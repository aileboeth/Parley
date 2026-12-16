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
const MAX_EXCERPT_CHARS: usize = 700;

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
}

impl EntryAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            EntryAction::Discuss => "discuss",
            EntryAction::ParallelDev => "parallel_dev",
            EntryAction::SequentialDev => "sequential_dev",
            EntryAction::Single => "single",
        }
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
    pub enabled_vendors: Vec<Vendor>,
    pub user_message: String,
    #[serde(default)]
    pub explicit_targets: Vec<Vendor>,
    #[serde(default)]
    pub inflight_turns: Vec<InflightTurnSummary>,
    #[serde(default)]
    pub recent_messages: Vec<RecentMessageSummary>,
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
        }
    }

    /// True when this entry decision permits file edits in the room repository.
    pub fn allows_write(&self) -> bool {
        match self.action {
            EntryAction::Discuss => false,
            EntryAction::ParallelDev | EntryAction::SequentialDev => true,
            EntryAction::Single => self.allow_write,
        }
    }

    /// Concrete collaboration mode implied by this entry decision.
    pub fn effective_collab_mode(&self) -> RoomCollabMode {
        match self.action {
            EntryAction::Discuss => RoomCollabMode::Discuss,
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
}

impl HandoffAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            HandoffAction::Done => "done",
            HandoffAction::Handoff => "handoff",
            HandoffAction::AskUser => "ask_user",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HandoffSnapshot {
    pub room_id: String,
    pub has_repo: bool,
    pub collab_mode: RoomCollabMode,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffDecision {
    pub decision: HandoffAction,
    #[serde(default)]
    pub next_vendor: Option<Vendor>,
    /// Populated when the LLM selected `handoff` for an enabled vendor present in
    /// `snapshot.blocked_vendors` (while `decision` is safely downgraded to `Done` and
    /// `next_vendor` to `None`) so the orchestrator can trigger exact quota/cap pauses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_target: Option<Vendor>,
    #[serde(default)]
    pub focus_note: String,
    #[serde(default)]
    pub reason: String,
}

impl HandoffDecision {
    /// Safe fallback: stop cleanly (`Done`) without launching unexpected extra turns.
    pub fn fallback(reason: impl Into<String>) -> Self {
        Self {
            decision: HandoffAction::Done,
            next_vendor: None,
            blocked_target: None,
            focus_note: String::new(),
            reason: truncate_chars(reason.into().trim(), MAX_REASON_CHARS),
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
    let mut out = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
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
        _ => None,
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
        _ => None,
    }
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

    if !snapshot.has_repo
        && matches!(
            action,
            EntryAction::ParallelDev | EntryAction::SequentialDev
        )
    {
        action = EntryAction::Discuss;
    }

    let explicit_allowed = dedup_vendors_in_allowed(
        snapshot.explicit_targets.iter().copied(),
        &snapshot.enabled_vendors,
    );
    let requested_single_write = snapshot.has_repo
        && obj
            .get("allow_write")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let targets = if !explicit_allowed.is_empty() {
        // Explicit user `@mentions` / target overrides are a hard constraint: never drop or
        // substitute them. If multiple explicit targets were named while the LLM chose `single`,
        // preserve all explicit targets by upgrading `single` to the matching multi-member mode.
        if action == EntryAction::Single && explicit_allowed.len() > 1 {
            action = if requested_single_write {
                EntryAction::SequentialDev
            } else {
                EntryAction::Discuss
            };
        }
        explicit_allowed.clone()
    } else {
        let parsed_targets: Vec<Vendor> = obj
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(parse_vendor_lossy)
                    .collect()
            })
            .unwrap_or_default();

        let mut resolved = dedup_vendors_in_allowed(parsed_targets, &snapshot.enabled_vendors);
        if resolved.is_empty() {
            resolved = fallback_entry_targets(snapshot);
        }
        if action == EntryAction::Single && resolved.len() > 1 {
            resolved.truncate(1);
        }
        resolved
    };

    let allow_write = match action {
        EntryAction::Discuss => false,
        EntryAction::ParallelDev | EntryAction::SequentialDev => snapshot.has_repo,
        EntryAction::Single => requested_single_write,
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
                if !clean.is_empty() && snapshot.enabled_vendors.contains(&vendor) {
                    focus_notes.insert(vendor, truncate_chars(clean, MAX_FOCUS_NOTE_CHARS));
                }
            }
        }
    }

    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(|s| truncate_chars(s, MAX_REASON_CHARS))
        .unwrap_or_default();

    Ok(EntryDecision {
        action,
        targets,
        allow_write,
        inflight_actions,
        focus_notes,
        reason,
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

    let mut next_vendor = obj
        .get("next_vendor")
        .and_then(Value::as_str)
        .and_then(parse_vendor_lossy);

    let mut focus_note = obj
        .get("focus_note")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(|s| truncate_chars(s, MAX_FOCUS_NOTE_CHARS))
        .unwrap_or_default();

    let mut reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(|s| truncate_chars(s, MAX_REASON_CHARS))
        .unwrap_or_default();

    let mut blocked_target = None;
    if decision == HandoffAction::Handoff {
        match next_vendor {
            Some(v)
                if snapshot.enabled_vendors.contains(&v)
                    && !snapshot.blocked_vendors.contains(&v) =>
            {
                next_vendor = Some(v);
            }
            other => {
                if let Some(v) = other {
                    if snapshot.enabled_vendors.contains(&v)
                        && snapshot.blocked_vendors.contains(&v)
                    {
                        blocked_target = Some(v);
                    }
                }
                decision = HandoffAction::Done;
                next_vendor = None;
                focus_note.clear();
                if reason.is_empty() {
                    reason = "Requested handoff target is disabled or quota-blocked; stopping."
                        .to_string();
                }
            }
        }
    } else {
        next_vendor = None;
    }

    Ok(HandoffDecision {
        decision,
        next_vendor,
        blocked_target,
        focus_note,
        reason,
    })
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

fn format_recent_msg_lines(msgs: &[RecentMessageSummary], max_items: usize) -> String {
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
                truncate_chars(m.content_excerpt.trim(), 260)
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
  - \"discuss\": read-only parallel opinions/analysis/planning (no edits).
  - \"parallel_dev\": concurrent coding across independent tasks/worktrees (requires has_repo=true).
  - \"sequential_dev\": ordered relay coding when edits depend on each other or share files (requires has_repo=true).
  - \"single\": one vendor handles a focused request (set allow_write=true only if user asks for code edits and has_repo=true).
- For any currently running inflight_turns:
  - \"cancel_and_restart\": new user message contradicts, redirects, or supersedes that running turn.
  - \"keep_and_queue\": running turn is still valuable; queue the new turn after it.
  - \"keep_and_skip\": running turn already covers it or vendor is not needed for this message.
- When `Explicit @mentions/targets` is not \"none\", you MUST preserve those exact enabled vendor(s) in `targets` (do NOT drop or substitute them, and do NOT use \"keep_and_skip\" for them); still choose the best `action`, `allow_write`, `inflight_actions`, and `focus_notes`.
- Only use vendor names from enabled_vendors: \"claude\", \"codex\", \"agy\".
- Keep `reason` concise (<= 1 sentence, same language as user_message).

JSON schema:
{\"action\":\"discuss|parallel_dev|sequential_dev|single\",\"targets\":[\"claude\"],\"allow_write\":false,\"inflight_actions\":{\"agy\":\"cancel_and_restart\"},\"focus_notes\":{\"claude\":\"optional brief focus\"},\"reason\":\"short reason\"}".to_string();

    let user = format!(
        "Room: {} (has_repo={}, is_git_repo={}, edit_mode={})\n\
         Enabled vendors: {}\n\
         Explicit @mentions/targets: {}\n\
         In-flight turns:\n{}\n\
         Recent messages:\n{}\n\
         New user message:\n{}",
        truncate_chars(snapshot.room_title.trim(), 80),
        snapshot.has_repo,
        snapshot.is_git_repo,
        snapshot.edit_mode.as_str(),
        vendor_list_str(&snapshot.enabled_vendors),
        vendor_list_str(&snapshot.explicit_targets),
        format_inflight_lines(&snapshot.inflight_turns),
        format_recent_msg_lines(&snapshot.recent_messages, 8),
        truncate_chars(snapshot.user_message.trim(), MAX_EXCERPT_CHARS),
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
- One vendor just finished early (possibly asking the user to pick an option via parley-choices or reporting a blocker) while sibling vendor(s) from the same batch are still running.
- Put a sibling vendor in `cancel_vendors` ONLY if its continued execution would be wasted, redundant, or invalidated until the user replies.
- Return `\"cancel_vendors\": []` if running siblings are doing independent useful work that should complete.
- Only include vendors currently listed in `inflight_siblings`.
- Keep `reason` concise (<= 1 sentence).

JSON schema:
{\"cancel_vendors\":[\"agy\"],\"reason\":\"short reason\"}".to_string();

    let user = format!(
        "User prompt: {}\n\
         Early finished vendor: {} (msg#{}, has_choice_block={})\n\
         Early reply excerpt:\n{}\n\
         Still-running siblings:\n{}",
        truncate_chars(snapshot.user_message_excerpt.trim(), 300),
        snapshot.trigger_vendor.as_str(),
        snapshot.trigger_msg_id,
        snapshot.trigger_has_choice_block,
        truncate_chars(snapshot.trigger_content_excerpt.trim(), MAX_EXCERPT_CHARS),
        format_inflight_lines(&snapshot.inflight_siblings),
    );

    (system, user)
}

/// Build `(system_prompt, user_prompt)` for a post-batch handoff & anti-rework decision.
pub fn build_handoff_prompt(snapshot: &HandoffSnapshot) -> (String, String) {
    let system = "\
You are Parley's post-batch handoff & anti-rework arbiter.
RULES:
- Do NOT use any tools, shell commands, or file operations.
- Output ONLY a single raw JSON object (no markdown fences, no commentary).
- Decide whether the room should stop (`done`), wait for user input (`ask_user`), or hand off to ONE next vendor (`handoff`).
- ANTI-REWORK: If siblings mutually @mentioned each other or one sibling already answered/resolved what another asked, return `done`! Do NOT bounce work back and forth without genuinely new, concrete work remaining.
- Never pick a vendor in `blocked_vendors` or outside `enabled_vendors`.
- When returning `handoff`, provide a sharp 1-2 sentence `focus_note` telling `next_vendor` exactly what new work to do (and what NOT to repeat).
- Keep `reason` concise (<= 1 sentence).

JSON schema:
{\"decision\":\"done|handoff|ask_user\",\"next_vendor\":\"codex\",\"focus_note\":\"concrete next step\",\"reason\":\"short reason\"}".to_string();

    let round_label = if snapshot.max_rounds == 0 {
        format!("round {} (unlimited)", snapshot.current_round)
    } else {
        format!("round {}/{}", snapshot.current_round, snapshot.max_rounds)
    };

    let user = format!(
        "Room mode: {} (has_repo={}, {})\n\
         Enabled vendors: {}\n\
         Blocked vendors (cannot select): {}\n\
         User request: {}\n\
         Just-completed batch messages:\n{}\n\
         Earlier context:\n{}",
        snapshot.collab_mode.as_str(),
        snapshot.has_repo,
        round_label,
        vendor_list_str(&snapshot.enabled_vendors),
        vendor_list_str(&snapshot.blocked_vendors),
        truncate_chars(snapshot.user_message_excerpt.trim(), 400),
        format_recent_msg_lines(&snapshot.batch_messages, 6),
        format_recent_msg_lines(&snapshot.recent_messages, 6),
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
                "max_tokens": 600,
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
                "max_tokens": 600,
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

        let (sys, usr) = build_handoff_prompt(snapshot);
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
}
