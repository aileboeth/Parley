//! Room collaboration arbiter: Windows DPAPI secret storage, strict JSON decision types
//! with resilient parsing & safe fallback, WinHTTP external API client (OpenAI-compatible,
//! Gemini, Anthropic), and dedicated 1-permit local CLI arbiter executor.
//!
//! Security & account-safety invariants:
//! - API keys are encrypted at rest with Windows DPAPI (`CryptProtectData` /
//!   `CryptUnprotectData`) in `<PARLEY_HOME>/data/arbiter-secret.dpapi` via atomic rename.
//! - Plaintext API keys are NEVER written to `config.toml`, `.parley.toml`, logs, debug
//!   output, or IPC views.
//! - NEVER reads or extracts third-party CLI OAuth tokens.
//! - Local Claude CLI arbiter ALWAYS delegates through [`ClaudeArbiterTransport`]
//!   (interactive ConPTY zero-tool session) and NEVER spawns `claude -p`.
//! - Local CLI arbiter runs under its own dedicated 1-permit semaphore (`arbiter_sem`),
//!   completely separate from the 3-slot Claude+Codex worker semaphore (`3 + 1 <= 4`,
//!   deadlock-free).

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::claude_sync::atomic_write_file;
use crate::codex_sync::prepare_codex_shadow_home;
use crate::config::{
    ArbiterApiConfig, ArbiterApiProvider, ArbiterCliConfig, ArbiterConfig, ArbiterMode,
    ParleyConfig,
};
use crate::engine::ENGINE_VERSION;
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::Vendor;
use crate::rooms::models::{RoomCollabMode, RoomEditMode, RoomMessageStatus, RoomTurnMode};
use crate::runners::agy::{
    build_stream_json_stdin, find_agy_binary, sanitize_agy_env, AgyRunner,
};
use crate::runners::claude::sanitize_claude_env;
use crate::runners::codex::{
    find_codex_binary, CodexRunner, MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES,
};
use crate::runners::VendorRunner;
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

const ARBITER_SECRET_FILE: &str = "arbiter-secret.dpapi";
const ARBITER_CWD_DIR: &str = "arbiter-cwd";
const ARBITER_DPAPI_ENTROPY: &[u8] = b"parley-arbiter-api-key-v1";
const MAX_ARBITER_SECRET_BYTES: usize = 64 * 1024;
const MAX_ARBITER_HTTP_BYTES: u64 = 1024 * 1024;
const MAX_JSON_SCAN_BUDGET_BYTES: usize = 2_000_000;
const MAX_FOCUS_NOTE_CHARS: usize = 500;
const MAX_REASON_CHARS: usize = 300;
const MAX_ENTRY_USER_HEAD_CHARS: usize = 500;
const MAX_ENTRY_USER_TAIL_CHARS: usize = 400;
const MAX_STOP_LOSS_TRIGGER_HEAD_CHARS: usize = 520;
const MAX_STOP_LOSS_TRIGGER_TAIL_CHARS: usize = 730;
/// Size of a handoff prompt (bytes). Members' replies go in whole when they fit: with only the start
/// and end shown, the arbiter once guessed a view it had not seen and passed on its opposite.
pub const HANDOFF_PROMPT_BYTES: usize = 48_000;
/// The same for a Claude arbiter: its prompt is pasted into a terminal that takes 16 KB at most.
pub const HANDOFF_PROMPT_BYTES_CLAUDE_CLI: usize = 15_800;
// A little above what the rooms engine cuts to, so an excerpt is not cut twice.
const MAX_RECENT_MSG_HEAD_CHARS: usize = 240;
const MAX_RECENT_MSG_TAIL_CHARS: usize = 300;

/// Stable empty working directory shared by serialized local CLI arbiter calls
/// (`<parley_home>/data/arbiter-cwd`). Reusing a single empty directory prevents
/// Claude ConPTY arbiter turns from polluting `~/.claude.json` and `~/.claude/projects/`
/// with a new random-UUID entry on every decision.
pub fn arbiter_cwd_path(parley_home: &Path) -> PathBuf {
    parley_home.join("data").join(ARBITER_CWD_DIR)
}

/// Boxed `Send` future alias used by arbiter async traits (zero external crate dependencies).
pub type ArbiterFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Local DPAPI Secret Storage (`<PARLEY_HOME>/data/arbiter-secret.dpapi`)
// ---------------------------------------------------------------------------

fn arbiter_secret_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Deterministic path to the Windows DPAPI-encrypted arbiter API key blob.
pub fn arbiter_secret_path(parley_home: &Path) -> PathBuf {
    parley_home.join("data").join(ARBITER_SECRET_FILE)
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Encrypt bytes for the current Windows user via DPAPI (`CryptProtectData`).
#[cfg(windows)]
pub fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    if plaintext.is_empty() {
        return Err(ParleyError::InvalidInput(
            "Cannot DPAPI-protect an empty secret".to_string(),
        ));
    }
    if plaintext.len() > MAX_ARBITER_SECRET_BYTES {
        return Err(ParleyError::InvalidInput(format!(
            "Arbiter API key exceeds maximum length ({MAX_ARBITER_SECRET_BYTES} bytes)"
        )));
    }

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: ARBITER_DPAPI_ENTROPY.len() as u32,
        pbData: ARBITER_DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let descr = to_wide("Parley Arbiter API Key");
    let mut data_out = CRYPT_INTEGER_BLOB::default();

    struct LocalBlobGuard {
        ptr: *mut u8,
    }
    impl Drop for LocalBlobGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.ptr as *mut c_void)));
                }
            }
        }
    }

    unsafe {
        CryptProtectData(
            &data_in,
            PCWSTR(descr.as_ptr()),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut data_out,
        )
        .map_err(|e| ParleyError::InvalidInput(format!("DPAPI CryptProtectData failed: {e}")))?;
    }

    let _guard = LocalBlobGuard {
        ptr: data_out.pbData,
    };
    if data_out.pbData.is_null() || data_out.cbData == 0 {
        return Err(ParleyError::InvalidInput(
            "DPAPI CryptProtectData returned empty buffer".to_string(),
        ));
    }
    let slice = unsafe { std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize) };
    Ok(slice.to_vec())
}

#[cfg(not(windows))]
pub fn dpapi_protect(_plaintext: &[u8]) -> Result<Vec<u8>> {
    Err(ParleyError::InvalidInput(
        "DPAPI secret storage is only supported on Windows".to_string(),
    ))
}

/// Decrypt bytes previously encrypted with [`dpapi_protect`] via Windows DPAPI.
#[cfg(windows)]
pub fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    if ciphertext.is_empty() {
        return Err(ParleyError::InvalidInput(
            "Cannot DPAPI-unprotect an empty blob".to_string(),
        ));
    }
    if ciphertext.len() > MAX_ARBITER_SECRET_BYTES * 4 {
        return Err(ParleyError::InvalidInput(
            "Encrypted arbiter secret blob is unexpectedly large".to_string(),
        ));
    }

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: ciphertext.len() as u32,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: ARBITER_DPAPI_ENTROPY.len() as u32,
        pbData: ARBITER_DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB::default();

    struct ZeroizingLocalBlobGuard {
        ptr: *mut u8,
        len: usize,
    }
    impl Drop for ZeroizingLocalBlobGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    for i in 0..self.len {
                        std::ptr::write_volatile(self.ptr.add(i), 0u8);
                    }
                    let _ = LocalFree(Some(HLOCAL(self.ptr as *mut c_void)));
                }
            }
        }
    }

    unsafe {
        CryptUnprotectData(
            &data_in,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut data_out,
        )
        .map_err(|e| ParleyError::InvalidInput(format!("DPAPI CryptUnprotectData failed: {e}")))?;
    }

    let _guard = ZeroizingLocalBlobGuard {
        ptr: data_out.pbData,
        len: data_out.cbData as usize,
    };
    if data_out.pbData.is_null() {
        return Ok(Vec::new());
    }
    let slice = unsafe { std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize) };
    Ok(slice.to_vec())
}

#[cfg(not(windows))]
pub fn dpapi_unprotect(_ciphertext: &[u8]) -> Result<Vec<u8>> {
    Err(ParleyError::InvalidInput(
        "DPAPI secret storage is only supported on Windows".to_string(),
    ))
}

/// Returns `true` if a non-empty encrypted DPAPI secret file exists for `parley_home`.
pub fn has_arbiter_api_key(parley_home: &Path) -> bool {
    let path = arbiter_secret_path(parley_home);
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Encrypt `api_key` with Windows DPAPI and atomically write it to
/// `<parley_home>/data/arbiter-secret.dpapi`. Passing an empty/whitespace string clears the file.
pub fn save_arbiter_api_key(parley_home: &Path, api_key: &str) -> Result<()> {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        let _ = clear_arbiter_api_key(parley_home)?;
        return Ok(());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(ParleyError::InvalidInput(
            "Arbiter API key must not contain control characters".to_string(),
        ));
    }
    let encrypted = dpapi_protect(trimmed.as_bytes())?;
    let path = arbiter_secret_path(parley_home);
    let _guard = arbiter_secret_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    atomic_write_file(&path, &encrypted)?;
    Ok(())
}

/// Decrypt and load the stored arbiter API key, returning `Ok(None)` if no secret file exists.
pub fn load_arbiter_api_key(parley_home: &Path) -> Result<Option<String>> {
    let path = arbiter_secret_path(parley_home);
    let bytes = {
        let _guard = arbiter_secret_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut plain = dpapi_unprotect(&bytes)?;
    let decoded = std::str::from_utf8(&plain)
        .map(|s| s.trim().to_string())
        .map_err(|_| {
            ParleyError::InvalidInput("Decrypted arbiter secret is not valid UTF-8".to_string())
        });
    for b in &mut plain {
        unsafe {
            std::ptr::write_volatile(b, 0u8);
        }
    }
    let key = decoded?;
    if key.is_empty() {
        Ok(None)
    } else {
        Ok(Some(key))
    }
}

/// Delete `<parley_home>/data/arbiter-secret.dpapi` if present.
/// Returns `Ok(true)` if removed, `Ok(false)` if no file existed.
pub fn clear_arbiter_api_key(parley_home: &Path) -> Result<bool> {
    let path = arbiter_secret_path(parley_home);
    let _guard = arbiter_secret_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Decision Types, Snapshots & Metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryAction {
    Discuss,
    ParallelDev,
    SequentialDev,
    Single,
    AskUser,
}

impl EntryAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            EntryAction::Discuss => "discuss",
            EntryAction::ParallelDev => "parallel_dev",
            EntryAction::SequentialDev => "sequential_dev",
            EntryAction::Single => "single",
            EntryAction::AskUser => "ask_user",
        }
    }
}

/// Interactive option emitted by the arbiter when asking the user to decide a fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterChoiceOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub desc: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub recommended: bool,
}

/// Single interactive question in an arbiter `parley-choices` card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterChoiceQuestion {
    pub question: String,
    #[serde(default)]
    pub multi: bool,
    pub options: Vec<ArbiterChoiceOption>,
}

/// Validated `parley-choices` block emitted by the arbiter on `ask_user` decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterChoiceBlock {
    pub questions: Vec<ArbiterChoiceQuestion>,
}

