//! Common runner contract, typed session errors, and resilient JSON fallback parser.

pub mod agy;
pub mod claude;
pub mod claude_pty;
pub mod codex;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::ParleyConfig;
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
    /// Context size the vendor reported right after compaction, when it reports one.
    #[serde(default)]
    pub post_tokens: Option<u64>,
    /// Subscription quota the compaction request itself reported.
    #[serde(default)]
    pub quota: Option<QuotaObservation>,
}

/// What a runner needs to resume a native session just to compact it.
#[derive(Debug, Clone, Default)]
pub struct CompactContext {
    /// Folder the session was created in (Claude looks sessions up per project folder).
    pub cwd: Option<PathBuf>,
    pub model: String,
    pub effort: String,
    /// Optional frozen room system prompt so an unpooled interactive `--resume` launched for
    /// `/compact` retains the room protocol if later turns reuse that warm PTY process.
    pub system_prompt: Option<String>,
    /// Extra directories (`--add-dir`, e.g. room attachments dir) so an unpooled or
    /// dirty-relaunched interactive `--resume` PTY spawned for `/compact` matches later turns.
    pub add_dirs: Vec<PathBuf>,
    /// Set to stop the compaction (Stop in the UI, room deletion, shutdown).
    pub cancel: Option<Arc<AtomicBool>>,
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

#[derive(Clone)]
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
    /// Local image files attached to this turn (passed natively via `-i` on Codex).
    pub image_paths: Vec<PathBuf>,
    /// Additional directories granted read access alongside `cwd` (Claude PTY + headless `--add-dir`, Agy `--add-dir`).
    pub add_dirs: Vec<PathBuf>,
    /// Extra read directories passed via `--add-dir` ONLY on Claude headless (`-p`) non-FullAccess turns
    /// (omitted from InteractivePty launch config to preserve warm PTY session reuse).
    pub extra_headless_read_dirs: Vec<PathBuf>,
    /// Programs and files outside the CLI's own process tree whose activity also holds off the
    /// idle timeout (see [`crate::win_job::ActivityWatch`]).
    pub activity: crate::win_job::ActivityWatch,
    pub cancel: Option<Arc<AtomicBool>>,
    pub on_stdout_line: Option<Arc<dyn Fn(usize, &str) + Send + Sync>>,
}

impl TurnRequest {
    /// Returns `true` if either `ephemeral` or `ephemeral_session` is enabled.
    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral || self.ephemeral_session
    }
}

/// Normalize and deduplicate directory paths while preserving first-seen order.
/// Uses case-insensitive comparison on Windows so equivalent drive/path casing never duplicates flags.
pub(crate) fn dedup_normalized_dirs<'a>(
    dirs: impl IntoIterator<Item = &'a PathBuf>,
) -> Vec<PathBuf> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let norm = crate::config::normalize_path(dir);
        let key = if cfg!(windows) {
            norm.to_string_lossy().to_ascii_lowercase()
        } else {
            norm.to_string_lossy().to_string()
        };
        if seen.insert(key) {
            out.push(norm);
        }
    }
    out
}

pub type RunnerTurnRequest = TurnRequest;

/// Resolved effective timeouts for a vendor turn:
/// - `hard_timeout_sec`: total wall-clock cap in seconds (`0.0` = unlimited while outputting).
/// - `idle_timeout_sec`: `Some(secs)` when no-output idle timeout is active, `None` when disabled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectiveTurnTimeouts {
    pub hard_timeout_sec: f64,
    pub idle_timeout_sec: Option<f64>,
}

