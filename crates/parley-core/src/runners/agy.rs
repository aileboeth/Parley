//! Antigravity CLI headless runner (`agy.exe --input-format stream-json --output-format stream-json`,
//! `--mode plan`, `conversations compact`, and hardened leftover-file cleanup).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};

use crate::config::{normalize_path, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::claude::{ensure_loopback_no_proxy, sanitize_claude_env};
use crate::runners::{
    extract_json_fallback, extract_rate_limit_reset_hint, format_turn_timeout_error,
    resolve_turn_timeouts, CompactContext, CompactResult, SessionErrorKind, TurnRequest, TurnResult, VendorRunner,
};
use crate::win_job::{
    run_process_in_job, run_process_in_job_watched, ProcessCommand, ProcessResult,
    RunProcessOptions,
};

/// Historical inline prompt threshold (kept exported for compatibility; stream-json stdin
/// eliminates command-line length spills during normal headless runs).
pub const MAX_INLINE_PROMPT_CHARS: usize = 16_000;
/// `--print-timeout` when the user set no total cap (24 hours).
pub const AGY_UNLIMITED_PRINT_TIMEOUT_SEC: u64 = 86_400;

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

/// Scrub case-variants of `AGY_CLI_DISABLE_AUTO_UPDATE` and enforce `=true` so background
/// auto-updaters never steal window focus or replace `agy.exe` mid-flight on Windows.
pub fn sanitize_agy_env(env: &mut HashMap<String, String>) {
    sanitize_claude_env(env);
    env.retain(|k, _| !k.eq_ignore_ascii_case("AGY_CLI_DISABLE_AUTO_UPDATE"));
    env.insert(
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
        "true".to_string(),
    );
}

/// Build an NDJSON user message line for `agy --input-format stream-json --output-format stream-json`.
/// On Turn 1 (non-resume), prepends `system_prompt` if provided.
pub fn build_stream_json_stdin(
    prompt: &str,
    system_prompt: Option<&str>,
    is_resume: bool,
) -> String {
    let content = if !is_resume {
        if let Some(sp) = system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
            format!("{sp}\n\n{prompt}")
        } else {
            prompt.to_string()
        }
    } else {
        prompt.to_string()
    };
    let payload = json!({
        "event": "user",
        "message": {
            "content": content
        }
    });
    format!("{payload}\n")
}

/// Dynamically resolve the Antigravity CLI data directory (`GEMINI_HOME/antigravity-cli`
/// if `GEMINI_HOME` is set, else `~/.gemini/antigravity-cli`).
pub fn resolve_agy_cli_home() -> Option<PathBuf> {
    for (k, v) in std::env::vars() {
        if k.eq_ignore_ascii_case("GEMINI_HOME") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let is_already_cli_dir = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.eq_ignore_ascii_case("antigravity-cli"))
                    .unwrap_or(false);
                return Some(if is_already_cli_dir {
                    p
                } else {
                    p.join("antigravity-cli")
                });
            }
        }
    }
    dirs::home_dir().map(|h| h.join(".gemini").join("antigravity-cli"))
}

