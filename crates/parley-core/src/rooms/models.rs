//! Domain models, request/response payloads, and chat-card attachments for multi-AI group rooms.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::ParleyError;
use crate::models::{CleanupResult, Vendor};
use crate::rooms::images::StagedImage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoomEditMode {
    /// Default: each vendor works on its own background `parley/rm-*` branch in its fixed worktree slot.
    #[default]
    Isolated,
    /// Optional per-room mode: edits land directly in the bound repository under a repo-level write lock.
    Direct,
}

/// Multi-AI collaboration mode selectable per room / per turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomCollabMode {
    /// Arbiter-managed automatic mode: dynamically selects Discuss / ParallelDev / SequentialDev
    /// / Single and target vendors per turn when an arbiter is enabled (falls back to Discuss
    /// when arbiter is off).
    Auto,
    /// Blind parallel read-only brainstorm: all targets run simultaneously without seeing each
    /// other's in-flight replies (zero anchor bias, zero accidental edits).
    #[default]
    Discuss,
    /// Parallel development: all targets write concurrently (Isolated Git worktrees have zero
    /// file/build contention; shared folders follow strict file-ownership boundaries).
    ParallelDev,
    /// Sequential relay: targets write one after another so later peers see earlier peers'
    /// replies and latest disk edits (ideal for shared-file integration & debugging).
    SequentialDev,
}

impl RoomCollabMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomCollabMode::Auto => "auto",
            RoomCollabMode::Discuss => "discuss",
            RoomCollabMode::ParallelDev => "parallel_dev",
            RoomCollabMode::SequentialDev => "sequential_dev",
        }
    }

    pub fn allows_write(&self) -> bool {
        matches!(self, RoomCollabMode::ParallelDev | RoomCollabMode::SequentialDev)
    }

    pub fn is_auto(&self) -> bool {
        matches!(self, RoomCollabMode::Auto)
    }
}

impl fmt::Display for RoomCollabMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoomCollabMode {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "arbiter" | "smart" => Ok(RoomCollabMode::Auto),
            "discuss" | "parallel_discuss" | "brainstorm" | "readonly" => {
                Ok(RoomCollabMode::Discuss)
            }
            "parallel_dev" | "parallel" | "concurrent" => Ok(RoomCollabMode::ParallelDev),
            "sequential_dev" | "sequential" | "relay" | "serial" => {
                Ok(RoomCollabMode::SequentialDev)
            }
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown collaboration mode `{other}` (expected: auto, discuss, parallel_dev, sequential_dev)"
            ))),
        }
    }
}

impl RoomEditMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomEditMode::Isolated => "isolated",
            RoomEditMode::Direct => "direct",
        }
    }
}

impl fmt::Display for RoomEditMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoomEditMode {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "isolated" | "branch" | "worktree" => Ok(RoomEditMode::Isolated),
            "direct" | "inplace" => Ok(RoomEditMode::Direct),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown room edit mode `{other}` (expected: isolated, direct)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoomSender {
    User,
    Vendor(Vendor),
    System,
}

impl RoomSender {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomSender::User => "user",
            RoomSender::Vendor(v) => v.as_str(),
            RoomSender::System => "system",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            RoomSender::User => "用户",
            RoomSender::Vendor(Vendor::Claude) => "Claude",
            RoomSender::Vendor(Vendor::Codex) => "Codex",
            RoomSender::Vendor(Vendor::Agy) => "Antigravity",
            RoomSender::System => "系统",
        }
    }

    pub fn as_vendor(&self) -> Option<Vendor> {
        match self {
            RoomSender::Vendor(v) => Some(*v),
            _ => None,
        }
    }
}

impl fmt::Display for RoomSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoomSender {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(RoomSender::User),
            "system" => Ok(RoomSender::System),
            "claude" => Ok(RoomSender::Vendor(Vendor::Claude)),
            "codex" => Ok(RoomSender::Vendor(Vendor::Codex)),
            "agy" | "antigravity" => Ok(RoomSender::Vendor(Vendor::Agy)),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown room sender `{other}`"
            ))),
        }
    }
}