/// Resolve effective `(hard_timeout_sec, idle_timeout_sec)` from global `ParleyConfig`
/// and per-turn `TurnRequest`.
///
/// - When `req.timeout_sec > 0.0`, it sets the explicit wall-clock cap.
/// - When `req.timeout_sec <= 0.0` (or non-finite), falls back to `cfg.max_turn_timeout_sec`
///   (`0` = unlimited total duration while outputting).
/// - `idle_timeout_sec` is taken from `cfg.idle_timeout_sec` (`0` = disabled).
pub fn resolve_turn_timeouts(cfg: &ParleyConfig, req: &TurnRequest) -> EffectiveTurnTimeouts {
    let hard_timeout_sec = if req.timeout_sec.is_finite() && req.timeout_sec > 0.0 {
        req.timeout_sec
    } else {
        cfg.max_turn_timeout_sec as f64
    };
    let idle_timeout_sec = if cfg.idle_timeout_sec > 0 {
        Some(cfg.idle_timeout_sec as f64)
    } else {
        None
    };
    EffectiveTurnTimeouts {
        hard_timeout_sec,
        idle_timeout_sec,
    }
}

/// Format a clear timeout error message distinguishing idle (no-output) vs total wall-clock timeout.
pub(crate) fn format_turn_timeout_error(
    vendor_label: &str,
    duration_sec: f64,
    timed_out_idle: bool,
    configured_idle_sec: Option<f64>,
) -> String {
    if timed_out_idle {
        if let Some(idle_s) = configured_idle_sec {
            let idle_rounded = idle_s.round() as u64;
            if duration_sec > idle_s + 2.0 {
                return format!(
                    "{vendor_label} turn timed out after {idle_rounded}s of no output (total {duration_sec}s)"
                );
            }
        }
        format!("{vendor_label} turn timed out after {duration_sec}s of no output")
    } else {
        format!("{vendor_label} turn timed out after {duration_sec}s")
    }
}

#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    /// True when the timeout was caused by silence (`idle_timeout_sec`) rather than total duration.
    pub timed_out_idle: bool,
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
    /// Subscription quota windows the vendor reported during the turn (Claude `rate_limit_event`).
    pub quota: Option<QuotaObservation>,
    /// Model requests made during the turn, when the vendor reports them (Claude: distinct
    /// assistant message ids).
    pub api_calls: Option<u32>,
    /// The vendor's own list-price cost figure (Claude `total_cost_usd`; cumulative over a
    /// resumed session, so per-turn cost is the difference between consecutive turns).
    pub session_cost_usd: Option<f64>,
}

/// Five-hour subscription quota use reported while a turn ran (`0.0..=1.0`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaObservation {
    /// First five-hour utilization reported in the turn.
    pub five_hour_start: f64,
    /// Last five-hour utilization reported in the turn.
    pub five_hour_end: f64,
    /// Unix seconds when the five-hour window resets (`0` = unknown).
    pub resets_at: u64,
    /// Unix seconds when this reading was taken (bounds a reading whose reset time is unknown).
    #[serde(default)]
    pub observed_at: u64,
}

impl QuotaObservation {
    /// True while this reading can still describe the current five-hour window: before its reset
    /// time, or, when the reset time is unknown, for at most five hours after it was taken.
    pub fn still_current(&self, now_unix: u64) -> bool {
        if self.resets_at > 0 {
            now_unix < self.resets_at
        } else {
            self.observed_at > 0 && now_unix < self.observed_at.saturating_add(5 * 3600)
        }
    }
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
    fn compact_session(&self, session_id: &str, _ctx: &CompactContext) -> CompactResult {
        CompactResult {
            supported: false,
            compacted: false,
            session_id: session_id.to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            reason: format!("{} does not support CLI session compaction", self.vendor()),
            post_tokens: None,
            quota: None,
        }
    }

    /// Return read-only screen snapshots of any live interactive PTY sessions managed by this runner.
    fn active_pty_snapshots(&self) -> Vec<crate::runners::claude_pty::ClaudePtySnapshot> {
        Vec::new()
    }

    /// Gracefully shut down any long-lived runner processes (e.g. interactive PTY pool).
    /// Defaults to a no-op for runners that spawn short-lived subprocesses per turn.
    fn shutdown(&self) {}

    /// Synchronously detach / retire any long-lived runner sessions (e.g. bump PTY pool
    /// generation and mark active sessions `retire_after_turn`) without blocking the caller on
    /// child exit, offloading graceful close of idle detached sessions to a background thread.
    /// Defaults to [`Self::shutdown`].
    fn shutdown_nonblocking(&self) {
        self.shutdown();
    }
}
