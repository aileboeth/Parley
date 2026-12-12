//! Claude Code headless runner (`claude.exe -p`) with isolated `CLAUDE_CONFIG_DIR`
//! and surgical single-session UUID cleanup.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

use crate::claude_sync::{is_claude_home_initialized, sync_claude_env_block};
use crate::config::{normalize_path, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::{extract_json_fallback, TurnRequest, TurnResult, VendorRunner};
use crate::win_job::{run_process_in_job, ProcessCommand, ProcessResult, RunProcessOptions};

fn session_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .unwrap()
    })
}

/// Prefer native `claude.exe` over `claude.ps1` wrapper on Windows.
pub fn find_claude_binary() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let which_claude = which::which("claude").ok();
    if let Some(p) = &which_claude {
        if p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("exe"))
            .unwrap_or(false)
        {
            return Some(p.to_string_lossy().to_string());
        }
        if let Some(parent) = p.parent() {
            candidates.push(
                parent
                    .join("node_modules")
                    .join("@anthropic-ai")
                    .join("claude-code")
                    .join("bin")
                    .join("claude.exe"),
            );
        }
    }

    candidates.push(PathBuf::from(
        r"D:\Development\npm-global\node_modules\@anthropic-ai\claude-code\bin\claude.exe",
    ));
    if let Some(home) = dirs::home_dir() {
        candidates.push(
            home.join("AppData")
                .join("Roaming")
                .join("npm")
                .join("node_modules")
                .join("@anthropic-ai")
                .join("claude-code")
                .join("bin")
                .join("claude.exe"),
        );
    }

    for c in candidates {
        if c.is_file() {
            return Some(c.to_string_lossy().to_string());
        }
    }

    which_claude.map(|p| p.to_string_lossy().to_string())
}

pub struct ClaudeRunner {
    config: ParleyConfig,
}