impl Serialize for RoomSender {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for RoomSender {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        RoomSender::from_str(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomMessageStatus {
    Queued,
    Streaming,
    #[default]
    Done,
    Cancelled,
    Error,
}

impl RoomMessageStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomMessageStatus::Queued => "queued",
            RoomMessageStatus::Streaming => "streaming",
            RoomMessageStatus::Done => "done",
            RoomMessageStatus::Cancelled => "cancelled",
            RoomMessageStatus::Error => "error",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, RoomMessageStatus::Queued | RoomMessageStatus::Streaming)
    }
}

impl fmt::Display for RoomMessageStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoomMessageStatus {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "queued" => Ok(RoomMessageStatus::Queued),
            "streaming" => Ok(RoomMessageStatus::Streaming),
            "done" => Ok(RoomMessageStatus::Done),
            "cancelled" => Ok(RoomMessageStatus::Cancelled),
            "error" => Ok(RoomMessageStatus::Error),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown room message status `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoomTurnMode {
    #[default]
    Readonly,
    Write,
}

impl RoomTurnMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomTurnMode::Readonly => "readonly",
            RoomTurnMode::Write => "write",
        }
    }
}

impl fmt::Display for RoomTurnMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoomTurnMode {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "readonly" | "read" | "discuss" => Ok(RoomTurnMode::Readonly),
            "write" | "edit" | "code" => Ok(RoomTurnMode::Write),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown room turn mode `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomRecord {
    pub room_id: String,
    pub title: String,
    /// Empty string means a pure-discussion room not bound to any local git repository.
    pub repo_path: String,
    pub base_branch: String,
    pub edit_mode: RoomEditMode,
    pub auto_chat_enabled: bool,
    pub auto_chat_max_rounds: u8,
    pub write_lock_sticky: bool,
    pub archived: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_message_at: String,
    #[serde(default)]
    pub message_count: i64,
    #[serde(default)]
    pub last_message_preview: String,
    #[serde(default)]
    pub active_run_count: usize,
    #[serde(default)]
    pub auto_chat_round: u8,
    /// Optional per-room custom instructions appended to the L1 system protocol.
    #[serde(default)]
    pub custom_system_prompt: String,
    /// True when `title` is still an auto/placeholder name eligible for first-message auto-titling.
    #[serde(default)]
    pub title_is_default: bool,
    /// Runtime workspace status: true when `repo_path` points to a Git repository.
    #[serde(default)]
    pub is_git_repo: bool,
    /// Runtime workspace status: true when `repo_path` is a Git repo with at least one commit (`HEAD`).
    #[serde(default)]
    pub has_git_head: bool,
    /// Collaboration mode (`auto`, `discuss`, `parallel_dev`, `sequential_dev`).
    #[serde(default)]
    pub collab_mode: RoomCollabMode,
}

impl RoomRecord {
    /// True when this room can run isolated Git worktree branches (Git repo with a valid HEAD commit).
    pub fn supports_isolated_git(&self) -> bool {
        !self.repo_path.is_empty() && self.is_git_repo && self.has_git_head
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMemberRecord {
    pub room_id: String,
    pub vendor: Vendor,
    pub enabled: bool,
    pub native_session_id: String,
    pub session_cwd: String,
    pub branch_name: String,
    pub last_seen_msg_id: i64,
    /// Monotonic per-room `display_seq` watermark up to which this member's native session has
    /// already received committed room messages.
    #[serde(default)]
    pub last_seen_display_seq: i64,
    pub model: String,
    pub effort: String,
    pub total_input_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_output_tokens: i64,
    pub updated_at: String,
    /// Context-window occupancy of the last LLM request of the latest completed turn.
    #[serde(default)]
    pub last_turn_context_tokens: u64,
    /// Number of completed turns in the current native session.
    #[serde(default)]
    pub turn_count: u64,
    /// Compact JSON `RoomStateFingerprint` last delivered to this member's native session.
    #[serde(default)]
    pub last_state_fingerprint: String,
    #[serde(default)]
    pub last_active_at: Option<String>,
    /// Frozen L1 system prompt captured when `native_session_id` was created, reused verbatim
    /// across resumed turns so `--append-system-prompt` never drifts mid-session.
    #[serde(default)]
    pub frozen_system_prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomStepRecord {
    pub id: i64,
    pub msg_id: i64,
    pub step_no: i64,
    pub kind: String,
    pub label: String,
    pub detail: String,
    pub ts: String,
}

/// Structured chat-card payload attached to a room message when code edits, safety blocks,
/// test runs, or read-only boundary violations occur.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomAttachment {
    /// `"code_change"` | `"safety_blocked"` | `"readonly_violation"`
    pub kind: String,
    pub edit_mode: RoomEditMode,
    #[serde(default)]
    pub repo_path: String,
    #[serde(default)]
    pub base_branch: String,
    #[serde(default)]
    pub branch_name: String,
    #[serde(default)]
    pub commit_sha: String,
    /// Isolated cards: the branch tip right before this turn, so the card's diff and actions
    /// cover this turn only (`turn_base_sha..commit_sha`). Empty on cards made before 2026-12-13.
    #[serde(default)]
    pub turn_base_sha: String,
    #[serde(default)]
    pub diff_path: String,
    #[serde(default)]
    pub direct_snapshot_path: String,
    /// Direct cards made with the "report only" setting: commits that landed during the turn
    /// and were left in place (`from..to`, short SHAs). Reverting the card undoes them too.
    #[serde(default)]
    pub direct_commit_range: String,
    #[serde(default)]
    pub reverted: bool,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub merge_commit: String,
    #[serde(default)]
    pub total_files: usize,
    #[serde(default)]
    pub total_additions: usize,
    #[serde(default)]
    pub total_deletions: usize,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub diff_stat: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub hard_blocks: Vec<String>,
    #[serde(default)]
    pub blocked_patch_path: String,
    #[serde(default)]
    pub unblocked_action: String,
    #[serde(default)]
    pub test_exit_code: Option<i32>,
    #[serde(default)]
    pub test_output: String,
    #[serde(default)]
    pub summary: String,
    /// Outcome of the user's acceptance rules after this change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<crate::acceptance::AcceptanceReport>,
    /// `kind == "task"`: the background task this card stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<crate::rooms::tasks::RoomTaskInfo>,
}

/// User-attached raster image stored under `<PARLEY_HOME>/data/rooms/<room_id>/attachments/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomImageAttachment {
    /// Stable UUID (v4 simple hex) identifying this attachment.
    pub id: String,
    /// Sanitized original display filename (never a directory path).
    pub filename: String,
    /// Relative path under `cfg.room_data_dir(room_id)`, always `"attachments/<id>.<ext>"`.
    pub rel_path: String,
    /// Canonical MIME type: `"image/png"`, `"image/jpeg"`, `"image/gif"`, or `"image/webp"`.
    pub mime_type: String,
    /// Stored file size in bytes.
    pub size_bytes: u64,
    /// Pixel width decoded from image header, if available.
    #[serde(default)]
    pub width: Option<u32>,
    /// Pixel height decoded from image header, if available.
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMessageRecord {
    pub msg_id: i64,
    /// Monotonic per-room committed display order (`Some(seq)` for User/System and finalized
    /// Agent messages; `None` while an Agent turn is still `Queued` or `Streaming`).
    #[serde(default)]
    pub display_seq: Option<i64>,
    pub room_id: String,
    pub sender: RoomSender,
    pub status: RoomMessageStatus,
    pub mode: RoomTurnMode,
    pub content_md: String,
    pub mentions: Vec<Vendor>,
    pub reply_to_msg_id: Option<i64>,
    pub auto_round: u8,
    pub attachment: Option<RoomAttachment>,
    #[serde(default)]
    pub images: Vec<RoomImageAttachment>,
    #[serde(default)]
    pub steps: Vec<RoomStepRecord>,
    pub duration_sec: f64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub error: String,
    pub created_at: String,
    pub finished_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomDetail {
    pub room: RoomRecord,
    pub members: Vec<RoomMemberRecord>,
    pub messages: Vec<RoomMessageRecord>,
}

// --- Requests & Responses ---

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateRoomRequest {
    #[serde(default)]
    pub title: String,
    /// Optional local git repository path; omit or empty for pure-discussion room.
    #[serde(default)]
    pub repo_path: String,
    #[serde(default)]
    pub base_branch: String,
    #[serde(default)]
    pub edit_mode: RoomEditMode,
    /// Enabled vendors; empty defaults to all three `[Claude, Codex, Agy]`.
    #[serde(default)]
    pub members: Vec<Vendor>,
    #[serde(default)]
    pub auto_chat_enabled: bool,
    #[serde(default)]
    pub auto_chat_max_rounds: Option<u8>,
    #[serde(default)]
    pub write_lock_sticky: bool,
    #[serde(default)]
    pub custom_system_prompt: Option<String>,
    #[serde(default)]
    pub collab_mode: Option<RoomCollabMode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateRoomRequest {
    pub title: Option<String>,
    /// Set to `Some("")` to detach repository and turn into pure discussion, or `Some(path)` to bind.
    pub repo_path: Option<String>,
    pub base_branch: Option<String>,
    pub edit_mode: Option<RoomEditMode>,
    pub auto_chat_enabled: Option<bool>,
    pub auto_chat_max_rounds: Option<u8>,
    pub write_lock_sticky: Option<bool>,
    pub archived: Option<bool>,
    /// `Some("")` clears the room's custom system prompt.
    #[serde(default)]
    pub custom_system_prompt: Option<String>,
    #[serde(default)]
    pub collab_mode: Option<RoomCollabMode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateRoomMemberRequest {
    pub enabled: Option<bool>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendRoomMessageRequest {
    pub room_id: String,
    pub text: String,
    /// Explicit target vendors (e.g. quick "Ask Codex to review" button).
    /// When empty: parses `@mentions` in `text`; if none present, targets ALL enabled members in parallel.
    #[serde(default)]
    pub targets: Vec<Vendor>,
    /// Opt-in write permission for this user turn (default `false` = read-only discussion).
    #[serde(default)]
    pub allow_write: bool,
    #[serde(default)]
    pub reply_to_msg_id: Option<i64>,
    #[serde(default)]
    pub files: Vec<String>,
    /// Optional local image paths to validate, copy into room attachments storage, and attach to this user message.
    #[serde(default)]
    pub images: Vec<String>,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
    /// Explicit collaboration mode override for this turn (`auto` | `discuss` | `parallel_dev` | `sequential_dev`).
    /// When `None`, falls back to legacy `allow_write` semantics for backward compatibility.
    #[serde(default)]
    pub collab_mode: Option<RoomCollabMode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRoomMessageResult {
    pub room_id: String,
    pub user_message: RoomMessageRecord,
    pub triggered_messages: Vec<RoomMessageRecord>,
    pub targets: Vec<Vendor>,
    pub mode: RoomTurnMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomWaitRequest {
    pub room_id: String,
    #[serde(default)]
    pub timeout_sec: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomWaitResult {
    pub room_id: String,
    pub settled: bool,
    pub timed_out: bool,
    pub active_run_count: usize,
    pub latest_messages: Vec<RoomMessageRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomMergeRequest {
    #[serde(default = "default_true")]
    pub no_ff: bool,
    #[serde(default = "default_true")]
    pub delete_branch: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomResetResult {
    pub room_id: String,
    pub cleanups: Vec<CleanupResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomRevertResult {
    pub room_id: String,
    pub msg_id: i64,
    pub reverted: bool,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    /// Files modified after this turn finished; when non-empty and `force == false`,
    /// revert is aborted (`reverted == false`) so newer edits are never silently overwritten.
    #[serde(default)]
    pub conflict_files: Vec<String>,
    pub warnings: Vec<String>,
}

/// Result of discarding an isolated change card: the member's branch is moved back to before
/// that turn (or deleted when nothing is left on it), and this card plus the member's later
/// turns stacked on it are marked discarded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomDiscardResult {
    pub room_id: String,
    pub msg_id: i64,
    pub branch_name: String,
    /// The branch no longer exists (nothing of the member's work was left on it).
    pub branch_deleted: bool,
    /// Where the branch points now (empty when deleted or untouched).
    pub branch_tip: String,
    /// Cards marked discarded: this one first, then later turns that were stacked on it.
    pub discarded_msg_ids: Vec<i64>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomDeleteResult {
    pub room_id: String,
    pub deleted: bool,
    pub cleanups: Vec<CleanupResult>,
    #[serde(default)]
    pub deleted_branches: Vec<String>,
    #[serde(default)]
    pub pruned_events: usize,
}

/// Result of compacting (or rolling over) a single room member's native session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactMemberResult {
    pub room_id: String,
    pub vendor: Vendor,
    /// `"native_compact"` | `"rollover"` | `"noop"`
    pub mode: String,
    pub previous_session_id: Option<String>,
    pub cleared_context_tokens: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomGcRequest {
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_true")]
    pub prune_events: bool,
    #[serde(default = "default_true")]
    pub prune_spills: bool,
    #[serde(default = "default_true")]
    pub prune_orphan_branches: bool,
    #[serde(default = "default_true")]
    pub prune_orphan_sessions: bool,
}

impl Default for RoomGcRequest {
    fn default() -> Self {
        Self {
            dry_run: false,
            prune_events: true,
            prune_spills: true,
            prune_orphan_branches: true,
            prune_orphan_sessions: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomGcReport {
    pub dry_run: bool,
    pub pruned_events: usize,
    pub pruned_spill_files: usize,
    pub deleted_branches: Vec<String>,
    pub cleaned_orphan_dirs: Vec<String>,
    pub warnings: Vec<String>,
}

/// Result of soft-clearing native context (`/clear`) with a visible timeline divider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomClearResult {
    pub room_id: String,
    pub vendor: Option<Vendor>,
    pub divider_message: RoomMessageRecord,
    pub cleanups: Vec<CleanupResult>,
}

/// Result of compacting native context (`/compact`) with a visible timeline divider while keeping
/// prior room history available for the next turn's budgeted recovery handoff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomCompactResult {
    pub room_id: String,
    pub vendor: Option<Vendor>,
    /// `None` when nothing was compacted (stopped, no session, member busy): no divider then.
    pub divider_message: Option<RoomMessageRecord>,
    pub results: Vec<CompactMemberResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkRoomRequest {
    pub source_room_id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Optional upper bound message ID (inclusive) to carry from the source room.
    #[serde(default)]
    pub up_to_msg_id: Option<i64>,
    #[serde(default = "default_true")]
    pub include_summary: bool,
    #[serde(default)]
    pub edit_mode: Option<RoomEditMode>,
    #[serde(default)]
    pub members: Option<Vec<Vendor>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkRoomResult {
    pub source_room_id: String,
    pub room: RoomRecord,
    pub members: Vec<RoomMemberRecord>,
    pub seed_message: Option<RoomMessageRecord>,
    pub carried_message_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadRoomFileRequest {
    pub room_id: String,
    pub rel_path: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomFilePreview {
    pub room_id: String,
    pub rel_path: String,
    pub abs_path: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub truncated: bool,
    pub size_bytes: u64,
    pub content: String,
    /// Optional 1-based target line parsed from `:line` / `#L<n>` references.
    #[serde(default)]
    pub focus_line: Option<usize>,
    /// What to show (see `rooms::files`); `content` is empty unless it is text.
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMessageScope {
    /// Delete only the target `msg_id`.
    #[default]
    Single,
    /// When targeting a user message, delete it and all descendant replies chaining `reply_to_msg_id` back to it.
    Turn,
    /// Rewind/withdraw from this message onward: delete this message and every subsequent message in the room.
    FromHere,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteRoomMessageRequest {
    pub room_id: String,
    pub msg_id: i64,
    #[serde(default)]
    pub scope: DeleteMessageScope,
    #[serde(default)]
    pub allow_unsettled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteRoomMessageResult {
    pub room_id: String,
    pub deleted_msg_ids: Vec<i64>,
    /// Members whose warm native sessions covered a deleted message and were reset so their
    /// next turn starts fresh from the surviving room transcript.
    #[serde(default)]
    pub stale_session_vendors: Vec<Vendor>,
    /// Message IDs whose unsettled code edits were automatically reverted/discarded during rewind.
    #[serde(default)]
    pub reverted_msg_ids: Vec<i64>,
    /// Original user prompt text when rewinding/withdrawing a user message (convenient to restore into composer).
    #[serde(default)]
    pub restored_text: String,
    /// Staged temporary copies of the withdrawn user message's image attachments when rewinding,
    /// so the UI can restore them into the composer before the room attachments are deleted.
    #[serde(default)]
    pub restored_images: Vec<StagedImage>,
    pub room: RoomRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMessageWindow {
    pub room_id: String,
    #[serde(default)]
    pub target_msg_id: Option<i64>,
    pub messages: Vec<RoomMessageRecord>,
    pub has_older: bool,
    pub has_newer: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomSearchRequest {
    pub query: String,
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSearchHit {
    pub room_id: String,
    pub room_title: String,
    pub msg_id: i64,
    pub sender: RoomSender,
    pub status: RoomMessageStatus,
    pub snippet: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomSearchResult {
    pub query: String,
    pub total: usize,
    pub hits: Vec<RoomSearchHit>,
}