fn is_safe_agy_session_id(sid: &str) -> bool {
    !sid.is_empty()
        && sid.len() <= 128
        && sid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn remove_dir_no_symlinks(dir: &Path) -> std::io::Result<()> {
    if is_symlink_or_reparse(dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to follow symlink or reparse point",
        ));
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if is_symlink_or_reparse(&p) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to traverse symlink inside {}", p.display()),
            ));
        }
        if p.is_dir() {
            remove_dir_no_symlinks(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    std::fs::remove_dir(dir)
}

/// Compute the deterministic list of leftover files/directories under `agy_cli_home`
/// associated with `session_id` (`.db`, `.db-wal`, `.db-shm`, `.db-journal`, `.meta`,
/// `brain/<id>`, `annotations/<id>.pbtxt`).
pub fn agy_leftover_paths(agy_cli_home: &Path, session_id: &str) -> Vec<PathBuf> {
    let convs = agy_cli_home.join("conversations");
    vec![
        convs.join(format!("{session_id}.db")),
        convs.join(format!("{session_id}.db-wal")),
        convs.join(format!("{session_id}.db-shm")),
        convs.join(format!("{session_id}.db-journal")),
        convs.join(format!("{session_id}.meta")),
        agy_cli_home.join("brain").join(session_id),
        agy_cli_home
            .join("annotations")
            .join(format!("{session_id}.pbtxt")),
        agy_cli_home
            .join("presence")
            .join(format!("{session_id}.lock")),
    ]
}

/// Extract any child subagent `conversation_id`s from a single Agy `stream-json` line
/// (`step_update.subagent_info.subagents[*].conversation_id`).
pub fn extract_agy_subagent_conversation_ids_from_line(raw_line: &str) -> Vec<String> {
    let s = raw_line.trim();
    if !s.starts_with('{') || (!s.contains("subagent_info") && !s.contains("subagentInfo")) {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(s) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    if obj.get("event").and_then(Value::as_str) != Some("step_update") {
        return Vec::new();
    }
    let Some(su) = obj.get("step_update").and_then(Value::as_object) else {
        return Vec::new();
    };
    extract_agy_subagent_conversation_ids_from_step(su)
}

fn extract_agy_subagent_conversation_ids_from_step(
    su: &serde_json::Map<String, Value>,
) -> Vec<String> {
    let Some(subagents) = su
        .get("subagent_info")
        .or_else(|| su.get("subagentInfo"))
        .and_then(|si| si.get("subagents"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for sa in subagents {
        let Some(cid) = sa
            .get("conversation_id")
            .or_else(|| sa.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
        else {
            continue;
        };
        if is_safe_agy_session_id(cid) && seen.insert(cid.to_string()) {
            out.push(cid.to_string());
        }
    }
    out
}

/// Extract child subagent conversation UUIDs persisted inside a parent Antigravity `.db`
/// SQLite file (read-only, symlink-safe) so `cleanup_session` can also sweep orphaned child
/// subagent files after a Parley restart.
pub fn discover_agy_child_conversation_ids_in_db(db_path: &Path, parent_sid: &str) -> Vec<String> {
    if !db_path.is_file() || is_symlink_or_reparse(db_path) {
        return Vec::new();
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let mut tables: Vec<String> = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
    {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for name in rows.flatten() {
                let low = name.to_ascii_lowercase();
                if low.contains("step") || low.contains("subagent") || low.contains("event") {
                    tables.push(name);
                }
            }
        }
    }
    if tables.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(parent_sid.to_string());

    let extract_ids_from_text = |text: &str, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if !text.contains("subagent") && !text.contains("conversation_id") && !text.contains("conversationId") {
            return;
        }
        // Try structured JSON extraction first if the cell is JSON.
        if let Ok(val) = serde_json::from_str::<Value>(text) {
            fn walk(v: &Value, out: &mut Vec<String>, seen: &mut HashSet<String>) {
                match v {
                    Value::Object(map) => {
                        if let Some(arr) = map
                            .get("subagent_info")
                            .or_else(|| map.get("subagentInfo"))
                            .and_then(|si| si.get("subagents"))
                            .and_then(Value::as_array)
                        {
                            for sa in arr {
                                if let Some(cid) = sa
                                    .get("conversation_id")
                                    .or_else(|| sa.get("conversationId"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                {
                                    if is_safe_agy_session_id(cid) && seen.insert(cid.to_string()) {
                                        out.push(cid.to_string());
                                    }
                                }
                            }
                        }
                        for child in map.values() {
                            walk(child, out, seen);
                        }
                    }
                    Value::Array(arr) => {
                        for child in arr {
                            walk(child, out, seen);
                        }
                    }
                    _ => {}
                }
            }
            walk(&val, out, seen);
        } else {
            // Protobuf / raw blob fallback: scan ASCII UUIDs adjacent to `subagent` / `conversation_id`.
            static UUID_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let re = UUID_RE.get_or_init(|| {
                regex::Regex::new(
                    r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
                )
                .unwrap()
            });
            for m in re.find_iter(text) {
                let cid = m.as_str();
                if is_safe_agy_session_id(cid) && seen.insert(cid.to_string()) {
                    out.push(cid.to_string());
                }
            }
        }
    };

    for tbl in tables {
        let quoted_tbl = format!("\"{}\"", tbl.replace('"', "\"\""));
        let sql = format!("SELECT * FROM {quoted_tbl} LIMIT 5000");
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let col_count = stmt.column_count();
        let Ok(mut rows) = stmt.query([]) else {
            continue;
        };
        while let Ok(Some(row)) = rows.next() {
            for idx in 0..col_count {
                match row.get_ref(idx) {
                    Ok(rusqlite::types::ValueRef::Text(bytes)) => {
                        if let Ok(s) = std::str::from_utf8(bytes) {
                            extract_ids_from_text(s, &mut out, &mut seen);
                        }
                    }
                    Ok(rusqlite::types::ValueRef::Blob(bytes)) => {
                        let lossy = String::from_utf8_lossy(bytes);
                        extract_ids_from_text(&lossy, &mut out, &mut seen);
                    }
                    _ => {}
                }
            }
        }
    }

    out
}

fn is_already_absent_cleanup_output(stdout: &str, stderr: &str) -> bool {
    let low = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    low.contains("not found")
        || low.contains("no conversation")
        || low.contains("does not exist")
        || low.contains("already deleted")
        || low.contains("no such")
}

/// Safely remove leftover Antigravity CLI files for `session_id` under `agy_cli_home`
/// without ever following symlinks or Windows junctions/reparse points.
pub fn cleanup_agy_leftover_files(
    agy_cli_home: &Path,
    session_id: &str,
) -> (Vec<String>, Vec<String>) {
    let mut removed = Vec::new();
    let mut errors = Vec::new();

    if !is_safe_agy_session_id(session_id) {
        errors.push(format!("Refused: unsafe agy session id {session_id:?}"));
        return (removed, errors);
    }
    if !agy_cli_home.is_dir() || is_symlink_or_reparse(agy_cli_home) {
        return (removed, errors);
    }

    let root = normalize_path(agy_cli_home);
    for target in agy_leftover_paths(&root, session_id) {
        let Ok(meta) = std::fs::symlink_metadata(&target) else {
            continue;
        };
        if is_symlink_or_reparse(&target) {
            errors.push(format!(
                "Refused to follow symlink/reparse point: {}",
                target.display()
            ));
            continue;
        }
        // Double-check parent containment after normalizing parent dir.
        let Some(parent) = target.parent() else {
            continue;
        };
        if !normalize_path(parent).starts_with(&root) {
            errors.push(format!("outside agy-cli-home: {}", target.display()));
            continue;
        }
        let res = if meta.is_dir() {
            remove_dir_no_symlinks(&target)
        } else {
            std::fs::remove_file(&target)
        };
        match res {
            Ok(()) => {
                if let Ok(rel) = target.strip_prefix(&root) {
                    removed.push(to_posix_string(rel));
                }
            }
            Err(e) => {
                errors.push(format!("{}: {}", target.display(), e));
            }
        }
    }

    (removed, errors)
}

/// Classify a failed Antigravity (`agy`) turn into a typed `SessionErrorKind`.
pub fn classify_agy_error(error_msg: &str, stderr_text: &str) -> SessionErrorKind {
    let combined = format!("{error_msg}\n{stderr_text}");
    let lower = combined.to_ascii_lowercase();

    if lower.contains("not logged in")
        || lower.contains("unauthenticated")
        || lower.contains("authentication failed")
        || lower.contains("please run `agy login`")
        || lower.contains("login required")
    {
        return SessionErrorKind::AuthRequired;
    }
    if (lower.contains("conversation") && lower.contains("not found"))
        || lower.contains("trajectory not found")
        || lower.contains("session not found")
        || lower.contains("no conversation found")
    {
        return SessionErrorKind::SessionMissing;
    }
    if lower.contains("already running") || lower.contains("conversation is in use") {
        return SessionErrorKind::SessionInUse;
    }
    if lower.contains("context_length")
        || lower.contains("context length")
        || lower.contains("context window")
        || lower.contains("prompt is too long")
        || lower.contains("token limit")
        || lower.contains("exceeds the maximum number of tokens")
        || lower.contains("request too large")
    {
        return SessionErrorKind::ContextFull;
    }
    if lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("quota")
        || lower.contains("resource_exhausted")
    {
        let hint = extract_rate_limit_reset_hint(&combined);
        return SessionErrorKind::RateLimited { reset_hint: hint };
    }

    SessionErrorKind::Other
}

pub struct AgyRunner {
    config: Arc<RwLock<ParleyConfig>>,
    child_sessions: Mutex<HashMap<String, HashSet<String>>>,
}

impl AgyRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            child_sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_shared_config(config: Arc<RwLock<ParleyConfig>>) -> Self {
        Self {
            config,
            child_sessions: Mutex::new(HashMap::new()),
        }
    }

    fn record_child_sessions(&self, parent_sid: &str, children: &[String]) {
        let parent = parent_sid.trim();
        if parent.is_empty() || children.is_empty() {
            return;
        }
        let mut map = self
            .child_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() >= 256 && !map.contains_key(parent) {
            if let Some(evict) = map.keys().next().cloned() {
                map.remove(&evict);
            }
        }
        let entry = map.entry(parent.to_string()).or_default();
        for cid in children {
            let trimmed = cid.trim();
            if trimmed != parent && is_safe_agy_session_id(trimmed) {
                entry.insert(trimmed.to_string());
            }
        }
    }

    fn take_recorded_child_sessions(&self, parent_sid: &str) -> Vec<String> {
        self.child_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(parent_sid.trim())
            .map(|s| s.into_iter().collect())
            .unwrap_or_default()
    }

    fn cfg(&self) -> ParleyConfig {
        self.config.read().expect("agy config lock").clone()
    }

    fn write_schema_file(&self, kind: &str, schema: &Value) -> Result<PathBuf> {
        let dir = self.cfg().schemas_dir();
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

    /// Build `agy` CLI argv using stdin `--input-format stream-json` + `--output-format stream-json`.
    /// Eliminates Windows command-line length limits (`-p=` spill files) and passes `--mode plan`
    /// on read-only turns.
    pub fn build_stream_argv(
        &self,
        req: &TurnRequest,
        schema_file: Option<&Path>,
    ) -> Result<Vec<String>> {
        let exe = find_agy_binary().ok_or_else(|| {
            ParleyError::Runner("Antigravity CLI (`agy.exe`) not found.".to_string())
        })?;
        Ok(self.build_stream_argv_for_binary(exe, req, schema_file))
    }

    fn effective_print_timeout_sec(&self, req: &TurnRequest) -> u64 {
        let cfg = self.cfg();
        let timeouts = resolve_turn_timeouts(&cfg, req);
        if timeouts.hard_timeout_sec > 0.0 {
            (timeouts.hard_timeout_sec.ceil() as u64).max(30)
        } else {
            // "Unlimited" in Settings has to mean it: Parley's own idle timeout stops a hung run.
            // Not `0` (wait forever), which older `agy` builds may read as "no time at all".
            AGY_UNLIMITED_PRINT_TIMEOUT_SEC
        }
    }

    /// Build `agy` stream-json argv for a specific binary path (testable even if `agy` is absent).
    pub fn build_stream_argv_for_binary(
        &self,
        exe: String,
        req: &TurnRequest,
        schema_file: Option<&Path>,
    ) -> Vec<String> {
        let timeout_i = self.effective_print_timeout_sec(req);
        let mut argv = vec![
            exe,
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--print-timeout".to_string(),
            format!("{timeout_i}s"),
        ];
        if req.disable_all_tools {
            argv.push("--disable-slash-commands".to_string());
        }

        if !req.session_id.is_empty() && !req.is_ephemeral() {
            argv.push("--conversation".to_string());
            argv.push(req.session_id.clone());
        }

        if req.readonly {
            // Plan mode keeps a read-only turn from editing; skipping the prompts lets it read
            // files anywhere (outside the cwd too) - nobody can click "allow" in a headless run,
            // and a denied read ended the turn with an empty reply. Probed 12-15: plan mode +
            // skip-permissions reads an outside file and still creates nothing in the cwd.
            argv.push("--mode".to_string());
            argv.push("plan".to_string());
        }
        argv.push("--dangerously-skip-permissions".to_string());

        if !req.disable_all_tools {
            for dir in crate::runners::dedup_normalized_dirs(&req.add_dirs) {
                argv.push("--add-dir".to_string());
                argv.push(dir.to_string_lossy().to_string());
            }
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

        argv
    }

    /// Legacy `-p=<prompt>` argv builder retained for fallback compatibility.
    pub fn build_argv(
        &self,
        req: &TurnRequest,
        prompt_arg: &str,
        schema_file: Option<&Path>,
    ) -> Result<Vec<String>> {
        let exe = find_agy_binary().ok_or_else(|| {
            ParleyError::Runner("Antigravity CLI (`agy.exe`) not found.".to_string())
        })?;

        let timeout_i = self.effective_print_timeout_sec(req);
        let mut argv = vec![
            exe,
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--print-timeout".to_string(),
            format!("{timeout_i}s"),
        ];
        if req.disable_all_tools {
            argv.push("--disable-slash-commands".to_string());
        }

        if !req.session_id.is_empty() && !req.is_ephemeral() {
            argv.push("--conversation".to_string());
            argv.push(req.session_id.clone());
        }

        if req.readonly {
            // Plan mode keeps a read-only turn from editing; skipping the prompts lets it read
            // files anywhere (outside the cwd too) - nobody can click "allow" in a headless run,
            // and a denied read ended the turn with an empty reply. Probed 12-15: plan mode +
            // skip-permissions reads an outside file and still creates nothing in the cwd.
            argv.push("--mode".to_string());
            argv.push("plan".to_string());
        }
        argv.push("--dangerously-skip-permissions".to_string());

        if !req.disable_all_tools {
            for dir in crate::runners::dedup_normalized_dirs(&req.add_dirs) {
                argv.push("--add-dir".to_string());
                argv.push(dir.to_string_lossy().to_string());
            }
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

        argv.push(format!("-p={prompt_arg}"));
        Ok(argv)
    }

    pub fn parse_stream_json(proc_res: &ProcessResult, fallback_session_id: &str) -> TurnResult {
        Self::parse_stream_json_with_observed(proc_res, fallback_session_id).0
    }

    /// Like [`Self::parse_stream_json`], also returning the raw `observed_conv_id` emitted by
    /// `agy` even when the turn failed/timed out/cancelled so ephemeral runs can still clean up
    /// the created conversation on disk without exposing a dead session ID to callers.
    pub fn parse_stream_json_with_observed(
        proc_res: &ProcessResult,
        fallback_session_id: &str,
    ) -> (TurnResult, Option<String>) {
        let (res, observed, _children) =
            Self::parse_stream_json_with_observed_and_children(proc_res, fallback_session_id);
        (res, observed)
    }

    /// Like [`Self::parse_stream_json_with_observed`], also returning all distinct child
    /// `subagent_info.subagents[*].conversation_id` values observed during the turn.
    pub fn parse_stream_json_with_observed_and_children(
        proc_res: &ProcessResult,
        fallback_session_id: &str,
    ) -> (TurnResult, Option<String>, Vec<String>) {
        let mut observed_conv_id: Option<String> = None;
        let mut child_conv_ids: Vec<String> = Vec::new();
        let mut child_conv_seen: HashSet<String> = HashSet::new();
        let mut response_text = String::new();
        let mut deltas: Vec<String> = Vec::new();
        let mut response_phases: Vec<String> = Vec::new();
        let mut current_phase = String::new();
        let mut current_phase_step: Option<i64> = None;
        let mut saw_work_since_response = false;
        let mut per_step_usage: HashMap<String, (i64, i64, i64)> = HashMap::new();
        let mut anon_step_usage_seq: usize = 0;
        let mut fallback_result_usage: Option<(i64, i64, i64, u64)> = None;
        let mut last_step_context_tokens: Option<u64> = None;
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
                    observed_conv_id = Some(cid.to_string());
                }
            }

            match obj.get("event").and_then(Value::as_str) {
                Some("step_update") => {
                    if let Some(su) = obj.get("step_update").and_then(Value::as_object) {
                        if let Some(cid) = su.get("conversation_id").and_then(Value::as_str) {
                            if !cid.is_empty() {
                                observed_conv_id = Some(cid.to_string());
                            }
                        }
                        for child_cid in extract_agy_subagent_conversation_ids_from_step(su) {
                            if child_conv_seen.insert(child_cid.clone()) {
                                child_conv_ids.push(child_cid);
                            }
                        }
                        let st = su.get("step_type").and_then(Value::as_str).unwrap_or("");
                        if st.eq_ignore_ascii_case("agent_response") {
                            if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                                if !delta.is_empty() {
                                    let step = su.get("step_index").and_then(Value::as_i64);
                                    // A tool row in the middle of one answer (a background command
                                    // that ends meanwhile) does not start a new one.
                                    let same_answer = step.is_some() && step == current_phase_step;
                                    if saw_work_since_response
                                        && !same_answer
                                        && !current_phase.trim().is_empty()
                                    {
                                        response_phases.push(std::mem::take(&mut current_phase));
                                    }
                                    saw_work_since_response = false;
                                    current_phase_step = step;
                                    current_phase.push_str(delta);
                                    deltas.push(delta.to_string());
                                }
                            }
                        } else if !st.is_empty()
                            && !st.eq_ignore_ascii_case("user_input")
                            && !st.eq_ignore_ascii_case("system_message")
                            && !st.eq_ignore_ascii_case("checkpoint")
                            && !current_phase.trim().is_empty()
                        {
                            saw_work_since_response = true;
                        }
                        // Each `step_update.usage` holds that single model call's actual per-step
                        // tokens (`input_tokens` uncached + `cache_read_tokens` + `output_tokens`),
                        // whereas `result.usage` is cumulative across the entire resumed session.
                        // Deduplicate by `step_index` and sum across the turn so per-turn usage and
                        // `api_calls` stay exact without O(N^2) cumulative inflation.
                        if let Some(usage) = su.get("usage").and_then(Value::as_object) {
                            let inp = usage
                                .get("input_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                                .max(0);
                            let cr = usage
                                .get("cache_read_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                                .max(0);
                            let out = usage
                                .get("output_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                                .max(0);
                            if inp + cr + out > 0 {
                                let key = match su.get("step_index").and_then(Value::as_i64) {
                                    Some(idx) => format!("step:{idx}"),
                                    None => {
                                        anon_step_usage_seq += 1;
                                        format!("anon:{anon_step_usage_seq}")
                                    }
                                };
                                let entry = per_step_usage.entry(key).or_insert((0, 0, 0));
                                entry.0 = entry.0.max(inp);
                                entry.1 = entry.1.max(cr);
                                entry.2 = entry.2.max(out);
                            }
                            let step_ctx = (inp + cr) as u64;
                            if step_ctx > 0 {
                                last_step_context_tokens = Some(step_ctx);
                            }
                        }
                    }
                }
                Some("result") => {
                    if let Some(res) = obj.get("result").and_then(Value::as_object) {
                        if let Some(cid) = res.get("conversation_id").and_then(Value::as_str) {
                            if !cid.is_empty() {
                                observed_conv_id = Some(cid.to_string());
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
                            let inp = usage
                                .get("input_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                                .max(0);
                            let cr = usage
                                .get("cache_read_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                                .max(0);
                            let out = usage
                                .get("output_tokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                                .max(0);
                            // Fallback only when zero `step_update.usage` events were seen.
                            // Verified live: `agy` `result.usage.input_tokens` is ALWAYS uncached
                            // (never includes `cache_read_tokens`), so NEVER subtract `cr` from `inp`.
                            let ctx_total = inp.saturating_add(cr) as u64;
                            fallback_result_usage = Some((inp, cr, out, ctx_total));
                        }
                    }
                }
                _ => {}
            }
        }

        // Never treat the parent conversation ID itself as a child subagent conversation ID.
        child_conv_ids.retain(|cid| {
            cid != fallback_session_id
                && observed_conv_id.as_deref() != Some(cid.as_str())
        });

        let (input_tokens, cache_read_tokens, output_tokens, last_turn_context_tokens, api_calls) =
            if !per_step_usage.is_empty() {
                let mut inp_sum: i64 = 0;
                let mut cr_sum: i64 = 0;
                let mut out_sum: i64 = 0;
                for (inp, cr, out) in per_step_usage.values() {
                    inp_sum = inp_sum.saturating_add(*inp);
                    cr_sum = cr_sum.saturating_add(*cr);
                    out_sum = out_sum.saturating_add(*out);
                }
                let calls = per_step_usage.len().min(u32::MAX as usize) as u32;
                let ctx = last_step_context_tokens.or_else(|| {
                    fallback_result_usage
                        .map(|(_, _, _, ctx_total)| ctx_total)
                        .filter(|&c| c > 0)
                });
                (inp_sum, cr_sum, out_sum, ctx, Some(calls))
            } else if let Some((uncached_inp, cr, out, ctx_total)) = fallback_result_usage {
                let ctx = last_step_context_tokens.or((ctx_total > 0).then_some(ctx_total));
                (uncached_inp, cr, out, ctx, None)
            } else {
                (0, 0, 0, last_step_context_tokens, None)
            };

        if !current_phase.trim().is_empty() {
            response_phases.push(current_phase);
        }

        // Multi-phase Antigravity turns emit mid-turn progress updates as separate
        // `agent_response` steps before tool calls, and `result.response` concatenates all of
        // them onto the final answer. Keep only what was said last; earlier updates were already
        // persisted as timestamped `narration` steps. Two cases keep everything: a `response`
        // that is not that concatenation (structured output), and an earlier update that hands
        // Parley a task or a choice card, which are read from the reply only.
        let conclusion = response_phases
            .split_last()
            .filter(|(_, earlier)| {
                !earlier.is_empty() && !earlier.iter().any(|p| crate::rooms::prompt::ends_relay(p))
            })
            .map(|(last, _)| last.trim())
            .filter(|last| response_text.is_empty() || response_text.trim_end().ends_with(last));

        let raw_text = if let Some(conclusion) = conclusion {
            conclusion.to_string()
        } else if !response_text.is_empty() {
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
            error_msg = format_turn_timeout_error(
                "Antigravity",
                proc_res.duration_sec,
                proc_res.timed_out_idle,
                None,
            );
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

        let session_error_kind = if ok {
            None
        } else {
            Some(classify_agy_error(&error_msg, &proc_res.stderr_text))
        };

        // CRITICAL: Never return a dead fallback_session_id when resume fails with SessionMissing
        // or AuthRequired, or when Turn 1 fails before any real reply succeeded.
        let session_id = if matches!(
            session_error_kind,
            Some(SessionErrorKind::SessionMissing | SessionErrorKind::AuthRequired)
        ) {
            String::new()
        } else if !ok && fallback_session_id.is_empty() {
            String::new()
        } else if let Some(ref cid) = observed_conv_id {
            cid.clone()
        } else if ok {
            fallback_session_id.to_string()
        } else {
            String::new()
        };

        (
            TurnResult {
                ok,
                exit_code: proc_res.exit_code,
                timed_out: proc_res.timed_out,
                timed_out_idle: proc_res.timed_out_idle,
                session_id,
                raw_text,
                structured,
                input_tokens,
                cache_read_tokens,
                output_tokens,
                duration_sec: proc_res.duration_sec,
                error: error_msg,
                session_error_kind,
                last_turn_context_tokens,
                cache_creation_tokens: None,
                quota: None,
                api_calls,
                session_cost_usd: None,
            },
            observed_conv_id,
            child_conv_ids,
        )
    }
}

/// Observed Antigravity native `checkpoint` context compaction transition within a single turn.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyCheckpointCompaction {
    pub pre_tokens: u64,
    pub post_tokens: u64,
    pub duration_sec: f64,
}

/// Stateful line-by-line detector for Antigravity native `checkpoint` compaction transitions.
/// Tracks `step_update.usage` context occupancy across a `checkpoint` step and emits an
/// [`AgyCheckpointCompaction`] once the subsequent model call reflects a meaningful drop.
#[derive(Debug, Default)]
pub struct AgyCheckpointTracker {
    last_ctx: Option<u64>,
    pending_checkpoint: Option<(u64, f64)>,
}

impl AgyCheckpointTracker {
    pub fn observe_line(&mut self, raw_line: &str) -> Option<AgyCheckpointCompaction> {
        let s = raw_line.trim();
        if !s.starts_with('{') {
            return None;
        }
        let Ok(val) = serde_json::from_str::<Value>(s) else {
            return None;
        };
        let obj = val.as_object()?;
        if obj.get("event").and_then(Value::as_str) != Some("step_update") {
            return None;
        }
        let su = obj.get("step_update").and_then(Value::as_object)?;
        let st = su.get("step_type").and_then(Value::as_str).unwrap_or("");
        let step_ctx = su
            .get("usage")
            .and_then(Value::as_object)
            .map(|usage| {
                let inp = usage
                    .get("input_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0) as u64;
                let cr = usage
                    .get("cache_read_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0) as u64;
                inp.saturating_add(cr)
            })
            .filter(|&c| c > 0);

        if st.eq_ignore_ascii_case("checkpoint") {
            let pre = step_ctx.unwrap_or(0).max(self.last_ctx.unwrap_or(0));
            let dur = su
                .get("duration_seconds")
                .and_then(Value::as_f64)
                .filter(|d| d.is_finite() && *d >= 0.0)
                .unwrap_or(0.0);
            let (prev_pre, prev_dur) = self.pending_checkpoint.unwrap_or((0, 0.0));
            self.pending_checkpoint = Some((pre.max(prev_pre), dur.max(prev_dur)));
            if let Some(c) = step_ctx {
                self.last_ctx = Some(c);
            }
            return None;
        }

        if let Some(ctx) = step_ctx {
            self.last_ctx = Some(ctx);
            if let Some((pre_tokens, duration_sec)) = self.pending_checkpoint.take() {
                let freed = pre_tokens.saturating_sub(ctx);
                if pre_tokens > 0
                    && ctx < pre_tokens
                    && (ctx.saturating_mul(10) <= pre_tokens.saturating_mul(8) || freed >= 10_000)
                {
                    return Some(AgyCheckpointCompaction {
                        pre_tokens,
                        post_tokens: ctx,
                        duration_sec,
                    });
                }
            }
        }
        None
    }
}

/// Scan Agy `stream-json` stdout lines for native `checkpoint` compaction transitions.
pub fn detect_agy_checkpoint_compactions(lines: &[String]) -> Vec<AgyCheckpointCompaction> {
    let mut tracker = AgyCheckpointTracker::default();
    let mut out = Vec::new();
    for line in lines {
        if let Some(comp) = tracker.observe_line(line) {
            out.push(comp);
        }
    }
    out
}

pub(crate) fn run_agy_helper_bounded(
    exe: &str,
    args: &[&str],
    timeout_sec: f64,
) -> Result<ProcessResult> {
    run_agy_helper_cancellable(exe, args, timeout_sec, None)
}

/// [`run_agy_helper_bounded`] that also stops (kills the process tree) when `cancel` is set.
pub(crate) fn run_agy_helper_cancellable(
    exe: &str,
    args: &[&str],
    timeout_sec: f64,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<ProcessResult> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    sanitize_agy_env(&mut env);
    ensure_loopback_no_proxy(&mut env);

    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(exe.to_string());
    argv.extend(args.iter().map(|s| (*s).to_string()));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Argv(argv),
        cwd: &cwd,
        env: &env,
        stdin_text: None,
        timeout_sec,
        log_path: None,
        cancel,
        on_stdout_line: None,
    })
}

/// Parse the exit code and sanitized output of `agy login --status` into `(logged_in, auth_method)`.
pub fn parse_agy_login_status_output(
    exit_code: i32,
    stdout_lines: &[String],
    stderr_text: &str,
) -> (bool, Option<String>) {
    if exit_code != 0 {
        return (false, None);
    }
    let combined = format!("{}\n{}", stdout_lines.join("\n"), stderr_text).to_ascii_lowercase();
    let method = if combined.contains("google oauth") || combined.contains("oauth") {
        Some("google_oauth".to_string())
    } else if combined.contains("api key") || combined.contains("api_key") {
        Some("api_key".to_string())
    } else {
        None
    };
    (true, method)
}

impl VendorRunner for AgyRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Agy
    }

    fn detect(&self) -> VendorDiagnostic {
        let exe = find_agy_binary();
        let (auth_initialized, auth_method) = if let Some(bin) = exe.as_deref() {
            match run_agy_helper_bounded(bin, &["login", "--status"], 5.0) {
                Ok(res) if !res.timed_out => {
                    let (ok, method) = parse_agy_login_status_output(
                        res.exit_code,
                        &res.stdout_lines,
                        &res.stderr_text,
                    );
                    (Some(ok), method)
                }
                _ => (None, None),
            }
        } else {
            (None, None)
        };

        let hint = if exe.is_none() {
            "Install Antigravity CLI (`agy.exe`).".to_string()
        } else if auth_initialized == Some(false) {
            "Antigravity CLI is not logged in yet. Run `agy login`.".to_string()
        } else {
            String::new()
        };
        VendorDiagnostic {
            vendor: Vendor::Agy,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: None,
            auth_initialized,
            login_command: Some("agy login".to_string()),
            uses_user_config_toml: None,
            configured_model: None,
            model_provider: None,
            model_reasoning_effort: None,
            isolated_from_ide: Some(true),
            auth_method,
            plan_tier: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        let cfg = self.cfg();
        let schema_file = match &req.schema {
            Some(s) => Some(self.write_schema_file(req.kind.as_str(), s)?),
            None => None,
        };
        let is_resume = !req.session_id.is_empty() && !req.is_ephemeral();
        let argv = self.build_stream_argv(req, schema_file.as_deref())?;
        let stdin_payload =
            build_stream_json_stdin(&req.prompt, req.system_prompt.as_deref(), is_resume);

        let mut env = build_seat_env(
            &cfg.hooks_dir(),
            self.vendor().as_str(),
            req.port,
            None,
        )?;
        sanitize_agy_env(&mut env);

        let timeouts = resolve_turn_timeouts(&cfg, req);
        let win_hard_timeout = if timeouts.hard_timeout_sec > 0.0 {
            timeouts.hard_timeout_sec + 15.0
        } else {
            0.0
        };
        let live_child_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let live_child_ids_cb = live_child_ids.clone();
        let inner_cb = req.on_stdout_line.clone();
        let wrapped_cb: Arc<dyn Fn(usize, &str) + Send + Sync> =
            Arc::new(move |line_no: usize, line: &str| {
                let ids = extract_agy_subagent_conversation_ids_from_line(line);
                if !ids.is_empty() {
                    if let Ok(mut guard) = live_child_ids_cb.lock() {
                        for id in ids {
                            if !guard.contains(&id) {
                                guard.push(id);
                            }
                        }
                    }
                }
                if let Some(cb) = &inner_cb {
                    cb(line_no, line);
                }
            });

        let proc_res = run_process_in_job_watched(
            RunProcessOptions {
                cmd: ProcessCommand::Argv(argv),
                cwd: &req.cwd,
                env: &env,
                stdin_text: Some(&stdin_payload),
                timeout_sec: win_hard_timeout,
                log_path: Some(&req.log_path),
                cancel: req.cancel.clone(),
                on_stdout_line: Some(wrapped_cb),
            },
            timeouts.idle_timeout_sec,
            &req.activity,
        )?;

        let (mut result, observed_conv_id, parsed_child_ids) =
            Self::parse_stream_json_with_observed_and_children(&proc_res, &req.session_id);
        if proc_res.timed_out && proc_res.timed_out_idle {
            result.error = format_turn_timeout_error(
                "Antigravity",
                proc_res.duration_sec,
                true,
                timeouts.idle_timeout_sec,
            );
        }

        // Merge child subagent conversation IDs observed live (surviving buffer truncation or
        // mid-turn cancellation) and parsed from final stdout.
        let mut all_child_ids: Vec<String> = Vec::new();
        let mut child_seen: HashSet<String> = HashSet::new();
        let live_snapshot = live_child_ids
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        for cid in live_snapshot.into_iter().chain(parsed_child_ids.into_iter()) {
            if cid != req.session_id
                && cid != result.session_id
                && observed_conv_id.as_deref() != Some(cid.as_str())
                && is_safe_agy_session_id(&cid)
                && child_seen.insert(cid.clone())
            {
                all_child_ids.push(cid);
            }
        }

        if req.is_ephemeral() {
            let cleanup_id = if !result.session_id.is_empty() {
                Some(result.session_id.clone())
            } else {
                observed_conv_id
            };
            if let Some(cid) = cleanup_id {
                let _ = self.cleanup_session(&cid, None);
            }
            for child_cid in &all_child_ids {
                let _ = self.cleanup_session(child_cid, None);
            }
            if !result.ok {
                result.session_id.clear();
            }
        } else if !result.ok {
            // Sweep any child subagent conversations leaked during a cancelled/timed-out/errored
            // turn so their `.db` / `brain/<id>` / `annotations/<id>.pbtxt` never orphan on disk.
            for child_cid in &all_child_ids {
                let _ = self.cleanup_session(child_cid, None);
            }
            // Sweep orphaned Turn-1 conversation on disk when Turn 1 fails/cancels and Parley
            // clears `result.session_id = ""` so the caller will never retain or clean it later.
            if req.session_id.is_empty() && result.session_id.is_empty() {
                if let Some(ref obs_cid) = observed_conv_id {
                    let _ = self.cleanup_session(obs_cid, None);
                }
            }
        } else if !result.session_id.is_empty() && !all_child_ids.is_empty() {
            self.record_child_sessions(&result.session_id, &all_child_ids);
        }
        Ok(result)
    }

    fn compact_session(&self, session_id: &str, ctx: &CompactContext) -> CompactResult {
        let sid = session_id.trim();
        if sid.is_empty() {
            return CompactResult {
                supported: true,
                compacted: false,
                session_id: String::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                reason: "no conversation_id to compact".to_string(),
                post_tokens: None,
                quota: None,
            };
        }
        if !is_safe_agy_session_id(sid) {
            return CompactResult {
                supported: true,
                compacted: false,
                session_id: sid.to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                reason: format!("Refused: unexpected agy conversation id {sid:?}"),
                post_tokens: None,
                quota: None,
            };
        }
        let Some(exe) = find_agy_binary() else {
            return CompactResult {
                supported: true,
                compacted: false,
                session_id: sid.to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                reason: "agy binary not found".to_string(),
                post_tokens: None,
                quota: None,
            };
        };

        // Call `agy conversations compact -y <id>` with NO trailing instruction text.
        match run_agy_helper_cancellable(
            &exe,
            &["conversations", "compact", "-y", sid],
            60.0,
            ctx.cancel.clone(),
        ) {
            Ok(res) if res.timed_out => CompactResult {
                supported: true,
                compacted: false,
                session_id: sid.to_string(),
                exit_code: Some(res.exit_code),
                stdout: res
                    .stdout_lines
                    .join("\n")
                    .trim()
                    .chars()
                    .take(300)
                    .collect(),
                stderr: res.stderr_text.trim().chars().take(300).collect(),
                reason: "agy conversations compact timed out after 60s".to_string(),
                post_tokens: None,
                quota: None,
            },
            Ok(res) => {
                let stdout: String = res
                    .stdout_lines
                    .join("\n")
                    .trim()
                    .chars()
                    .take(300)
                    .collect();
                let stderr: String = res.stderr_text.trim().chars().take(300).collect();
                let compacted = res.exit_code == 0 && !res.cancelled;
                let reason = if compacted {
                    String::new()
                } else if res.cancelled {
                    "Cancelled".to_string()
                } else if !stderr.is_empty() {
                    stderr.clone()
                } else if !stdout.is_empty() {
                    stdout.clone()
                } else {
                    format!("agy conversations compact exited with code {}", res.exit_code)
                };
                CompactResult {
                    supported: true,
                    compacted,
                    session_id: sid.to_string(),
                    exit_code: Some(res.exit_code),
                    stdout,
                    stderr,
                    reason,
                    post_tokens: None,
                    quota: None,
                }
            }
            Err(e) => CompactResult {
                supported: true,
                compacted: false,
                session_id: sid.to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                reason: e.to_string(),
                post_tokens: None,
                quota: None,
            },
        }
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        let sid = session_id.trim();
        if sid.is_empty() {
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
        if !is_safe_agy_session_id(sid) {
            return CleanupResult {
                cleaned: false,
                reason: format!("Refused: unexpected agy conversation id {sid:?}"),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }

        // Discover child subagent conversation IDs BEFORE deleting the parent `.db` so both
        // in-memory tracked children and persisted post-restart children are cleaned cleanly.
        let cli_home = resolve_agy_cli_home();
        let mut child_ids: Vec<String> = self.take_recorded_child_sessions(sid);
        if let Some(ref home) = cli_home {
            let db_path = home.join("conversations").join(format!("{sid}.db"));
            for cid in discover_agy_child_conversation_ids_in_db(&db_path, sid) {
                if cid != sid && !child_ids.contains(&cid) {
                    child_ids.push(cid);
                }
            }
        }

        let mut exit_code = None;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut reason = String::new();
        let mut cli_ok = false;

        let exe_opt = find_agy_binary();
        if let Some(ref exe) = exe_opt {
            match run_agy_helper_bounded(exe, &["conversations", "clean", "-y", sid], 20.0) {
                Ok(res) if res.timed_out => {
                    exit_code = Some(res.exit_code);
                    reason = "agy conversations clean timed out after 20s".to_string();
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
            reason = "agy binary not found".to_string();
        }

        // Sweep any leftover `.db*` / `.meta` / `brain/<id>` / `annotations/<id>.pbtxt`
        // under `~/.gemini/antigravity-cli` (or `$GEMINI_HOME/antigravity-cli`) without
        // following symlinks or junctions.
        let (mut removed, mut errors) = match cli_home.as_deref() {
            Some(home) => cleanup_agy_leftover_files(home, sid),
            None => (Vec::new(), Vec::new()),
        };

        // Also sweep every discovered child subagent conversation ID.
        for child_cid in child_ids {
            if !is_safe_agy_session_id(&child_cid) || child_cid == sid {
                continue;
            }
            if let Some(ref exe) = exe_opt {
                let _ = run_agy_helper_bounded(
                    exe,
                    &["conversations", "clean", "-y", &child_cid],
                    10.0,
                );
            }
            if let Some(home) = cli_home.as_deref() {
                let (child_removed, child_errors) = cleanup_agy_leftover_files(home, &child_cid);
                removed.extend(child_removed);
                errors.extend(child_errors);
            }
        }

        if !reason.is_empty() && exit_code.is_none() && removed.is_empty() {
            errors.push(reason.clone());
        }

        let already_absent_on_disk = cli_home.as_deref().is_some_and(|home| {
            agy_leftover_paths(&normalize_path(home), sid)
                .iter()
                .all(|p| std::fs::symlink_metadata(p).is_err())
        });
        let cli_reported_absent =
            exit_code.is_some() && reason.is_empty() && is_already_absent_cleanup_output(&stdout, &stderr);

        CleanupResult {
            cleaned: (cli_ok || !removed.is_empty() || (already_absent_on_disk && cli_reported_absent))
                && errors.is_empty(),
            reason,
            session_id: sid.to_string(),
            removed,
            errors,
            exit_code,
            stdout,
            stderr,
        }
    }
}