impl ClaudeRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self { config }
    }

    fn ensure_empty_mcp(&self) -> Result<PathBuf> {
        let p = self.config.schemas_dir().join("empty_mcp.json");
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !p.is_file() {
            std::fs::write(&p, "{\"mcpServers\":{}}\n")?;
        }
        Ok(p)
    }

    pub fn build_argv(&self, req: &TurnRequest, assigned_session_id: &str) -> Result<Vec<String>> {
        let exe = find_claude_binary().ok_or_else(|| {
            ParleyError::Runner("Claude Code CLI (`claude.exe`) not found on PATH.".to_string())
        })?;
        let empty_mcp = self.ensure_empty_mcp()?;

        let mut argv = vec![
            exe,
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--mcp-config".to_string(),
            empty_mcp.to_string_lossy().to_string(),
            "--strict-mcp-config".to_string(),
            "--disable-slash-commands".to_string(),
            "--exclude-dynamic-system-prompt-sections".to_string(),
        ];

        if req.stream_partial_text {
            argv.push("--include-partial-messages".to_string());
        }

        if req.ephemeral {
            argv.push("--no-session-persistence".to_string());
        } else if !req.session_id.is_empty() {
            argv.push("-r".to_string());
            argv.push(req.session_id.clone());
        } else {
            argv.push("--session-id".to_string());
            argv.push(assigned_session_id.to_string());
        }

        if req.readonly && req.disable_all_tools {
            argv.extend([
                "--tools".to_string(),
                String::new(),
                "--permission-prompts".to_string(),
                "none".to_string(),
            ]);
        } else if req.readonly {
            let mut allowed_tools = vec![
                "Read".to_string(),
                "Grep".to_string(),
                "Glob".to_string(),
                "Bash(git diff:*)".to_string(),
                "Bash(git log:*)".to_string(),
                "Bash(git show:*)".to_string(),
                "Bash(git status:*)".to_string(),
            ];
            for extra in &req.extra_allowed_cmds {
                let cleaned = extra.trim();
                if !cleaned.is_empty() {
                    allowed_tools.push(format!("Bash({cleaned}:*)"));
                }
            }
            argv.extend([
                "--tools".to_string(),
                "Read,Grep,Glob,Bash".to_string(),
                "--allowedTools".to_string(),
                allowed_tools.join(","),
                "--disallowedTools".to_string(),
                "Edit,Write,NotebookEdit,Bash(git push:*),Bash(git commit:*)".to_string(),
                "--permission-prompts".to_string(),
                "none".to_string(),
            ]);
        } else {
            argv.extend([
                "--permission-mode".to_string(),
                "acceptEdits".to_string(),
                "--disallowedTools".to_string(),
                "Bash(git push:*)".to_string(),
                "--permission-prompts".to_string(),
                "none".to_string(),
            ]);
        }

        if !req.model.is_empty() {
            argv.push("--model".to_string());
            argv.push(req.model.clone());
        }
        if !req.effort.is_empty() {
            argv.push("--effort".to_string());
            argv.push(req.effort.clone());
        }
        if let Some(schema) = &req.schema {
            argv.push("--json-schema".to_string());
            argv.push(serde_json::to_string(schema)?);
        }

        Ok(argv)
    }

    pub fn parse_stream_json(proc_res: &ProcessResult, fallback_session_id: &str) -> TurnResult {
        let mut session_id = fallback_session_id.to_string();
        let mut result_text = String::new();
        let mut assistant_texts: Vec<String> = Vec::new();
        let mut structured: Option<Value> = None;
        let mut input_tokens: i64 = 0;
        let mut cache_read_tokens: i64 = 0;
        let mut output_tokens: i64 = 0;
        let mut error_msg = String::new();
        let mut is_error_event = false;

        for line in &proc_res.stdout_lines {
            let s = line.trim();
            if !s.starts_with('{') {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(s) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };

            if let Some(sid) = obj.get("session_id").and_then(Value::as_str) {
                if !sid.is_empty() {
                    session_id = sid.to_string();
                }
            }

            match obj.get("type").and_then(Value::as_str) {
                Some("assistant") => {
                    if let Some(blocks) = obj
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for b in blocks {
                            if b.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    if !t.is_empty() {
                                        assistant_texts.push(t.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                Some("result") => {
                    if obj.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                        is_error_event = true;
                    }
                    if let Some(so) = obj.get("structured_output") {
                        if so.is_object() {
                            structured = Some(so.clone());
                        }
                    }
                    if let Some(res_val) = obj.get("result") {
                        if let Some(s) = res_val.as_str() {
                            if !s.is_empty() {
                                result_text = s.to_string();
                            }
                        } else if res_val.is_object() {
                            if structured.is_none() {
                                structured = Some(res_val.clone());
                            }
                            result_text = serde_json::to_string(res_val).unwrap_or_default();
                        }
                    }
                    if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                        input_tokens = usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        cache_read_tokens = usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        output_tokens = usage
                            .get("output_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                    }
                    if let Some(err) = obj.get("error").and_then(Value::as_str) {
                        if !err.is_empty() {
                            error_msg = err.to_string();
                        }
                    } else if is_error_event && !result_text.is_empty() {
                        error_msg = result_text.clone();
                    }
                }
                _ => {}
            }
        }

        let raw_text = if !result_text.is_empty() {
            result_text
        } else {
            assistant_texts.join("\n").trim().to_string()
        };

        if structured.is_none() && !raw_text.is_empty() {
            structured = extract_json_fallback(&raw_text);
        }

        if proc_res.cancelled && error_msg.is_empty() {
            error_msg = "Cancelled".to_string();
        } else if proc_res.timed_out && error_msg.is_empty() {
            error_msg = format!("Claude turn timed out after {}s", proc_res.duration_sec);
        } else if proc_res.exit_code != 0 && error_msg.is_empty() {
            let trimmed: String = proc_res.stderr_text.trim().chars().take(500).collect();
            error_msg = if !trimmed.is_empty() {
                trimmed
            } else {
                format!("Claude exited with code {}", proc_res.exit_code)
            };
        }

        let ok = proc_res.exit_code == 0
            && !proc_res.timed_out
            && !proc_res.cancelled
            && !is_error_event;
        TurnResult {
            ok,
            exit_code: proc_res.exit_code,
            timed_out: proc_res.timed_out,
            session_id,
            raw_text,
            structured,
            input_tokens,
            cache_read_tokens,
            output_tokens,
            duration_sec: proc_res.duration_sec,
            error: error_msg,
        }
    }
}

impl VendorRunner for ClaudeRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Claude
    }

    fn detect(&self) -> VendorDiagnostic {
        let exe = find_claude_binary();
        let claude_home = self.config.claude_home();
        let auth_ready = is_claude_home_initialized(&claude_home);
        let login_cmd = format!(
            "$env:CLAUDE_CONFIG_DIR=\"{}\"; claude /login",
            claude_home.display()
        );
        let hint = if auth_ready {
            String::new()
        } else {
            format!("Isolated Claude seat home is not logged in yet. Run once in PowerShell: {login_cmd}")
        };
        VendorDiagnostic {
            vendor: Vendor::Claude,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: Some(claude_home.to_string_lossy().to_string()),
            auth_initialized: Some(auth_ready),
            login_command: Some(login_cmd),
            uses_user_config_toml: None,
            configured_model: None,
            model_provider: None,
            model_reasoning_effort: None,
            isolated_from_ide: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        sync_claude_env_block(&self.config.claude_home(), None);

        let assigned_sid = if !req.session_id.is_empty() {
            req.session_id.clone()
        } else if req.ephemeral {
            String::new()
        } else {
            Uuid::new_v4().to_string()
        };

        let argv = self.build_argv(req, &assigned_sid)?;
        let extra = [(
            "CLAUDE_CONFIG_DIR",
            self.config.claude_home().to_string_lossy().to_string(),
        )];
        let env = build_seat_env(
            &self.config.hooks_dir(),
            self.vendor().as_str(),
            req.port,
            Some(&extra),
        )?;

        let proc_res = run_process_in_job(RunProcessOptions {
            cmd: ProcessCommand::Argv(argv),
            cwd: &req.cwd,
            env: &env,
            stdin_text: Some(&req.prompt),
            timeout_sec: req.timeout_sec,
            log_path: Some(&req.log_path),
            cancel: req.cancel.clone(),
            on_stdout_line: req.on_stdout_line.clone(),
        })?;

        Ok(Self::parse_stream_json(&proc_res, &assigned_sid))
    }

    /// Delete ONE session's data from the isolated `claude-home`.
    ///
    /// Never runs `claude purge <worktree>` because all Claude delegate jobs of a repo
    /// share one fixed worktree; deleting the whole project would break follow-ups on
    /// sibling open jobs. Only removes UUID-named files strictly inside Parley's `claude-home`.
    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        let sid = session_id.trim();
        if sid.is_empty() {
            return CleanupResult {
                cleaned: true,
                reason: "no session_id to delete".to_string(),
                session_id: String::new(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }
        if !session_id_re().is_match(sid) {
            return CleanupResult {
                cleaned: false,
                reason: format!("Refused: unexpected session id format: {sid:?}"),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }

        let home = normalize_path(&self.config.claude_home());
        let mut targets: Vec<PathBuf> = Vec::new();

        let projects = home.join("projects");
        if projects.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&projects) {
                for entry in entries.flatten() {
                    let proj = entry.path();
                    if proj.is_dir() {
                        let jsonl = proj.join(format!("{sid}.jsonl"));
                        if jsonl.exists() {
                            targets.push(jsonl);
                        }
                        let dir = proj.join(sid);
                        if dir.exists() {
                            targets.push(dir);
                        }
                    }
                }
            }
        }
        for sub in ["file-history", "session-env"] {
            let p = home.join(sub).join(sid);
            if p.exists() {
                targets.push(p);
            }
        }

        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for p in targets {
            let norm_p = normalize_path(&p);
            if !norm_p.starts_with(&home) {
                errors.push(format!("outside claude-home: {}", p.display()));
                continue;
            }
            let res = if norm_p.is_dir() {
                std::fs::remove_dir_all(&norm_p)
            } else {
                std::fs::remove_file(&norm_p)
            };
            match res {
                Ok(()) => {
                    if let Ok(rel) = norm_p.strip_prefix(&home) {
                        removed.push(to_posix_string(rel));
                    }
                }
                Err(e) => {
                    errors.push(format!("{}: {}", norm_p.display(), e));
                }
            }
        }

        CleanupResult {
            cleaned: errors.is_empty(),
            reason: String::new(),
            session_id: sid.to_string(),
            removed,
            errors,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}
