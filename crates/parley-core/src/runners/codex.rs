//! Codex CLI headless runner (`codex.exe exec` / `exec resume` / `delete --force`)
//! with universal Codex Shadow Home isolation, accurate OpenAI token accounting
//! (non-double-counted `cached_input_tokens`), and typed session error classification.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::Value;
use uuid::Uuid;

use crate::codex_sync::{prepare_codex_shadow_home, resolve_source_codex_home};
use crate::config::{normalize_path, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::claude::{
    ensure_loopback_no_proxy, is_symlink_or_reparse, sanitize_claude_env,
};
use crate::runners::{
    extract_json_fallback, extract_rate_limit_reset_hint, format_turn_timeout_error,
    resolve_turn_timeouts, SessionErrorKind, TurnRequest, TurnResult, VendorRunner,
};
use crate::win_job::{
    run_process_in_job, run_process_in_job_watched, ProcessCommand, ProcessResult,
    RunProcessOptions,
};

/// Safe per-section byte budget for Codex `developer_instructions` (below Codex's 4KB truncation cap).
pub const MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES: usize = 3_900;

/// Validate a Codex thread/session ID before passing it to `codex delete --force -- <id>`.
pub fn is_safe_codex_session_id(sid: &str) -> bool {
    !sid.is_empty()
        && sid.len() <= 128
        && !sid.starts_with('-')
        && !sid.contains("..")
        && sid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Mirror `prepare_codex_shadow_home`'s isolation check so `cleanup_session` targets the exact
/// same Codex home directory that `run_turn` actually used (instead of assuming `codex-home`
/// being an existing directory implies isolation was active).
pub fn should_use_codex_shadow_home(cfg: &ParleyConfig, source_override: Option<&Path>) -> bool {
    if !cfg.isolate_codex_home {
        return false;
    }
    let shadow_home = cfg.codex_home();
    if !shadow_home.is_dir() {
        return false;
    }
    let source = source_override
        .map(PathBuf::from)
        .or_else(|| resolve_source_codex_home(&shadow_home));
    match source {
        Some(src) if src.is_dir() => normalize_path(&src) != normalize_path(&shadow_home),
        _ => false,
    }
}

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
    pub model_catalog_json: String,
    pub custom_provider_ready: bool,
}

/// Read ONLY sanitized non-secret model metadata from `$CODEX_HOME/config.toml` or `~/.codex/config.toml`.
pub fn inspect_codex_user_config(config_path: Option<&Path>) -> CodexUserConfigMeta {
    let path = config_path.map(PathBuf::from).or_else(|| {
        for (k, v) in std::env::vars() {
            if k.eq_ignore_ascii_case("CODEX_HOME") && !v.trim().is_empty() {
                return Some(PathBuf::from(v.trim()).join("config.toml"));
            }
        }
        dirs::home_dir().map(|h| h.join(".codex").join("config.toml"))
    });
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
    let model_provider = tbl
        .get("model_provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let custom_provider_ready = if !model_provider.is_empty() {
        tbl.get("model_providers")
            .and_then(|v| v.as_table())
            .and_then(|mp| mp.get(&model_provider))
            .and_then(|v| v.as_table())
            .map(|ptbl| {
                let no_openai_auth = ptbl
                    .get("requires_openai_auth")
                    .and_then(|v| v.as_bool())
                    == Some(false);
                let has_bearer = ptbl
                    .get("experimental_bearer_token")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                let has_env_key = ["env_key", "bearer_token_env_var"]
                    .iter()
                    .filter_map(|k| ptbl.get(*k).and_then(|v| v.as_str()))
                    .any(|env_name| {
                        std::env::var(env_name)
                            .map(|v| !v.trim().is_empty())
                            .unwrap_or(false)
                    });
                no_openai_auth || has_bearer || has_env_key
            })
            .unwrap_or(false)
    } else {
        false
    };
    CodexUserConfigMeta {
        configured_model: tbl
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        model_provider,
        model_reasoning_effort: tbl
            .get("model_reasoning_effort")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        model_catalog_json: tbl
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        custom_provider_ready,
    }
}

/// Truncate UTF-8 text cleanly at a character boundary so it fits within `max_bytes`.
fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Classify a failed Codex turn into a typed `SessionErrorKind`.
pub fn classify_codex_error(error_msg: &str, stderr_text: &str) -> SessionErrorKind {
    let combined = format!("{error_msg}\n{stderr_text}");
    let lower = combined.to_ascii_lowercase();

    if lower.contains("not logged in")
        || lower.contains("invalid_api_key")
        || lower.contains("invalid api key")
        || lower.contains("authentication failed")
        || lower.contains("unauthorized")
    {
        return SessionErrorKind::AuthRequired;
    }
    if lower.contains("no rollout found")
        || lower.contains("thread not found")
        || lower.contains("conversation not found")
        || lower.contains("session not found")
    {
        return SessionErrorKind::SessionMissing;
    }
    if lower.contains("is archived") || lower.contains("thread archived") {
        return SessionErrorKind::SessionArchived;
    }
    if lower.contains("already has an active writer")
        || lower.contains("is closing")
        || lower.contains("active writer")
    {
        return SessionErrorKind::SessionInUse;
    }
    if lower.contains("context_length_exceeded")
        || lower.contains("context window")
        || lower.contains("context length")
        || lower.contains("maximum context")
        || lower.contains("prompt is too long")
    {
        return SessionErrorKind::ContextFull;
    }
    if lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("usage limit")
        || lower.contains("quota exceeded")
    {
        let hint = extract_rate_limit_reset_hint(&combined);
        return SessionErrorKind::RateLimited { reset_hint: hint };
    }

    SessionErrorKind::Other
}

pub struct CodexRunner {
    config: Arc<RwLock<ParleyConfig>>,
    cached_binary: Mutex<Option<String>>,
}

impl CodexRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            cached_binary: Mutex::new(None),
        }
    }

    pub fn with_shared_config(config: Arc<RwLock<ParleyConfig>>) -> Self {
        Self {
            config,
            cached_binary: Mutex::new(None),
        }
    }

    fn cfg(&self) -> ParleyConfig {
        self.config.read().expect("codex config lock").clone()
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
        let dir = self.cfg().schemas_dir();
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
        self.build_argv_for_binary(exe, req, schema_file, last_msg_file)
    }

    /// Build Codex CLI argv for a specific binary path (also used by unit tests).
    pub fn build_argv_for_binary(
        &self,
        exe: String,
        req: &TurnRequest,
        schema_file: Option<&Path>,
        last_msg_file: &Path,
    ) -> Result<Vec<String>> {
        let sandbox = if req.readonly {
            "read-only"
        } else {
            "danger-full-access"
        };
        let ephemeral = req.is_ephemeral();
        let is_resume = !req.session_id.is_empty() && !ephemeral;

        let mut argv = vec![exe, "exec".to_string()];

        // Forward additional directories before any `resume` subcommand (Codex clap defines
        // `--add-dir` on `codex exec`, which applies to both fresh and `resume` invocations).
        if !req.disable_all_tools {
            for dir in crate::runners::dedup_normalized_dirs(&req.add_dirs) {
                argv.push("--add-dir".to_string());
                argv.push(dir.to_string_lossy().to_string());
            }
        }

        if is_resume {
            argv.push("resume".to_string());
            argv.push(req.session_id.clone());
        }

        // Attach local images via `-i <path>` BEFORE `--disable` so clap never confuses
        // the trailing `-` (stdin prompt) with a variadic `<FILE>...` argument.
        for img_path in &req.image_paths {
            if img_path.as_os_str().is_empty() {
                continue;
            }
            argv.push("-i".to_string());
            argv.push(img_path.to_string_lossy().to_string());
        }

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

        // Inject immutable launch system prompt ONLY on fresh turns (never on `exec resume`),
        // staying strictly under Codex's 4KB per-section truncation cap.
        if !is_resume {
            if let Some(sp) = req
                .system_prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let bounded = truncate_utf8_bytes(sp, MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES);
                let encoded = serde_json::to_string(bounded)?;
                argv.push("-c".to_string());
                argv.push(format!("developer_instructions={encoded}"));
            }
        }

        if req.skip_git_repo_check {
            argv.push("--skip-git-repo-check".to_string());
        }
        if ephemeral && !is_resume {
            argv.push("--ephemeral".to_string());
        }
        if !req.model.is_empty() {
            argv.push("-m".to_string());
            argv.push(req.model.clone());
        }
        let effort = req.effort.trim();
        if !effort.is_empty() {
            if effort.chars().any(|c| c.is_control()) {
                return Err(ParleyError::InvalidInput(
                    "Invalid Codex reasoning effort value".to_string(),
                ));
            }
            let encoded_effort = serde_json::to_string(effort)?;
            argv.push("-c".to_string());
            argv.push(format!("model_reasoning_effort={encoded_effort}"));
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
        let mut observed_thread_id: Option<String> = None;
        let mut agent_messages: Vec<String> = Vec::new();
        let mut uncached_input_tokens: i64 = 0;
        let mut cache_read_tokens: i64 = 0;
        let mut output_tokens: i64 = 0;
        let mut last_turn_context_tokens: Option<u64> = None;
        let mut tool_steps_in_turn: u64 = 0;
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
                            observed_thread_id = Some(tid.to_string());
                        }
                    }
                }
                Some("turn.started") => {
                    tool_steps_in_turn = 0;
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
                        } else if matches!(
                            itype,
                            "command_execution" | "file_change" | "mcp_tool_call" | "web_search"
                        ) {
                            tool_steps_in_turn = tool_steps_in_turn.saturating_add(1);
                        }
                    }
                }
                Some("turn.completed") => {
                    // A completed turn recovers from earlier transient `type: "error"` notices
                    // (e.g. `Reconnecting... 1/5`).
                    turn_failed = false;
                    error_msg.clear();
                    if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                        // OpenAI `cached_input_tokens` is a SUBSET of `input_tokens` —
                        // NEVER add them together! Store uncached input in `input_tokens`
                        // so downstream `input_tokens + cache_read_tokens` equals true total
                        // input without double-counting.
                        let raw_input = usage
                            .get("input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0);
                        let cached = usage
                            .get("cached_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0)
                            .min(raw_input);
                        uncached_input_tokens += raw_input - cached;
                        cache_read_tokens += cached;
                        output_tokens += usage
                            .get("output_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0);
                        // `turn.completed.usage.input_tokens` is cumulative across all tool steps
                        // in the turn; prefer explicit `last_input_tokens` when present, keep
                        // exact `raw_input` on single-step turns, and normalize multi-step turns
                        // by `(tool_steps_in_turn + 1)` to prevent N× context window inflation.
                        if let Some(last_in) = usage
                            .get("last_input_tokens")
                            .and_then(Value::as_u64)
                            .filter(|&v| v > 0)
                        {
                            last_turn_context_tokens = Some(last_in);
                        } else if raw_input > 0 {
                            let step_divisor = tool_steps_in_turn.saturating_add(1);
                            last_turn_context_tokens = Some((raw_input as u64) / step_divisor);
                        }
                    }
                    tool_steps_in_turn = 0;
                }
                Some("error") => {
                    let msg = obj
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("message").and_then(Value::as_str))
                        .unwrap_or("");
                    let low = msg.trim().to_ascii_lowercase();
                    let is_transient_reconnect =
                        low.starts_with("reconnecting") || low.contains("reconnecting...");
                    if !is_transient_reconnect {
                        turn_failed = true;
                        if !msg.is_empty() {
                            error_msg = msg.to_string();
                        }
                    }
                }
                Some("turn.failed") => {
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
            error_msg = format_turn_timeout_error(
                "Codex",
                proc_res.duration_sec,
                proc_res.timed_out_idle,
                None,
            );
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

        let session_error_kind = if ok {
            None
        } else {
            Some(classify_codex_error(&error_msg, &proc_res.stderr_text))
        };

        // CRITICAL: Never return a dead fallback_session_id when resume fails with
        // SessionMissing / SessionArchived / AuthRequired, or when Turn 1 fails.
        let session_id = if matches!(
            session_error_kind,
            Some(
                SessionErrorKind::SessionMissing
                    | SessionErrorKind::SessionArchived
                    | SessionErrorKind::AuthRequired
            )
        ) {
            String::new()
        } else if !ok && fallback_session_id.is_empty() {
            String::new()
        } else if let Some(tid) = observed_thread_id {
            tid
        } else if ok {
            fallback_session_id.to_string()
        } else {
            String::new()
        };

        TurnResult {
            ok,
            exit_code: proc_res.exit_code,
            timed_out: proc_res.timed_out,
            timed_out_idle: proc_res.timed_out_idle,
            session_id,
            raw_text,
            structured,
            input_tokens: uncached_input_tokens,
            cache_read_tokens,
            output_tokens,
            duration_sec: proc_res.duration_sec,
            error: error_msg,
            session_error_kind,
            last_turn_context_tokens,
            cache_creation_tokens: None,
            quota: None,
            api_calls: None,
            session_cost_usd: None,
        }
    }
}

