//! Antigravity CLI headless runner (`agy.exe -p=...` / `--conversation` / `conversations clean`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::config::{normalize_path, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::{extract_json_fallback, TurnRequest, TurnResult, VendorRunner};
use crate::win_job::{run_process_in_job, ProcessCommand, ProcessResult, RunProcessOptions};

pub const MAX_INLINE_PROMPT_CHARS: usize = 16_000;

pub fn find_agy_binary() -> Option<String> {
    if let Ok(p) = which::which("agy") {
        return Some(p.to_string_lossy().to_string());
    }
    if let Some(home) = dirs::home_dir() {
        let default_win = home
            .join("AppData")
            .join("Local")
            .join("agy")
            .join("bin")
            .join("agy.exe");
        if default_win.is_file() {
            return Some(default_win.to_string_lossy().to_string());
        }
    }
    None
}

pub struct AgyRunner {
    config: ParleyConfig,
}

impl AgyRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self { config }
    }

    fn write_schema_file(&self, kind: &str, schema: &Value) -> Result<PathBuf> {
        let dir = self.config.schemas_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("agy_{kind}_schema.json"));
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
        prompt_arg: &str,
        schema_file: Option<&Path>,
    ) -> Result<Vec<String>> {
        let exe = find_agy_binary().ok_or_else(|| {
            ParleyError::Runner("Antigravity CLI (`agy.exe`) not found.".to_string())
        })?;

        let timeout_i = (req.timeout_sec as i64).max(30);
        let mut argv = vec![
            exe,
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--disable-slash-commands".to_string(),
            "--print-timeout".to_string(),
            format!("{timeout_i}s"),
        ];

        if !req.session_id.is_empty() && !req.ephemeral {
            argv.push("--conversation".to_string());
            argv.push(req.session_id.clone());
        }

        if req.readonly {
            argv.push("--sandbox".to_string());
        } else {
            argv.push("--sandbox".to_string());
            argv.push("--dangerously-skip-permissions".to_string());
        }

        if !req.model.is_empty() {
            argv.push("--model".to_string());
            argv.push(req.model.clone());
        }
        if !req.effort.is_empty() {
            argv.push("--effort".to_string());
            argv.push(req.effort.clone());
        }
        if let Some(sf) = schema_file {
            argv.push("--json-schema".to_string());
            argv.push(sf.to_string_lossy().to_string());
        }

        // `-p=<prompt>` attached form avoids `-p -` being parsed as literal "-".
        argv.push(format!("-p={prompt_arg}"));
        Ok(argv)
    }

    pub fn parse_stream_json(proc_res: &ProcessResult, fallback_session_id: &str) -> TurnResult {
        let mut conv_id = fallback_session_id.to_string();
        let mut response_text = String::new();
        let mut deltas: Vec<String> = Vec::new();
        let mut input_tokens: i64 = 0;
        let mut cache_read_tokens: i64 = 0;
        let mut output_tokens: i64 = 0;
        let mut status_str = String::new();
        let mut error_msg = String::new();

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

            if let Some(cid) = obj.get("conversation_id").and_then(Value::as_str) {
                if !cid.is_empty() {
                    conv_id = cid.to_string();
                }
            }

            match obj.get("event").and_then(Value::as_str) {
                Some("step_update") => {
                    if let Some(su) = obj.get("step_update").and_then(Value::as_object) {
                        if let Some(cid) = su.get("conversation_id").and_then(Value::as_str) {
                            if !cid.is_empty() {
                                conv_id = cid.to_string();
                            }
                        }
                        if su.get("step_type").and_then(Value::as_str) == Some("agent_response") {
                            if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                                if !delta.is_empty() {
                                    deltas.push(delta.to_string());
                                }
                            }
                        }
                    }
                }
                Some("result") => {
                    if let Some(res) = obj.get("result").and_then(Value::as_object) {
                        if let Some(cid) = res.get("conversation_id").and_then(Value::as_str) {
                            if !cid.is_empty() {
                                conv_id = cid.to_string();
                            }
                        }
                        if let Some(st) = res.get("status").and_then(Value::as_str) {
                            status_str = st.to_string();
                        }
                        if let Some(resp) = res.get("response").and_then(Value::as_str) {
                            if !resp.is_empty() {
                                response_text = resp.to_string();
                            }
                        }
                        if let Some(err) = res.get("error").and_then(Value::as_str) {
                            if !err.is_empty() {
                                error_msg = err.to_string();
                            }
                        }
                        if let Some(usage) = res.get("usage").and_then(Value::as_object) {
                            input_tokens =
                                usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                            cache_read_tokens = usage
                                .get("cache_read_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            output_tokens =
                                usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
        }

        let raw_text = if !response_text.is_empty() {
            response_text.trim().to_string()
        } else {
            deltas.concat().trim().to_string()
        };

        let structured = if raw_text.is_empty() {
            None
        } else {
            extract_json_fallback(&raw_text)
        };

        let status_upper = status_str.to_ascii_uppercase();
        let status_ok = status_str.is_empty() || status_upper == "SUCCESS" || status_upper == "OK";

        if proc_res.cancelled && error_msg.is_empty() {
            error_msg = "Cancelled".to_string();
        } else if proc_res.timed_out && error_msg.is_empty() {
            error_msg = format!("Antigravity turn timed out after {}s", proc_res.duration_sec);
        } else if proc_res.exit_code != 0 && error_msg.is_empty() {
            let trimmed: String = proc_res.stderr_text.trim().chars().take(500).collect();
            error_msg = if !trimmed.is_empty() {
                trimmed
            } else {
                format!("agy exited with code {}", proc_res.exit_code)
            };
        } else if !status_ok && error_msg.is_empty() {
            error_msg = format!("agy returned status={status_str}");
        }

        let ok = proc_res.exit_code == 0 && !proc_res.timed_out && !proc_res.cancelled && status_ok;
        TurnResult {
            ok,
            exit_code: proc_res.exit_code,
            timed_out: proc_res.timed_out,
            session_id: conv_id,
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

impl VendorRunner for AgyRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Agy
    }

    fn detect(&self) -> VendorDiagnostic {
        let exe = find_agy_binary();
        let hint = if exe.is_some() {
            String::new()
        } else {
            "Install Antigravity CLI (`agy.exe`).".to_string()
        };
        VendorDiagnostic {
            vendor: Vendor::Agy,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: None,
            auth_initialized: None,
            login_command: None,
            uses_user_config_toml: None,
            configured_model: None,
            model_provider: None,
            model_reasoning_effort: None,
            isolated_from_ide: Some(true),
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        let prompt_arg = if req.prompt.chars().count() > MAX_INLINE_PROMPT_CHARS
            || req.prompt.contains('\0')
        {
            let prompt_file = req
                .log_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("turn_{}_prompt.md", req.turn_no));
            if let Some(parent) = prompt_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&prompt_file, &req.prompt)?;
            format!(
                "Read and execute the complete task instructions in {}. Follow all constraints inside that file.",
                to_posix_string(&normalize_path(&prompt_file))
            )
        } else {
            req.prompt.clone()
        };

        let schema_file = match &req.schema {
            Some(s) => Some(self.write_schema_file(req.kind.as_str(), s)?),
            None => None,
        };
        let argv = self.build_argv(req, &prompt_arg, schema_file.as_deref())?;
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
            stdin_text: None,
            timeout_sec: req.timeout_sec + 15.0,
            log_path: Some(&req.log_path),
            cancel: req.cancel.clone(),
            on_stdout_line: req.on_stdout_line.clone(),
        })?;

        let result = Self::parse_stream_json(&proc_res, &req.session_id);
        if req.ephemeral && !result.session_id.is_empty() {
            let _ = self.cleanup_session(&result.session_id, None);
        }
        Ok(result)
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        let Some(exe) = find_agy_binary() else {
            return CleanupResult {
                cleaned: false,
                reason: "agy binary not found".to_string(),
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
                reason: "no conversation_id to delete".to_string(),
                session_id: String::new(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }

        let mut cmd = Command::new(&exe);
        cmd.args(["conversations", "clean", "-y", session_id])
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
