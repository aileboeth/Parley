//! Common runner contract and resilient JSON fallback parser.

pub mod agy;
pub mod claude;
pub mod codex;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;

use crate::error::Result;
use crate::models::{CleanupResult, JobKind, Vendor, VendorDiagnostic};

fn fenced_json_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```(?:json)?\s*(\{.*?\})\s*```").unwrap())
}

/// Parse a JSON object from raw model output with graceful fallback.
/// Returns `None` instead of failing so callers degrade cleanly to plain text + git diff.
pub fn extract_json_fallback(text: &str) -> Option<Value> {
    let stripped = text.trim();
    if stripped.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(stripped) {
        if val.is_object() {
            return Some(val);
        }
    }

    let fenced: Vec<&str> = fenced_json_re()
        .captures_iter(stripped)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
    for candidate in fenced.into_iter().rev() {
        if let Ok(val) = serde_json::from_str::<Value>(candidate) {
            if val.is_object() {
                return Some(val);
            }
        }
    }

    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if end > start {
            if let Ok(val) = serde_json::from_str::<Value>(&stripped[start..=end]) {
                if val.is_object() {
                    return Some(val);
                }
            }
        }
    }
    None
}

pub struct TurnRequest {
    pub job_id: String,
    pub turn_no: i64,
    pub kind: JobKind,
    pub vendor: Vendor,
    pub cwd: PathBuf,
    pub prompt: String,
    pub log_path: PathBuf,
    pub port: u16,
    pub timeout_sec: f64,
    pub session_id: String,
    pub ephemeral: bool,
    pub readonly: bool,
    pub schema: Option<Value>,
    pub model: String,
    pub effort: String,
    pub extra_allowed_cmds: Vec<String>,
    /// Allow running Codex outside a Git repository (e.g. pure-discussion rooms).
    pub skip_git_repo_check: bool,
    /// Enable token/chunk-level streaming deltas where supported (e.g. Claude `--include-partial-messages`).
    pub stream_partial_text: bool,
    /// Disable built-in file/bash tools completely (e.g. pure-discussion rooms with no repository).
    pub disable_all_tools: bool,
    pub cancel: Option<Arc<AtomicBool>>,
    pub on_stdout_line: Option<Arc<dyn Fn(usize, &str) + Send + Sync>>,
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub session_id: String,
    pub raw_text: String,
    pub structured: Option<Value>,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub duration_sec: f64,
    pub error: String,
}

pub trait VendorRunner: Send + Sync {
    fn vendor(&self) -> Vendor;
    fn detect(&self) -> VendorDiagnostic;
    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult>;
    fn cleanup_session(&self, session_id: &str, worktree_path: Option<&Path>) -> CleanupResult;
}
