//! Codex CLI headless runner (AppX `codex.exe exec` / `exec resume` / `delete --force`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde_json::Value;

use crate::config::ParleyConfig;
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::{extract_json_fallback, TurnRequest, TurnResult, VendorRunner};
use crate::win_job::{run_process_in_job, ProcessCommand, ProcessResult, RunProcessOptions};

/// Locate `codex.exe` from PATH or dynamically from the Windows `OpenAI.Codex` AppX package.
pub fn find_codex_binary() -> Option<String> {
    if let Ok(p) = which::which("codex") {
        return Some(p.to_string_lossy().to_string());
    }

    #[cfg(windows)]
    {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-Command",
            "(Get-AppxPackage OpenAI.Codex | Select-Object -First 1).InstallLocation",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        if let Ok(out) = cmd.output() {
            let install_loc = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !install_loc.is_empty() {
                let candidate = PathBuf::from(&install_loc)
                    .join("app")
                    .join("resources")
                    .join("codex.exe");
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
        }
    }

    None
}

#[derive(Debug, Default, Clone)]
pub struct CodexUserConfigMeta {
    pub configured_model: String,
    pub model_provider: String,
    pub model_reasoning_effort: String,
}

/// Read ONLY sanitized non-secret model metadata from `~/.codex/config.toml`.
pub fn inspect_codex_user_config(config_path: Option<&Path>) -> CodexUserConfigMeta {
    let path = config_path
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex").join("config.toml")));
    let Some(p) = path else {
        return CodexUserConfigMeta::default();
    };
    let Ok(raw) = std::fs::read_to_string(p) else {
        return CodexUserConfigMeta::default();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = toml::from_str::<toml::Value>(clean) else {
        return CodexUserConfigMeta::default();
    };
    let Some(tbl) = val.as_table() else {
        return CodexUserConfigMeta::default();
    };
    CodexUserConfigMeta {
        configured_model: tbl
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        model_provider: tbl
            .get("model_provider")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        model_reasoning_effort: tbl
            .get("model_reasoning_effort")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

pub struct CodexRunner {
    config: ParleyConfig,
    cached_binary: Mutex<Option<String>>,
}

impl CodexRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self {
            config,
            cached_binary: Mutex::new(None),
        }
    }

    fn binary(&self) -> Option<String> {
        let mut guard = self.cached_binary.lock().expect("codex binary lock");
        if let Some(b) = guard.as_ref() {
            if Path::new(b).is_file() {
                return Some(b.clone());
            }
        }
        let found = find_codex_binary();
        *guard = found.clone();
        found
    }

    fn write_schema_file(&self, kind: &str, schema: &Value) -> Result<PathBuf> {
        let dir = self.config.schemas_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("codex_{kind}_schema.json"));
        let content = format!("{}\n", serde_json::to_string_pretty(schema)?);
        let needs_write = match std::fs::read_to_string(&path) {
            Ok(existing) => existing != content,
            Err(_) => true,
        };
        if needs_write {
            std::fs::write(&path, content)?;
        }
        Ok(path)
    }

    pub fn build_argv(
        &self,
        req: &TurnRequest,
        schema_file: Option<&Path>,
        last_msg_file: &Path,
    ) -> Result<Vec<String>> {
        let exe = self.binary().ok_or_else(|| {
            ParleyError::Runner("Codex CLI (`codex.exe`) not found on PATH or AppX.".to_string())
        })?;

        let sandbox = if req.readonly {
            "read-only"
        } else {
            "workspace-write"
        };
        let is_resume = !req.session_id.is_empty() && !req.ephemeral;

        let mut argv = if is_resume {
            vec![
                exe,
                "exec".to_string(),
                "resume".to_string(),
                req.session_id.clone(),
            ]
        } else {
            vec![exe, "exec".to_string()]
        };

        argv.extend([
            "--disable".to_string(),
            "hooks".to_string(),
            "-c".to_string(),
            "notify=[]".to_string(),
            "-c".to_string(),
            "approval_policy=\"never\"".to_string(),
            "-c".to_string(),
            format!("sandbox_mode=\"{sandbox}\""),
            "--json".to_string(),
            "-o".to_string(),
            last_msg_file.to_string_lossy().to_string(),
        ]);

        if req.skip_git_repo_check {
            argv.push("--skip-git-repo-check".to_string());
        }
        if req.ephemeral && !is_resume {
            argv.push("--ephemeral".to_string());
        }
        if !req.model.is_empty() {
            argv.push("-m".to_string());
            argv.push(req.model.clone());
        }
        if !req.effort.is_empty() {
            argv.push("-c".to_string());
            argv.push(format!("model_reasoning_effort=\"{}\"", req.effort));
        }
        if let Some(sf) = schema_file {
            argv.push("--output-schema".to_string());
            argv.push(sf.to_string_lossy().to_string());
        }

        argv.push("-".to_string());
        Ok(argv)
    }

    pub fn parse_jsonl(
        proc_res: &ProcessResult,
        fallback_session_id: &str,
        last_msg_file: Option<&Path>,
    ) -> TurnResult {
        let mut thread_id = fallback_session_id.to_string();
        let mut agent_messages: Vec<String> = Vec::new();
        let mut input_tokens: i64 = 0;
        let mut cache_read_tokens: i64 = 0;
        let mut output_tokens: i64 = 0;
        let mut error_msg = String::new();
        let mut turn_failed = false;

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

            match obj.get("type").and_then(Value::as_str) {
                Some("thread.started") => {
                    if let Some(tid) = obj.get("thread_id").and_then(Value::as_str) {
                        if !tid.is_empty() {
                            thread_id = tid.to_string();
                        }
                    }
                }
                Some("item.completed") => {
                    if let Some(item) = obj.get("item").and_then(Value::as_object) {
                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                        if itype == "agent_message" || itype == "message" {
                            if let Some(txt) = item.get("text").and_then(Value::as_str) {
                                if !txt.is_empty() {
                                    agent_messages.push(txt.to_string());
                                }
                            }
                        }
                    }
                }
                Some("turn.completed") => {
                    if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                        input_tokens += usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        cache_read_tokens += usage
                            .get("cached_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        output_tokens += usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
                    }
                }
                Some("error") | Some("turn.failed") => {
                    turn_failed = true;
                    if let Some(msg) = obj
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("message").and_then(Value::as_str))
                    {
                        error_msg = msg.to_string();
                    }
                }
                _ => {}
            }
        }

        let mut raw_text = last_msg_file
            .filter(|p| p.is_file())
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if raw_text.is_empty() {
            if let Some(last) = agent_messages.last() {
                raw_text = last.trim().to_string();
            }
        }

        let structured = if raw_text.is_empty() {
            None
        } else {
            extract_json_fallback(&raw_text)
        };

        if proc_res.cancelled && error_msg.is_empty() {
            error_msg = "Cancelled".to_string();
        } else if proc_res.timed_out && error_msg.is_empty() {
            error_msg = format!("Codex turn timed out after {}s", proc_res.duration_sec);
        } else if proc_res.exit_code != 0 && error_msg.is_empty() {
            let trimmed: String = proc_res.stderr_text.trim().chars().take(500).collect();
            error_msg = if !trimmed.is_empty() {
                trimmed
            } else {
                format!("Codex exited with code {}", proc_res.exit_code)
            };
        }

        let ok = proc_res.exit_code == 0
            && !proc_res.timed_out
            && !proc_res.cancelled
            && !turn_failed;
        TurnResult {
            ok,
            exit_code: proc_res.exit_code,
            timed_out: proc_res.timed_out,
            session_id: thread_id,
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

impl VendorRunner for CodexRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Codex
    }

    fn detect(&self) -> VendorDiagnostic {
        let exe = self.binary();
        let meta = inspect_codex_user_config(None);
        let hint = if exe.is_some() {
            String::new()
        } else {
            "Install OpenAI Codex CLI or OpenAI.Codex desktop package.".to_string()
        };
        VendorDiagnostic {
            vendor: Vendor::Codex,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: None,
            auth_initialized: None,
            login_command: None,
            uses_user_config_toml: Some(true),
            configured_model: Some(meta.configured_model),
            model_provider: Some(meta.model_provider),
            model_reasoning_effort: Some(meta.model_reasoning_effort),
            isolated_from_ide: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        let schema_file = match &req.schema {
            Some(s) => Some(self.write_schema_file(req.kind.as_str(), s)?),
            None => None,
        };
        let last_msg_file = req
            .log_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("turn_{}_last.txt", req.turn_no));

        let argv = self.build_argv(req, schema_file.as_deref(), &last_msg_file)?;
        let env = build_seat_env(
            &self.config.hooks_dir(),
            self.vendor().as_str(),
            req.port,
            None,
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

        Ok(Self::parse_jsonl(
            &proc_res,
            &req.session_id,
            Some(&last_msg_file),
        ))
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        let Some(exe) = self.binary() else {
            return CleanupResult {
                cleaned: false,
                reason: "codex binary not found".to_string(),
                session_id: session_id.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        };
        if session_id.trim().is_empty() {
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

        let mut cmd = Command::new(&exe);
        cmd.args(["delete", "--force", session_id])
            .env("NO_PROXY", "127.0.0.1,localhost,::1")
            .env("no_proxy", "127.0.0.1,localhost,::1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }

        match cmd.output() {
            Ok(out) => {
                let code = out.status.code().unwrap_or(-1);
                CleanupResult {
                    cleaned: code == 0,
                    reason: String::new(),
                    session_id: session_id.to_string(),
                    removed: Vec::new(),
                    errors: Vec::new(),
                    exit_code: Some(code),
                    stdout: String::from_utf8_lossy(&out.stdout)
                        .trim()
                        .chars()
                        .take(300)
                        .collect(),
                    stderr: String::from_utf8_lossy(&out.stderr)
                        .trim()
                        .chars()
                        .take(300)
                        .collect(),
                }
            }
            Err(e) => CleanupResult {
                cleaned: false,
                reason: e.to_string(),
                session_id: session_id.to_string(),
                removed: Vec::new(),
                errors: vec![e.to_string()],
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            },
        }
    }
}
