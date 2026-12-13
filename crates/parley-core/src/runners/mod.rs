//! Common runner contract, typed session errors, and resilient JSON fallback parser.

pub mod agy;
pub mod claude;
pub mod codex;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::models::{CleanupResult, JobKind, Vendor, VendorDiagnostic};

fn fenced_json_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```(?:json)?\s*(\{.*?\})\s*```").unwrap())
}

fn rate_limit_reset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:resets?\s+(?:at|in|after)|try again\s+(?:at|in|after)|retry[- ]after[:\s]+)\s*([^\r\n.;,}\)]+)",
        )
        .unwrap()
    })
}

fn iso_timestamp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b20\d{2}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\b")
            .unwrap()
    })
}

/// Extract a human-readable rate-limit reset hint (e.g. `2026-12-13T04:00:00Z`, `5m 12s`,
/// `3:00 PM UTC`) from CLI error or rate-limit event text.
pub fn extract_rate_limit_reset_hint(text: &str) -> Option<String> {
    if let Some(caps) = rate_limit_reset_re().captures(text) {
        if let Some(m) = caps.get(1) {
            let cleaned = m.as_str().trim().trim_matches('"').trim_matches('\'');
            if !cleaned.is_empty() {
                return Some(cleaned.chars().take(80).collect());
            }
        }
    }
    if let Some(m) = iso_timestamp_re().find(text) {
        return Some(m.as_str().to_string());
    }
    None
}

/// Typed classification of provider session / turn failures so orchestrators can
/// auto-recover missing sessions, unarchive/rollover, or surface rate-limit reset hints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionErrorKind {
    SessionMissing,
    SessionArchived,
    SessionInUse,
    ContextFull,
    AuthRequired,
    RateLimited { reset_hint: Option<String> },
    Other,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactResult {
    pub supported: bool,
    pub compacted: bool,
    pub session_id: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub reason: String,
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
    /// Optional immutable launch system prompt (appended via native CLI channels where supported).
    pub system_prompt: Option<String>,
    /// Opt-in ephemeral session flag (treated identically to `ephemeral` by all runners).
    pub ephemeral_session: bool,
    pub cancel: Option<Arc<AtomicBool>>,
    pub on_stdout_line: Option<Arc<dyn Fn(usize, &str) + Send + Sync>>,
}

impl TurnRequest {
    /// Returns `true` if either `ephemeral` or `ephemeral_session` is enabled.
    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral || self.ephemeral_session
    }
}

pub type RunnerTurnRequest = TurnRequest;

#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    /// Native CLI session/thread/conversation ID. Empty when the session is absent or
    /// failed before the CLI reported a real session ID (prevents dead-session poison loops).
    pub session_id: String,
    pub raw_text: String,
    pub structured: Option<Value>,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub duration_sec: f64,
    pub error: String,
    pub session_error_kind: Option<SessionErrorKind>,
    /// Actual context window occupancy of the LAST LLM request in this turn (not cumulative across tool calls).
    pub last_turn_context_tokens: Option<u64>,
    /// Prompt-cache creation tokens reported by the provider (e.g. Claude `cache_creation_input_tokens`).
    pub cache_creation_tokens: Option<u64>,
}

impl TurnResult {
    pub fn session_id_opt(&self) -> Option<&str> {
        if self.session_id.is_empty() {
            None
        } else {
            Some(self.session_id.as_str())
        }
    }
}

pub type RunnerTurnResult = TurnResult;

pub trait VendorRunner: Send + Sync {
    fn vendor(&self) -> Vendor;
    fn detect(&self) -> VendorDiagnostic;
    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult>;
    fn cleanup_session(&self, session_id: &str, worktree_path: Option<&Path>) -> CleanupResult;

    /// Optionally compact an existing native session via the vendor's official CLI.
    /// Defaults to unsupported no-op for vendors without a standalone compaction subcommand.
    fn compact_session(&self, session_id: &str) -> CompactResult {
        CompactResult {
            supported: false,
            compacted: false,
            session_id: session_id.to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            reason: format!("{} does not support CLI session compaction", self.vendor()),
        }
    }
}