impl VendorRunner for CodexRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Codex
    }

    fn detect(&self) -> VendorDiagnostic {
        let cfg = self.cfg();
        let exe = self.binary();
        let meta = inspect_codex_user_config(None);

        let (auth_initialized, auth_method) = if exe.is_none() {
            (None, None)
        } else if meta.custom_provider_ready {
            (Some(true), Some("custom_provider".to_string()))
        } else if std::env::var("OPENAI_API_KEY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            (Some(true), Some("api_key".to_string()))
        } else if resolve_source_codex_home(&cfg.codex_home())
            .map(|d| d.join("auth.json").is_file())
            .unwrap_or(false)
        {
            (Some(true), Some("chatgpt".to_string()))
        } else if let Some(bin) = exe.as_deref() {
            let mut env: HashMap<String, String> = std::env::vars().collect();
            sanitize_claude_env(&mut env);
            ensure_loopback_no_proxy(&mut env);
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            match run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Argv(vec![
                    bin.to_string(),
                    "login".to_string(),
                    "status".to_string(),
                ]),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 5.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            }) {
                Ok(res) if !res.timed_out && res.exit_code == 0 => {
                    (Some(true), Some("chatgpt".to_string()))
                }
                Ok(res) if !res.timed_out => {
                    let combined =
                        format!("{}\n{}", res.stdout_lines.join("\n"), res.stderr_text)
                            .to_ascii_lowercase();
                    if combined.contains("not logged in") {
                        (Some(false), None)
                    } else {
                        (None, None)
                    }
                }
                _ => (None, None),
            }
        } else {
            (None, None)
        };

        let hint = if exe.is_none() {
            "Install OpenAI Codex CLI or OpenAI.Codex desktop package.".to_string()
        } else if auth_initialized == Some(false) {
            "Codex CLI is not logged in yet. Run `codex login` or configure a provider in `~/.codex/config.toml`.".to_string()
        } else {
            String::new()
        };
        VendorDiagnostic {
            vendor: Vendor::Codex,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: None,
            auth_initialized,
            login_command: Some("codex login".to_string()),
            uses_user_config_toml: Some(true),
            configured_model: Some(meta.configured_model),
            model_provider: Some(meta.model_provider),
            model_reasoning_effort: Some(meta.model_reasoning_effort),
            isolated_from_ide: Some(cfg.isolate_codex_home),
            auth_method,
            plan_tier: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        let cfg = self.cfg();
        let shadow_home = cfg.codex_home();
        let shadow_report =
            prepare_codex_shadow_home(&shadow_home, None, cfg.isolate_codex_home);

        let schema_file = match &req.schema {
            Some(s) => Some(self.write_schema_file(req.kind.as_str(), s)?),
            None => None,
        };
        struct TempFileGuard(PathBuf);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let last_msg_dir = req.log_path.parent().unwrap_or_else(|| Path::new("."));
        let _ = std::fs::create_dir_all(last_msg_dir);
        let last_msg_file = last_msg_dir.join(format!(
            "turn_{}_last_{}.txt",
            req.turn_no,
            Uuid::new_v4().simple()
        ));
        let _ = std::fs::remove_file(&last_msg_file);
        let _last_msg_guard = TempFileGuard(last_msg_file.clone());

        let argv = self.build_argv(req, schema_file.as_deref(), &last_msg_file)?;
        let mut env = build_seat_env(
            &cfg.hooks_dir(),
            self.vendor().as_str(),
            req.port,
            None,
        )?;
        sanitize_claude_env(&mut env);
        if shadow_report.isolated {
            env.retain(|k, _| !k.eq_ignore_ascii_case("CODEX_HOME"));
            env.insert(
                "CODEX_HOME".to_string(),
                shadow_home.to_string_lossy().to_string(),
            );
        }

        let timeouts = resolve_turn_timeouts(&cfg, req);
        let proc_res = run_process_in_job_watched(
            RunProcessOptions {
                cmd: ProcessCommand::Argv(argv),
                cwd: &req.cwd,
                env: &env,
                stdin_text: Some(&req.prompt),
                timeout_sec: timeouts.hard_timeout_sec,
                log_path: Some(&req.log_path),
                cancel: req.cancel.clone(),
                on_stdout_line: req.on_stdout_line.clone(),
            },
            timeouts.idle_timeout_sec,
            &req.activity,
        )?;

        let mut res = Self::parse_jsonl(&proc_res, &req.session_id, Some(&last_msg_file));
        if proc_res.timed_out && proc_res.timed_out_idle {
            res.error = format_turn_timeout_error(
                "Codex",
                proc_res.duration_sec,
                true,
                timeouts.idle_timeout_sec,
            );
        }
        Ok(res)
    }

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
        if !is_safe_codex_session_id(sid) {
            return CleanupResult {
                cleaned: false,
                reason: format!("Refused: unexpected codex session id {sid:?}"),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }
        let cfg = self.cfg();
        let mut cli_ok = false;
        let mut exit_code = None;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut reason = String::new();

        if let Some(exe) = self.binary() {
            let mut env: HashMap<String, String> = std::env::vars().collect();
            sanitize_claude_env(&mut env);
            ensure_loopback_no_proxy(&mut env);

            if should_use_codex_shadow_home(&cfg, None) {
                env.retain(|k, _| !k.eq_ignore_ascii_case("CODEX_HOME"));
                env.insert(
                    "CODEX_HOME".to_string(),
                    cfg.codex_home().to_string_lossy().to_string(),
                );
            }

            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            match run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Argv(vec![
                    exe,
                    "delete".to_string(),
                    "--force".to_string(),
                    "--".to_string(),
                    sid.to_string(),
                ]),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            }) {
                Ok(res) if res.timed_out => {
                    exit_code = Some(res.exit_code);
                    reason = "codex delete timed out after 15s".to_string();
                    stdout = res
                        .stdout_lines
                        .join("\n")
                        .trim()
                        .chars()
                        .take(300)
                        .collect();
                    stderr = res.stderr_text.trim().chars().take(300).collect();
                }
                Ok(res) => {
                    exit_code = Some(res.exit_code);
                    cli_ok = res.exit_code == 0;
                    stdout = res
                        .stdout_lines
                        .join("\n")
                        .trim()
                        .chars()
                        .take(300)
                        .collect();
                    stderr = res.stderr_text.trim().chars().take(300).collect();
                }
                Err(e) => {
                    reason = e.to_string();
                }
            }
        } else {
            reason = "codex binary not found".to_string();
        }

        // Sweep any leftover rollout `.jsonl` files matching `sid` under active & shadow
        // `CODEX_HOME/sessions/` so deleted room transcripts never linger on disk even when
        // `codex delete` is unavailable or returns non-zero.
        let (removed, errors) = cleanup_codex_leftover_rollouts(&cfg, sid);
        let cleaned = (cli_ok || !removed.is_empty()) && errors.is_empty();
        CleanupResult {
            cleaned,
            reason: if cleaned { String::new() } else { reason },
            session_id: sid.to_string(),
            removed,
            errors,
            exit_code,
            stdout,
            stderr,
        }
    }
}