impl ArbiterChoiceBlock {
    /// Format as a fenced `parley-choices` block compatible with the room chat choice-card parser.
    pub fn to_fenced_markdown(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{\"questions\":[]}".to_string());
        format!("```parley-choices\n{json}\n```")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InflightAction {
    CancelAndRestart,
    KeepAndQueue,
    KeepAndSkip,
}

impl InflightAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            InflightAction::CancelAndRestart => "cancel_and_restart",
            InflightAction::KeepAndQueue => "keep_and_queue",
            InflightAction::KeepAndSkip => "keep_and_skip",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InflightTurnSummary {
    pub vendor: Vendor,
    pub msg_id: i64,
    pub mode: RoomTurnMode,
    pub elapsed_sec: u64,
    #[serde(default)]
    pub prompt_excerpt: String,
    #[serde(default)]
    pub recent_steps: Vec<String>,
    #[serde(default)]
    pub partial_output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentMessageSummary {
    pub msg_id: i64,
    pub sender: String,
    pub mode: RoomTurnMode,
    pub status: RoomMessageStatus,
    pub content_excerpt: String,
    #[serde(default)]
    pub mentions: Vec<Vendor>,
    #[serde(default)]
    pub has_choice_block: bool,
    #[serde(default)]
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EntrySnapshot {
    pub room_id: String,
    pub room_title: String,
    pub has_repo: bool,
    pub is_git_repo: bool,
    pub edit_mode: RoomEditMode,
    #[serde(default)]
    pub auto_chat_enabled: bool,
    pub enabled_vendors: Vec<Vendor>,
    pub user_message: String,
    #[serde(default)]
    pub explicit_targets: Vec<Vendor>,
    #[serde(default)]
    pub inflight_turns: Vec<InflightTurnSummary>,
    #[serde(default)]
    pub recent_messages: Vec<RecentMessageSummary>,
    /// Optional compact 1-line summary when `user_message` explicitly invokes a discovered `/skill`.
    #[serde(default)]
    pub active_skill_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryDecision {
    pub action: EntryAction,
    #[serde(default)]
    pub targets: Vec<Vendor>,
    #[serde(default)]
    pub allow_write: bool,
    #[serde(default)]
    pub inflight_actions: HashMap<Vendor, InflightAction>,
    #[serde(default)]
    pub focus_notes: HashMap<Vendor, String>,
    #[serde(default)]
    pub reason: String,
    /// Optional interactive choice card emitted when `action == EntryAction::AskUser`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<ArbiterChoiceBlock>,
}

impl EntryDecision {
    /// Safe conservative fallback used on timeout, network failure, or malformed JSON:
    /// read-only `Discuss` targeting explicit targets (or all enabled vendors), without
    /// cancelling any in-flight turns.
    pub fn fallback(snapshot: &EntrySnapshot, reason: impl Into<String>) -> Self {
        Self {
            action: EntryAction::Discuss,
            targets: fallback_entry_targets(snapshot),
            allow_write: false,
            inflight_actions: HashMap::new(),
            focus_notes: HashMap::new(),
            reason: truncate_chars(reason.into().trim(), MAX_REASON_CHARS),
            choices: None,
        }
    }

    /// True when this entry decision permits file edits in the room repository.
    pub fn allows_write(&self) -> bool {
        match self.action {
            EntryAction::Discuss | EntryAction::AskUser => false,
            EntryAction::ParallelDev | EntryAction::SequentialDev => true,
            EntryAction::Single => self.allow_write,
        }
    }

    /// Concrete collaboration mode implied by this entry decision.
    pub fn effective_collab_mode(&self) -> RoomCollabMode {
        match self.action {
            EntryAction::Discuss | EntryAction::AskUser => RoomCollabMode::Discuss,
            EntryAction::ParallelDev => RoomCollabMode::ParallelDev,
            EntryAction::SequentialDev => RoomCollabMode::SequentialDev,
            EntryAction::Single => {
                if self.allow_write {
                    RoomCollabMode::SequentialDev
                } else {
                    RoomCollabMode::Discuss
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopLossSnapshot {
    pub room_id: String,
    pub trigger_vendor: Vendor,
    pub trigger_msg_id: i64,
    pub trigger_has_choice_block: bool,
    pub trigger_content_excerpt: String,
    #[serde(default)]
    pub inflight_siblings: Vec<InflightTurnSummary>,
    #[serde(default)]
    pub user_message_excerpt: String,
}

impl Default for StopLossSnapshot {
    fn default() -> Self {
        Self {
            room_id: String::new(),
            trigger_vendor: Vendor::Claude,
            trigger_msg_id: 0,
            trigger_has_choice_block: false,
            trigger_content_excerpt: String::new(),
            inflight_siblings: Vec::new(),
            user_message_excerpt: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StopLossDecision {
    #[serde(default)]
    pub cancel_vendors: Vec<Vendor>,
    #[serde(default)]
    pub reason: String,
}

impl StopLossDecision {
    /// Safe fallback: never cancels running siblings on arbiter error or timeout.
    pub fn fallback(reason: impl Into<String>) -> Self {
        Self {
            cancel_vendors: Vec::new(),
            reason: truncate_chars(reason.into().trim(), MAX_REASON_CHARS),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffAction {
    Done,
    Handoff,
    AskUser,
    StartParallelDev,
    StartSequentialDev,
}

impl HandoffAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            HandoffAction::Done => "done",
            HandoffAction::Handoff => "handoff",
            HandoffAction::AskUser => "ask_user",
            HandoffAction::StartParallelDev => "start_parallel_dev",
            HandoffAction::StartSequentialDev => "start_sequential_dev",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HandoffSnapshot {
    pub room_id: String,
    pub has_repo: bool,
    pub collab_mode: RoomCollabMode,
    #[serde(default)]
    pub current_mode: RoomTurnMode,
    #[serde(default)]
    pub user_requested_readonly: bool,
    pub enabled_vendors: Vec<Vendor>,
    pub current_round: u8,
    pub max_rounds: u8,
    pub user_message_excerpt: String,
    #[serde(default)]
    pub batch_messages: Vec<RecentMessageSummary>,
    #[serde(default)]
    pub recent_messages: Vec<RecentMessageSummary>,
    #[serde(default)]
    pub blocked_vendors: Vec<Vendor>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffDecision {
    pub decision: HandoffAction,
    #[serde(default)]
    pub next_vendor: Option<Vendor>,
    /// Ordered target vendors for `StartParallelDev` / `StartSequentialDev`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_vendors: Vec<Vendor>,
    /// Always `true` for `StartParallelDev` / `StartSequentialDev`; optional `true` on single
    /// `Handoff` to upgrade a `Readonly` discussion turn into a `Write` turn.
    #[serde(default)]
    pub allow_write: bool,
    /// Populated when the LLM selected a handoff / dev batch targeting an enabled vendor present
    /// in `snapshot.blocked_vendors` (while `decision` is safely downgraded to `Done` and target
    /// fields are cleared) so the orchestrator can trigger exact quota/cap pauses.
    /// Prefers `Vendor::Claude` when multiple requested targets are blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_target: Option<Vendor>,
    /// All enabled requested targets present in `snapshot.blocked_vendors`, preserving request order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_targets: Vec<Vendor>,
    /// `true` when a blocked target aborted a write-upgrade intent (`StartParallelDev`,
    /// `StartSequentialDev`, or writable `Handoff` with `allow_write == true` and not read-only
    /// clamped) while `decision` was downgraded to `Done` and `allow_write` remains `false`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub blocked_write_intent: bool,
    #[serde(default)]
    pub focus_note: String,
    /// Per-vendor focus instructions for multi-vendor dev batches (`StartParallelDev` /
    /// `StartSequentialDev`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub focus_notes: HashMap<Vendor, String>,
    #[serde(default)]
    pub reason: String,
    /// Optional interactive choice card emitted when `decision == HandoffAction::AskUser` and no
    /// sibling message in the completed batch already emitted a choice card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<ArbiterChoiceBlock>,
}

impl HandoffDecision {
    /// Safe fallback: stop cleanly (`Done`) without launching unexpected extra turns.
    pub fn fallback(reason: impl Into<String>) -> Self {
        Self {
            decision: HandoffAction::Done,
            next_vendor: None,
            next_vendors: Vec::new(),
            allow_write: false,
            blocked_target: None,
            blocked_targets: Vec::new(),
            blocked_write_intent: false,
            focus_note: String::new(),
            focus_notes: HashMap::new(),
            reason: truncate_chars(reason.into().trim(), MAX_REASON_CHARS),
            choices: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterDecisionMeta {
    pub used_fallback: bool,
    pub backend_label: String,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterOutcome<T> {
    pub decision: T,
    pub meta: ArbiterDecisionMeta,
}

/// Optional override payload for `arbiter.test` IPC / Settings "Test Connection" button
/// so users can validate settings before saving. Never persists `api_key`.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterTestRequest {
    pub mode: Option<ArbiterMode>,
    pub cli: Option<ArbiterCliConfig>,
    pub api: Option<ArbiterApiConfig>,
    pub api_key: Option<String>,
    pub timeout_sec: Option<u64>,
}

impl std::fmt::Debug for ArbiterTestRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArbiterTestRequest")
            .field("mode", &self.mode)
            .field("cli", &self.cli)
            .field("api", &self.api)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|k| {
                    if k.trim().is_empty() {
                        "<empty>"
                    } else {
                        "<redacted>"
                    }
                }),
            )
            .field("timeout_sec", &self.timeout_sec)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterTestResult {
    pub ok: bool,
    pub mode: ArbiterMode,
    pub backend_label: String,
    pub latency_ms: u64,
    pub message: String,
    #[serde(default)]
    pub raw_reply_excerpt: String,
}

// ---------------------------------------------------------------------------
// Resilient JSON Extractor & Decision Parsers
// ---------------------------------------------------------------------------

fn fenced_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```(?:[a-zA-Z0-9_-]+)?\s*(.*?)```").unwrap())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Stands where text was cut, so the reader knows there was more.
pub(crate) fn left_out_marker(chars: usize) -> String {
    format!("\n[… {chars} characters left out …]\n")
}

/// Keep the start (40%) and end of `s` within `max_bytes`, cut at line ends where one is near.
fn clip_middle(s: &str, max_bytes: usize) -> String {
    let s = s.trim();
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let keep = max_bytes.saturating_sub(64);
    let mut head = keep * 2 / 5;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    if let Some(nl) = s[..head].rfind('\n').filter(|nl| *nl >= head / 4 * 3) {
        head = nl;
    }
    let mut tail = s.len() - (keep - keep * 2 / 5);
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    if let Some(nl) = s[tail..].find('\n').filter(|nl| *nl <= (s.len() - tail) / 4) {
        tail += nl + 1;
    }
    let gone = s[head..tail].chars().count();
    format!("{}{}{}", s[..head].trim_end(), left_out_marker(gone), s[tail..].trim_start())
}

/// Split `budget` between texts of these sizes: short ones get all they need, long ones share the rest.
fn share_budget(sizes: &[usize], budget: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&ix| sizes[ix]);
    let mut out = vec![0; sizes.len()];
    let mut left = budget;
    for (done, &ix) in order.iter().enumerate() {
        let fair = left / (sizes.len() - done);
        out[ix] = sizes[ix].min(fair);
        left -= out[ix];
    }
    out
}

fn truncate_head_tail_chars(s: &str, head_chars: usize, tail_chars: usize) -> String {
    let total = s.chars().count();
    let limit = head_chars.saturating_add(tail_chars);
    if total <= limit {
        return s.to_string();
    }
    let head: String = s.chars().take(head_chars).collect();
    let tail: String = s.chars().skip(total.saturating_sub(tail_chars)).collect();
    format!("{head}{}{tail}", left_out_marker(total - limit))
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || ('\u{F900}'..='\u{FAFF}').contains(&c)
    })
}

fn prefer_zh_clamp_note(reason: &str, user_message: &str) -> bool {
    if !reason.trim().is_empty() {
        contains_cjk(reason)
    } else {
        contains_cjk(user_message)
    }
}

fn append_clamp_note(reason: &mut String, note: &str) {
    let clean_note = note.trim();
    if clean_note.is_empty() {
        return;
    }
    if reason.trim().is_empty() {
        *reason = truncate_chars(clean_note, MAX_REASON_CHARS);
        return;
    }
    let sep = if contains_cjk(clean_note) { "；" } else { "; " };
    let reserved = clean_note.chars().count() + sep.chars().count();
    if reserved >= MAX_REASON_CHARS {
        *reason = truncate_chars(clean_note, MAX_REASON_CHARS);
        return;
    }
    let base_budget = MAX_REASON_CHARS.saturating_sub(reserved);
    let base = truncate_chars(reason.trim(), base_budget);
    *reason = format!("{base}{sep}{clean_note}");
}

/// Replace fenced code blocks, inline backtick spans, and quoted spans (`"..."`, `“...”`,
/// `「...」`, `『...』`, and non-contraction `'...'`) with `" __span__ "` so mentions of
/// phrases inside code/quotes never trigger read-only detection while preserving the presence
/// of a quoted target (e.g. ``Do not edit `config.rs`, fix `arbiter.rs` instead``).
fn strip_quoted_and_code_spans(text: &str) -> String {
    let chars: Vec<char> = text
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            _ => c,
        })
        .collect();
    let len = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    while i < len {
        // 1. Fenced code block ```...```
        if i + 2 < len && chars[i] == '`' && chars[i + 1] == '`' && chars[i + 2] == '`' {
            let mut j = i + 3;
            let mut closed = None;
            while j + 2 < len {
                if chars[j] == '`' && chars[j + 1] == '`' && chars[j + 2] == '`' {
                    closed = Some(j + 3);
                    break;
                }
                j += 1;
            }
            if let Some(end) = closed {
                out.push_str(" __span__ ");
                i = end;
                continue;
            }
        }

        // 2. Inline backtick span `...`
        if chars[i] == '`' {
            let mut j = i + 1;
            while j < len && chars[j] != '`' && chars[j] != '\n' {
                j += 1;
            }
            if j < len && chars[j] == '`' && j > i + 1 {
                out.push_str(" __span__ ");
                i = j + 1;
                continue;
            }
        }

        // 3. Double-quoted and CJK-bracket-quoted spans
        let pair_close = match chars[i] {
            '"' => Some('"'),
            '\u{201C}' => Some('\u{201D}'), // “...”
            '\u{300C}' => Some('\u{300D}'), // 「...」
            '\u{300E}' => Some('\u{300F}'), // 『...』
            _ => None,
        };
        if let Some(close_ch) = pair_close {
            let mut j = i + 1;
            let mut escaped = false;
            let mut found = None;
            while j < len && chars[j] != '\n' {
                if escaped {
                    escaped = false;
                } else if close_ch == '"' && chars[j] == '\\' {
                    escaped = true;
                } else if chars[j] == close_ch {
                    found = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                out.push_str(" __span__ ");
                i = end;
                continue;
            }
        }

        // 4. Single-quoted span '...' (ignoring English contractions/possessives like `don't`, `let's`, `users'`)
        if chars[i] == '\'' {
            let prev_alnum = i > 0 && chars[i - 1].is_ascii_alphanumeric();
            if !prev_alnum {
                let mut j = i + 1;
                let mut found = None;
                while j < len && chars[j] != '\n' {
                    if chars[j] == '\'' {
                        let inner_prev = chars[j - 1].is_ascii_alphanumeric();
                        let inner_next = j + 1 < len && chars[j + 1].is_ascii_alphanumeric();
                        if !(inner_prev && inner_next) {
                            found = Some(j + 1);
                            break;
                        }
                    }
                    j += 1;
                }
                if let Some(end) = found {
                    out.push_str(" __span__ ");
                    i = end;
                    continue;
                }
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn split_prompt_clauses(text: &str) -> Vec<String> {
    let stripped = strip_quoted_and_code_spans(text).to_lowercase();
    let chars: Vec<char> = stripped.chars().collect();
    let len = chars.len();
    let mut raw_clauses = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;

    while i < len {
        let ch = chars[i];
        let is_split = match ch {
            '\n' | '\r' | ',' | ';' | '!' | '?' | '，' | '。' | '；' | '！' | '？' | '、'
            | '\u{2014}' | '\u{2013}' => true,
            '.' => {
                // Keep dots inside filenames/identifiers/versions (e.g. `config.rs`, `v0.1.4`).
                let prev_id = i > 0 && (chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
                let next_id =
                    i + 1 < len && (chars[i + 1].is_ascii_alphanumeric() || chars[i + 1] == '_');
                !(prev_id && next_id)
            }
            '-' if i + 1 < len
                && chars[i + 1] == '-'
                && (i == 0 || chars[i - 1].is_whitespace())
                && (i + 2 >= len || chars[i + 2].is_whitespace()) =>
            {
                i += 1;
                true
            }
            _ => false,
        };
        if is_split {
            let clean = collapse_whitespace(&cur);
            if !clean.is_empty() {
                raw_clauses.push(clean);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
        i += 1;
    }
    let clean = collapse_whitespace(&cur);
    if !clean.is_empty() {
        raw_clauses.push(clean);
    }

    // Further split on clear contrastive conjunctions (` but `, `而是`, `但是`, `不过`) so
    // single-sentence contrasts like "Do not edit config.rs but fix arbiter.rs" cleanly separate.
    let mut clauses = Vec::new();
    for clause in raw_clauses {
        let mut rest = clause.as_str();
        while !rest.is_empty() {
            let mut best: Option<(usize, usize)> = None;
            for sep in [" but ", "而是", "但是", "不过"] {
                if let Some(pos) = rest.find(sep) {
                    if best.map_or(true, |(bpos, _)| pos < bpos) {
                        best = Some((pos, sep.len()));
                    }
                }
            }
            if let Some((pos, sep_len)) = best {
                let left = rest[..pos].trim();
                if !left.is_empty() {
                    clauses.push(left.to_string());
                }
                rest = rest[pos + sep_len..].trim();
            } else {
                let rem = rest.trim();
                if !rem.is_empty() {
                    clauses.push(rem.to_string());
                }
                break;
            }
        }
    }
    clauses
}

fn find_ascii_phrase_positions(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut matches = Vec::new();
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .map_or(true, |c| !c.is_ascii_alphanumeric());
        let after_ok = haystack[end..]
            .chars()
            .next()
            .map_or(true, |c| !c.is_ascii_alphanumeric());
        if before_ok && after_ok {
            matches.push((start, end));
        }
        offset = start + 1;
        while offset < haystack.len() && !haystack.is_char_boundary(offset) {
            offset += 1;
        }
    }
    matches
}

fn find_all_substring_positions(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut matches = Vec::new();
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        matches.push((start, end));
        offset = start + needle.len().max(1);
    }
    matches
}

fn zh_prefix_negates_phrase(prefix: &str) -> bool {
    let mut rem = prefix.trim();
    // Strip trailing adverbial modifiers between a negator and the matched read-only phrase
    // (e.g. `不要再只讨论`, `别一直只分析`, `不要停留在只给方案`).
    const ADVERBS: &[&str] = &[
        "再继续",
        "一直都",
        "每次都",
        "停留在",
        "局限于",
        "光顾着",
        "只顾着",
        "一味地",
        "总是",
        "老是",
        "一直",
        "每次",
        "继续",
        "一味",
        "只顾",
        "限于",
        "再",
        "总",
        "老",
        "光",
        "还",
        "去",
        "在",
        "着",
    ];
    for _ in 0..4 {
        let mut stripped = false;
        for adv in ADVERBS {
            if let Some(next) = rem.strip_suffix(adv) {
                rem = next.trim_end();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    if rem.is_empty() {
        return false;
    }
    const NEGATORS: &[&str] = &[
        "不要", "别再", "不是", "不再", "不用", "不必", "无需", "无须", "不能", "不可", "不想",
        "不该", "不仅", "不只", "停止", "取消", "退出", "解除", "拒绝", "关闭", "关掉", "别", "勿",
        "莫", "非",
    ];
    if NEGATORS.iter().any(|n| rem.ends_with(n)) {
        return true;
    }
    // Catch bare `不` directly before `只讨论` / `仅讨论` / `只分析` / `仅分析` / `只给方案`
    // (idioms `不只...` / `不仅...`), while sparing suggestive `要不` ("how about").
    rem.ends_with('不') && !rem.ends_with("要不") && !rem.ends_with("不如")
}

fn zh_prefix_is_historical_or_meta(prefix: &str) -> bool {
    const ALWAYS_HISTORICAL_OR_META: &[&str] = &[
        "之前", "刚才", "刚刚", "原本", "本来", "以前", "上次", "先前", "此前", "起初", "一开始",
        "卡在", "困在", "退出", "解除", "关闭", "关掉", "取消", "离开", "脱离", "误判", "误触",
        "为什么", "为啥", "怎么会",
    ];
    if ALWAYS_HISTORICAL_OR_META.iter().any(|p| prefix.contains(p)) {
        return true;
    }
    // Repair prefixes immediately preceding (or within 2 chars of) the matched phrase
    // (e.g. `修复只读模式判断 bug`, `去掉只讨论限制`, `修掉先别改误判`).
    // Deliberately excludes `测试`/`排查`/`检查` so prompts like `测试一下不要改代码` or
    // `排查一下只分析原因` remain read-only unless paired with a meta suffix (`判断`/`逻辑`).
    let trimmed = prefix.trim();
    const REPAIR_PREFIXES: &[&str] = &[
        "修复一下", "修一下", "修复", "修掉", "去掉", "移除", "解决", "优化", "改进",
    ];
    for rep in REPAIR_PREFIXES {
        if let Some(pos) = trimmed.rfind(rep) {
            let between = trimmed[pos + rep.len()..].trim();
            if between.chars().count() <= 2 {
                return true;
            }
        }
    }
    false
}

fn zh_suffix_is_meta(suffix: &str) -> bool {
    let trimmed = suffix.trim_start();
    const META_SUFFIXES: &[&str] = &[
        "判断", "检测", "逻辑", "规则", "误判", "误触", "开关", "限制", "提示", "文案", "状态",
        "bug", "guard", "check", "flag", "regex", "filter",
    ];
    META_SUFFIXES.iter().any(|m| {
        trimmed.starts_with(m)
            || trimmed
                .strip_prefix('的')
                .is_some_and(|rest| rest.trim_start().starts_with(m))
    })
}

fn zh_readonly_mode_is_affirmative(prefix: &str, suffix: &str) -> bool {
    if zh_prefix_is_historical_or_meta(prefix) || zh_suffix_is_meta(suffix) {
        return false;
    }
    let p = prefix.trim();
    let s = suffix.trim();

    // Check affirmative directive prefix right before `只读模式` (and ensure that directive itself
    // is not negated, e.g. `不要保持只读模式` / `别用只读模式`).
    const AFFIRMATIVE_PREFIXES: &[&str] = &[
        "切换到", "限制在", "保持", "维持", "继续", "坚持", "使用", "进入", "开启", "启用", "切到",
        "切回", "转为", "改成", "改为", "设为", "限于", "用", "按", "以", "走", "先", "请", "纯",
        "在",
    ];
    for ap in AFFIRMATIVE_PREFIXES {
        if let Some(before) = p.strip_suffix(ap) {
            if !zh_prefix_negates_phrase(before) && !zh_prefix_is_historical_or_meta(before) {
                // `在只读模式` alone is only affirmative when paired with an analysis/discuss suffix
                // (avoids `卡在只读模式` / `一直处在只读模式`).
                if *ap == "在" {
                    if ["下讨论", "下分析", "下先看", "下看看"]
                        .iter()
                        .any(|suf| s.starts_with(suf))
                    {
                        return true;
                    }
                    continue;
                }
                return true;
            }
        }
    }

    // Check affirmative directive suffix right after `只读模式` (e.g. `只读模式即可`, `只读模式讨论`).
    const AFFIRMATIVE_SUFFIXES: &[&str] = &[
        "即可", "就行", "就好", "讨论", "分析", "先看", "看看", "为主", "下讨论", "下分析",
    ];
    if AFFIRMATIVE_SUFFIXES.iter().any(|suf| s.starts_with(suf)) && !zh_prefix_negates_phrase(p) {
        return true;
    }

    false
}

fn is_generic_zh_edit_tail(phrase: &str, tail: &str) -> bool {
    let mut rem = tail.trim();
    if rem.is_empty() {
        return true;
    }
    // Strip trailing modal/politeness particles.
    const PARTICLES: &[&str] = &[
        "了", "吧", "哦", "啊", "呀", "呢", "哈", "嘛", "呗", "噢", "就行", "就好", "即可", "先",
        "谢谢", "感谢",
    ];
    if PARTICLES.contains(&rem) {
        return true;
    }
    if rem.starts_with("任何") || rem.starts_with("里的任何") || rem.starts_with("中的任何")
    {
        return true;
    }
    if phrase == "先别改" {
        const GENERIC_ZH_TARGETS: &[&str] = &[
            "任何代码", "任何文件", "任何东西", "源代码", "代码", "文件", "项目", "仓库", "源码",
            "这里", "这些", "东西",
        ];
        for gt in GENERIC_ZH_TARGETS {
            if let Some(after) = rem.strip_prefix(gt) {
                let after = after.trim();
                if after.is_empty() || PARTICLES.contains(&after) {
                    return true;
                }
            }
        }
    }
    // Check if stripping one trailing particle empties `rem`.
    for pt in PARTICLES {
        if let Some(before) = rem.strip_suffix(pt) {
            rem = before.trim();
            if rem.is_empty() {
                return true;
            }
        }
    }
    false
}

fn en_words(s: &str) -> Vec<&str> {
    s.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'' && c != '-' && c != '_')
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn en_prefix_negates_discuss_only(prefix: &str) -> bool {
    let mut words = en_words(prefix);
    while let Some(&last) = words.last() {
        if matches!(
            last,
            "always" | "keep" | "still" | "merely" | "simply" | "ever"
        ) {
            words.pop();
        } else {
            break;
        }
    }
    let Some(&last) = words.last() else {
        return false;
    };
    if matches!(
        last,
        "don't"
            | "doesn't"
            | "didn't"
            | "shouldn't"
            | "can't"
            | "cannot"
            | "won't"
            | "couldn't"
            | "mustn't"
            | "not"
            | "never"
            | "stop"
            | "quit"
            | "avoid"
            | "without"
            | "beyond"
    ) {
        return true;
    }
    if words.len() >= 2 {
        let pair = (words[words.len() - 2], last);
        if matches!(
            pair,
            ("do", "not")
                | ("does", "not")
                | ("did", "not")
                | ("should", "not")
                | ("can", "not")
                | ("will", "not")
                | ("must", "not")
                | ("instead", "of")
                | ("rather", "than")
                | ("more", "than")
                | ("no", "longer")
        ) {
            return true;
        }
    }
    false
}

fn en_prefix_is_historical_or_meta(prefix: &str, allow_negators: bool) -> bool {
    let words = en_words(prefix);
    for (i, &w) in words.iter().enumerate() {
        if matches!(
            w,
            "earlier"
                | "previously"
                | "said"
                | "fix"
                | "fixing"
                | "debug"
                | "debugging"
                | "test"
                | "testing"
                | "remove"
                | "removing"
                | "disable"
                | "disabling"
                | "exit"
                | "exiting"
                | "leave"
                | "leaving"
        ) {
            return true;
        }
        if allow_negators && matches!(w, "not" | "never" | "don't") {
            return true;
        }
        if i + 1 < words.len() {
            let pair = (w, words[i + 1]);
            if matches!(
                pair,
                ("used", "to")
                    | ("stuck", "in")
                    | ("false", "positive")
                    | ("false", "positives")
                    | ("no", "longer")
            ) {
                return true;
            }
            if allow_negators && pair == ("do", "not") {
                return true;
            }
        }
    }
    false
}

fn en_suffix_is_meta(suffix: &str) -> bool {
    let words = en_words(suffix);
    words.first().is_some_and(|&w| {
        matches!(
            w,
            "bug"
                | "bugs"
                | "check"
                | "checks"
                | "guard"
                | "rule"
                | "rules"
                | "logic"
                | "detection"
                | "filter"
                | "flag"
                | "phrase"
                | "match"
                | "matching"
        )
    }) || (words.len() >= 2 && words[0] == "false" && words[1].starts_with("positive"))
}

fn is_generic_en_edit_target(tail: &str) -> bool {
    let clean =
        tail.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '!' || c == '?');
    if clean.is_empty() {
        return true;
    }
    const GENERIC_OBJECTS: &[&str] = &[
        "any files",
        "any file",
        "all files",
        "the files",
        "files",
        "any code",
        "the code",
        "code",
        "the codebase",
        "codebase",
        "the source code",
        "source code",
        "the source",
        "source",
        "the repo",
        "repo",
        "the repository",
        "repository",
        "the project",
        "project",
        "the workspace",
        "workspace",
        "local files",
        "disk",
        "anything",
        "nothing",
    ];
    const TEMPORAL_OR_FILLER: &[&str] = &[
        "",
        "yet",
        "now",
        "for now",
        "right now",
        "first",
        "here",
        "please",
        "thanks",
        "thank you",
        "at all",
        "at this stage",
        "for the moment",
        "in the repo",
        "in this repo",
        "in the project",
        "in this project",
        "in the workspace",
        "in this workspace",
        "yet please",
        "for now please",
    ];
    if TEMPORAL_OR_FILLER.contains(&clean) {
        return true;
    }
    for obj in GENERIC_OBJECTS {
        if let Some(rest) = clean.strip_prefix(obj) {
            if rest.is_empty() || rest.starts_with(' ') {
                let rem = rest.trim();
                if TEMPORAL_OR_FILLER.contains(&rem) {
                    return true;
                }
            }
        }
    }
    false
}

fn clause_has_positive_edit_directive(clause: &str) -> bool {
    // Exclude clauses that themselves carry a read-only / no-edit directive.
    const SKIP_MARKERS: &[&str] = &[
        "only discuss",
        "discuss only",
        "just discuss",
        "do not edit",
        "don't edit",
        "do not modify",
        "don't modify",
        "no code changes",
        "no file edits",
        "只讨论",
        "仅讨论",
        "只分析",
        "仅分析",
        "只给方案",
        "不要改",
        "别改",
        "先别改",
        "不要修改",
        "别动",
    ];
    if SKIP_MARKERS.iter().any(|m| clause.contains(m)) {
        return false;
    }

    // 1. Check English imperative edit verbs.
    let words = en_words(clause);
    let has_discuss_framing = words.iter().any(|&w| {
        matches!(
            w,
            "discuss"
                | "discussing"
                | "explain"
                | "explaining"
                | "analyze"
                | "analyzing"
                | "analyse"
                | "plan"
                | "planning"
                | "propose"
                | "suggest"
                | "review"
                | "describe"
        )
    });
    if !has_discuss_framing {
        const EN_EDIT_VERBS: &[&str] = &[
            "fix",
            "implement",
            "refactor",
            "rewrite",
            "update",
            "patch",
            "modify",
            "edit",
            "change",
            "add",
            "create",
            "write",
            "remove",
            "delete",
            "rename",
            "migrate",
            "wire",
            "build",
            "apply",
            "replace",
            "adjust",
        ];
        for (idx, &w) in words.iter().enumerate() {
            if !EN_EDIT_VERBS.contains(&w) {
                continue;
            }
            let negated_earlier = words[..idx].iter().any(|&pw| {
                matches!(
                    pw,
                    "not"
                        | "no"
                        | "never"
                        | "don't"
                        | "doesn't"
                        | "didn't"
                        | "can't"
                        | "cannot"
                        | "won't"
                        | "shouldn't"
                        | "without"
                        | "avoid"
                )
            });
            if negated_earlier {
                continue;
            }
            let allowed_prefix = idx == 0
                || matches!(
                    words[idx - 1],
                    "please"
                        | "just"
                        | "only"
                        | "instead"
                        | "directly"
                        | "now"
                        | "let's"
                        | "lets"
                        | "can"
                        | "should"
                        | "must"
                        | "will"
                        | "go"
                        | "and"
                        | "then"
                        | "also"
                        | "still"
                        | "rather"
                        | "actually"
                        | "you"
                        | "we"
                );
            if allowed_prefix {
                return true;
            }
        }
    }

    // 2. Check Chinese imperative edit verbs/phrases (excluding plan/proposal nouns,
    //    discussion-framed clauses without an immediate action override, and negated/deferred
    //    edits like `修复方案` or `等确认后再改`).
    const ZH_DISCUSS_FRAMING: &[&str] = &["讨论", "分析", "先看", "看看", "先说", "解释", "聊聊"];
    const ZH_ACTION_OVERRIDE: &[&str] = &["直接", "顺手", "动手", "立刻", "马上", "现在"];
    let zh_discuss_only_clause = ZH_DISCUSS_FRAMING.iter().any(|m| clause.contains(m))
        && !ZH_ACTION_OVERRIDE.iter().any(|m| clause.contains(m));
    if !zh_discuss_only_clause {
        const ZH_EDIT_VERBS: &[&str] = &[
            "写代码", "修改", "修复", "修掉", "修一下", "实现", "重构", "重写", "编写", "补齐",
            "补上", "添加", "加上", "新增", "删掉", "删除", "移除", "更新", "替换", "动手", "改",
            "修",
        ];
        const ZH_PLAN_NOUNS: &[&str] = &["方案", "建议", "思路", "计划", "报告", "说明", "方向"];
        const ZH_DEFER_OR_NEG: &[&str] = &[
            "不要", "先别", "别", "不", "未", "勿", "莫", "等", "待", "之后再", "以后再", "稍后再",
            "再考虑",
        ];
        for verb in ZH_EDIT_VERBS {
            for (start, end) in find_all_substring_positions(clause, verb) {
                let after = clause[end..].trim_start();
                // Skip single-char `修`/`改` when part of a compound noun/plan phrase like
                // `修复方案`, `修改建议`, `改动计划`, `改进方案`.
                if *verb == "修" && (after.starts_with('复') || after.starts_with('改')) {
                    continue;
                }
                let after_skip_1: &str = after
                    .chars()
                    .next()
                    .map(|c| &after[c.len_utf8()..])
                    .unwrap_or("");
                if ZH_PLAN_NOUNS
                    .iter()
                    .any(|n| after.starts_with(n) || (*verb == "改" && after_skip_1.starts_with(n)))
                {
                    continue;
                }
                let before = clause[..start].trim_end();
                // Look back up to 4 chars for a negator or deferral (`等...再`).
                let recent_before: String = before
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                if ZH_DEFER_OR_NEG.iter().any(|d| recent_before.contains(d)) {
                    continue;
                }
                return true;
            }
        }
    }

    false
}

fn prompt_has_positive_edit_for_scoped_constraint(
    clauses: &[String],
    constraint_idx: usize,
    tail_after_constraint: &str,
) -> bool {
    for (idx, clause) in clauses.iter().enumerate() {
        if idx != constraint_idx && clause_has_positive_edit_directive(clause) {
            return true;
        }
    }
    // Also handle same-clause coordination like `Do not edit config.rs and fix arbiter.rs`.
    if let Some(pos) = tail_after_constraint.find(" and ") {
        let rhs = tail_after_constraint[pos + 5..].trim();
        if clause_has_positive_edit_directive(rhs) {
            return true;
        }
    }
    if let Some(pos) = tail_after_constraint.find(" instead ") {
        let rhs = tail_after_constraint[pos + 9..].trim();
        if clause_has_positive_edit_directive(rhs) {
            return true;
        }
    }
    false
}

/// Returns `true` when the user's prompt unambiguously forbids code/file edits
/// (Chinese or English explicit read-only / discuss-only phrases), while avoiding
/// false positives on quoted/backtick spans, negations (`不要只讨论` / `Don't just discuss`),
/// `"不仅/不只"` idioms, historical/repair meta-mentions (`修复只读模式判断 bug` /
/// `刚才说先别改，现在可以改了`), and scoped target exclusions paired with a positive
/// edit request (`Do not edit config.rs, fix arbiter.rs instead`).
pub fn user_request_forbids_write(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    let clauses = split_prompt_clauses(trimmed);
    if clauses.is_empty() {
        return false;
    }

    const ZH_DISCUSS_ONLY: &[&str] = &["只讨论", "仅讨论", "只分析", "仅分析", "只给方案"];
    const ZH_NO_EDIT: &[&str] = &[
        "不要修改文件",
        "不要改文件",
        "不要改代码",
        "别改代码",
        "别动代码",
        "先别改",
    ];
    const EN_DISCUSS_ONLY: &[&str] = &["only discuss", "discuss only", "just discuss"];
    const EN_NO_EDIT: &[&str] = &["do not edit", "don't edit", "do not modify", "don't modify"];
    const EN_GLOBAL_RO: &[&str] = &["no code changes", "no file edits", "read-only only"];

    for (idx, clause) in clauses.iter().enumerate() {
        // 1. ZH discuss/analyze/plan-only directives
        for phrase in ZH_DISCUSS_ONLY {
            for (start, end) in find_all_substring_positions(clause, phrase) {
                let prefix = &clause[..start];
                let suffix = &clause[end..];
                if !zh_prefix_negates_phrase(prefix)
                    && !zh_prefix_is_historical_or_meta(prefix)
                    && !zh_suffix_is_meta(suffix)
                {
                    return true;
                }
            }
        }

        // 2. ZH explicit do-not-edit directives (with scoped target + positive edit awareness)
        for phrase in ZH_NO_EDIT {
            for (start, end) in find_all_substring_positions(clause, phrase) {
                let prefix = &clause[..start];
                let suffix = &clause[end..];
                if zh_prefix_negates_phrase(prefix)
                    || zh_prefix_is_historical_or_meta(prefix)
                    || zh_suffix_is_meta(suffix)
                {
                    continue;
                }
                if is_generic_zh_edit_tail(phrase, suffix) {
                    return true;
                }
                if !prompt_has_positive_edit_for_scoped_constraint(&clauses, idx, suffix) {
                    return true;
                }
            }
        }

        // 3. ZH `只读模式` requires an affirmative directive (never bare/meta/historical/negated)
        for (start, end) in find_all_substring_positions(clause, "只读模式") {
            if zh_readonly_mode_is_affirmative(&clause[..start], &clause[end..]) {
                return true;
            }
        }

        // 4. EN discuss-only directives
        for phrase in EN_DISCUSS_ONLY {
            for (start, end) in find_ascii_phrase_positions(clause, phrase) {
                let prefix = &clause[..start];
                let suffix = &clause[end..];
                if !en_prefix_negates_discuss_only(prefix)
                    && !en_prefix_is_historical_or_meta(prefix, false)
                    && !en_suffix_is_meta(suffix)
                {
                    return true;
                }
            }
        }

        // 5. EN do-not-edit / do-not-modify directives (scoped exclusion + positive edit aware)
        for phrase in EN_NO_EDIT {
            for (start, end) in find_ascii_phrase_positions(clause, phrase) {
                let prefix = &clause[..start];
                let suffix = &clause[end..];
                if en_prefix_is_historical_or_meta(prefix, true) || en_suffix_is_meta(suffix) {
                    continue;
                }
                if is_generic_en_edit_target(suffix) {
                    return true;
                }
                if !prompt_has_positive_edit_for_scoped_constraint(&clauses, idx, suffix) {
                    return true;
                }
            }
        }

        // 6. EN global read-only phrases
        for phrase in EN_GLOBAL_RO {
            for (start, end) in find_ascii_phrase_positions(clause, phrase) {
                let prefix = &clause[..start];
                let suffix = &clause[end..];
                if !en_prefix_is_historical_or_meta(prefix, true) && !en_suffix_is_meta(suffix) {
                    return true;
                }
            }
        }
    }

    false
}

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

/// Try to scan and parse a single balanced `{ ... }` JSON object beginning at `start_byte`,
/// respecting JSON string literals & escapes. Returns `(value, end_byte)` on success, or `None`
/// if the brace never closes, fails JSON parsing, or is not a JSON object.
fn try_parse_json_object_at(
    text: &str,
    start_byte: usize,
    budget: &mut usize,
) -> Option<(Value, usize)> {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth: usize = 0;

    for (rel_idx, ch) in text[start_byte..].char_indices() {
        let ch_len = ch.len_utf8();
        if *budget < ch_len {
            *budget = 0;
            return None;
        }
        *budget -= ch_len;

        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                if depth > 0 {
                    in_string = true;
                }
            }
            '{' => {
                depth += 1;
            }
            '}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        let end_byte = start_byte + rel_idx + ch_len;
                        let slice = &text[start_byte..end_byte];
                        if let Ok(val) = serde_json::from_str::<Value>(slice) {
                            if val.is_object() {
                                return Some((val, end_byte));
                            }
                        }
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Scan balanced `{ ... }` JSON objects respecting string literals & escapes, returning
/// valid parsed JSON objects from first to last. If an earlier `{` fails to close or fails
/// `serde_json::from_str` (e.g. prose quoting `fn foo() {`), scanning resumes from
/// subsequent `{` positions.
fn scan_balanced_json_objects(text: &str) -> Vec<Value> {
    let mut objects = Vec::new();
    let mut cursor = 0usize;
    let mut budget = MAX_JSON_SCAN_BUDGET_BYTES;

    while budget > 0 {
        let Some(rel) = text[cursor..].find('{') else {
            break;
        };
        let start = cursor + rel;
        if let Some((val, end)) = try_parse_json_object_at(text, start, &mut budget) {
            objects.push(val);
            cursor = end;
        } else {
            cursor = start + 1;
        }
    }
    objects
}

fn extract_json_object_matching<F>(raw: &str, predicate: F) -> Option<Value>
where
    F: Fn(&serde_json::Map<String, Value>) -> bool,
{
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim();
    if clean.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(clean) {
        if val.is_object() {
            return Some(val);
        }
    }

    let mut fenced_objs: Vec<Value> = Vec::new();
    for cap in fenced_block_re().captures_iter(clean) {
        let Some(block) = cap.get(1).map(|m| m.as_str().trim()) else {
            continue;
        };
        if let Ok(val) = serde_json::from_str::<Value>(block) {
            if val.is_object() {
                fenced_objs.push(val);
                continue;
            }
        }
        fenced_objs.extend(scan_balanced_json_objects(block));
    }

    if let Some(found) = fenced_objs
        .iter()
        .rev()
        .find(|v| v.as_object().is_some_and(&predicate))
    {
        return Some(found.clone());
    }

    let full_objs = scan_balanced_json_objects(clean);
    if let Some(found) = full_objs
        .iter()
        .rev()
        .find(|v| v.as_object().is_some_and(&predicate))
    {
        return Some(found.clone());
    }

    // Fallback when no object matches the schema predicate: prefer the last non-empty object
    // (fenced first, then full text) so trailing `{}` commentary never masks an earlier object.
    if let Some(found) = fenced_objs
        .iter()
        .rev()
        .find(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        return Some(found.clone());
    }
    if let Some(found) = full_objs
        .iter()
        .rev()
        .find(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        return Some(found.clone());
    }
    fenced_objs
        .into_iter()
        .last()
        .or_else(|| full_objs.into_iter().last())
}

/// Resiliently extract a JSON object from raw LLM output:
/// 1. Direct JSON parse (after stripping BOM/whitespace).
/// 2. Markdown code fences (last valid non-empty JSON object first).
/// 3. Balanced brace scanner over prose-wrapped responses (resuming past unmatched `{`
///    and preferring the last valid non-empty JSON object).
pub fn extract_json_object(raw: &str) -> Option<Value> {
    extract_json_object_matching(raw, |obj| !obj.is_empty())
}

fn parse_vendor_lossy(raw: &str) -> Option<Vendor> {
    let cleaned = raw.trim().trim_start_matches('@').to_ascii_lowercase();
    match cleaned.as_str() {
        "claude" | "claude code" | "claude_code" => Some(Vendor::Claude),
        "codex" | "codex cli" | "codex_cli" => Some(Vendor::Codex),
        "agy" | "antigravity" | "gemini" => Some(Vendor::Agy),
        _ => None,
    }
}

fn parse_entry_action(raw: &str) -> Option<EntryAction> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "discuss" | "brainstorm" | "readonly" | "read_only" | "parallel_discuss" => {
            Some(EntryAction::Discuss)
        }
        "parallel_dev" | "parallel-dev" | "paralleldev" | "parallel" => {
            Some(EntryAction::ParallelDev)
        }
        "sequential_dev" | "sequential-dev" | "sequentialdev" | "sequential" | "relay" => {
            Some(EntryAction::SequentialDev)
        }
        "single" | "one" | "direct" => Some(EntryAction::Single),
        "ask_user" | "ask-user" | "askuser" | "ask" | "confirm" | "clarify" => {
            Some(EntryAction::AskUser)
        }
        _ => None,
    }
}

/// Strictly parse and sanitize an optional `parley-choices` block emitted by the arbiter.
/// Accepts either `{"questions": [...]}` or a bare `[...]` array of question objects.
fn parse_arbiter_choices(obj: &serde_json::Map<String, Value>) -> Option<ArbiterChoiceBlock> {
    const MAX_QUESTIONS: usize = 3;
    const MAX_OPTIONS: usize = 6;
    const MAX_QUESTION_CHARS: usize = 180;
    const MAX_LABEL_CHARS: usize = 80;
    const MAX_DESC_CHARS: usize = 180;

    let raw_questions = obj
        .get("choices")
        .or_else(|| obj.get("user_choices"))
        .and_then(|v| {
            v.get("questions")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
        })
        .or_else(|| obj.get("questions").and_then(Value::as_array))?;

    let mut questions = Vec::new();
    for qv in raw_questions.iter().take(MAX_QUESTIONS) {
        let Some(qo) = qv.as_object() else { continue };
        let q_text = qo
            .get("question")
            .or_else(|| qo.get("title"))
            .or_else(|| qo.get("prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if q_text.is_empty() {
            continue;
        }
        let multi = qo
            .get("multi")
            .or_else(|| qo.get("multiple"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(raw_opts) = qo.get("options").and_then(Value::as_array) else {
            continue;
        };
        let mut options = Vec::new();
        for ov in raw_opts.iter().take(MAX_OPTIONS) {
            if let Some(s) = ov.as_str() {
                let label = s.trim();
                if !label.is_empty() {
                    options.push(ArbiterChoiceOption {
                        label: truncate_chars(label, MAX_LABEL_CHARS),
                        desc: String::new(),
                        recommended: false,
                    });
                }
            } else if let Some(oo) = ov.as_object() {
                let label = oo
                    .get("label")
                    .or_else(|| oo.get("title"))
                    .or_else(|| oo.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if label.is_empty() {
                    continue;
                }
                let desc = oo
                    .get("desc")
                    .or_else(|| oo.get("description"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let recommended = oo
                    .get("recommended")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                options.push(ArbiterChoiceOption {
                    label: truncate_chars(label, MAX_LABEL_CHARS),
                    desc: truncate_chars(desc, MAX_DESC_CHARS),
                    recommended,
                });
            }
        }
        if options.len() >= 2 {
            questions.push(ArbiterChoiceQuestion {
                question: truncate_chars(q_text, MAX_QUESTION_CHARS),
                multi,
                options,
            });
        }
    }
    if questions.is_empty() {
        None
    } else {
        Some(ArbiterChoiceBlock { questions })
    }
}

fn parse_inflight_action(raw: &str) -> Option<InflightAction> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cancel_and_restart" | "cancel-and-restart" | "cancelandrestart" | "cancel" | "restart" => {
            Some(InflightAction::CancelAndRestart)
        }
        "keep_and_queue" | "keep-and-queue" | "keepandqueue" | "queue" => {
            Some(InflightAction::KeepAndQueue)
        }
        "keep_and_skip" | "keep-and-skip" | "keepandskip" | "skip" | "keep" => {
            Some(InflightAction::KeepAndSkip)
        }
        _ => None,
    }
}

fn parse_handoff_action(raw: &str) -> Option<HandoffAction> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "done" | "stop" | "complete" | "completed" | "finish" | "finished" => {
            Some(HandoffAction::Done)
        }
        "handoff" | "hand_off" | "hand-off" | "relay" | "next" | "continue" => {
            Some(HandoffAction::Handoff)
        }
        "ask_user" | "ask-user" | "askuser" | "wait_user" | "needs_user" => {
            Some(HandoffAction::AskUser)
        }
        "start_parallel_dev"
        | "start-parallel-dev"
        | "startparalleldev"
        | "parallel_dev"
        | "parallel-dev"
        | "start_parallel"
        | "start-parallel" => Some(HandoffAction::StartParallelDev),
        "start_sequential_dev"
        | "start-sequential-dev"
        | "startsequentialdev"
        | "sequential_dev"
        | "sequential-dev"
        | "start_sequential"
        | "start-sequential" => Some(HandoffAction::StartSequentialDev),
        _ => None,
    }
}

fn parse_vendor_array(obj: &serde_json::Map<String, Value>, key: &str) -> Vec<Vendor> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(parse_vendor_lossy)
                .collect()
        })
        .unwrap_or_default()
}

fn dedup_vendors_in_allowed(vendors: impl IntoIterator<Item = Vendor>, allowed: &[Vendor]) -> Vec<Vendor> {
    let mut out = Vec::new();
    for v in vendors {
        if allowed.contains(&v) && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn fallback_entry_targets(snapshot: &EntrySnapshot) -> Vec<Vendor> {
    let explicit = dedup_vendors_in_allowed(
        snapshot.explicit_targets.iter().copied(),
        &snapshot.enabled_vendors,
    );
    if !explicit.is_empty() {
        return explicit;
    }
    dedup_vendors_in_allowed(
        snapshot.enabled_vendors.iter().copied(),
        &snapshot.enabled_vendors,
    )
}

/// Strictly parse and sanitize an [`EntryDecision`] from raw arbiter output.
pub fn parse_entry_decision(raw: &str, snapshot: &EntrySnapshot) -> Result<EntryDecision> {
    let val = extract_json_object_matching(raw, |o| {
        o.get("action").and_then(Value::as_str).is_some()
    })
    .ok_or_else(|| {
        ParleyError::InvalidInput("Arbiter entry reply did not contain a valid JSON object".into())
    })?;
    let obj = val.as_object().ok_or_else(|| {
        ParleyError::InvalidInput("Arbiter entry reply JSON root is not an object".into())
    })?;

    let action_str = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ParleyError::InvalidInput("Arbiter entry JSON missing string field `action`".into())
        })?;
    let mut action = parse_entry_action(action_str).ok_or_else(|| {
        ParleyError::InvalidInput(format!("Unknown arbiter entry action `{action_str}`"))
    })?;

    let explicit_allowed = dedup_vendors_in_allowed(
        snapshot.explicit_targets.iter().copied(),
        &snapshot.enabled_vendors,
    );
    let mut requested_single_write = obj
        .get("allow_write")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let raw_reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let is_zh = prefer_zh_clamp_note(raw_reason, &snapshot.user_message);
    let mut clamp_notes: Vec<&'static str> = Vec::new();

    // Hard guardrail: explicit user read-only request overrides write actions.
    if user_request_forbids_write(&snapshot.user_message) {
        if matches!(
            action,
            EntryAction::ParallelDev | EntryAction::SequentialDev
        ) {
            action = EntryAction::Discuss;
            clamp_notes.push(if is_zh {
                "用户明确要求只读，已转为只读讨论"
            } else {
                "user requested read-only, downgraded to discuss"
            });
        } else if action == EntryAction::Single && requested_single_write {
            requested_single_write = false;
            clamp_notes.push(if is_zh {
                "用户明确要求只读，已关闭写入权限"
            } else {
                "user requested read-only, write disabled"
            });
        }
    }

    let targets = if action == EntryAction::AskUser {
        Vec::new()
    } else if !explicit_allowed.is_empty() {
        // Explicit user `@mentions` / target overrides are a hard set constraint: never drop or
        // substitute them. If multiple explicit targets were named while the LLM chose `single`,
        // preserve all explicit targets by upgrading `single` to the matching multi-member mode.
        if action == EntryAction::Single && explicit_allowed.len() > 1 {
            action = if requested_single_write {
                EntryAction::SequentialDev
            } else {
                EntryAction::Discuss
            };
            clamp_notes.push(if is_zh {
                "已保留用户显式 @ 指定的全部成员"
            } else {
                "preserved all explicit @mentions"
            });
        }
        // For `SequentialDev` with >1 explicit target, allow the arbiter to reorder the exact
        // explicit vendor set by dependency order instead of forcing fixed `Vendor::ALL` order.
        if action == EntryAction::SequentialDev && explicit_allowed.len() > 1 {
            let parsed_targets = dedup_vendors_in_allowed(
                parse_vendor_array(obj, "targets"),
                &explicit_allowed,
            );
            if parsed_targets.len() == explicit_allowed.len() {
                parsed_targets
            } else {
                explicit_allowed.clone()
            }
        } else {
            explicit_allowed.clone()
        }
    } else {
        let parsed_targets = parse_vendor_array(obj, "targets");

        let mut resolved = dedup_vendors_in_allowed(parsed_targets, &snapshot.enabled_vendors);
        if resolved.is_empty() {
            resolved = fallback_entry_targets(snapshot);
        }
        if action == EntryAction::Single && resolved.len() > 1 {
            resolved.truncate(1);
        }
        resolved
    };

    // Normalize 1-target `ParallelDev` / `SequentialDev` to writable `Single` so a single-vendor
    // dev turn never pretends to be a multi-vendor batch.
    if matches!(action, EntryAction::ParallelDev | EntryAction::SequentialDev)
        && targets.len() == 1
    {
        action = EntryAction::Single;
        requested_single_write = true;
    }

    let reason = if clamp_notes.is_empty() {
        truncate_chars(raw_reason, MAX_REASON_CHARS)
    } else {
        let combined = if is_zh {
            format!("规则限制：{}", clamp_notes.join("；"))
        } else {
            format!("policy clamp: {}", clamp_notes.join("; "))
        };
        let mut r = raw_reason.to_string();
        append_clamp_note(&mut r, &combined);
        r
    };

    let allow_write = match action {
        EntryAction::Discuss | EntryAction::AskUser => false,
        EntryAction::ParallelDev | EntryAction::SequentialDev => true,
        EntryAction::Single => requested_single_write,
    };
    let choices = if action == EntryAction::AskUser {
        parse_arbiter_choices(obj)
    } else {
        None
    };

    let inflight_vendors: Vec<Vendor> = snapshot.inflight_turns.iter().map(|t| t.vendor).collect();
    let mut inflight_actions = HashMap::new();
    if let Some(map) = obj.get("inflight_actions").and_then(Value::as_object) {
        for (k, v) in map {
            if let (Some(vendor), Some(mut act)) = (
                parse_vendor_lossy(k),
                v.as_str().and_then(parse_inflight_action),
            ) {
                if inflight_vendors.contains(&vendor) {
                    // Never allow `keep_and_skip` to silently drop an explicitly targeted vendor.
                    if act == InflightAction::KeepAndSkip && explicit_allowed.contains(&vendor) {
                        act = InflightAction::KeepAndQueue;
                    }
                    inflight_actions.insert(vendor, act);
                }
            }
        }
    }

    let mut focus_notes = HashMap::new();
    if let Some(map) = obj.get("focus_notes").and_then(Value::as_object) {
        for (k, v) in map {
            if let (Some(vendor), Some(note)) = (parse_vendor_lossy(k), v.as_str()) {
                let clean = note.trim();
                if !clean.is_empty() && targets.contains(&vendor) {
                    focus_notes.insert(vendor, truncate_chars(clean, MAX_FOCUS_NOTE_CHARS));
                }
            }
        }
    }

    Ok(EntryDecision {
        action,
        targets,
        allow_write,
        inflight_actions,
        focus_notes,
        reason,
        choices,
    })
}

/// Strictly parse and sanitize a [`StopLossDecision`] from raw arbiter output.
pub fn parse_stop_loss_decision(raw: &str, snapshot: &StopLossSnapshot) -> Result<StopLossDecision> {
    let val = extract_json_object_matching(raw, |o| {
        o.get("cancel_vendors").and_then(Value::as_array).is_some()
    })
    .ok_or_else(|| {
        ParleyError::InvalidInput(
            "Arbiter stop-loss reply did not contain a valid JSON object".into(),
        )
    })?;
    let obj = val.as_object().ok_or_else(|| {
        ParleyError::InvalidInput("Arbiter stop-loss reply JSON root is not an object".into())
    })?;

    let arr = obj
        .get("cancel_vendors")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ParleyError::InvalidInput(
                "Arbiter stop-loss JSON missing array field `cancel_vendors`".into(),
            )
        })?;

    let allowed_siblings: Vec<Vendor> = snapshot
        .inflight_siblings
        .iter()
        .map(|t| t.vendor)
        .filter(|&v| v != snapshot.trigger_vendor)
        .collect();

    let cancel_vendors = dedup_vendors_in_allowed(
        arr.iter()
            .filter_map(Value::as_str)
            .filter_map(parse_vendor_lossy),
        &allowed_siblings,
    );

    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(|s| truncate_chars(s, MAX_REASON_CHARS))
        .unwrap_or_default();

    Ok(StopLossDecision {
        cancel_vendors,
        reason,
    })
}

/// Strictly parse and sanitize a [`HandoffDecision`] from raw arbiter output.
pub fn parse_handoff_decision(raw: &str, snapshot: &HandoffSnapshot) -> Result<HandoffDecision> {
    let val = extract_json_object_matching(raw, |o| {
        o.get("decision").and_then(Value::as_str).is_some()
    })
    .ok_or_else(|| {
        ParleyError::InvalidInput(
            "Arbiter handoff reply did not contain a valid JSON object".into(),
        )
    })?;
    let obj = val.as_object().ok_or_else(|| {
        ParleyError::InvalidInput("Arbiter handoff reply JSON root is not an object".into())
    })?;

    let decision_str = obj
        .get("decision")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ParleyError::InvalidInput(
                "Arbiter handoff JSON missing string field `decision`".into(),
            )
        })?;
    let mut decision = parse_handoff_action(decision_str).ok_or_else(|| {
        ParleyError::InvalidInput(format!("Unknown arbiter handoff decision `{decision_str}`"))
    })?;

    let raw_next_vendor = obj
        .get("next_vendor")
        .and_then(Value::as_str)
        .and_then(parse_vendor_lossy);
    let raw_next_vendors = {
        let primary = parse_vendor_array(obj, "next_vendors");
        if !primary.is_empty() {
            primary
        } else {
            let fallback_targets = parse_vendor_array(obj, "targets");
            if !fallback_targets.is_empty() {
                fallback_targets
            } else if let Some(v) = raw_next_vendor {
                vec![v]
            } else {
                Vec::new()
            }
        }
    };
    let raw_allow_write = obj
        .get("allow_write")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut focus_note = obj
        .get("focus_note")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(|s| truncate_chars(s, MAX_FOCUS_NOTE_CHARS))
        .unwrap_or_default();

    let mut raw_focus_notes = HashMap::new();
    if let Some(map) = obj.get("focus_notes").and_then(Value::as_object) {
        for (k, v) in map {
            if let (Some(vendor), Some(note)) = (parse_vendor_lossy(k), v.as_str()) {
                let clean = note.trim();
                if !clean.is_empty() && snapshot.enabled_vendors.contains(&vendor) {
                    raw_focus_notes.insert(vendor, truncate_chars(clean, MAX_FOCUS_NOTE_CHARS));
                }
            }
        }
    }

    let raw_reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let mut reason = raw_reason.to_string();

    let is_zh = prefer_zh_clamp_note(raw_reason, &snapshot.user_message_excerpt);
    let has_choice_block = snapshot
        .batch_messages
        .iter()
        .chain(&snapshot.recent_messages)
        .any(|m| m.has_choice_block);
    let forbids_write = snapshot.user_requested_readonly
        || user_request_forbids_write(&snapshot.user_message_excerpt);

    let mut next_vendor: Option<Vendor> = None;
    let mut next_vendors: Vec<Vendor> = Vec::new();
    let mut allow_write = false;
    let mut blocked_target: Option<Vendor> = None;
    let mut blocked_targets: Vec<Vendor> = Vec::new();
    let mut blocked_write_intent = false;
    let mut focus_notes: HashMap<Vendor, String> = HashMap::new();
    let mut clamped = false;

    // Guardrail 1: Choice-card guard — no edits while a `parley-choices` card waits for the user.
    // Members may go on talking: a read-only handoff passes.
    if has_choice_block
        && (matches!(
            decision,
            HandoffAction::StartParallelDev | HandoffAction::StartSequentialDev
        ) || (decision == HandoffAction::Handoff && raw_allow_write))
    {
        decision = HandoffAction::AskUser;
        focus_note.clear();
        append_clamp_note(
            &mut reason,
            if is_zh {
                "规则限制：存在待用户确认的选项卡，已转为等待用户选择"
            } else {
                "policy clamp: unanswered choice card present, clamped to ask_user"
            },
        );
        return Ok(HandoffDecision {
            decision,
            next_vendor,
            next_vendors,
            allow_write,
            blocked_target,
            blocked_targets,
            blocked_write_intent,
            focus_note,
            focus_notes,
            reason,
            choices: None,
        });
    }

    // Guardrail 2: Explicit user read-only request forbids batch dev transitions and strips
    // `allow_write` from single-vendor handoffs.
    let mut effective_allow_write = raw_allow_write;
    let mut stripped_handoff_write = false;
    if forbids_write {
        if matches!(
            decision,
            HandoffAction::StartParallelDev | HandoffAction::StartSequentialDev
        ) {
            decision = HandoffAction::Done;
            focus_note.clear();
            append_clamp_note(
                &mut reason,
                if is_zh {
                    "规则限制：用户明确要求只读，已取消自动转入开发"
                } else {
                    "policy clamp: user requested read-only, cancelled write dev transition"
                },
            );
            return Ok(HandoffDecision {
                decision,
                next_vendor,
                next_vendors,
                allow_write,
                blocked_target,
                blocked_targets,
                blocked_write_intent,
                focus_note,
                focus_notes,
                reason,
                choices: None,
            });
        } else if decision == HandoffAction::Handoff && effective_allow_write {
            effective_allow_write = false;
            stripped_handoff_write = true;
        }
    }

    // Guardrail 3: Per-action target validation, write-mode batch guard, single-vendor
    // normalization, enabled/blocked checks, and focus sanitization.
    match decision {
        HandoffAction::StartParallelDev | HandoffAction::StartSequentialDev => {
            let enabled_requested =
                dedup_vendors_in_allowed(raw_next_vendors, &snapshot.enabled_vendors);
            if enabled_requested.is_empty() {
                decision = HandoffAction::Done;
                focus_note.clear();
                append_clamp_note(
                    &mut reason,
                    if is_zh {
                        "规则限制：未指定有效的已启用成员，已停止"
                    } else {
                        "policy clamp: no enabled target vendors specified; stopping"
                    },
                );
                clamped = true;
            } else if snapshot.current_mode == RoomTurnMode::Write && enabled_requested.len() > 1 {
                decision = HandoffAction::Done;
                focus_note.clear();
                append_clamp_note(
                    &mut reason,
                    if is_zh {
                        "规则限制：当前已处于可写开发模式，禁止重复发起批量开发，已停止"
                    } else {
                        "policy clamp: already in write mode, batch dev transition forbidden; stopping"
                    },
                );
                clamped = true;
            } else {
                let blocked_in_req: Vec<Vendor> = enabled_requested
                    .iter()
                    .copied()
                    .filter(|v| snapshot.blocked_vendors.contains(v))
                    .collect();
                if !blocked_in_req.is_empty() {
                    blocked_target = if blocked_in_req.contains(&Vendor::Claude) {
                        Some(Vendor::Claude)
                    } else {
                        blocked_in_req.first().copied()
                    };
                    blocked_targets = blocked_in_req;
                    blocked_write_intent = true;
                    decision = HandoffAction::Done;
                    focus_note.clear();
                    append_clamp_note(
                        &mut reason,
                        if is_zh {
                            "规则限制：目标成员受配额或上限限制，已暂停自动转入开发"
                        } else {
                            "policy clamp: requested dev target is quota/cap-blocked; stopping"
                        },
                    );
                    clamped = true;
                } else if enabled_requested.len() == 1 {
                    let v = enabled_requested[0];
                    decision = HandoffAction::Handoff;
                    next_vendor = Some(v);
                    allow_write = true;
                    if focus_note.is_empty() {
                        if let Some(note) = raw_focus_notes.remove(&v) {
                            focus_note = note;
                        }
                    }
                    if snapshot.current_mode == RoomTurnMode::Write {
                        append_clamp_note(
                            &mut reason,
                            if is_zh {
                                "规则限制：当前已处于可写模式，已转为单成员交接"
                            } else {
                                "policy clamp: already in write mode, clamped to single-vendor handoff"
                            },
                        );
                        clamped = true;
                    }
                } else {
                    allow_write = true;
                    for v in &enabled_requested {
                        if let Some(note) = raw_focus_notes.remove(v) {
                            focus_notes.insert(*v, note);
                        }
                    }
                    next_vendors = enabled_requested;
                }
            }
        }
        HandoffAction::Handoff => {
            let candidate = raw_next_vendor.or_else(|| raw_next_vendors.first().copied());
            match candidate {
                Some(v)
                    if snapshot.enabled_vendors.contains(&v)
                        && !snapshot.blocked_vendors.contains(&v) =>
                {
                    next_vendor = Some(v);
                    allow_write = effective_allow_write;
                    if focus_note.is_empty() {
                        if let Some(note) = raw_focus_notes.remove(&v) {
                            focus_note = note;
                        }
                    }
                    if stripped_handoff_write {
                        append_clamp_note(
                            &mut reason,
                            if is_zh {
                                "规则限制：用户明确要求只读，已保持只读交接"
                            } else {
                                "policy clamp: user requested read-only, kept handoff read-only"
                            },
                        );
                        clamped = true;
                    }
                }
                other => {
                    if let Some(v) = other {
                        if snapshot.enabled_vendors.contains(&v)
                            && snapshot.blocked_vendors.contains(&v)
                        {
                            blocked_target = Some(v);
                            blocked_targets.push(v);
                            blocked_write_intent = effective_allow_write;
                        }
                    }
                    decision = HandoffAction::Done;
                    focus_note.clear();
                    append_clamp_note(
                        &mut reason,
                        if blocked_target.is_some() {
                            if is_zh {
                                "规则限制：目标成员受配额或上限限制，已暂停自动交接"
                            } else {
                                "policy clamp: requested handoff target is quota/cap-blocked; stopping"
                            }
                        } else if is_zh {
                            "规则限制：目标成员未启用或无效，已停止交接"
                        } else {
                            "policy clamp: requested handoff target is disabled or invalid; stopping"
                        },
                    );
                    clamped = true;
                }
            }
        }
        HandoffAction::Done | HandoffAction::AskUser => {
            focus_note.clear();
        }
    }

    if !clamped {
        reason = truncate_chars(raw_reason, MAX_REASON_CHARS);
    }

    let choices = if decision == HandoffAction::AskUser && !has_choice_block {
        parse_arbiter_choices(obj)
    } else {
        None
    };

    Ok(HandoffDecision {
        decision,
        next_vendor,
        next_vendors,
        allow_write,
        blocked_target,
        blocked_targets,
        blocked_write_intent,
        focus_note,
        focus_notes,
        reason,
        choices,
    })
}

/// Did the user ask the members to talk it over (and not say to skip that)?
fn asks_for_discussion(user_message: &str) -> bool {
    let text = user_message.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|w| text.contains(w));
    says(&["讨论", "商量", "辩论", "discuss", "debate", "talk it over"])
        && !says(&[
            "不用讨论", "不要讨论", "别讨论", "无需讨论", "不需要讨论", "不用商量", "别商量",
            "don't discuss", "do not discuss", "no discussion", "no need to discuss", "without discuss",
        ])
}

/// Members of a parallel batch answered without reading each other, so that alone is no discussion.
/// When the user asked for one, the first round always gets an answer from the other side: the live
/// arbiter model closed half of such rounds with a question to the user instead (2026-12-22).
/// Everything after that first exchange is the arbiter's call.
fn ensure_first_exchange(decision: &mut HandoffDecision, snapshot: &HandoffSnapshot) {
    if !matches!(decision.decision, HandoffAction::Done | HandoffAction::AskUser)
        || decision.blocked_target.is_some()
        || snapshot.current_round != 0
        || snapshot.current_mode != RoomTurnMode::Readonly
        || !asks_for_discussion(&snapshot.user_message_excerpt)
    {
        return;
    }
    let replies: Vec<(Vendor, &RecentMessageSummary)> = snapshot
        .batch_messages
        .iter()
        .filter_map(|m| Some((m.sender.parse::<Vendor>().ok()?, m)))
        .collect();
    let speakers: std::collections::HashSet<Vendor> = replies.iter().map(|(v, _)| *v).collect();
    if speakers.len() < 2 {
        return;
    }
    // Who answers: a member that wrote nothing, else one that did not put the card on the table,
    // else whoever was done first.
    let Some((next, _)) = replies
        .iter()
        .filter(|(v, _)| snapshot.enabled_vendors.contains(v) && !snapshot.blocked_vendors.contains(v))
        .min_by_key(|(_, m)| (!m.content_excerpt.trim().is_empty(), m.has_choice_block))
    else {
        return;
    };
    let zh = prefer_zh_clamp_note("", &snapshot.user_message_excerpt);
    decision.decision = HandoffAction::Handoff;
    decision.next_vendor = Some(*next);
    decision.next_vendors.clear();
    decision.allow_write = false;
    decision.choices = None;
    decision.focus_notes.clear();
    decision.focus_note = if zh {
        "用户要你们互相讨论，你们刚才是各说各的。读完其他成员的回复，直接回应：同意哪些、不同意哪些、理由是什么，还漏了什么。不要重复你说过的清单，不要改文件。"
    } else {
        "The user asked you to discuss, and so far each of you answered alone. Read the other members' replies and answer them: what you agree with, what you do not and why, what is missing. Do not repeat your own list and do not edit files."
    }
    .to_string();
    decision.reason = if zh {
        "先让成员看过对方的意见再回应".to_string()
    } else {
        "members answer each other first".to_string()
    };
}

// ---------------------------------------------------------------------------
// Prompt Builders (Concise, Zero-Tool, Strict JSON)
// ---------------------------------------------------------------------------

fn vendor_list_str(vendors: &[Vendor]) -> String {
    if vendors.is_empty() {
        return "none".to_string();
    }
    vendors
        .iter()
        .map(|v| v.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_inflight_lines(turns: &[InflightTurnSummary]) -> String {
    if turns.is_empty() {
        return "(none)".to_string();
    }
    turns
        .iter()
        .map(|t| {
            let steps = if t.recent_steps.is_empty() {
                String::new()
            } else {
                format!(
                    " | steps: {}",
                    truncate_chars(&t.recent_steps.join("; "), 220)
                )
            };
            let partial = if t.partial_output.trim().is_empty() {
                String::new()
            } else {
                format!(
                    " | partial: {}",
                    truncate_chars(t.partial_output.trim(), 220)
                )
            };
            format!(
                "- {} msg#{} ({}, {}s): prompt={}{}{}",
                t.vendor.as_str(),
                t.msg_id,
                t.mode.as_str(),
                t.elapsed_sec,
                truncate_chars(t.prompt_excerpt.trim(), 180),
                steps,
                partial
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_recent_msg_lines(
    msgs: &[RecentMessageSummary],
    max_items: usize,
    head_chars: usize,
    tail_chars: usize,
) -> String {
    if msgs.is_empty() {
        return "(none)".to_string();
    }
    let start = msgs.len().saturating_sub(max_items);
    msgs[start..]
        .iter()
        .map(|m| {
            let mut tags = Vec::new();
            if !m.mentions.is_empty() {
                tags.push(format!("@{}", vendor_list_str(&m.mentions)));
            }
            if m.has_choice_block {
                tags.push("HAS_CHOICE_BLOCK".to_string());
            }
            if !m.changed_files.is_empty() {
                tags.push(format!("files={}", m.changed_files.len()));
            }
            let tag_str = if tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", tags.join(", "))
            };
            format!(
                "- #{} {} ({}/{}){}: {}",
                m.msg_id,
                m.sender,
                m.mode.as_str(),
                m.status.as_str(),
                tag_str,
                truncate_head_tail_chars(m.content_excerpt.trim(), head_chars, tail_chars)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build `(system_prompt, user_prompt)` for an Entry routing & in-flight preemption decision.
pub fn build_entry_prompt(snapshot: &EntrySnapshot) -> (String, String) {
    let system = "\
You are Parley's room collaboration arbiter.
RULES:
- Do NOT use any tools, shell commands, or file operations.
- Output ONLY a single raw JSON object (no markdown fences, no commentary).
- Choose the lightest, cleanest execution mode and target vendor(s):
  - \"discuss\": read-only parallel opinions/analysis/planning (no edits). Always use this when the user asks only to discuss/analyze/plan without editing files. When `auto_chat_enabled=true` and the user gives an open-ended, exploratory, or multi-aspect polish/optimization request, start in blind parallel \"discuss\" so members propose independently without anchoring — the post-batch arbiter will autonomously upgrade \"discuss\" into `start_parallel_dev` or `start_sequential_dev` once a concrete plan aligns.
  - \"parallel_dev\": concurrent coding across independent tasks.
  - \"sequential_dev\": ordered relay coding when edits depend on each other or share files. For non-final legs, instruct them in `focus_notes` to run fast compile/unit checks only and defer heavy final packaging, release builds, or full E2E suites to the final leg.
  - \"single\": one vendor handles a focused request (set allow_write=true when the user asks for code/file edits, false for read-only questions).
  - \"ask_user\": pause with no targets and emit 1-2 short choice questions in `choices` (2-4 options, same language as user_message). Use ONLY for real forks: e.g. right after blind parallel \"discuss\" when the user mixed choices across multiple vendors (who have not seen each other's proposals yet) or skipped key questions, so it is unclear whether to run a read-only convergence \"discuss\" round first vs start coding; or major scope ambiguity. Never use for clear direct requests or right after the user answered the arbiter's own card (`【裁判】`/`【Arbiter】`).
- VIEWS: earlier messages below are excerpts; `characters left out` marks a gap. In `focus_notes` and `reason` never say who holds which view unless their visible words say so, and keep negations.
- Workspace: `has_repo=false` uses the room's default workspace (external paths named by the user are allowed) and does NOT forbid writes. Worktrees apply only when `has_repo=true && is_git_repo=true && edit_mode=isolated`; otherwise use `parallel_dev` only with non-overlapping file ownership in `focus_notes`, else prefer `sequential_dev` (or `discuss` first when `auto_chat_enabled=true` and scope is open).
- Inflight turns (`inflight_actions`): \"cancel_and_restart\" (superseded/redirected), \"keep_and_queue\" (still valuable), \"keep_and_skip\" (already covered/unneeded).
- When `Explicit @mentions/targets` is not \"none\", you MUST preserve that exact enabled set in `targets` (never drop/substitute or \"keep_and_skip\"); for `sequential_dev`, you may reorder by dependency.
- Bare `/skill` when no task arguments were provided: prefer read-only \"discuss\" (or \"single\" with `allow_write=false`).
- Vendor neutrality: pick only from `Enabled vendors`, purely by task fit/dependency (never fixed vendor order). Keep `reason` <= 1 sentence (same language as user_message).

JSON schema:
{\"action\":\"discuss|parallel_dev|sequential_dev|single|ask_user\",\"targets\":[\"<vendor>\"],\"allow_write\":false,\"inflight_actions\":{\"<running_vendor>\":\"cancel_and_restart\"},\"focus_notes\":{\"<vendor>\":\"brief focus\"},\"choices\":{\"questions\":[{\"question\":\"...\",\"multi\":false,\"options\":[{\"label\":\"...\",\"desc\":\"...\",\"recommended\":true}]}]},\"reason\":\"short reason\"}".to_string();

    let skill_line = snapshot
        .active_skill_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|h| format!("Active skill: {}\n", truncate_chars(h, 240)))
        .unwrap_or_default();

    let user = format!(
        "Room: {} (has_repo={}, is_git_repo={}, edit_mode={}, auto_chat_enabled={})\n\
         Enabled vendors: {}\n\
         Explicit @mentions/targets: {}\n\
         In-flight turns:\n{}\n\
         Recent messages:\n{}\n\
         {skill_line}\
         New user message:\n{}",
        truncate_chars(snapshot.room_title.trim(), 80),
        snapshot.has_repo,
        snapshot.is_git_repo,
        snapshot.edit_mode.as_str(),
        snapshot.auto_chat_enabled,
        vendor_list_str(&snapshot.enabled_vendors),
        vendor_list_str(&snapshot.explicit_targets),
        format_inflight_lines(&snapshot.inflight_turns),
        format_recent_msg_lines(
            &snapshot.recent_messages,
            8,
            MAX_RECENT_MSG_HEAD_CHARS,
            MAX_RECENT_MSG_TAIL_CHARS,
        ),
        truncate_head_tail_chars(
            snapshot.user_message.trim(),
            MAX_ENTRY_USER_HEAD_CHARS,
            MAX_ENTRY_USER_TAIL_CHARS,
        ),
    );

    (system, user)
}

/// Build `(system_prompt, user_prompt)` for a mid-batch direct stop-loss decision.
pub fn build_stop_loss_prompt(snapshot: &StopLossSnapshot) -> (String, String) {
    let system = "\
You are Parley's mid-batch stop-loss arbiter.
RULES:
- Do NOT use any tools, shell commands, or file operations.
- Output ONLY a single raw JSON object (no markdown fences, no commentary).
- One vendor just finished early and reported a blocker while sibling vendor(s) from the same batch are still running.
- Put a sibling vendor in `cancel_vendors` ONLY if the blocker makes its work useless. A question to the user, or a different opinion, is never a reason: the user wants to hear every member.
- Return `\"cancel_vendors\": []` if running siblings are doing independent useful work that should complete.
- Only include vendors currently listed in `inflight_siblings`.
- Keep `reason` concise (<= 1 sentence, same language as user_message).

JSON schema:
{\"cancel_vendors\":[\"agy\"],\"reason\":\"short reason\"}".to_string();

    let user = format!(
        "User prompt: {}\n\
         Early finished vendor: {} (msg#{}, has_choice_block={})\n\
         Early reply excerpt:\n{}\n\
         Still-running siblings:\n{}",
        truncate_head_tail_chars(snapshot.user_message_excerpt.trim(), 200, 200),
        snapshot.trigger_vendor.as_str(),
        snapshot.trigger_msg_id,
        snapshot.trigger_has_choice_block,
        truncate_head_tail_chars(
            snapshot.trigger_content_excerpt.trim(),
            MAX_STOP_LOSS_TRIGGER_HEAD_CHARS,
            MAX_STOP_LOSS_TRIGGER_TAIL_CHARS,
        ),
        format_inflight_lines(&snapshot.inflight_siblings),
    );

    (system, user)
}

/// Build `(system_prompt, user_prompt)` for a post-batch handoff & anti-rework decision.
pub fn build_handoff_prompt(snapshot: &HandoffSnapshot) -> (String, String) {
    build_handoff_prompt_within(snapshot, HANDOFF_PROMPT_BYTES)
}

/// [`build_handoff_prompt`] with the user prompt kept within `max_bytes`.
pub fn build_handoff_prompt_within(snapshot: &HandoffSnapshot, max_bytes: usize) -> (String, String) {
    let system = "\
You are Parley's post-batch handoff & anti-rework arbiter.
RULES:
- Do NOT use any tools, shell commands, or file operations.
- Output ONLY a single raw JSON object (no markdown fences, no commentary).
- Choose one of five decisions:
  - \"done\": all requested work is complete, or no genuinely new concrete work remains.
  - \"ask_user\": the members have heard each other and the rest is up to the user (`HAS_CHOICE_BLOCK`, open questions, sign-off before big edits). Omit `choices` if a message has `HAS_CHOICE_BLOCK`; else you may include them (1-2 questions, 2-4 options, user's language).
  - \"handoff\": hand off to ONE `next_vendor` with a sharp 1-2 sentence `focus_note` stating exactly what new work to do (and what NOT to repeat). Set `\"allow_write\": true` to upgrade a `current_mode=readonly` discussion into single-vendor edits (only if `user_requested_readonly=false` and no open user questions). In `current_mode=write`, edits stay writable.
  - \"start_parallel_dev\": autonomously upgrade a `current_mode=readonly` discussion batch into concurrent write-mode coding across `next_vendors` (enabled, non-blocked vendors) ONCE members aligned on a concrete plan, zero `HAS_CHOICE_BLOCK` or open user questions remain, `user_requested_readonly=false`, and the user wants implementation. You MUST assign clear non-overlapping file ownership per vendor in `focus_notes` (especially when `has_repo=false` or using a shared workspace).
  - \"start_sequential_dev\": autonomously upgrade a `current_mode=readonly` discussion batch into ordered write-mode relay across `next_vendors` when edits share files or depend on each other, once aligned with zero open user questions / `HAS_CHOICE_BLOCK` and `user_requested_readonly=false`. Instruct non-final legs in `focus_notes` to run fast compile/unit checks only and defer heavy final packaging, release builds, or full E2E verification to the final leg.
- Workspace & read-only guardrails: `has_repo=false` uses the room's default workspace (and external paths named by the user) and does NOT forbid write upgrades. When `user_requested_readonly=true` (or the user explicitly asked only to discuss/analyze/plan without edits), NEVER emit `start_parallel_dev`, `start_sequential_dev`, or `allow_write=true`. When `current_mode=write`, NEVER emit `start_parallel_dev` or `start_sequential_dev` (use `handoff` for single-vendor follow-up, `done`, or `ask_user`).
- DISCUSSION: a batch of one that the user addressed alone needs no second opinion. Members of a parallel batch have not read each other: if the user asked them to discuss, or they hold different views or conflicting contracts, `handoff` so one answers the other's points before `ask_user`/`done`; likewise if a member replied with nothing or was @mentioned with a real question. `HAS_CHOICE_BLOCK` never silences a member: it only blocks edits, so such a `handoff` is read-only (`allow_write=false`).
- ANTI-REWORK: once views are aligned or each side has answered, stop. Never bounce for thank-yous, echoes or points already resolved.
- VIEWS: say who holds which view only from that member's own words, keeping negations (\"not\", \"先不\"); never guess text marked `characters left out`.
- Never pick a vendor in `blocked_vendors` or outside `enabled_vendors`. Pick vendors and `next_vendors` order purely by task fit and dependency order (never fixed vendor order).
- Keep `reason` concise (<= 1 sentence, same language as user_message).

JSON schema:
{\"decision\":\"done|handoff|ask_user|start_parallel_dev|start_sequential_dev\",\"next_vendor\":\"<vendor>\",\"next_vendors\":[\"<vendor_a>\",\"<vendor_b>\"],\"allow_write\":false,\"focus_note\":\"concrete next step\",\"focus_notes\":{\"<vendor_a>\":\"file ownership & task\",\"<vendor_b>\":\"non-overlapping task\"},\"choices\":{\"questions\":[{\"question\":\"...\",\"multi\":false,\"options\":[{\"label\":\"...\",\"desc\":\"...\",\"recommended\":true}]}]},\"reason\":\"short reason\"}".to_string();

    let round_label = if snapshot.max_rounds == 0 {
        format!("round {} (unlimited)", snapshot.current_round)
    } else {
        format!("round {}/{}", snapshot.current_round, snapshot.max_rounds)
    };

    let request = clip_middle(&snapshot.user_message_excerpt, max_bytes / 5);
    let batch = &snapshot.batch_messages[snapshot.batch_messages.len().saturating_sub(6)..];
    let sizes: Vec<usize> = batch.iter().map(|m| m.content_excerpt.trim().len()).collect();
    let batch: Vec<RecentMessageSummary> = batch
        .iter()
        .zip(share_budget(&sizes, max_bytes / 5 * 3))
        .map(|(m, room)| RecentMessageSummary {
            content_excerpt: clip_middle(&m.content_excerpt, room),
            ..m.clone()
        })
        .collect();
    let batch_lines = format_recent_msg_lines(&batch, 6, usize::MAX, 0);
    // The batch is above in full; do not spend room on its excerpts again.
    let earlier: Vec<RecentMessageSummary> = snapshot
        .recent_messages
        .iter()
        .filter(|m| !batch.iter().any(|b| b.msg_id == m.msg_id))
        .cloned()
        .collect();
    let earlier_lines = clip_middle(
        &format_recent_msg_lines(&earlier, 6, MAX_RECENT_MSG_HEAD_CHARS, MAX_RECENT_MSG_TAIL_CHARS),
        max_bytes.saturating_sub(request.len() + batch_lines.len() + 600),
    );

    let user = format!(
        "Room mode: {} (current_mode={}, has_repo={}, user_requested_readonly={}, {})\n\
         Enabled vendors: {}\n\
         Blocked vendors (cannot select): {}\n\
         User request: {}\n\
         Just-completed batch messages:\n{}\n\
         Earlier context:\n{}",
        snapshot.collab_mode.as_str(),
        snapshot.current_mode.as_str(),
        snapshot.has_repo,
        snapshot.user_requested_readonly,
        round_label,
        vendor_list_str(&snapshot.enabled_vendors),
        vendor_list_str(&snapshot.blocked_vendors),
        request,
        batch_lines,
        earlier_lines,
    );

    (system, user)
}

// ---------------------------------------------------------------------------
// External HTTP API Client (WinHTTP + Proxy + SOCKS5 Curl Fallback)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedApiUrl {
    scheme: String,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedApiUrl {
    fn is_https(&self) -> bool {
        self.scheme == "https"
    }

    fn is_loopback(&self) -> bool {
        matches!(self.host.as_str(), "127.0.0.1" | "localhost" | "::1")
    }
}

fn sanitize_url_for_error(raw: &str) -> String {
    let without_query = raw.split(['?', '#']).next().unwrap_or("").trim();
    let scrubbed = scrub_arbiter_text(without_query, None);
    let no_bare_userinfo = match scrubbed.split_once('/') {
        Some((head, tail)) if head.contains('@') && !head.contains("://") => {
            let host = head.rsplit_once('@').map(|(_, h)| h).unwrap_or(head);
            format!("<redacted>@{host}/{tail}")
        }
        None if scrubbed.contains('@') && !scrubbed.contains("://") => {
            let host = scrubbed.rsplit_once('@').map(|(_, h)| h).unwrap_or(&scrubbed);
            format!("<redacted>@{host}")
        }
        _ => scrubbed,
    };
    truncate_chars(&no_bare_userinfo, 120)
}

fn parse_api_url(raw: &str) -> Result<ParsedApiUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ParleyError::InvalidInput(
            "Arbiter API URL is empty or contains invalid whitespace/control characters".into(),
        ));
    }
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        ParleyError::InvalidInput(format!(
            "Arbiter API URL missing scheme: {}",
            sanitize_url_for_error(trimmed)
        ))
    })?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(ParleyError::InvalidInput(format!(
            "Arbiter API URL must use http:// or https:// (got {scheme}://)"
        )));
    }
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (a, p) = rest.split_at(idx);
            let pq = if p.starts_with('/') {
                p.to_string()
            } else {
                format!("/{p}")
            };
            (a, pq)
        }
        None => (rest, "/".to_string()),
    };
    if authority.contains('@') {
        return Err(ParleyError::InvalidInput(
            "Userinfo in arbiter API URL is not allowed".into(),
        ));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(bracket_rest) = authority.strip_prefix('[') {
        let Some((ipv6_host, tail)) = bracket_rest.split_once(']') else {
            return Err(ParleyError::InvalidInput(
                "Malformed IPv6 host in arbiter API URL".into(),
            ));
        };
        let port = if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| ParleyError::InvalidInput("Invalid port in arbiter API URL".into()))?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(ParleyError::InvalidInput(
                "Malformed authority after IPv6 host in arbiter API URL".into(),
            ));
        };
        (ipv6_host.to_ascii_lowercase(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port_num = p
            .parse::<u16>()
            .map_err(|_| ParleyError::InvalidInput("Invalid port in arbiter API URL".into()))?;
        (h.to_ascii_lowercase(), port_num)
    } else {
        (authority.to_ascii_lowercase(), default_port)
    };

    if host.is_empty() {
        return Err(ParleyError::InvalidInput(
            "Arbiter API URL has empty host".into(),
        ));
    }

    Ok(ParsedApiUrl {
        scheme,
        host,
        port,
        path_and_query,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApiProxyStrategy {
    Direct,
    AutomaticWindowsProxy,
    NamedHttpProxy {
        server: String,
        username: Option<String>,
        password: Option<String>,
    },
    CurlFallback {
        proxy_url: String,
    },
}

fn host_matches_no_proxy(host: &str, no_proxy: &str) -> bool {
    let h = host.to_ascii_lowercase();
    for item in no_proxy.split([',', ';']) {
        let pat = item.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        let pat_host = pat.split(':').next().unwrap_or(&pat);
        if let Some(suffix) = pat_host.strip_prefix('.') {
            if h == suffix || h.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if h == pat_host || h.ends_with(&format!(".{pat_host}")) {
            return true;
        }
    }
    false
}

fn env_non_empty(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn resolve_api_proxy_strategy(url: &ParsedApiUrl) -> ApiProxyStrategy {
    if url.is_loopback() {
        return ApiProxyStrategy::Direct;
    }
    let no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if !no_proxy.is_empty() && host_matches_no_proxy(&url.host, &no_proxy) {
        return ApiProxyStrategy::Direct;
    }

    let raw_proxy = if url.is_https() {
        env_non_empty(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"])
    } else {
        env_non_empty(&["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"])
    };
    let Some(proxy) = raw_proxy else {
        return ApiProxyStrategy::AutomaticWindowsProxy;
    };

    let trimmed = proxy.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("socks4://")
        || lower.starts_with("socks4a://")
        || lower.starts_with("socks5://")
        || lower.starts_with("socks5h://")
    {
        return ApiProxyStrategy::CurlFallback {
            proxy_url: trimmed.to_string(),
        };
    }

    let after_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
        .unwrap_or(trimmed);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let (username, password, host_port) = match authority.rsplit_once('@') {
        Some((creds, hp)) => match creds.split_once(':') {
            Some((u, p)) => (Some(u.to_string()), Some(p.to_string()), hp),
            None => (Some(creds.to_string()), None, hp),
        },
        None => (None, None, authority),
    };

    if host_port.is_empty() {
        ApiProxyStrategy::AutomaticWindowsProxy
    } else {
        ApiProxyStrategy::NamedHttpProxy {
            server: host_port.to_string(),
            username,
            password,
        }
    }
}

#[cfg(windows)]
unsafe fn winhttp_set_wide_string_option(
    handle: *mut std::ffi::c_void,
    option: u32,
    value: &str,
) -> bool {
    #[link(name = "winhttp")]
    extern "system" {
        #[link_name = "WinHttpSetOption"]
        fn winhttp_set_option_raw(
            h_internet: *mut std::ffi::c_void,
            dw_option: u32,
            lp_buffer: *const std::ffi::c_void,
            dw_buffer_length: u32,
        ) -> i32;
    }
    let wide = to_wide(value);
    let char_len = wide.len().saturating_sub(1) as u32;
    winhttp_set_option_raw(
        handle,
        option,
        wide.as_ptr() as *const std::ffi::c_void,
        char_len,
    ) != 0
}

#[derive(Debug)]
struct HttpJsonResponse {
    status: u32,
    body: Vec<u8>,
}

fn post_json_http(
    url: &str,
    headers: &[(&str, String)],
    body: &[u8],
    timeout: Duration,
    secret: Option<&str>,
    cancel: Arc<AtomicBool>,
) -> Result<HttpJsonResponse> {
    let parsed = parse_api_url(url)?;
    let strategy = resolve_api_proxy_strategy(&parsed);
    if let ApiProxyStrategy::CurlFallback { proxy_url } = strategy {
        return curl_post_json(url, &proxy_url, headers, body, timeout, secret, cancel);
    }

    #[cfg(windows)]
    {
        let _ = (secret, cancel);
        winhttp_post_json(&parsed, strategy, headers, body, timeout)
    }

    #[cfg(not(windows))]
    {
        let _ = (headers, body, timeout, secret, cancel);
        Err(ParleyError::Runner(
            "WinHTTP arbiter API client is only implemented on Windows".into(),
        ))
    }
}

#[cfg(windows)]
fn winhttp_post_json(
    parsed: &ParsedApiUrl,
    strategy: ApiProxyStrategy,
    headers: &[(&str, String)],
    body: &[u8],
    timeout: Duration,
) -> Result<HttpJsonResponse> {
    use std::ffi::c_void;
    use std::mem::size_of;

    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NAMED_PROXY,
        WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2,
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3, WINHTTP_OPEN_REQUEST_FLAGS,
        WINHTTP_OPTION_PROXY_PASSWORD, WINHTTP_OPTION_PROXY_USERNAME,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };

    struct WinHttpHandle(*mut c_void);
    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let (access_type, proxy_wide, proxy_user, proxy_pass) = match strategy {
        ApiProxyStrategy::Direct => (WINHTTP_ACCESS_TYPE_NO_PROXY, None, None, None),
        ApiProxyStrategy::AutomaticWindowsProxy => {
            (WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None, None)
        }
        ApiProxyStrategy::NamedHttpProxy {
            server,
            username,
            password,
        } => (
            WINHTTP_ACCESS_TYPE_NAMED_PROXY,
            Some(to_wide(&server)),
            username,
            password,
        ),
        ApiProxyStrategy::CurlFallback { .. } => unreachable!(),
    };

    let user_agent = to_wide(&format!("Parley/{ENGINE_VERSION}"));
    let proxy_pcwstr = proxy_wide
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    let bypass_wide = to_wide("<local>");
    let bypass_pcwstr = if proxy_wide.is_some() {
        PCWSTR(bypass_wide.as_ptr())
    } else {
        PCWSTR::null()
    };

    let h_session_raw = unsafe {
        WinHttpOpen(
            PCWSTR(user_agent.as_ptr()),
            access_type,
            proxy_pcwstr,
            bypass_pcwstr,
            0,
        )
    };
    if h_session_raw.is_null() {
        return Err(ParleyError::Runner(format!(
            "WinHttpOpen failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let h_session = WinHttpHandle(h_session_raw);

    let total_ms = timeout.as_millis().clamp(1_000, 120_000) as i32;
    let connect_ms = total_ms.min(10_000);
    unsafe {
        let _ = WinHttpSetTimeouts(h_session.0, connect_ms, connect_ms, total_ms, total_ms);
        let tls_flags = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        let _ = WinHttpSetOption(
            Some(h_session.0 as *const c_void),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&tls_flags.to_ne_bytes()),
        );
    }

    let host_wide = to_wide(&parsed.host);
    let h_connect_raw =
        unsafe { WinHttpConnect(h_session.0, PCWSTR(host_wide.as_ptr()), parsed.port, 0) };
    if h_connect_raw.is_null() {
        return Err(ParleyError::Runner(format!(
            "WinHttpConnect failed for {}: {}",
            parsed.host,
            std::io::Error::last_os_error()
        )));
    }
    let h_connect = WinHttpHandle(h_connect_raw);

    let verb_wide = to_wide("POST");
    let path_wide = to_wide(&parsed.path_and_query);
    let req_flags = if parsed.is_https() {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    let h_request_raw = unsafe {
        WinHttpOpenRequest(
            h_connect.0,
            PCWSTR(verb_wide.as_ptr()),
            PCWSTR(path_wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            req_flags,
        )
    };
    if h_request_raw.is_null() {
        return Err(ParleyError::Runner(format!(
            "WinHttpOpenRequest failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let h_request = WinHttpHandle(h_request_raw);

    unsafe {
        // Never follow cross-host redirects automatically on POST carrying API credentials.
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(h_request.0 as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_ne_bytes()),
        );
        if let Some(u) = proxy_user.as_deref() {
            let _ = winhttp_set_wide_string_option(h_request.0, WINHTTP_OPTION_PROXY_USERNAME, u);
        }
        if let Some(p) = proxy_pass.as_deref() {
            let _ = winhttp_set_wide_string_option(h_request.0, WINHTTP_OPTION_PROXY_PASSWORD, p);
        }
    }

    let mut headers_str = String::new();
    for (k, v) in headers {
        headers_str.push_str(k);
        headers_str.push_str(": ");
        headers_str.push_str(v);
        headers_str.push_str("\r\n");
    }
    let headers_u16: Vec<u16> = headers_str.encode_utf16().collect();
    let body_len = u32::try_from(body.len())
        .map_err(|_| ParleyError::InvalidInput("Arbiter API request body too large".into()))?;
    let body_ptr = if body.is_empty() {
        None
    } else {
        Some(body.as_ptr() as *const c_void)
    };

    unsafe {
        WinHttpSendRequest(
            h_request.0,
            Some(&headers_u16),
            body_ptr,
            body_len,
            body_len,
            0,
        )
        .map_err(|e| ParleyError::Runner(format!("Arbiter HTTP request failed: {e}")))?;

        WinHttpReceiveResponse(h_request.0, std::ptr::null_mut())
            .map_err(|e| ParleyError::Runner(format!("Arbiter HTTP response failed: {e}")))?;
    }

    let mut status: u32 = 0;
    let mut status_len = size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            h_request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| ParleyError::Runner(format!("Failed reading arbiter HTTP status: {e}")))?;
    }

    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let mut bytes_read: u32 = 0;
        unsafe {
            WinHttpReadData(
                h_request.0,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                &mut bytes_read,
            )
            .map_err(|e| ParleyError::Runner(format!("Arbiter HTTP read interrupted: {e}")))?;
        }
        if bytes_read == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(bytes_read as u64) > MAX_ARBITER_HTTP_BYTES {
            return Err(ParleyError::Runner(format!(
                "Arbiter HTTP response exceeded {MAX_ARBITER_HTTP_BYTES} bytes"
            )));
        }
        out.extend_from_slice(&buf[..bytes_read as usize]);
    }

    Ok(HttpJsonResponse { status, body: out })
}

/// Build the hardened `curl.exe` argv for SOCKS5 external arbiter API fallback
/// (enforces `--max-filesize 1048576` and reads URL/proxy/headers/body via `-K -` on stdin).
pub fn build_curl_arbiter_argv(curl_bin: &Path, timeout: Duration) -> Vec<String> {
    let max_time_secs = timeout.as_secs().max(1).to_string();
    let connect_timeout_secs = timeout.as_secs().clamp(1, 10).to_string();
    vec![
        curl_bin.to_string_lossy().to_string(),
        "-sS".to_string(),
        "-X".to_string(),
        "POST".to_string(),
        "--max-time".to_string(),
        max_time_secs,
        "--connect-timeout".to_string(),
        connect_timeout_secs,
        "--max-filesize".to_string(),
        MAX_ARBITER_HTTP_BYTES.to_string(),
        "--write-out".to_string(),
        r"\n%{http_code}".to_string(),
        "-K".to_string(),
        "-".to_string(),
    ]
}

fn extract_url_userinfo_secret(url: &str) -> Option<String> {
    let (_, after_scheme) = url.split_once("://")?;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let (creds, _) = authority.rsplit_once('@')?;
    let pass = creds
        .split_once(':')
        .map(|(_, p)| p)
        .unwrap_or(creds)
        .trim();
    if pass.is_empty() {
        None
    } else {
        Some(pass.to_string())
    }
}

/// SOCKS5 proxy fallback using Windows inbox `curl.exe` inside a Win32 Job Object
/// (`run_process_in_job`), passing URL/proxy/headers/body via `-K -` on stdin so API keys
/// and proxy credentials NEVER appear in command-line arguments, enforcing a 1 MiB response
/// cap, and scrubbing all secrets before truncating error text.
fn curl_post_json(
    url: &str,
    proxy_url: &str,
    headers: &[(&str, String)],
    body: &[u8],
    timeout: Duration,
    secret: Option<&str>,
    cancel: Arc<AtomicBool>,
) -> Result<HttpJsonResponse> {
    let _cancel_guard = CancelOnDrop(cancel.clone());
    let curl_bin = if cfg!(windows) {
        std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\curl.exe")
    } else {
        PathBuf::from("curl")
    };

    let mut config_lines = String::new();
    config_lines.push_str(&format!(
        "url = {}\n",
        serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_string())
    ));
    config_lines.push_str(&format!(
        "proxy = {}\n",
        serde_json::to_string(proxy_url).unwrap_or_else(|_| "\"\"".to_string())
    ));
    for (k, v) in headers {
        let hdr = format!("{k}: {v}");
        config_lines.push_str(&format!(
            "header = {}\n",
            serde_json::to_string(&hdr).unwrap_or_else(|_| "\"\"".to_string())
        ));
    }
    let body_str = std::str::from_utf8(body)
        .map_err(|_| ParleyError::InvalidInput("Arbiter JSON body is not UTF-8".into()))?;
    config_lines.push_str(&format!(
        "data-raw = {}\n",
        serde_json::to_string(body_str).unwrap_or_else(|_| "\"\"".to_string())
    ));

    let argv = build_curl_arbiter_argv(&curl_bin, timeout);
    let mut env: HashMap<String, String> = std::env::vars().collect();
    // Proxy is explicitly supplied on stdin via `-K -`; strip proxy env vars so curl never
    // mixes conflicting proxy sources.
    env.retain(|k, _| {
        !k.eq_ignore_ascii_case("HTTP_PROXY")
            && !k.eq_ignore_ascii_case("HTTPS_PROXY")
            && !k.eq_ignore_ascii_case("ALL_PROXY")
    });

    let work_dir = std::env::temp_dir();
    let oversized = Arc::new(AtomicBool::new(false));
    let seen_bytes = Arc::new(AtomicUsize::new(0));
    let oversized_cb = oversized.clone();
    let cancel_cb = cancel.clone();
    let on_stdout_line = Arc::new(move |_line_no: usize, line: &str| {
        let total = seen_bytes.fetch_add(line.len().saturating_add(1), Ordering::Relaxed)
            + line.len().saturating_add(1);
        if total as u64 > MAX_ARBITER_HTTP_BYTES + 64 {
            oversized_cb.store(true, Ordering::SeqCst);
            cancel_cb.store(true, Ordering::SeqCst);
        }
    });

    let proc_res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Argv(argv),
        cwd: &work_dir,
        env: &env,
        stdin_text: Some(&config_lines),
        timeout_sec: timeout.as_secs_f64().max(1.0) + 1.0,
        log_path: None,
        cancel: Some(cancel),
        on_stdout_line: Some(on_stdout_line),
    })
    .map_err(|e| ParleyError::Runner(format!("Failed running curl for SOCKS proxy: {e}")))?;

    if oversized.load(Ordering::SeqCst) {
        return Err(ParleyError::Runner(format!(
            "Arbiter HTTP response exceeded {MAX_ARBITER_HTTP_BYTES} bytes"
        )));
    }
    if proc_res.cancelled {
        return Err(ParleyError::Runner(
            "Arbiter SOCKS proxy HTTP request cancelled".into(),
        ));
    }
    if proc_res.timed_out {
        return Err(ParleyError::Runner(format!(
            "Arbiter SOCKS proxy HTTP request timed out after {}s",
            timeout.as_secs()
        )));
    }
    if proc_res.exit_code != 0 {
        // Scrub proxy credentials, query secrets, and API key BEFORE truncating stderr so
        // secrets near the truncation boundary are never half-exposed.
        let proxy_pass = extract_url_userinfo_secret(proxy_url);
        let mut scrubbed = scrub_arbiter_text(proc_res.stderr_text.trim(), secret);
        if let Some(p) = proxy_pass.as_deref().filter(|p| p.len() >= 4) {
            scrubbed = scrubbed.replace(p, "<redacted>");
        }
        let stderr = truncate_chars(&scrubbed, 200);
        return Err(ParleyError::Runner(format!(
            "Arbiter SOCKS proxy HTTP error: {stderr}"
        )));
    }
    let mut lines = proc_res.stdout_lines;
    let status_line = lines
        .pop()
        .ok_or_else(|| ParleyError::Runner("Malformed curl response (missing status)".into()))?;
    let status_str = status_line.trim();
    let status: u32 = status_str.parse().map_err(|_| {
        ParleyError::Runner(format!("Invalid HTTP status from curl: `{status_str}`"))
    })?;
    let body_bytes = lines.join("\n").into_bytes();
    if body_bytes.len() as u64 > MAX_ARBITER_HTTP_BYTES {
        return Err(ParleyError::Runner(format!(
            "Arbiter HTTP response exceeded {MAX_ARBITER_HTTP_BYTES} bytes"
        )));
    }
    Ok(HttpJsonResponse {
        status,
        body: body_bytes,
    })
}

fn resolve_api_endpoint(api: &ArbiterApiConfig) -> Result<(String, String)> {
    let base = {
        let b = api.base_url.trim().trim_end_matches('/');
        if b.is_empty() {
            api.provider.default_base_url().to_string()
        } else {
            b.to_string()
        }
    };
    let model = {
        let m = api.model.trim();
        if m.is_empty() {
            api.provider.default_model().to_string()
        } else {
            m.to_string()
        }
    };

    let endpoint = match api.provider {
        ArbiterApiProvider::OpenAiCompat => {
            if base.ends_with("/chat/completions") {
                base
            } else {
                format!("{base}/chat/completions")
            }
        }
        ArbiterApiProvider::Gemini => {
            if base.contains(":generateContent") {
                base
            } else {
                let clean_model = model.strip_prefix("models/").unwrap_or(&model);
                format!("{base}/models/{clean_model}:generateContent")
            }
        }
        ArbiterApiProvider::Anthropic => {
            if base.ends_with("/messages") {
                base
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
    };
    Ok((endpoint, model))
}

fn url_userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)([a-z][a-z0-9+.-]*://)([^\s/'"<>]+)@"#).unwrap())
}

fn url_query_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)([?&](?:key|api[_-]?key|api[_-]?token|token|access[_-]?token|secret|auth|password|passwd)=)([^&\s'"<>#]+)"#,
        )
        .unwrap()
    })
}

/// Scrub an optional API key, URL userinfo credentials (`scheme://user:pass@`), and URL query
/// secrets (`?key=...`, `&api_key=...`, `&token=...`) from arbitrary error/diagnostic text.
pub fn scrub_arbiter_text(text: &str, secret: Option<&str>) -> String {
    let mut out = match secret.map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) => text.replace(k, "<redacted>"),
        None => text.to_string(),
    };
    out = url_userinfo_re()
        .replace_all(&out, "${1}<redacted>@")
        .into_owned();
    out = url_query_secret_re()
        .replace_all(&out, "${1}<redacted>")
        .into_owned();
    out
}

fn scrub_secret(text: &str, secret: Option<&str>) -> String {
    scrub_arbiter_text(text, secret)
}

fn scrub_error(err: ParleyError, secret: Option<&str>) -> ParleyError {
    match err {
        ParleyError::Runner(msg) => ParleyError::Runner(scrub_secret(&msg, secret)),
        ParleyError::InvalidInput(msg) => ParleyError::InvalidInput(scrub_secret(&msg, secret)),
        other => ParleyError::Runner(scrub_secret(&other.to_string(), secret)),
    }
}

fn extract_http_error_summary(status: u32, body: &[u8], secret: Option<&str>) -> String {
    let text = String::from_utf8_lossy(body);
    if let Ok(val) = serde_json::from_str::<Value>(&text) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
            .or_else(|| val.get("message").and_then(Value::as_str))
        {
            // Scrub BEFORE truncating so a secret near the truncation boundary is never half-exposed.
            let scrubbed = scrub_secret(msg.trim(), secret);
            let clean = truncate_chars(&scrubbed, 220);
            if !clean.is_empty() {
                return format!("HTTP {status}: {clean}");
            }
        }
    }
    let scrubbed = scrub_secret(text.trim(), secret);
    let snippet = truncate_chars(&scrubbed, 180);
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

fn extract_api_reply_text(provider: ArbiterApiProvider, body: &[u8]) -> Result<String> {
    let val: Value = serde_json::from_slice(body).map_err(|e| {
        ParleyError::Runner(format!("Invalid JSON response from arbiter API: {e}"))
    })?;

    let text = match provider {
        ArbiterApiProvider::OpenAiCompat => {
            let content = val
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"));
            match content {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            }
        }
        ArbiterApiProvider::Gemini => val
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| !p.get("thought").and_then(Value::as_bool).unwrap_or(false))
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
        ArbiterApiProvider::Anthropic => val
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
    };

    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err(ParleyError::Runner(
            "Arbiter API returned an empty completion".into(),
        ));
    }
    Ok(trimmed)
}

fn call_external_api_blocking(
    api: &ArbiterApiConfig,
    api_key: Option<&str>,
    system_prompt: &str,
    user_prompt: &str,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
) -> Result<String> {
    let clean_key = api_key.map(str::trim).filter(|s| !s.is_empty());
    if let Some(k) = clean_key {
        if k.chars().any(|c| c.is_control()) {
            return Err(ParleyError::InvalidInput(
                "Arbiter API key must not contain control characters".into(),
            ));
        }
    }

    let (endpoint, model) = resolve_api_endpoint(api).map_err(|e| scrub_error(e, clean_key))?;
    let parsed = parse_api_url(&endpoint).map_err(|e| scrub_error(e, clean_key))?;

    if clean_key.is_none() && !parsed.is_loopback() {
        return Err(ParleyError::InvalidInput(
            "No arbiter API key saved (configure an API key in Settings)".into(),
        ));
    }

    let mut headers: Vec<(&str, String)> = vec![
        ("Content-Type", "application/json".to_string()),
        ("Accept", "application/json".to_string()),
    ];

    let payload = match api.provider {
        ArbiterApiProvider::OpenAiCompat => {
            if let Some(k) = clean_key {
                headers.push(("Authorization", format!("Bearer {k}")));
            }
            json!({
                "model": model,
                "temperature": 0,
                "max_tokens": 1400,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": user_prompt }
                ]
            })
        }
        ArbiterApiProvider::Gemini => {
            if let Some(k) = clean_key {
                headers.push(("x-goog-api-key", k.to_string()));
            }
            let model_norm = model
                .strip_prefix("models/")
                .unwrap_or(&model)
                .to_ascii_lowercase();
            let mut gen_cfg = json!({
                "temperature": 0,
                "maxOutputTokens": 2048,
                "responseMimeType": "application/json"
            });
            if model_norm.starts_with("gemini-2.5-flash") {
                gen_cfg["thinkingConfig"] = json!({ "thinkingBudget": 0 });
            }
            json!({
                "systemInstruction": {
                    "parts": [{ "text": system_prompt }]
                },
                "contents": [
                    { "role": "user", "parts": [{ "text": user_prompt }] }
                ],
                "generationConfig": gen_cfg
            })
        }
        ArbiterApiProvider::Anthropic => {
            if let Some(k) = clean_key {
                headers.push(("x-api-key", k.to_string()));
            }
            headers.push(("anthropic-version", "2023-06-01".to_string()));
            json!({
                "model": model,
                "max_tokens": 1400,
                "temperature": 0,
                "system": system_prompt,
                "messages": [
                    { "role": "user", "content": user_prompt }
                ]
            })
        }
    };

    let body = serde_json::to_vec(&payload)?;
    let resp = post_json_http(&endpoint, &headers, &body, timeout, clean_key, cancel)
        .map_err(|e| scrub_error(e, clean_key))?;
    if !(200..300).contains(&resp.status) {
        return Err(ParleyError::Runner(extract_http_error_summary(
            resp.status,
            &resp.body,
            clean_key,
        )));
    }
    extract_api_reply_text(api.provider, &resp.body)
        .map(|reply| scrub_secret(&reply, clean_key))
        .map_err(|e| scrub_error(e, clean_key))
}

// ---------------------------------------------------------------------------
// Local CLI Arbiter Transports & Isolated Zero-Tool Executors
// ---------------------------------------------------------------------------

/// Request passed to [`ClaudeArbiterTransport`] for a lightweight interactive ConPTY turn.
#[derive(Debug, Clone)]
pub struct ClaudeArbiterRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    pub model: String,
    pub effort: String,
    pub timeout: Duration,
    /// Stable empty arbiter working directory (`<parley_home>/data/arbiter-cwd`, never the user's repo).
    pub scratch_dir: PathBuf,
    /// Cooperative cancellation flag set by the caller immediately on outer timeout or drop
    /// while the arbiter semaphore permit remains held until subprocess teardown completes.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Async transport implemented by `claude_pty` so Claude CLI arbiter turns ALWAYS execute
/// inside a dedicated lightweight interactive ConPTY zero-tool session (NEVER `claude -p`).
pub trait ClaudeArbiterTransport: Send + Sync {
    fn run_arbiter_turn<'a>(
        &'a self,
        req: ClaudeArbiterRequest,
    ) -> ArbiterFuture<'a, Result<String>>;
}

/// Optional mock transport override for deterministic unit and E2E tests.
pub trait MockArbiterTransport: Send + Sync {
    fn complete<'a>(
        &'a self,
        system_prompt: String,
        user_prompt: String,
        timeout: Duration,
    ) -> ArbiterFuture<'a, Result<String>>;
}

/// Ensure the single stable empty arbiter working directory exists (`<parley_home>/data/arbiter-cwd`)
/// and sweep any leftover `arbiter_last_*.txt` files from a prior hard crash.
/// Must be called while holding `arbiter_sem` so no concurrent Codex arbiter call is active.
fn ensure_arbiter_cwd(parley_home: &Path) -> Result<PathBuf> {
    let dir = arbiter_cwd_path(parley_home);
    std::fs::create_dir_all(&dir)?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("arbiter_last_") && n.ends_with(".txt"))
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    Ok(dir)
}

/// RAII cleanup guard for ephemeral per-call temp files (such as Codex `-o` output) inside
/// the shared stable `arbiter-cwd`.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Build the hardened `codex exec` argv for silent zero-edit arbiter turns.
/// Disables user hooks, desktop `notify`, and `mcp_servers` while preserving user
/// `model_providers` from `config.toml`.
pub fn build_codex_arbiter_argv(
    exe: String,
    cli_cfg: &ArbiterCliConfig,
    last_msg_file: &Path,
    system_prompt: &str,
) -> Result<Vec<String>> {
    let mut argv = vec![
        exe,
        "exec".to_string(),
        "--disable".to_string(),
        "hooks".to_string(),
        "-c".to_string(),
        "notify=[]".to_string(),
        "-c".to_string(),
        "mcp_servers={}".to_string(),
        "-c".to_string(),
        "sandbox_mode=\"read-only\"".to_string(),
        "-c".to_string(),
        "approval_policy=\"never\"".to_string(),
        "--json".to_string(),
        "-o".to_string(),
        last_msg_file.to_string_lossy().to_string(),
        "--skip-git-repo-check".to_string(),
        "--ephemeral".to_string(),
    ];

    let sys_trimmed = system_prompt.trim();
    if !sys_trimmed.is_empty() {
        let bounded = truncate_utf8_bytes(sys_trimmed, MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES);
        let encoded = serde_json::to_string(bounded)?;
        argv.push("-c".to_string());
        argv.push(format!("developer_instructions={encoded}"));
    }

    let model = cli_cfg.model.trim();
    if !model.is_empty() {
        argv.push("-m".to_string());
        argv.push(model.to_string());
    }
    let effort = cli_cfg.effort.trim();
    if !effort.is_empty() && !effort.chars().any(|c| c.is_control()) {
        let encoded_effort = serde_json::to_string(effort)?;
        argv.push("-c".to_string());
        argv.push(format!("model_reasoning_effort={encoded_effort}"));
    }
    argv.push("-".to_string());
    Ok(argv)
}

/// Run a lightweight, isolated, zero-edit `codex exec` arbiter turn inside the stable empty arbiter CWD.
fn run_codex_cli_arbiter_blocking(
    parley_cfg: &ParleyConfig,
    cli_cfg: &ArbiterCliConfig,
    arbiter_cwd: &Path,
    system_prompt: &str,
    user_prompt: &str,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
) -> Result<String> {
    let exe = find_codex_binary()
        .ok_or_else(|| ParleyError::Runner("Codex CLI (`codex.exe`) not found.".to_string()))?;

    let shadow_home = parley_cfg.codex_home();
    let shadow_report =
        prepare_codex_shadow_home(&shadow_home, None, parley_cfg.isolate_codex_home);

    let last_msg_file = arbiter_cwd.join(format!("arbiter_last_{}.txt", Uuid::new_v4().simple()));
    let _last_msg_guard = TempFileGuard(last_msg_file.clone());
    let argv = build_codex_arbiter_argv(exe, cli_cfg, &last_msg_file, system_prompt)?;

    let mut env = build_seat_env(&parley_cfg.hooks_dir(), "codex", 0, None)?;
    sanitize_claude_env(&mut env);
    if shadow_report.isolated {
        env.retain(|k, _| !k.eq_ignore_ascii_case("CODEX_HOME"));
        env.insert(
            "CODEX_HOME".to_string(),
            shadow_home.to_string_lossy().to_string(),
        );
    }

    let proc_res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Argv(argv),
        cwd: arbiter_cwd,
        env: &env,
        stdin_text: Some(user_prompt),
        timeout_sec: timeout.as_secs_f64().max(1.0),
        log_path: None,
        cancel: Some(cancel),
        on_stdout_line: None,
    })?;

    let turn = CodexRunner::parse_jsonl(&proc_res, "", Some(&last_msg_file));
    if !turn.ok {
        let err = if turn.error.trim().is_empty() {
            format!("Codex arbiter failed (exit {})", turn.exit_code)
        } else {
            turn.error
        };
        return Err(ParleyError::Runner(err));
    }
    if turn.raw_text.trim().is_empty() {
        return Err(ParleyError::Runner(
            "Codex arbiter returned empty response".into(),
        ));
    }
    Ok(turn.raw_text)
}

/// Build the hardened `agy` argv for silent zero-edit arbiter turns.
/// Aligns `--print-timeout` with `timeout` (`max(1)`) and enables `--sandbox` to block
/// prompt-injected reads outside the empty arbiter CWD.
pub fn build_agy_arbiter_argv(
    exe: String,
    cli_cfg: &ArbiterCliConfig,
    timeout: Duration,
) -> Vec<String> {
    let timeout_secs = timeout.as_secs().max(1);
    let mut argv = vec![
        exe,
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--print-timeout".to_string(),
        format!("{timeout_secs}s"),
        "--disable-slash-commands".to_string(),
        "--mode".to_string(),
        "plan".to_string(),
        "--sandbox".to_string(),
        "--dangerously-skip-permissions".to_string(),
    ];

    let model = cli_cfg.model.trim();
    if !model.is_empty() {
        argv.push("--model".to_string());
        argv.push(model.to_string());
    }
    let effort = cli_cfg.effort.trim();
    if !effort.is_empty() {
        argv.push("--effort".to_string());
        argv.push(effort.to_string());
    }
    argv
}

/// Clean up an ephemeral Antigravity arbiter conversation asynchronously (outside the reply
/// timeout and outside `arbiter_sem`) so teardown never discards a valid reply.
fn spawn_agy_arbiter_cleanup(parley_cfg: ParleyConfig, conversation_id: String) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || {
            let runner = AgyRunner::new(parley_cfg);
            let _ = runner.cleanup_session(&conversation_id, None);
        });
    } else {
        let _ = std::thread::Builder::new()
            .name("parley-agy-arbiter-clean".to_string())
            .spawn(move || {
                let runner = AgyRunner::new(parley_cfg);
                let _ = runner.cleanup_session(&conversation_id, None);
            });
    }
}

/// Run a lightweight, isolated, sandboxed `agy` arbiter turn inside the stable empty arbiter CWD
/// and schedule asynchronous cleanup of the ephemeral Antigravity conversation afterward.
fn run_agy_cli_arbiter_blocking(
    parley_cfg: &ParleyConfig,
    cli_cfg: &ArbiterCliConfig,
    arbiter_cwd: &Path,
    system_prompt: &str,
    user_prompt: &str,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
) -> Result<String> {
    let exe = find_agy_binary()
        .ok_or_else(|| ParleyError::Runner("Antigravity CLI (`agy.exe`) not found.".to_string()))?;

    let argv = build_agy_arbiter_argv(exe, cli_cfg, timeout);

    let stdin_payload = build_stream_json_stdin(user_prompt, Some(system_prompt), false);
    let mut env = build_seat_env(&parley_cfg.hooks_dir(), "agy", 0, None)?;
    sanitize_agy_env(&mut env);

    let proc_res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Argv(argv),
        cwd: arbiter_cwd,
        env: &env,
        stdin_text: Some(&stdin_payload),
        timeout_sec: timeout.as_secs_f64().max(1.0) + 0.5,
        log_path: None,
        cancel: Some(cancel),
        on_stdout_line: None,
    })?;

    let (turn, observed_conv_id) = AgyRunner::parse_stream_json_with_observed(&proc_res, "");
    let cleanup_id = if !turn.session_id.is_empty() {
        Some(turn.session_id.clone())
    } else {
        observed_conv_id
    };
    if let Some(cid) = cleanup_id {
        spawn_agy_arbiter_cleanup(parley_cfg.clone(), cid);
    }

    if !turn.ok {
        let err = if turn.error.trim().is_empty() {
            format!("Antigravity arbiter failed (exit {})", turn.exit_code)
        } else {
            turn.error
        };
        return Err(ParleyError::Runner(err));
    }
    if turn.raw_text.trim().is_empty() {
        return Err(ParleyError::Runner(
            "Antigravity arbiter returned empty response".into(),
        ));
    }
    Ok(turn.raw_text)
}

// ---------------------------------------------------------------------------
// ArbiterService (Global 1-Permit CLI Gate + API Client + Safe Fallbacks)
// ---------------------------------------------------------------------------

struct ArbiterServiceInner {
    config: Arc<RwLock<ParleyConfig>>,
    /// Dedicated 1-permit arbiter gate separate from the 3-slot Claude+Codex worker pool
    /// so total Claude+Codex concurrency is strictly `3 workers + 1 arbiter <= 4`, deadlock-free.
    arbiter_sem: Arc<Semaphore>,
    claude_transport: RwLock<Option<Arc<dyn ClaudeArbiterTransport>>>,
    mock_transport: RwLock<Option<Arc<dyn MockArbiterTransport>>>,
}

#[derive(Clone)]
pub struct ArbiterService {
    inner: Arc<ArbiterServiceInner>,
}

fn backend_label_for_config(cfg: &ArbiterConfig) -> String {
    match cfg.mode {
        ArbiterMode::Off => "off".to_string(),
        ArbiterMode::Cli => {
            if cfg.cli.model.trim().is_empty() {
                format!("cli:{}", cfg.cli.vendor.as_str())
            } else {
                format!("cli:{}:{}", cfg.cli.vendor.as_str(), cfg.cli.model.trim())
            }
        }
        ArbiterMode::Api => {
            let model = if cfg.api.model.trim().is_empty() {
                cfg.api.provider.default_model()
            } else {
                cfg.api.model.trim()
            };
            format!("api:{}:{}", cfg.api.provider.as_str(), model)
        }
    }
}

impl ArbiterService {
    pub fn new(
        config: Arc<RwLock<ParleyConfig>>,
        claude_transport: Option<Arc<dyn ClaudeArbiterTransport>>,
    ) -> Self {
        Self {
            inner: Arc::new(ArbiterServiceInner {
                config,
                arbiter_sem: Arc::new(Semaphore::new(1)),
                claude_transport: RwLock::new(claude_transport),
                mock_transport: RwLock::new(None),
            }),
        }
    }

    pub fn with_mock_transport(
        config: Arc<RwLock<ParleyConfig>>,
        mock: Arc<dyn MockArbiterTransport>,
    ) -> Self {
        Self {
            inner: Arc::new(ArbiterServiceInner {
                config,
                arbiter_sem: Arc::new(Semaphore::new(1)),
                claude_transport: RwLock::new(None),
                mock_transport: RwLock::new(Some(mock)),
            }),
        }
    }

    pub fn set_claude_transport(&self, transport: Option<Arc<dyn ClaudeArbiterTransport>>) {
        *self
            .inner
            .claude_transport
            .write()
            .expect("arbiter claude_transport lock") = transport;
    }

    pub fn set_mock_transport(&self, mock: Option<Arc<dyn MockArbiterTransport>>) {
        *self
            .inner
            .mock_transport
            .write()
            .expect("arbiter mock_transport lock") = mock;
    }

    /// Expose the dedicated 1-permit arbiter semaphore (separate from the 3-slot worker pool).
    pub fn arbiter_semaphore(&self) -> Arc<Semaphore> {
        self.inner.arbiter_sem.clone()
    }

    pub fn current_config(&self) -> ArbiterConfig {
        self.inner
            .config
            .read()
            .expect("arbiter config read lock")
            .arbiter
            .clone()
            .sanitized()
    }

    pub fn is_enabled(&self) -> bool {
        self.current_config().is_enabled()
    }

    async fn execute_raw(
        &self,
        parley_cfg: &ParleyConfig,
        arb_cfg: &ArbiterConfig,
        api_key_override: Option<&str>,
        system_prompt: String,
        user_prompt: String,
    ) -> Result<String> {
        let timeout = Duration::from_secs(arb_cfg.timeout_sec.clamp(3, 60));

        let mock_opt = {
            self.inner
                .mock_transport
                .read()
                .expect("arbiter mock_transport read lock")
                .clone()
        };
        if let Some(mock) = mock_opt {
            let started = Instant::now();
            let _cli_permit = if arb_cfg.mode == ArbiterMode::Cli {
                Some(
                    tokio::time::timeout(timeout, self.inner.arbiter_sem.clone().acquire_owned())
                        .await
                        .map_err(|_| {
                            ParleyError::Runner(format!(
                                "Arbiter CLI queue timed out after {}s",
                                timeout.as_secs()
                            ))
                        })?
                        .map_err(|_| ParleyError::Runner("Arbiter semaphore closed".into()))?,
                )
            } else {
                None
            };
            let remaining = timeout
                .checked_sub(started.elapsed())
                .unwrap_or(Duration::from_secs(1))
                .max(Duration::from_secs(1));
            return tokio::time::timeout(
                remaining,
                mock.complete(system_prompt, user_prompt, remaining),
            )
            .await
            .map_err(|_| {
                ParleyError::Runner(format!(
                    "Arbiter timed out after {}s",
                    timeout.as_secs()
                ))
            })?;
        }

        let claude_transport = self
            .inner
            .claude_transport
            .read()
            .expect("arbiter claude_transport read lock")
            .clone();

        execute_arbiter_prompt_with_sem(
            &self.inner.arbiter_sem,
            parley_cfg,
            arb_cfg,
            api_key_override,
            claude_transport.as_ref(),
            system_prompt,
            user_prompt,
            timeout,
        )
        .await
    }

    /// Run an Entry decision (mode, targets, in-flight preemption, per-vendor focus notes)
    /// with automatic safe fallback on timeout, error, or malformed JSON.
    pub async fn decide_entry(&self, snapshot: &EntrySnapshot) -> ArbiterOutcome<EntryDecision> {
        let started = Instant::now();
        let parley_cfg = self
            .inner
            .config
            .read()
            .expect("arbiter config read lock")
            .clone();
        let arb_cfg = parley_cfg.arbiter.clone().sanitized();
        let backend_label = backend_label_for_config(&arb_cfg);

        if !arb_cfg.is_enabled() {
            return ArbiterOutcome {
                decision: EntryDecision::fallback(snapshot, "Arbiter is off"),
                meta: ArbiterDecisionMeta {
                    used_fallback: true,
                    backend_label,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: None,
                },
            };
        }

        let (sys, usr) = build_entry_prompt(snapshot);
        match self
            .execute_raw(&parley_cfg, &arb_cfg, None, sys, usr)
            .await
        {
            Ok(raw) => match parse_entry_decision(&raw, snapshot) {
                Ok(decision) => ArbiterOutcome {
                    decision,
                    meta: ArbiterDecisionMeta {
                        used_fallback: false,
                        backend_label,
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: None,
                    },
                },
                Err(e) => {
                    let msg = e.to_string();
                    ArbiterOutcome {
                        decision: EntryDecision::fallback(snapshot, format!("Fallback: {msg}")),
                        meta: ArbiterDecisionMeta {
                            used_fallback: true,
                            backend_label,
                            latency_ms: started.elapsed().as_millis() as u64,
                            error: Some(msg),
                        },
                    }
                }
            },
            Err(e) => {
                let msg = e.to_string();
                ArbiterOutcome {
                    decision: EntryDecision::fallback(snapshot, format!("Fallback: {msg}")),
                    meta: ArbiterDecisionMeta {
                        used_fallback: true,
                        backend_label,
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some(msg),
                    },
                }
            }
        }
    }

    /// Run a mid-batch direct stop-loss decision with automatic safe fallback (never cancels on error).
    pub async fn decide_stop_loss(
        &self,
        snapshot: &StopLossSnapshot,
    ) -> ArbiterOutcome<StopLossDecision> {
        let started = Instant::now();
        let parley_cfg = self
            .inner
            .config
            .read()
            .expect("arbiter config read lock")
            .clone();
        let arb_cfg = parley_cfg.arbiter.clone().sanitized();
        let backend_label = backend_label_for_config(&arb_cfg);

        if !arb_cfg.is_enabled() || snapshot.inflight_siblings.is_empty() {
            return ArbiterOutcome {
                decision: StopLossDecision::fallback("No stop-loss check needed"),
                meta: ArbiterDecisionMeta {
                    used_fallback: true,
                    backend_label,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: None,
                },
            };
        }

        let (sys, usr) = build_stop_loss_prompt(snapshot);
        match self
            .execute_raw(&parley_cfg, &arb_cfg, None, sys, usr)
            .await
        {
            Ok(raw) => match parse_stop_loss_decision(&raw, snapshot) {
                Ok(decision) => ArbiterOutcome {
                    decision,
                    meta: ArbiterDecisionMeta {
                        used_fallback: false,
                        backend_label,
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: None,
                    },
                },
                Err(e) => {
                    let msg = e.to_string();
                    ArbiterOutcome {
                        decision: StopLossDecision::fallback(format!("Fallback: {msg}")),
                        meta: ArbiterDecisionMeta {
                            used_fallback: true,
                            backend_label,
                            latency_ms: started.elapsed().as_millis() as u64,
                            error: Some(msg),
                        },
                    }
                }
            },
            Err(e) => {
                let msg = e.to_string();
                ArbiterOutcome {
                    decision: StopLossDecision::fallback(format!("Fallback: {msg}")),
                    meta: ArbiterDecisionMeta {
                        used_fallback: true,
                        backend_label,
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some(msg),
                    },
                }
            }
        }
    }

    /// Run a post-batch handoff & anti-rework decision with automatic safe fallback (`Done`).
    pub async fn decide_handoff(
        &self,
        snapshot: &HandoffSnapshot,
    ) -> ArbiterOutcome<HandoffDecision> {
        let mut outcome = self.ask_handoff(snapshot).await;
        ensure_first_exchange(&mut outcome.decision, snapshot);
        outcome
    }

    async fn ask_handoff(&self, snapshot: &HandoffSnapshot) -> ArbiterOutcome<HandoffDecision> {
        let started = Instant::now();
        let parley_cfg = self
            .inner
            .config
            .read()
            .expect("arbiter config read lock")
            .clone();
        let arb_cfg = parley_cfg.arbiter.clone().sanitized();
        let backend_label = backend_label_for_config(&arb_cfg);

        if !arb_cfg.is_enabled() {
            return ArbiterOutcome {
                decision: HandoffDecision::fallback("Arbiter is off"),
                meta: ArbiterDecisionMeta {
                    used_fallback: true,
                    backend_label,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: None,
                },
            };
        }

        let claude_cli = arb_cfg.mode == ArbiterMode::Cli && arb_cfg.cli.vendor == Vendor::Claude;
        let (sys, usr) = build_handoff_prompt_within(
            snapshot,
            if claude_cli { HANDOFF_PROMPT_BYTES_CLAUDE_CLI } else { HANDOFF_PROMPT_BYTES },
        );
        match self
            .execute_raw(&parley_cfg, &arb_cfg, None, sys, usr)
            .await
        {
            Ok(raw) => match parse_handoff_decision(&raw, snapshot) {
                Ok(decision) => ArbiterOutcome {
                    decision,
                    meta: ArbiterDecisionMeta {
                        used_fallback: false,
                        backend_label,
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: None,
                    },
                },
                Err(e) => {
                    let msg = e.to_string();
                    ArbiterOutcome {
                        decision: HandoffDecision::fallback(format!("Fallback: {msg}")),
                        meta: ArbiterDecisionMeta {
                            used_fallback: true,
                            backend_label,
                            latency_ms: started.elapsed().as_millis() as u64,
                            error: Some(msg),
                        },
                    }
                }
            },
            Err(e) => {
                let msg = e.to_string();
                ArbiterOutcome {
                    decision: HandoffDecision::fallback(format!("Fallback: {msg}")),
                    meta: ArbiterDecisionMeta {
                        used_fallback: true,
                        backend_label,
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some(msg),
                    },
                }
            }
        }
    }

    /// Test connectivity against the saved arbiter config (or an unsaved Settings draft).
    pub async fn test_connection(&self, req: Option<ArbiterTestRequest>) -> ArbiterTestResult {
        let started = Instant::now();
        let parley_cfg = self
            .inner
            .config
            .read()
            .expect("arbiter config read lock")
            .clone();
        let mut arb_cfg = parley_cfg.arbiter.clone();
        let mut api_key_override: Option<String> = None;
        if let Some(r) = req {
            if let Some(m) = r.mode {
                arb_cfg.mode = m;
            }
            if let Some(c) = r.cli {
                arb_cfg.cli = c;
            }
            if let Some(a) = r.api {
                arb_cfg.api = a;
            }
            if let Some(t) = r.timeout_sec {
                arb_cfg.timeout_sec = t;
            }
            api_key_override = r.api_key;
        }
        let arb_cfg = arb_cfg.sanitized();
        let backend_label = backend_label_for_config(&arb_cfg);

        if arb_cfg.mode == ArbiterMode::Off {
            return ArbiterTestResult {
                ok: false,
                mode: ArbiterMode::Off,
                backend_label,
                latency_ms: started.elapsed().as_millis() as u64,
                message: "Arbiter is off (manual mode). Choose Local CLI or External API first."
                    .to_string(),
                raw_reply_excerpt: String::new(),
            };
        }

        let sys = "You are a connectivity test. Do NOT use any tools. Reply with ONLY valid JSON: {\"ok\":true}".to_string();
        let usr = "ping".to_string();

        match self
            .execute_raw(
                &parley_cfg,
                &arb_cfg,
                api_key_override.as_deref(),
                sys,
                usr,
            )
            .await
        {
            Ok(raw) => {
                let latency_ms = started.elapsed().as_millis() as u64;
                let has_json = extract_json_object(&raw).is_some();
                let message = if has_json {
                    format!("Connection succeeded ({latency_ms} ms, valid JSON).")
                } else {
                    format!(
                        "Connection succeeded ({latency_ms} ms; non-JSON reply, fallback parser active)."
                    )
                };
                ArbiterTestResult {
                    ok: true,
                    mode: arb_cfg.mode,
                    backend_label,
                    latency_ms,
                    message,
                    raw_reply_excerpt: truncate_chars(raw.trim(), 200),
                }
            }
            Err(e) => ArbiterTestResult {
                ok: false,
                mode: arb_cfg.mode,
                backend_label,
                latency_ms: started.elapsed().as_millis() as u64,
                message: e.to_string(),
                raw_reply_excerpt: String::new(),
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_arbiter_prompt_with_sem(
    arbiter_sem: &Arc<Semaphore>,
    parley_cfg: &ParleyConfig,
    arb_cfg: &ArbiterConfig,
    api_key_override: Option<&str>,
    claude_transport: Option<&Arc<dyn ClaudeArbiterTransport>>,
    system_prompt: String,
    user_prompt: String,
    timeout: Duration,
) -> Result<String> {
    match arb_cfg.mode {
        ArbiterMode::Off => Err(ParleyError::InvalidInput("Arbiter mode is off".into())),
        ArbiterMode::Api => {
            let resolved_key = match api_key_override.map(str::trim).filter(|s| !s.is_empty()) {
                Some(k) => Some(k.to_string()),
                None => load_arbiter_api_key(&parley_cfg.parley_home)?,
            };
            let api_cfg = arb_cfg.api.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let _cancel_guard = CancelOnDrop(cancel.clone());
            let fut = tokio::task::spawn_blocking(move || {
                call_external_api_blocking(
                    &api_cfg,
                    resolved_key.as_deref(),
                    &system_prompt,
                    &user_prompt,
                    timeout,
                    cancel,
                )
            });
            match tokio::time::timeout(timeout + Duration::from_secs(1), fut).await {
                Ok(Ok(res)) => res,
                Ok(Err(join_err)) => Err(ParleyError::Runner(format!(
                    "Arbiter API task panicked: {join_err}"
                ))),
                Err(_) => Err(ParleyError::Runner(format!(
                    "Arbiter API request timed out after {}s",
                    timeout.as_secs()
                ))),
            }
        }
        ArbiterMode::Cli => {
            let started = Instant::now();
            let permit = tokio::time::timeout(timeout, arbiter_sem.clone().acquire_owned())
                .await
                .map_err(|_| {
                    ParleyError::Runner(format!(
                        "Arbiter CLI queue timed out after {}s",
                        timeout.as_secs()
                    ))
                })?
                .map_err(|_| ParleyError::Runner("Arbiter semaphore closed".into()))?;

            let remaining = timeout
                .checked_sub(started.elapsed())
                .unwrap_or(Duration::from_secs(1))
                .max(Duration::from_secs(1));

            let cwd_path = ensure_arbiter_cwd(&parley_cfg.parley_home)?;

            match arb_cfg.cli.vendor {
                Vendor::Claude => {
                    // NEVER invoke `claude -p` for Claude arbiter: always route via interactive ConPTY.
                    let transport = claude_transport
                        .ok_or_else(|| {
                            ParleyError::Runner(
                                "Claude interactive PTY arbiter transport is not attached".into(),
                            )
                        })?
                        .clone();
                    let cancel = Arc::new(AtomicBool::new(false));
                    let _cancel_guard = CancelOnDrop(cancel.clone());
                    let req = ClaudeArbiterRequest {
                        system_prompt,
                        user_prompt,
                        model: arb_cfg.cli.model.clone(),
                        effort: arb_cfg.cli.effort.clone(),
                        timeout: remaining,
                        scratch_dir: cwd_path,
                        cancel: Some(cancel),
                    };
                    // Move `permit` into the spawned task (detached on outer timeout/drop) so
                    // `arbiter_sem` stays locked until `ClaudePtyArbiterTransport`'s blocking
                    // teardown + `pool.shutdown_all()` completely exit.
                    let handle = tokio::spawn(async move {
                        let _permit = permit;
                        transport.run_arbiter_turn(req).await
                    });
                    match tokio::time::timeout(remaining + Duration::from_secs(2), handle).await {
                        Ok(Ok(res)) => res,
                        Ok(Err(join_err)) => Err(ParleyError::Runner(format!(
                            "Claude arbiter task panicked: {join_err}"
                        ))),
                        Err(_) => Err(ParleyError::Runner(format!(
                            "Claude arbiter timed out after {}s",
                            timeout.as_secs()
                        ))),
                    }
                }
                Vendor::Codex => {
                    let cfg_clone = parley_cfg.clone();
                    let cli_clone = arb_cfg.cli.clone();
                    let cancel = Arc::new(AtomicBool::new(false));
                    let _cancel_guard = CancelOnDrop(cancel.clone());
                    let handle = tokio::task::spawn_blocking(move || {
                        // Hold `permit` until `codex.exe` and its Win32 Job Object fully exit.
                        let _permit = permit;
                        run_codex_cli_arbiter_blocking(
                            &cfg_clone,
                            &cli_clone,
                            &cwd_path,
                            &system_prompt,
                            &user_prompt,
                            remaining,
                            cancel,
                        )
                    });
                    match tokio::time::timeout(remaining + Duration::from_secs(2), handle).await {
                        Ok(Ok(res)) => res,
                        Ok(Err(join_err)) => Err(ParleyError::Runner(format!(
                            "Codex arbiter task panicked: {join_err}"
                        ))),
                        Err(_) => Err(ParleyError::Runner(format!(
                            "Codex arbiter timed out after {}s",
                            timeout.as_secs()
                        ))),
                    }
                }
                Vendor::Agy => {
                    let cfg_clone = parley_cfg.clone();
                    let cli_clone = arb_cfg.cli.clone();
                    let cancel = Arc::new(AtomicBool::new(false));
                    let _cancel_guard = CancelOnDrop(cancel.clone());
                    let handle = tokio::task::spawn_blocking(move || {
                        // Hold `permit` until `agy.exe` and its Win32 Job Object fully exit.
                        let _permit = permit;
                        run_agy_cli_arbiter_blocking(
                            &cfg_clone,
                            &cli_clone,
                            &cwd_path,
                            &system_prompt,
                            &user_prompt,
                            remaining,
                            cancel,
                        )
                    });
                    match tokio::time::timeout(remaining + Duration::from_secs(2), handle).await {
                        Ok(Ok(res)) => res,
                        Ok(Err(join_err)) => Err(ParleyError::Runner(format!(
                            "Antigravity arbiter task panicked: {join_err}"
                        ))),
                        Err(_) => Err(ParleyError::Runner(format!(
                            "Antigravity arbiter timed out after {}s",
                            timeout.as_secs()
                        ))),
                    }
                }
            }
        }
    }
}

fn fallback_arbiter_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(1)))
}

/// Standalone connectivity test helper for `ArbiterConfig` (supports both API and CLI backends).
/// Pass `arbiter_sem` (e.g. `engine.arbiter().arbiter_semaphore()`) to share the global 1-permit
/// CLI arbiter gate; when `None`, falls back to a process-wide shared 1-permit semaphore.
pub async fn test_arbiter_connection(
    parley_home: &Path,
    cfg: &ArbiterConfig,
    api_key_override: Option<&str>,
    claude_transport: Option<&Arc<dyn ClaudeArbiterTransport>>,
    parley_cfg: Option<&ParleyConfig>,
    arbiter_sem: Option<&Arc<Semaphore>>,
) -> ArbiterTestResult {
    let started = Instant::now();
    let clean_cfg = cfg.clone().sanitized();
    let backend_label = backend_label_for_config(&clean_cfg);
    if clean_cfg.mode == ArbiterMode::Off {
        return ArbiterTestResult {
            ok: false,
            mode: ArbiterMode::Off,
            backend_label,
            latency_ms: 0,
            message: "Arbiter is off (manual mode).".to_string(),
            raw_reply_excerpt: String::new(),
        };
    }

    let owned_cfg;
    let effective_parley = match parley_cfg {
        Some(c) => c,
        None => {
            owned_cfg = ParleyConfig::new(parley_home.to_path_buf());
            &owned_cfg
        }
    };
    let sem = arbiter_sem
        .cloned()
        .unwrap_or_else(|| fallback_arbiter_semaphore().clone());
    let timeout = Duration::from_secs(clean_cfg.timeout_sec.clamp(3, 60));
    let sys = "You are a connectivity test. Do NOT use any tools. Reply with ONLY valid JSON: {\"ok\":true}".to_string();
    let usr = "ping".to_string();

    match execute_arbiter_prompt_with_sem(
        &sem,
        effective_parley,
        &clean_cfg,
        api_key_override,
        claude_transport,
        sys,
        usr,
        timeout,
    )
    .await
    {
        Ok(raw) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let has_json = extract_json_object(&raw).is_some();
            let message = if has_json {
                format!("Connection succeeded ({latency_ms} ms, valid JSON).")
            } else {
                format!(
                    "Connection succeeded ({latency_ms} ms; non-JSON reply, fallback parser active)."
                )
            };
            ArbiterTestResult {
                ok: true,
                mode: clean_cfg.mode,
                backend_label,
                latency_ms,
                message,
                raw_reply_excerpt: truncate_chars(raw.trim(), 200),
            }
        }
        Err(e) => ArbiterTestResult {
            ok: false,
            mode: clean_cfg.mode,
            backend_label,
            latency_ms: started.elapsed().as_millis() as u64,
            message: e.to_string(),
            raw_reply_excerpt: String::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_api_url_strips_query_secrets_and_userinfo_in_errors() {
        let err = parse_api_url("generativelanguage.googleapis.com/v1beta?key=AIzaSuperSecret999")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("AIzaSuperSecret999"), "query secret leaked: {err}");
        assert!(!err.contains("?key="), "query string leaked: {err}");

        let err_ui = parse_api_url("proxyuser:TopSecretPass@example.com/v1?token=tok_123")
            .unwrap_err()
            .to_string();
        assert!(!err_ui.contains("TopSecretPass"), "userinfo leaked: {err_ui}");
        assert!(!err_ui.contains("tok_123"), "token leaked: {err_ui}");
    }

    #[cfg(windows)]
    #[test]
    fn curl_post_json_scrubs_proxy_credentials_and_honors_cancel_in_job_object() {
        use std::net::TcpListener;
        // 1. Malformed SOCKS5 proxy URL with credentials must never leak password or query key in stderr.
        let cancel = Arc::new(AtomicBool::new(false));
        let err = curl_post_json(
            "https://api.example.com/v1/chat/completions?key=AIzaQuerySecret777",
            "socks5://proxyuser:ProxyPassSecret999@invalid host:1080",
            &[("Authorization", "Bearer sk-key-secret-888".to_string())],
            b"{}",
            Duration::from_secs(5),
            Some("sk-key-secret-888"),
            cancel,
        )
        .unwrap_err()
        .to_string();
        assert!(
            !err.contains("ProxyPassSecret999"),
            "SOCKS5 proxy password leaked in curl error: {err}"
        );
        assert!(
            !err.contains("proxyuser"),
            "SOCKS5 proxy username leaked in curl error: {err}"
        );
        assert!(
            !err.contains("AIzaQuerySecret777"),
            "query key leaked in curl error: {err}"
        );
        assert!(
            !err.contains("sk-key-secret-888"),
            "API key leaked in curl error: {err}"
        );

        // 2. Cooperative cancel kills a hung curl.exe inside the Win32 Job Object promptly.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(10));
            }
        });
        let cancel2 = Arc::new(AtomicBool::new(false));
        let cancel2_trigger = cancel2.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            cancel2_trigger.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let err2 = curl_post_json(
            "http://example.invalid/v1/chat/completions",
            &format!("socks5h://127.0.0.1:{port}"),
            &[],
            b"{}",
            Duration::from_secs(15),
            None,
            cancel2,
        )
        .unwrap_err()
        .to_string();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "curl did not terminate promptly on cancel: {:?} ({err2})",
            started.elapsed()
        );
        assert!(
            err2.contains("cancelled"),
            "expected cancelled error, got: {err2}"
        );
    }

    #[test]
    fn entry_decision_ask_user_parses_choices_and_blocks_non_ask_choices() {
        let snapshot = EntrySnapshot {
            room_id: "rm_test".into(),
            room_title: "Test".into(),
            has_repo: false,
            is_git_repo: false,
            edit_mode: RoomEditMode::Direct,
            auto_chat_enabled: true,
            enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
            user_message: "我已确认以下选项：【Claude】...【Antigravity】...".into(),
            explicit_targets: Vec::new(),
            inflight_turns: Vec::new(),
            recent_messages: Vec::new(),
            active_skill_hint: None,
        };

        let raw_ask = r#"{
            "action": "ask_user",
            "targets": ["claude", "agy"],
            "allow_write": true,
            "reason": "你跨两个盲议方案混合选择了方向，先合拢方案还是直接开写？",
            "choices": {
                "questions": [{
                    "question": "下一步怎么推进？",
                    "multi": false,
                    "options": [
                        {"label": "先合拢出联合方案（只读）", "desc": "让两边互看提案并给出统一设计", "recommended": true},
                        {"label": "直接按顺序接力开写", "desc": "先 Antigravity 做资源，再 Claude 写代码"}
                    ]
                }]
            }
        }"#;
        let dec = parse_entry_decision(raw_ask, &snapshot).expect("parse ask_user");
        assert_eq!(dec.action, EntryAction::AskUser);
        assert!(dec.targets.is_empty(), "ask_user must not schedule vendor targets");
        assert!(!dec.allow_write);
        let block = dec.choices.expect("choices present on ask_user");
        assert_eq!(block.questions.len(), 1);
        assert_eq!(block.questions[0].options.len(), 2);
        assert!(block.questions[0].options[0].recommended);
        let fenced = block.to_fenced_markdown();
        assert!(fenced.starts_with("```parley-choices\n"));
        assert!(fenced.ends_with("\n```"));

        // Non-ask_user decisions must strip any accidental `choices`.
        let raw_discuss = r#"{
            "action": "discuss",
            "targets": ["claude", "agy"],
            "choices": {"questions": [{"question": "Q", "options": [{"label": "A"}, {"label": "B"}]}]},
            "reason": "discuss first"
        }"#;
        let dec2 = parse_entry_decision(raw_discuss, &snapshot).expect("parse discuss");
        assert_eq!(dec2.action, EntryAction::Discuss);
        assert!(dec2.choices.is_none());
    }

    #[test]
    fn handoff_decision_ask_user_choices_respects_existing_batch_choice_block() {
        let base_snapshot = HandoffSnapshot {
            room_id: "rm_test".into(),
            has_repo: false,
            collab_mode: RoomCollabMode::Discuss,
            current_mode: RoomTurnMode::Readonly,
            user_requested_readonly: false,
            enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
            current_round: 0,
            max_rounds: 3,
            user_message_excerpt: "优化这个 mod".into(),
            batch_messages: vec![RecentMessageSummary {
                msg_id: 1,
                sender: "claude".into(),
                mode: RoomTurnMode::Readonly,
                status: RoomMessageStatus::Done,
                content_excerpt: "联合方案已整理完成".into(),
                mentions: Vec::new(),
                has_choice_block: false,
                changed_files: Vec::new(),
            }],
            recent_messages: Vec::new(),
            blocked_vendors: Vec::new(),
        };
        let raw = r#"{
            "decision": "ask_user",
            "reason": "联合方案已收敛，是否按此开写？",
            "choices": {
                "questions": [{
                    "question": "确认按联合方案开始开发？",
                    "options": [
                        {"label": "确认开写", "recommended": true},
                        {"label": "再调整方案"}
                    ]
                }]
            }
        }"#;
        let dec = parse_handoff_decision(raw, &base_snapshot).expect("parse handoff ask_user");
        assert_eq!(dec.decision, HandoffAction::AskUser);
        assert!(dec.choices.is_some());

        // When a batch member ALREADY emitted a choice block, arbiter must NOT duplicate it.
        let mut with_member_choice = base_snapshot;
        with_member_choice.batch_messages[0].has_choice_block = true;
        let dec2 =
            parse_handoff_decision(raw, &with_member_choice).expect("parse handoff with member choice");
        assert_eq!(dec2.decision, HandoffAction::AskUser);
        assert!(dec2.choices.is_none());
    }
}
