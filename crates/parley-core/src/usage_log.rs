//! Append-only usage diagnostics log: `<PARLEY_HOME>/data/logs/usage-events.jsonl`.
//!
//! One JSON object per line for every vendor turn (room replies and delegate / consult / review
//! jobs), every compaction / session rollover, and every auto-relay quota brake: tokens by kind,
//! context size, API calls, Claude's own cost figure and the five-hour quota before / after.
//! It exists so a "why did this burn so much quota?" question (2026-12-14) can be answered from
//! data instead of reconstructed from raw CLI stream logs, which are per message and go away with
//! the message. Writing never fails a turn: errors are swallowed.
//!
//! The file rotates to `usage-events.1.jsonl` once it passes [`USAGE_LOG_MAX_BYTES`].

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Map, Value};

use crate::config::ParleyConfig;
use crate::runners::TurnResult;
use crate::storage::utc_now_iso;

/// File name of the current log inside `<data>/logs/`.
pub const USAGE_LOG_FILE: &str = "usage-events.jsonl";
/// Size at which the log rotates to `usage-events.1.jsonl` (the previous `.1` is replaced).
pub const USAGE_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;

fn write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Path of the current usage log.
pub fn usage_log_path(cfg: &ParleyConfig) -> PathBuf {
    cfg.data_dir().join("logs").join(USAGE_LOG_FILE)
}

/// Append one event. `kind` names it (`room_turn`, `job_turn`, `compaction`, `rollover`,
/// `quota_brake`); `ts` (UTC) is added. Never panics and never returns an error.
pub fn append_usage_event(cfg: &ParleyConfig, kind: &str, fields: Value) {
    let mut obj = Map::new();
    obj.insert("ts".to_string(), Value::String(utc_now_iso()));
    obj.insert("kind".to_string(), Value::String(kind.to_string()));
    if let Value::Object(f) = fields {
        obj.extend(f);
    }
    let Ok(line) = serde_json::to_string(&Value::Object(obj)) else {
        return;
    };
    let path = usage_log_path(cfg);
    let _guard = write_lock().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > USAGE_LOG_MAX_BYTES {
        // Move the full log aside first; only once that worked replace the old backup, so a
        // rename that fails (file held open on Windows) never costs the previous backup.
        let rotated = path.with_file_name("usage-events.1.jsonl");
        let pending = path.with_file_name("usage-events.rotating.jsonl");
        if std::fs::rename(&path, &pending).is_ok() {
            let _ = std::fs::remove_file(&rotated);
            if std::fs::rename(&pending, &rotated).is_err() {
                let _ = std::fs::rename(&pending, &path);
            }
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

/// The token / cost / quota part shared by every turn event.
pub fn turn_usage_fields(t: &TurnResult) -> Value {
    json!({
        "ok": t.ok,
        "timed_out": t.timed_out,
        "duration_sec": (t.duration_sec * 10.0).round() / 10.0,
        "api_calls": t.api_calls,
        // `input_tokens` already includes cache writes for Claude; both are kept for analysis.
        "input_tokens": t.input_tokens,
        "cache_read_tokens": t.cache_read_tokens,
        "cache_creation_tokens": t.cache_creation_tokens,
        "output_tokens": t.output_tokens,
        "context_tokens": t.last_turn_context_tokens,
        // Claude Code's own list-price figure; cumulative over a resumed session.
        "session_cost_usd": t.session_cost_usd,
        "quota_five_hour_start": t.quota.map(|q| q.five_hour_start),
        "quota_five_hour_end": t.quota.map(|q| q.five_hour_end),
        "quota_resets_at": t.quota.map(|q| q.resets_at),
        "error_kind": t.session_error_kind.as_ref().map(|k| format!("{k:?}")),
        "error": t.error.chars().take(200).collect::<String>(),
    })
}

/// Merge `extra` into `base` (both JSON objects).
pub fn with_fields(mut base: Value, extra: Value) -> Value {
    if let (Value::Object(b), Value::Object(e)) = (&mut base, extra) {
        b.extend(e);
    }
    base
}