pub fn cleanup_codex_leftover_rollouts(cfg: &ParleyConfig, sid: &str) -> (Vec<String>, Vec<String>) {
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    if sid.len() < 8 || !is_safe_codex_session_id(sid) {
        return (removed, errors);
    }
    let mut homes: Vec<PathBuf> = Vec::new();
    let shadow = normalize_path(&cfg.codex_home());
    if let Some(src) = resolve_source_codex_home(&shadow) {
        let norm = normalize_path(&src);
        if norm.is_dir() && !is_symlink_or_reparse(&norm) {
            homes.push(norm);
        }
    }
    if shadow.is_dir() && !is_symlink_or_reparse(&shadow) && !homes.iter().any(|h| h == &shadow) {
        homes.push(shadow);
    }

    for home in homes {
        let sessions = home.join("sessions");
        if !sessions.is_dir() || is_symlink_or_reparse(&sessions) {
            continue;
        }
        sweep_codex_session_dir(&home, &sessions, sid, 0, &mut removed, &mut errors);
    }
    (removed, errors)
}

fn sweep_codex_session_dir(
    home: &Path,
    dir: &Path,
    sid: &str,
    depth: usize,
    removed: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    if depth > 5 || is_symlink_or_reparse(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if is_symlink_or_reparse(&p) {
            continue;
        }
        let norm_p = normalize_path(&p);
        if !norm_p.starts_with(home) {
            continue;
        }
        if norm_p.is_dir() {
            sweep_codex_session_dir(home, &norm_p, sid, depth + 1, removed, errors);
        } else if norm_p.is_file() {
            if let Some(name) = norm_p.file_name().and_then(|n| n.to_str()) {
                if name.ends_with(".jsonl") && name.contains(sid) {
                    match std::fs::remove_file(&norm_p) {
                        Ok(()) => {
                            if let Ok(rel) = norm_p.strip_prefix(home) {
                                removed.push(to_posix_string(rel));
                            }
                        }
                        Err(e) => errors.push(format!("{}: {e}", norm_p.display())),
                    }
                }
            }
        }
    }
}
