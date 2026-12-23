//! Multi-AI group chat room engine, incremental cache-preserving sync, and auto-chat orchestrator.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{
    Mutex as AsyncMutex, Notify, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore,
};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::arbiter::{
    EntryAction, EntrySnapshot, HandoffAction, HandoffSnapshot, InflightAction,
    InflightTurnSummary, RecentMessageSummary, StopLossSnapshot,
};
use crate::config::{
    normalize_path, repo_config_trust, repo_slug, strip_verbatim_prefix, to_posix_string,
    ClaudeExecutionMode, ParleyConfig, RepoConfig,
};
use crate::diff_parser::parse_unified_diff;
use crate::engine::{
    build_write_extra_allowed_cmds, format_turn_timeout_error_for_engine,
    resolve_effective_req_timeout_sec, ParleyEngine,
};
use crate::error::{ParleyError, Result};
use crate::events::{parse_room_stream_line, room_stream_step_key, RoomStreamChunk};
use crate::git_ops::{
    abort_paused_git_op, branch_ahead_count_checked, branch_exists, build_seat_env_with_options,
    delete_branch_if_exists, detach_worktree_from_branch, detect_paused_git_op,
    export_dirty_worktree_patch, fast_git_workspace_status, get_branch_or_symbolic,
    get_current_branch, get_dirty_files, get_symbolic_branch, init_git_repo_with_initial_commit,
    is_ancestor, is_git_repo, list_dirty_worktree_files, list_parley_branches,
    reset_and_clean_worktree, resolve_commit, run_git, run_git_bytes, run_git_bytes_with_stdin,
    run_git_with_fallback_identity, run_git_with_stdin, validate_workspace_dir,
    worktree_fingerprint, WorktreeManager,
};
use crate::models::{
    AutoRelayCapPauseState, BrokenSlotInfo, CleanupResult, JobKind, MergePreview, MergeResult,
    PausedGitOp, RoomWorkspaceHealth, SlotRecoveryResult, StructuredDiff, UnblockAction, Vendor,
};
use crate::rooms::context::{build_recovery_handoff, HandoffInput, HandoffReason};
use crate::rooms::images::{
    cleanup_ingested_room_images, format_image_markers, ingest_room_images,
    resolve_room_image_path, stage_existing_room_attachments, MAX_ACTIVE_TURN_IMAGES,
};
use crate::rooms::models::{
    CompactMemberResult, CreateRoomRequest, DeleteMessageScope, DeleteRoomMessageRequest,
    DeleteRoomMessageResult, ForkRoomRequest, ForkRoomResult, ReadRoomFileRequest, RoomAttachment,
    RoomClearResult, RoomCollabMode, RoomCompactResult, RoomDeleteResult, RoomDetail,
    RoomDiscardResult, RoomEditMode, RoomFilePreview, RoomImageAttachment, RoomMemberRecord,
    RoomMergeRequest, RoomMessageRecord, RoomMessageStatus, RoomMessageWindow, RoomRecord,
    RoomResetResult, RoomRevertResult, RoomSearchRequest, RoomSearchResult, RoomSender,
    RoomStepRecord, RoomTurnMode, RoomWaitRequest, RoomWaitResult, SendRoomMessageRequest,
    SendRoomMessageResult, UpdateRoomMemberRequest, UpdateRoomRequest,
};
use crate::rooms::prompt::{
    blank_markdown_non_prose, build_room_turn_prompt_v2, contains_choice_block, ends_relay,
    resolve_auto_chat_targets, resolve_user_targets, RoomStateFingerprint, RoomTurnPromptV2Input,
};
use crate::rooms::subagents::{subagent_dir, SubagentBoard};
use crate::rooms::tasks::{remove_task_dir, TaskOrigin};
use crate::rooms::storage::{
    clear_ro_overlay_marker, recover_marked_ro_overlay_worktree, write_ro_overlay_marker,
    NewRoomMessage, NewRoomRecord, RoomMemberUpdateFields, RoomMessageFinish, RoomUpdateFields,
};
use crate::runners::claude::cleanup_parley_room_workspace_claude_artifacts;
use crate::runners::{CompactContext, QuotaObservation, SessionErrorKind, TurnRequest, TurnResult};
use crate::safety::{
    is_protected_config_path, is_readonly_path, is_sensitive_path, readonly_undone_warning,
    scan_direct_paths, scan_secret_line, stage_scan_and_commit, SafetyVerdict, SizeLimit,
};
use crate::storage::utc_now_iso;
use crate::win_job::{
    run_process_in_job, ActivityWatch, ProcessCommand, ProcessResult, RunProcessOptions,
};

/// Claude sessions at least this large are compacted while idle, and rolled over instead of being
/// resumed once their prompt cache has expired.
pub const CLAUDE_IDLE_COMPACT_MIN_TOKENS: u64 = 100_000;
/// Native Claude Code compacts an idle session 53-55 minutes after its last request, just before
/// the 1-hour prompt cache expires (seen in the user's own transcripts, 12-14). Parley does the
/// same when a member's last activity falls inside this window.
pub const CLAUDE_IDLE_COMPACT_FROM_MIN: i64 = 50;
pub const CLAUDE_IDLE_COMPACT_UNTIL_MIN: i64 = 58;
/// Lifetime of Claude Code's prompt cache; resuming a session idle longer than this rewrites its
/// whole context into the cache.
pub const CLAUDE_CACHE_TTL_MIN: i64 = 60;
/// Auto-relay stops handing turns to Claude once its five-hour quota reaches this share (user, 12-14).
pub const AUTO_CHAT_CLAUDE_QUOTA_BRAKE: f64 = 0.90;
/// Maximum number of local `Claude` + `Codex` worker processes allowed to execute concurrently
/// per engine (shared across all rooms, turns, jobs, and compactions). Combined with the
/// dedicated 1-slot arbiter gate, total concurrent `Claude + Codex` processes stay strictly `<= 4`.
/// `Vendor::Agy` is unconstrained so native Antigravity subagents run freely.
pub const MAX_CONCURRENT_RESTRICTED_WORKERS: usize = 3;
/// Backward-compatible alias for [`MAX_CONCURRENT_RESTRICTED_WORKERS`].
pub const MAX_CONCURRENT_CLAUDE_EXECUTIONS: usize = MAX_CONCURRENT_RESTRICTED_WORKERS;

/// True for vendors subject to the shared 3-worker execution semaphore (`Claude` and `Codex`).
/// `Vendor::Agy` is never gated by this semaphore.
pub const fn is_restricted_concurrency_vendor(vendor: Vendor) -> bool {
    matches!(vendor, Vendor::Claude | Vendor::Codex)
}

/// Minutes since the member's native session was last used, if known.
pub(crate) fn member_idle_minutes(
    m: &RoomMemberRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<i64> {
    let ts = m
        .last_active_at
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(m.updated_at.as_str());
    crate::engine::parse_iso_utc(ts.trim()).map(|t| (now - t).num_minutes())
}

/// True when a Claude member's session should be compacted now because it has sat idle almost as
/// long as its prompt cache lives (the cache is still warm, so compaction is cheap).
pub(crate) fn claude_needs_idle_compact(
    m: &RoomMemberRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    m.vendor == Vendor::Claude
        && m.enabled
        && !m.native_session_id.is_empty()
        && m.last_turn_context_tokens >= CLAUDE_IDLE_COMPACT_MIN_TOKENS
        && member_idle_minutes(m, now).is_some_and(|mins| {
            (CLAUDE_IDLE_COMPACT_FROM_MIN..CLAUDE_IDLE_COMPACT_UNTIL_MIN).contains(&mins)
        })
}

/// Identifies one idle period of a member's session for the idle-compaction sweep.
fn idle_attempt_key(m: &RoomMemberRecord) -> String {
    format!(
        "{}@{}",
        m.native_session_id,
        m.last_active_at.as_deref().unwrap_or(m.updated_at.as_str())
    )
}

/// True when the latest Claude quota reading says auto-relay must not hand Claude another turn.
pub(crate) fn claude_quota_brake_engaged(q: Option<QuotaObservation>, now_unix: u64) -> bool {
    q.is_some_and(|q| q.still_current(now_unix) && q.five_hour_end >= AUTO_CHAT_CLAUDE_QUOTA_BRAKE)
}

/// A compaction registered in `RoomControl::active_cancels` under a reserved negative id, so it
/// can be cancelled like a reply; unregistered on drop (also when the awaiting task is aborted).
struct CompactionRun {
    ctrl: Arc<RoomControl>,
    id: i64,
    flag: Arc<AtomicBool>,
}

impl CompactionRun {
    fn register(ctrl: Arc<RoomControl>, vendor: Vendor) -> Self {
        let id = i64::MIN + vendor_epoch_idx(vendor) as i64;
        let flag = ctrl.get_or_register_cancel(id, vendor);
        Self { ctrl, id, flag }
    }
}

impl Drop for CompactionRun {
    fn drop(&mut self) {
        // When the awaiting task is aborted (shutdown), the blocking compaction keeps running;
        // raising the flag makes the runner kill claude.exe instead of letting it finish.
        self.flag.store(true, Ordering::SeqCst);
        self.ctrl.unregister_cancel(self.id);
    }
}

fn vendor_epoch_idx(vendor: Vendor) -> usize {
    match vendor {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Agy => 2,
    }
}

/// Live metadata for an in-flight room turn, used to build `EntrySnapshot` / `StopLossSnapshot`.
#[derive(Debug, Clone)]
pub(crate) struct ActiveTurnMeta {
    pub vendor: Vendor,
    pub msg_id: i64,
    pub mode: RoomTurnMode,
    pub started_at: Instant,
    pub prompt_excerpt: String,
    pub streamed_buf: Option<Arc<Mutex<String>>>,
}

/// Mode-aware async lock for a shared working directory (Direct Git repo or plain folder):
/// - `ReadShared`: multiple read-only turns share concurrently; mutually excludes both
///   `ParallelWriteShared` and `ExclusiveWrite` (so a read-only baseline/revert never collides
///   with or deletes files written by a concurrent `ParallelDev` writer).
/// - `ParallelWriteShared`: multiple `ParallelDev` writers share concurrently; mutually excludes
///   both `ReadShared` and `ExclusiveWrite`.
/// - `ExclusiveWrite`: exclusive access for serial write turns, merges, reverts, and git aborts;
///   mutually excludes all other modes.
///
/// 100% cancel-safe: dropping an in-flight `acquire()` future always cleans up `waiting_exclusive`
/// and wakes waiting tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderLockMode {
    ReadShared,
    ParallelWriteShared,
    ExclusiveWrite,
}

#[derive(Default)]
struct FolderLockState {
    readers: usize,
    parallel_writers: usize,
    exclusive: bool,
    waiting_exclusive: usize,
}

pub(crate) struct FolderAccessLock {
    state: Mutex<FolderLockState>,
    notify: Notify,
}

pub(crate) struct FolderAccessGuard {
    lock: Arc<FolderAccessLock>,
    mode: FolderLockMode,
}

impl Drop for FolderAccessGuard {
    fn drop(&mut self) {
        let should_wake = {
            let mut st = self.lock.state.lock().expect("folder lock state");
            match self.mode {
                FolderLockMode::ReadShared => {
                    st.readers = st.readers.saturating_sub(1);
                    st.readers == 0
                }
                FolderLockMode::ParallelWriteShared => {
                    st.parallel_writers = st.parallel_writers.saturating_sub(1);
                    st.parallel_writers == 0
                }
                FolderLockMode::ExclusiveWrite => {
                    st.exclusive = false;
                    true
                }
            }
        };
        if should_wake {
            self.lock.notify.notify_waiters();
        }
    }
}

impl FolderAccessLock {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FolderLockState::default()),
            notify: Notify::new(),
        }
    }

    fn can_grant_locked(st: &FolderLockState, mode: FolderLockMode) -> bool {
        match mode {
            FolderLockMode::ReadShared => {
                !st.exclusive && st.parallel_writers == 0 && st.waiting_exclusive == 0
            }
            FolderLockMode::ParallelWriteShared => {
                !st.exclusive && st.readers == 0 && st.waiting_exclusive == 0
            }
            FolderLockMode::ExclusiveWrite => {
                !st.exclusive && st.readers == 0 && st.parallel_writers == 0
            }
        }
    }

    pub fn try_acquire(self: &Arc<Self>, mode: FolderLockMode) -> Option<FolderAccessGuard> {
        let mut st = self.state.lock().expect("folder lock state");
        if !Self::can_grant_locked(&st, mode) {
            return None;
        }
        match mode {
            FolderLockMode::ReadShared => st.readers += 1,
            FolderLockMode::ParallelWriteShared => st.parallel_writers += 1,
            FolderLockMode::ExclusiveWrite => st.exclusive = true,
        }
        Some(FolderAccessGuard {
            lock: self.clone(),
            mode,
        })
    }

    pub async fn acquire(self: &Arc<Self>, mode: FolderLockMode) -> FolderAccessGuard {
        if let Some(guard) = self.try_acquire(mode) {
            return guard;
        }
        struct ExclusiveWaitGuard {
            lock: Arc<FolderAccessLock>,
            armed: bool,
        }
        impl Drop for ExclusiveWaitGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.armed = false;
                    let wake = {
                        let mut st = self.lock.state.lock().expect("folder lock state");
                        st.waiting_exclusive = st.waiting_exclusive.saturating_sub(1);
                        st.waiting_exclusive == 0
                    };
                    if wake {
                        self.lock.notify.notify_waiters();
                    }
                }
            }
        }

        let mut excl_wait = if mode == FolderLockMode::ExclusiveWrite {
            let mut st = self.state.lock().expect("folder lock state");
            st.waiting_exclusive += 1;
            Some(ExclusiveWaitGuard {
                lock: self.clone(),
                armed: true,
            })
        } else {
            None
        };

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut st = self.state.lock().expect("folder lock state");
                if Self::can_grant_locked(&st, mode) {
                    match mode {
                        FolderLockMode::ReadShared => st.readers += 1,
                        FolderLockMode::ParallelWriteShared => st.parallel_writers += 1,
                        FolderLockMode::ExclusiveWrite => {
                            st.exclusive = true;
                            if let Some(ref mut g) = excl_wait {
                                g.armed = false;
                                st.waiting_exclusive = st.waiting_exclusive.saturating_sub(1);
                            }
                        }
                    }
                    return FolderAccessGuard {
                        lock: self.clone(),
                        mode,
                    };
                }
            }
            notified.await;
        }
    }

    pub async fn acquire_cancellable(
        self: &Arc<Self>,
        mode: FolderLockMode,
        cancel: &AtomicBool,
    ) -> Result<FolderAccessGuard> {
        if cancel.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }
        if let Some(guard) = self.try_acquire(mode) {
            return Ok(guard);
        }
        let fut = self.acquire(mode);
        tokio::pin!(fut);
        loop {
            tokio::select! {
                biased;
                guard = &mut fut => {
                    if cancel.load(Ordering::SeqCst) {
                        drop(guard);
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                    return Ok(guard);
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                }
            }
        }
    }
}

/// Per-room runtime coordinator for cancellation, auto-chat generations, and active turn tracking.
pub(crate) struct RoomControl {
    pub generation: AtomicU64,
    pub active_orchestrations: AtomicUsize,
    pub auto_chat_round: AtomicU8,
    /// Active per-message cancel entries: `(vendor, cancel_flag, committing_terminal)`.
    /// Once a turn enters `try_begin_commit_done`, `committing_terminal = true` prevents any late
    /// `CancelAndRestart` or `decide_stop_loss` from attaching a cancel step to a `Done` card.
    pub active_cancels: Mutex<HashMap<i64, (Vendor, Arc<AtomicBool>, bool)>>,
    pub active_turn_meta: Mutex<HashMap<i64, ActiveTurnMeta>>,
    /// Serializes per-room async `decide_entry` routing so concurrent sends never race out of order.
    pub entry_route_lock: Arc<AsyncMutex<()>>,
    /// Active in-flight `decide_entry` routing tasks keyed by `user_msg_id` so `stop_room`,
    /// `delete_room`, and `shutdown_rooms` cancel routing immediately and report active count >= 1.
    pub active_entry_routes: Mutex<HashMap<i64, Arc<AtomicBool>>>,
    pub tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Stop fence: replies with `msg_id <= stopped_through_msg_id` never enqueue auto-chat.
    pub stopped_through_msg_id: AtomicI64,
    /// One-shot handoff reasons for members whose native session was reset out-of-band
    /// (e.g. manual compaction rollover); consumed by that member's next fresh turn.
    pub pending_handoffs: Mutex<HashMap<Vendor, HandoffReason>>,
    /// Per-vendor epoch bumped on archive or that vendor's session reset; a turn started
    /// under an older epoch must never write its native session back (it cleans up any
    /// session it created instead), without disturbing sibling vendors.
    pub session_epochs: [AtomicU64; 3],
    /// Positive `msg_id` of the turn currently holding `room:{room_id}:{vendor}` `member_lock`
    /// (0 when idle), used to surface clear `等待 <Vendor> 完成上一轮 #<prev_msg_id>...` steps.
    pub running_member_msg_ids: [AtomicI64; 3],
    /// Guard set during `delete_room` so concurrent sends/retries/updates cannot race DB/dir cleanup.
    pub deleting: AtomicBool,
    /// Active serial-batch leg mapping: maps each leg's `msg_id` to all subsequent `(vendor, msg_id)`
    /// legs in the same serial batch so `CancelAndRestart` on Leg 1 also cancels queued Leg 2+.
    pub serial_batch_legs: Mutex<HashMap<i64, Vec<(Vendor, i64)>>>,
}

impl RoomControl {
    pub fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            active_orchestrations: AtomicUsize::new(0),
            auto_chat_round: AtomicU8::new(0),
            active_cancels: Mutex::new(HashMap::new()),
            active_turn_meta: Mutex::new(HashMap::new()),
            entry_route_lock: Arc::new(AsyncMutex::new(())),
            active_entry_routes: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
            stopped_through_msg_id: AtomicI64::new(0),
            pending_handoffs: Mutex::new(HashMap::new()),
            session_epochs: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            running_member_msg_ids: [AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)],
            deleting: AtomicBool::new(false),
            serial_batch_legs: Mutex::new(HashMap::new()),
        }
    }

    pub fn register_serial_batch(&self, batch_pairs: &[(Vendor, i64)]) {
        if batch_pairs.len() <= 1 {
            return;
        }
        let mut map = self
            .serial_batch_legs
            .lock()
            .expect("serial_batch_legs lock");
        for (idx, &(_, mid)) in batch_pairs.iter().enumerate() {
            let tail = batch_pairs[idx + 1..].to_vec();
            if !tail.is_empty() {
                map.insert(mid, tail);
            }
        }
    }

    pub fn unregister_serial_batch(&self, batch_pairs: &[(Vendor, i64)]) {
        let mut map = self
            .serial_batch_legs
            .lock()
            .expect("serial_batch_legs lock");
        for &(_, mid) in batch_pairs {
            map.remove(&mid);
        }
    }

    pub fn subsequent_serial_legs(&self, active_msg_id: i64) -> Vec<(Vendor, i64)> {
        self.serial_batch_legs
            .lock()
            .expect("serial_batch_legs lock")
            .get(&active_msg_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn register_active_turn_meta(
        &self,
        msg_id: i64,
        vendor: Vendor,
        mode: RoomTurnMode,
        prompt_excerpt: String,
    ) {
        self.active_turn_meta
            .lock()
            .expect("active_turn_meta lock")
            .insert(
                msg_id,
                ActiveTurnMeta {
                    vendor,
                    msg_id,
                    mode,
                    started_at: Instant::now(),
                    prompt_excerpt,
                    streamed_buf: None,
                },
            );
    }

    pub fn attach_turn_stream_buf(&self, msg_id: i64, buf: Arc<Mutex<String>>) {
        if let Some(meta) = self
            .active_turn_meta
            .lock()
            .expect("active_turn_meta lock")
            .get_mut(&msg_id)
        {
            meta.streamed_buf = Some(buf);
        }
    }

    pub fn snapshot_active_turns(&self, exclude_msg_id: Option<i64>) -> Vec<ActiveTurnMeta> {
        let mut out: Vec<ActiveTurnMeta> = self
            .active_turn_meta
            .lock()
            .expect("active_turn_meta lock")
            .values()
            .filter(|m| m.msg_id > 0 && Some(m.msg_id) != exclude_msg_id)
            .cloned()
            .collect();
        out.sort_by_key(|m| m.msg_id);
        out
    }

    pub fn running_member_msg_id(&self, vendor: Vendor) -> Option<i64> {
        let id = self.running_member_msg_ids[vendor_epoch_idx(vendor)].load(Ordering::SeqCst);
        (id > 0).then_some(id)
    }

    pub fn set_running_member_msg_id(&self, vendor: Vendor, msg_id: i64) {
        self.running_member_msg_ids[vendor_epoch_idx(vendor)].store(msg_id, Ordering::SeqCst);
    }

    pub fn clear_running_member_msg_id(&self, vendor: Vendor, msg_id: i64) {
        let _ = self.running_member_msg_ids[vendor_epoch_idx(vendor)].compare_exchange(
            msg_id,
            0,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    pub fn earliest_other_vendor_msg_id(&self, vendor: Vendor, exclude_msg_id: i64) -> Option<i64> {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .iter()
            .filter_map(|(&id, (v, _, _))| {
                if *v == vendor && id > 0 && id != exclude_msg_id {
                    Some(id)
                } else {
                    None
                }
            })
            .min()
    }

    pub fn active_vendor_msg_ids_before(&self, vendor: Vendor, before_msg_id: i64) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .active_cancels
            .lock()
            .expect("active_cancels lock")
            .iter()
            .filter_map(|(&id, (v, _, committing))| {
                if *v == vendor && id > 0 && id < before_msg_id && !*committing {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn is_deleting(&self) -> bool {
        self.deleting.load(Ordering::SeqCst)
    }

    pub fn session_epoch(&self, vendor: Vendor) -> u64 {
        self.session_epochs[vendor_epoch_idx(vendor)].load(Ordering::SeqCst)
    }

    pub fn bump_session_epoch(&self, vendor: Vendor) {
        self.session_epochs[vendor_epoch_idx(vendor)].fetch_add(1, Ordering::SeqCst);
    }

    pub fn bump_all_session_epochs(&self) {
        for epoch in &self.session_epochs {
            epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn stopped_through(&self) -> i64 {
        self.stopped_through_msg_id.load(Ordering::SeqCst)
    }

    fn raise_stop_fence(&self, msg_id: i64) {
        self.stopped_through_msg_id.fetch_max(msg_id, Ordering::SeqCst);
    }

    fn set_pending_handoff(&self, vendor: Vendor, reason: HandoffReason) {
        self.pending_handoffs
            .lock()
            .expect("pending_handoffs lock")
            .insert(vendor, reason);
    }

    fn take_pending_handoff(&self, vendor: Vendor) -> Option<HandoffReason> {
        self.pending_handoffs
            .lock()
            .expect("pending_handoffs lock")
            .remove(&vendor)
    }

    pub fn active_run_count(&self) -> usize {
        let msg_runs = self
            .active_cancels
            .lock()
            .expect("active_cancels lock")
            .len();
        let entry_routes = self
            .active_entry_routes
            .lock()
            .expect("active_entry_routes lock")
            .len();
        msg_runs + entry_routes
    }

    pub fn has_active_vendor_run(&self, vendor: Vendor) -> bool {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .values()
            .any(|(v, _, _)| *v == vendor)
    }

    pub fn has_active_entry_route(&self) -> bool {
        !self
            .active_entry_routes
            .lock()
            .expect("active_entry_routes lock")
            .is_empty()
    }

    pub fn register_entry_route(&self, user_msg_id: i64) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.active_entry_routes
            .lock()
            .expect("active_entry_routes lock")
            .insert(user_msg_id, flag.clone());
        flag
    }

    pub fn unregister_entry_route(&self, user_msg_id: i64) {
        self.active_entry_routes
            .lock()
            .expect("active_entry_routes lock")
            .remove(&user_msg_id);
    }

    pub fn is_busy(&self) -> bool {
        self.active_orchestrations.load(Ordering::SeqCst) > 0 || self.active_run_count() > 0
    }

    pub fn cancel_all_runs(&self) -> usize {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.auto_chat_round.store(0, Ordering::SeqCst);
        let msg_count = {
            let flags = self.active_cancels.lock().expect("active_cancels lock");
            for (_, flag, _) in flags.values() {
                flag.store(true, Ordering::SeqCst);
            }
            flags.len()
        };
        let route_count = {
            let routes = self
                .active_entry_routes
                .lock()
                .expect("active_entry_routes lock");
            for flag in routes.values() {
                flag.store(true, Ordering::SeqCst);
            }
            routes.len()
        };
        msg_count + route_count
    }

    pub fn cancel_vendor_runs(&self, vendor: Vendor) -> usize {
        let flags = self.active_cancels.lock().expect("active_cancels lock");
        let mut count = 0usize;
        for (v, flag, _) in flags.values() {
            if *v == vendor {
                flag.store(true, Ordering::SeqCst);
                count += 1;
            }
        }
        count
    }

    pub fn cancel_message_run(&self, msg_id: i64) -> bool {
        let flags = self.active_cancels.lock().expect("active_cancels lock");
        if let Some((_, flag, _)) = flags.get(&msg_id) {
            flag.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Atomically cancel `msg_id` ONLY if it has not yet started committing a terminal status
    /// (`Done`/`Error`) and was not already cancelled. Eliminates TOCTOU between arbiter
    /// `CancelAndRestart` / `decide_stop_loss` and a sibling finishing `Done`.
    pub fn try_cancel_active_msg_run(&self, msg_id: i64) -> bool {
        let flags = self.active_cancels.lock().expect("active_cancels lock");
        if let Some((_, flag, committing)) = flags.get(&msg_id) {
            if *committing {
                return false;
            }
            !flag.swap(true, Ordering::SeqCst)
        } else {
            false
        }
    }

    /// Atomically transition a running turn into committing `Done` iff no cancel won the race.
    /// Returns `false` if a cancel flag was already set (caller must persist `Cancelled` instead).
    pub fn try_begin_commit_done(&self, msg_id: i64) -> bool {
        let mut flags = self.active_cancels.lock().expect("active_cancels lock");
        if let Some((_, flag, committing)) = flags.get_mut(&msg_id) {
            if flag.load(Ordering::SeqCst) {
                *committing = true;
                false
            } else {
                *committing = true;
                true
            }
        } else {
            true
        }
    }

    pub fn mark_committing_terminal(&self, msg_id: i64) {
        let mut flags = self.active_cancels.lock().expect("active_cancels lock");
        if let Some((_, _, committing)) = flags.get_mut(&msg_id) {
            *committing = true;
        }
    }

    pub fn has_active_msg_run(&self, msg_id: i64) -> bool {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .contains_key(&msg_id)
    }

    pub fn is_msg_cancelled(&self, msg_id: i64) -> bool {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .get(&msg_id)
            .is_some_and(|(_, flag, _)| flag.load(Ordering::SeqCst))
    }

    pub(crate) fn get_or_register_cancel(&self, msg_id: i64, vendor: Vendor) -> Arc<AtomicBool> {
        let mut flags = self.active_cancels.lock().expect("active_cancels lock");
        if let Some((_, existing, _)) = flags.get(&msg_id) {
            return existing.clone();
        }
        let flag = Arc::new(AtomicBool::new(false));
        flags.insert(msg_id, (vendor, flag.clone(), false));
        flag
    }

    fn unregister_cancel(&self, msg_id: i64) {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .remove(&msg_id);
        self.active_turn_meta
            .lock()
            .expect("active_turn_meta lock")
            .remove(&msg_id);
    }

    pub(crate) fn push_task(&self, handle: JoinHandle<()>) {
        let mut tasks = self.tasks.lock().expect("room tasks lock");
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    pub fn drain_tasks(&self) -> Vec<JoinHandle<()>> {
        let mut tasks = self.tasks.lock().expect("room tasks lock");
        std::mem::take(&mut *tasks)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirectRevertEntry {
    rel: String,
    existed_before: bool,
    was_tracked: bool,
    pre_backup_path: String,
    /// File was already dirty (modified/untracked/deleted) before the turn; never restore it
    /// from `HEAD` (that would clobber the user's own uncommitted edits).
    #[serde(default)]
    was_dirty_before: bool,
    /// Post-turn SHA-256 hex (or `"<missing>"` if deleted by this turn) used to detect
    /// subsequent user/turn edits before reverting an older turn.
    #[serde(default)]
    after_hash: Option<String>,
    /// Commit holding the pre-turn content of a file that was clean before the turn. Empty =
    /// `HEAD` (the usual case). Set when commits landed during the turn and were left in place:
    /// `HEAD` then already holds the turn's own content.
    #[serde(default)]
    before_rev: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DirectRevertManifest {
    repo_path: String,
    msg_id: i64,
    entries: Vec<DirectRevertEntry>,
    /// Commits that landed on the branch during the turn and were left in place (the
    /// "report only" setting): reverting the card moves the branch back from `commit_to` to
    /// `commit_from`, provided it still sits at `commit_to` on `commit_branch` ("" = detached).
    #[serde(default)]
    commit_from: String,
    #[serde(default)]
    commit_to: String,
    #[serde(default)]
    commit_branch: String,
    #[serde(default)]
    commit_paths: Vec<String>,
}

/// Commits that moved the branch forward during a direct write turn and were left in place.
#[derive(Debug, Clone, Default)]
struct KeptTurnCommits {
    from: String,
    to: String,
    /// Branch the turn started on ("" = detached HEAD).
    branch: String,
    paths: Vec<String>,
}

fn short_room_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("rm_{}", &hex[..8])
}

/// Return messages strictly after the latest `context_clear` divider that applies to `vendor`
/// (global dividers have empty `mentions`; single-vendor dividers list that vendor).
fn slice_after_context_clear(
    msgs: Vec<RoomMessageRecord>,
    vendor: Option<Vendor>,
) -> Vec<RoomMessageRecord> {
    let last_clear_id = msgs
        .iter()
        .rev()
        .find(|m| {
            m.sender == RoomSender::System
                && m.attachment
                    .as_ref()
                    .is_some_and(|a| a.kind == "context_clear")
                && match vendor {
                    Some(v) => m.mentions.is_empty() || m.mentions.contains(&v),
                    None => m.mentions.is_empty(),
                }
        })
        .map(|m| m.msg_id);

    let sliced = match last_clear_id {
        Some(clear_id) => msgs.into_iter().filter(|m| m.msg_id > clear_id).collect(),
        None => msgs,
    };
    // Omit visual `/compact` divider cards and arbiter decision capsules from LLM prompts while
    // preserving all history before them.
    sliced
        .into_iter()
        .filter(|m| {
            !(m.sender == RoomSender::System
                && m.attachment
                    .as_ref()
                    .is_some_and(|a| {
                        a.kind == "context_compact" || a.kind == "arbiter_decision"
                    }))
        })
        .collect()
}

pub(crate) fn is_sensitive_preview_path(rel_posix: &str) -> bool {
    let lower = rel_posix.to_ascii_lowercase();
    for seg in lower.split('/') {
        if matches!(seg, ".git" | ".ssh" | ".aws" | ".gnupg") {
            return true;
        }
    }
    let file_name = lower.rsplit('/').next().unwrap_or("");
    if file_name == ".env"
        || (file_name.starts_with(".env.")
            && !matches!(
                file_name,
                ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
            ))
    {
        return true;
    }
    if matches!(
        file_name,
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | "credentials.json"
            | "auth.json"
            | ".npmrc"
            | ".netrc"
            | ".pypirc"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "secrets.toml"
    ) {
        return true;
    }
    matches!(
        file_name.rsplit('.').next(),
        Some("pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx") if file_name.contains('.')
    )
}

/// Follows a turn's subagents; closes their list when the turn ends, however it ends.
struct SubagentWatch {
    poll: JoinHandle<()>,
    board: Arc<Mutex<SubagentBoard>>,
}

impl Drop for SubagentWatch {
    fn drop(&mut self) {
        self.poll.abort();
        if let Ok(mut board) = self.board.lock() {
            board.finish();
        }
    }
}

struct DeletingFlagGuard {
    ctrl: Arc<RoomControl>,
    armed: bool,
}

impl DeletingFlagGuard {
    fn new(ctrl: Arc<RoomControl>) -> Self {
        ctrl.deleting.store(true, Ordering::SeqCst);
        Self { ctrl, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DeletingFlagGuard {
    fn drop(&mut self) {
        if self.armed {
            self.ctrl.deleting.store(false, Ordering::SeqCst);
        }
    }
}

/// True when `title` matches a known placeholder / auto-generated default room name.
pub(crate) fn is_default_room_title(title: &str, repo_path: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return true;
    }
    if t == "新群聊"
        || t == "新的讨论"
        || t.eq_ignore_ascii_case("new discussion")
        || t.eq_ignore_ascii_case("new room")
    {
        return true;
    }
    let repo_trimmed = repo_path.trim();
    if !repo_trimmed.is_empty() {
        let repo_name = Path::new(repo_trimmed)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim();
        if !repo_name.is_empty() {
            if t == repo_name
                || t == format!("{repo_name} · 讨论")
                || t.eq_ignore_ascii_case(&format!("{repo_name} · talk"))
                || t == format!("{repo_name} - 讨论")
                || t.eq_ignore_ascii_case(&format!("{repo_name} - talk"))
            {
                return true;
            }
        }
    }
    false
}

fn strip_leading_vendor_mentions(mut s: &str) -> &str {
    const VENDORS: [&str; 7] =
        ["antigravity", "claude-code", "claude", "codex", "agy", "all", "everyone"];
    loop {
        let trimmed = s.trim_start();
        let after_at = if let Some(rest) = trimmed.strip_prefix('@') {
            rest
        } else if let Some(rest) = trimmed.strip_prefix('＠') {
            rest
        } else {
            return trimmed;
        };
        let everyone = ["所有人", "全员", "大家"].into_iter().find(|k| after_at.starts_with(k));
        let end = everyone.map(str::len).unwrap_or_else(|| {
            after_at
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(after_at.len())
        });
        let word = after_at[..end].to_ascii_lowercase();
        if everyone.is_some() || VENDORS.contains(&word.as_str()) {
            let rest = &after_at[end..];
            s = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ',' | '，' | ':' | '：' | ';' | '；' | '、')
            });
        } else {
            return trimmed;
        }
    }
}

fn strip_inline_markdown(line: &str) -> String {
    // Strip markdown links `[label](url)` -> `label`.
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_br) = line[i + 1..].find(']') {
                let label_end = i + 1 + close_br;
                if line[label_end + 1..].starts_with('(') {
                    if let Some(close_par) = line[label_end + 2..].find(')') {
                        out.push_str(&line[i + 1..label_end]);
                        i = label_end + 2 + close_par + 1;
                        continue;
                    }
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        if !matches!(ch, '`' | '*' | '~') {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

fn truncate_title_weighted(s: &str, max_units: usize) -> String {
    // ASCII char = 2 units (max 36 chars at 72 units), non-ASCII/CJK = 3 units (max 24 chars at 72 units).
    let mut units = 0usize;
    let mut cut_byte = s.len();
    let mut truncated = false;
    for (idx, ch) in s.char_indices() {
        let w = if ch.is_ascii() { 2 } else { 3 };
        if units + w > max_units {
            cut_byte = idx;
            truncated = true;
            break;
        }
        units += w;
    }
    if !truncated {
        return s.to_string();
    }
    let mut prefix = &s[..cut_byte];
    // For ASCII words, avoid cutting mid-word when a reasonable space boundary exists.
    if s[cut_byte..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        if let Some(sp) = prefix.rfind(' ') {
            if sp * 2 >= cut_byte {
                prefix = &prefix[..sp];
            }
        }
    }
    let cleaned = prefix
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | '。' | ',' | '，' | ':' | '：' | ';' | '；' | '-')
        })
        .trim();
    if cleaned.is_empty() {
        s[..cut_byte].trim().to_string()
    } else {
        format!("{cleaned}…")
    }
}

fn shorten_inline_paths_for_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for token in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        // Replace long local paths like `D:\agent\antigravity\modao-qianren-ref` with just their
        // final folder/file segment so auto-derived room titles stay readable.
        let bytes = token.as_bytes();
        let has_drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/');
        if has_drive {
            let trimmed = token.trim_end_matches(['\\', '/']);
            let leaf = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
            out.push_str(leaf);
        } else if let Some(idx) = token.find(":\\").or_else(|| token.find(":/")) {
            if idx >= 1 && token.as_bytes()[idx - 1].is_ascii_alphabetic() {
                let prefix = &token[..idx - 1];
                let path_part = token[idx - 1..].trim_end_matches(['\\', '/']);
                let leaf = path_part.rsplit(['\\', '/']).next().unwrap_or(path_part);
                out.push_str(prefix);
                if !prefix.is_empty() && !prefix.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(leaf);
            } else {
                out.push_str(token);
            }
        } else {
            out.push_str(token);
        }
    }
    out
}

/// Deterministically derive a concise room title from the first user message
/// (~24 CJK / ~36 ASCII chars), stripping `@mentions`, code fences, and markdown punctuation.
pub(crate) fn derive_room_title_from_message(text: &str) -> Option<String> {
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if in_fence {
            if trimmed.starts_with(fence_char)
                && trimmed.chars().take_while(|&c| c == fence_char).count() >= fence_len
                && trimmed.trim_start_matches(fence_char).trim().is_empty()
            {
                in_fence = false;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.chars().next().unwrap();
            fence_char = fc;
            fence_len = trimmed.chars().take_while(|&c| c == fc).count();
            in_fence = true;
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        // Strip leading blockquote / heading / list markers.
        let mut line = trimmed.trim_start_matches(|c: char| matches!(c, '>' | '#')).trim_start();
        if let Some(rest) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
        {
            line = rest.trim_start();
        }
        let cleaned_mentions = strip_leading_vendor_mentions(line);
        let stripped_md = strip_inline_markdown(cleaned_mentions);
        let shortened = shorten_inline_paths_for_title(&stripped_md);
        let collapsed = shortened
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let without_trail = collapsed
            .trim()
            .trim_end_matches(|c: char| {
                matches!(c, '。' | '.' | '？' | '?' | '！' | '!' | ':' | '：' | ',' | '，' | ';' | '；')
            })
            .trim();
        if !without_trail.is_empty() {
            return Some(truncate_title_weighted(without_trail, 72));
        }
    }
    None
}

fn message_text_with_image_markers(text: &str, images: &[RoomImageAttachment]) -> String {
    let trimmed = text.trim();
    let Some(marker) = format_image_markers(images) else {
        return trimmed.to_string();
    };
    if trimmed.is_empty() {
        marker
    } else {
        format!("{trimmed}\n{marker}")
    }
}

pub(crate) fn derive_room_title_from_message_or_images(
    text: &str,
    images: &[RoomImageAttachment],
) -> Option<String> {
    if let Some(title) = derive_room_title_from_message(text) {
        return Some(title);
    }
    let first = images.first()?;
    let stem = Path::new(&first.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&first.filename)
        .trim();
    let candidate = if stem.is_empty() {
        "Image".to_string()
    } else if images.len() > 1 {
        format!("Image: {stem} (+{})", images.len() - 1)
    } else {
        format!("Image: {stem}")
    };
    Some(truncate_title_weighted(&candidate, 72))
}

fn has_unsettled_code_card(msg: &RoomMessageRecord) -> bool {
    let Some(att) = msg.attachment.as_ref() else {
        return false;
    };
    match att.kind.as_str() {
        "code_change" => match att.edit_mode {
            RoomEditMode::Isolated => !att.merged && att.unblocked_action != "discard",
            RoomEditMode::Direct => !att.reverted && !att.direct_snapshot_path.is_empty(),
        },
        "safety_blocked" => att.unblocked_action.is_empty(),
        _ => false,
    }
}

fn percent_decode_utf8(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ParleyError::InvalidInput(
                    "Invalid percent-encoding in file:// URL".to_string(),
                ));
            }
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            let (Some(hi), Some(lo)) = (hi, lo) else {
                return Err(ParleyError::InvalidInput(
                    "Invalid hex escape in file:// URL".to_string(),
                ));
            };
            let decoded = ((hi << 4) | lo) as u8;
            if decoded == 0 {
                return Err(ParleyError::InvalidInput(
                    "NUL byte is not allowed in file preview path".to_string(),
                ));
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| ParleyError::InvalidInput("file:// URL is not valid UTF-8".to_string()))
}

fn parse_hash_line_anchor(anchor: &str) -> Option<(Option<usize>, Option<usize>, Option<usize>)> {
    // Supports `L42`, `L42-L60`, `L42-60`, `L42C5` (case-insensitive).
    let a = anchor.trim();
    let rest = a.strip_prefix('L').or_else(|| a.strip_prefix('l'))?;
    if let Some((lhs, rhs)) = rest.split_once('-') {
        let start = lhs.parse::<usize>().ok().filter(|&n| n >= 1)?;
        let rhs_clean = rhs
            .strip_prefix('L')
            .or_else(|| rhs.strip_prefix('l'))
            .unwrap_or(rhs);
        let end = rhs_clean.parse::<usize>().ok().filter(|&n| n >= 1)?;
        return Some((Some(start), Some(end.max(start)), Some(start)));
    }
    let line_part = rest
        .split_once('C')
        .or_else(|| rest.split_once('c'))
        .map(|(l, _)| l)
        .unwrap_or(rest);
    let line = line_part.parse::<usize>().ok().filter(|&n| n >= 1)?;
    Some((None, None, Some(line)))
}

fn strip_colon_line_suffix(
    path: &str,
) -> (&str, Option<usize>, Option<usize>, Option<usize>) {
    // Guard: never treat Windows drive colon (index 1) as a `:line` separator.
    let Some(last_colon) = path.rfind(':') else {
        return (path, None, None, None);
    };
    if last_colon < 2 {
        return (path, None, None, None);
    }
    let tail = &path[last_colon + 1..];
    if tail.is_empty() {
        return (path, None, None, None);
    }
    // Check `:start-end`
    if let Some((lhs, rhs)) = tail.split_once('-') {
        if !lhs.is_empty()
            && !rhs.is_empty()
            && lhs.bytes().all(|b| b.is_ascii_digit())
            && rhs.bytes().all(|b| b.is_ascii_digit())
        {
            if let (Ok(s), Ok(e)) = (lhs.parse::<usize>(), rhs.parse::<usize>()) {
                if s >= 1 && e >= 1 {
                    return (&path[..last_colon], Some(s), Some(e.max(s)), Some(s));
                }
            }
        }
    }
    // Check `:line` or `:line:col`
    if tail.bytes().all(|b| b.is_ascii_digit()) {
        let prefix = &path[..last_colon];
        if let Some(prev_colon) = prefix.rfind(':') {
            if prev_colon >= 2 {
                let maybe_line = &prefix[prev_colon + 1..];
                if !maybe_line.is_empty() && maybe_line.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(line) = maybe_line.parse::<usize>() {
                        if line >= 1 {
                            return (&prefix[..prev_colon], None, None, Some(line));
                        }
                    }
                }
            }
        }
        if let Ok(line) = tail.parse::<usize>() {
            if line >= 1 {
                return (prefix, None, None, Some(line));
            }
        }
    }
    (path, None, None, None)
}

pub(crate) struct ParsedRoomFileSpec {
    pub(crate) cleaned_path: String,
    pub(crate) is_absolute: bool,
    pub(crate) parsed_start: Option<usize>,
    parsed_end: Option<usize>,
    pub(crate) focus_line: Option<usize>,
}

pub(crate) fn parse_room_file_spec(raw: &str) -> Result<ParsedRoomFileSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(ParleyError::InvalidInput("File path cannot be empty".to_string()));
    }

    let mut working = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        let rest = &trimmed[7..];
        let raw_path = if rest.starts_with('/') {
            rest
        } else if rest.len() >= 10 && rest[..10].eq_ignore_ascii_case("localhost/") {
            &rest[9..] // keep leading '/'
        } else if (rest.len() >= 2
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':')
            || (rest.len() >= 4
                && rest.as_bytes()[0].is_ascii_alphabetic()
                && rest[1..4].eq_ignore_ascii_case("%3a"))
        {
            // Tolerate loose `file://D:/repo/a.rs` or `file://D%3A/repo/a.rs`.
            rest
        } else {
            return Err(ParleyError::InvalidInput(
                "Remote file:// UNC hosts are not allowed in file preview".to_string(),
            ));
        };
        let decoded = percent_decode_utf8(raw_path)?;
        // Strip leading '/' before a Windows drive letter (`/[A-Za-z]:/` or `/[A-Za-z]:\`),
        // including RFC 8089 / VS Code percent-encoded drive colons (`file:///D%3A/...`).
        if let Some(after_slash) = decoded.strip_prefix('/') {
            let b = after_slash.as_bytes();
            if b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'/' | b'\\')
            {
                after_slash.to_string()
            } else {
                decoded
            }
        } else {
            decoded
        }
    } else {
        trimmed.to_string()
    };

    if working.contains('\0') {
        return Err(ParleyError::InvalidInput(
            "NUL byte is not allowed in file preview path".to_string(),
        ));
    }

    let mut parsed_start = None;
    let mut parsed_end = None;
    let mut focus_line = None;

    if let Some(hash_idx) = working.rfind('#') {
        if let Some((ps, pe, fl)) = parse_hash_line_anchor(&working[hash_idx + 1..]) {
            parsed_start = ps;
            parsed_end = pe;
            focus_line = fl;
            working.truncate(hash_idx);
        }
    }
    if focus_line.is_none() && parsed_start.is_none() {
        let (stripped, ps, pe, fl) = strip_colon_line_suffix(&working);
        if fl.is_some() || ps.is_some() {
            parsed_start = ps;
            parsed_end = pe;
            focus_line = fl;
            working = stripped.to_string();
        }
    }

    let normalized = working.trim().replace('\\', "/");
    if normalized.is_empty() || normalized.contains('\0') {
        return Err(ParleyError::InvalidInput("File path cannot be empty".to_string()));
    }

    // Strip Windows verbatim prefix `//?/X:/...` if present, while strictly rejecting UNC paths.
    let cleaned = if let Some(after_verb) = normalized.strip_prefix("//?/") {
        if after_verb.len() >= 4 && after_verb[..4].eq_ignore_ascii_case("unc/") {
            return Err(ParleyError::InvalidInput(
                "UNC paths are not allowed in file preview".to_string(),
            ));
        }
        after_verb.to_string()
    } else if normalized.starts_with("//") {
        return Err(ParleyError::InvalidInput(
            "UNC paths are not allowed in file preview".to_string(),
        ));
    } else {
        normalized
    };

    // Reject any remaining `:` outside a valid Windows drive prefix (`[A-Za-z]:/`).
    // Blocks NTFS Alternate Data Streams (`.env::$DATA`, `C:\repo\.env::$DATA`) and drive-relative paths (`C:foo`).
    let has_windows_drive_prefix = cleaned.len() >= 3
        && cleaned.as_bytes()[0].is_ascii_alphabetic()
        && cleaned.as_bytes()[1] == b':'
        && cleaned.as_bytes()[2] == b'/';
    let has_forbidden_colon = if has_windows_drive_prefix {
        cleaned[2..].contains(':')
    } else {
        cleaned.contains(':')
    };
    if has_forbidden_colon {
        return Err(ParleyError::InvalidInput(
            "Colons / NTFS alternate data streams are not allowed in file preview path".to_string(),
        ));
    }

    let raw_p = Path::new(&cleaned);
    let is_absolute = raw_p.is_absolute() || cleaned.starts_with('/') || has_windows_drive_prefix;

    for comp in raw_p.components() {
        match comp {
            std::path::Component::ParentDir => {
                return Err(ParleyError::InvalidInput(
                    "Path traversal is not allowed in file preview".to_string(),
                ));
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) if !is_absolute => {
                return Err(ParleyError::InvalidInput(
                    "Path traversal is not allowed in file preview".to_string(),
                ));
            }
            _ => {}
        }
    }

    Ok(ParsedRoomFileSpec {
        cleaned_path: cleaned,
        is_absolute,
        parsed_start,
        parsed_end,
        focus_line,
    })
}

fn strip_lexical_root(candidate_posix: &str, root_posix: &str) -> Option<String> {
    let cand = candidate_posix.trim_end_matches('/');
    let root = root_posix.trim_end_matches('/');
    if root.is_empty() {
        return None;
    }
    if cfg!(windows) {
        let cl = cand.to_ascii_lowercase();
        let rl = root.to_ascii_lowercase();
        if cl == rl {
            return Some(String::new());
        }
        cl.strip_prefix(&format!("{rl}/"))
            .map(|rest| rest.trim_start_matches('/').to_string())
    } else if cand == root {
        Some(String::new())
    } else {
        cand.strip_prefix(&format!("{root}/"))
            .map(|rest| rest.trim_start_matches('/').to_string())
    }
}

fn read_jailed_file_blocking(
    room_id: &str,
    root: &Path,
    rel_path: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    allow_external_abs: bool,
) -> Result<RoomFilePreview> {
    const MAX_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;
    const MAX_LINES_PER_READ: usize = 500;

    let spec = parse_room_file_spec(rel_path)?;
    let normalized = spec.cleaned_path;
    let canon_root = std::fs::canonicalize(root)
        .map_err(|e| ParleyError::NotFound(format!("Room workspace root unavailable: {e}")))?;

    let mut is_external_abs = false;
    let candidate = if spec.is_absolute {
        let canon_root_display = strip_verbatim_prefix(canon_root.clone())
            .to_string_lossy()
            .replace('\\', "/");
        let raw_root_display = strip_verbatim_prefix(root.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(lex_rel) = strip_lexical_root(&normalized, &canon_root_display)
            .or_else(|| strip_lexical_root(&normalized, &raw_root_display))
        {
            if is_sensitive_preview_path(&lex_rel) {
                return Err(ParleyError::InvalidInput(format!(
                    "Refusing to preview sensitive path `{lex_rel}`"
                )));
            }
            PathBuf::from(&normalized)
        } else if allow_external_abs {
            if is_sensitive_preview_path(&normalized) {
                return Err(ParleyError::InvalidInput(format!(
                    "Refusing to preview sensitive path `{normalized}`"
                )));
            }
            is_external_abs = true;
            PathBuf::from(&normalized)
        } else {
            return Err(ParleyError::InvalidInput(
                "Refusing to read file outside room workspace".to_string(),
            ));
        }
    } else {
        if is_sensitive_preview_path(&normalized) {
            return Err(ParleyError::InvalidInput(format!(
                "Refusing to preview sensitive path `{normalized}`"
            )));
        }
        root.join(Path::new(&normalized))
    };

    let canon_target = std::fs::canonicalize(&candidate)
        .map_err(|_| ParleyError::NotFound(format!("File `{normalized}` not found")))?;
    let clean_abs = strip_verbatim_prefix(canon_target.clone());
    let rel_from_canon = if canon_target.starts_with(&canon_root) {
        canon_target
            .strip_prefix(&canon_root)
            .map(to_posix_string)
            .unwrap_or_else(|_| normalized.clone())
    } else if is_external_abs {
        to_posix_string(&clean_abs)
    } else {
        return Err(ParleyError::InvalidInput(
            "Refusing to read file outside room workspace".to_string(),
        ));
    };
    if is_sensitive_preview_path(&rel_from_canon) {
        return Err(ParleyError::InvalidInput(format!(
            "Refusing to preview sensitive path `{rel_from_canon}`"
        )));
    }

    let meta = std::fs::metadata(&canon_target)?;
    if !meta.is_file() {
        return Err(ParleyError::InvalidInput(format!(
            "`{normalized}` is not a regular file"
        )));
    }
    let size_bytes = meta.len();
    if size_bytes > MAX_PREVIEW_BYTES {
        return Err(ParleyError::InvalidInput(format!(
            "File `{normalized}` is too large for preview ({size_bytes} bytes > {MAX_PREVIEW_BYTES} bytes)"
        )));
    }
    let bytes = std::fs::read(&canon_target)?;
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0u8) {
        return Err(ParleyError::InvalidInput(format!(
            "Binary file `{normalized}` cannot be previewed as text"
        )));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        ParleyError::InvalidInput(format!(
            "File `{normalized}` is not valid UTF-8 text"
        ))
    })?;

    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    let (req_start, req_end) = if start_line.is_some() || end_line.is_some() {
        let s = start_line.unwrap_or(1).max(1);
        let e = end_line
            .unwrap_or_else(|| s.saturating_add(199))
            .max(s)
            .min(s.saturating_add(MAX_LINES_PER_READ - 1));
        (s, e)
    } else if let (Some(ps), Some(pe)) = (spec.parsed_start, spec.parsed_end) {
        let s = ps.max(1);
        let e = pe.max(s).min(s.saturating_add(MAX_LINES_PER_READ - 1));
        (s, e)
    } else if let Some(fl) = spec.focus_line {
        let s = fl.saturating_sub(20).max(1);
        let e = fl
            .saturating_add(80)
            .max(s)
            .min(s.saturating_add(MAX_LINES_PER_READ - 1));
        (s, e)
    } else {
        (1, 200)
    };

    let (slice_start, slice_end, content, truncated) = if total_lines == 0 || req_start > total_lines {
        (req_start.min(total_lines.max(1)), total_lines, String::new(), false)
    } else {
        let clamped_end = req_end.min(total_lines);
        let joined = all_lines[(req_start - 1)..clamped_end].join("\n");
        (req_start, clamped_end, joined, clamped_end < total_lines)
    };

    Ok(RoomFilePreview {
        room_id: room_id.to_string(),
        rel_path: rel_from_canon,
        abs_path: clean_abs.to_string_lossy().to_string(),
        total_lines,
        start_line: slice_start,
        end_line: slice_end,
        truncated,
        size_bytes,
        content,
        focus_line: spec.focus_line,
        kind: crate::rooms::files::KIND_TEXT.to_string(),
    })
}

/// Agy auto-rollover threshold (`agy_context_window_tokens * agy_auto_rollover_ratio`); 0 disables.
pub(crate) fn agy_rollover_threshold(cfg: &ParleyConfig) -> u64 {
    let ratio = cfg.agy_auto_rollover_ratio as f64;
    if !ratio.is_finite() || ratio <= 0.0 {
        return 0;
    }
    (cfg.agy_context_window_tokens as f64 * ratio) as u64
}

fn clear_member_session_local(member: &mut RoomMemberRecord) {
    member.native_session_id.clear();
    member.session_cwd.clear();
    member.last_state_fingerprint.clear();
    member.frozen_system_prompt.clear();
    member.last_turn_context_tokens = 0;
    member.turn_count = 0;
}

/// RAII guard tracking the positive `msg_id` currently executing under a vendor's `member_lock`.
/// Declared after `_member_guard` so LIFO drop clears `running_member_msg_ids` before unlocking.
struct MemberRunGuard {
    ctrl: Arc<RoomControl>,
    vendor: Vendor,
    msg_id: i64,
}

impl MemberRunGuard {
    fn new(ctrl: Arc<RoomControl>, vendor: Vendor, msg_id: i64) -> Self {
        ctrl.set_running_member_msg_id(vendor, msg_id);
        Self {
            ctrl,
            vendor,
            msg_id,
        }
    }
}

impl Drop for MemberRunGuard {
    fn drop(&mut self) {
        self.ctrl.clear_running_member_msg_id(self.vendor, self.msg_id);
    }
}

fn truncate_arbiter_excerpt_head_tail(
    s: &str,
    head_chars: usize,
    tail_chars: usize,
) -> String {
    let trimmed = s.trim();
    let total = trimmed.chars().count();
    let budget = head_chars.saturating_add(tail_chars);
    if total <= budget || budget == 0 {
        return trimmed.to_string();
    }
    if tail_chars == 0 {
        let mut out: String = trimmed.chars().take(head_chars).collect();
        out.push('…');
        return out;
    }
    let head: String = trimmed.chars().take(head_chars).collect();
    let tail: String = trimmed
        .chars()
        .skip(total.saturating_sub(tail_chars))
        .collect();
    format!(
        "{}{}{}",
        head.trim_end(),
        crate::arbiter::left_out_marker(total - budget),
        tail.trim_start()
    )
}

fn truncate_arbiter_excerpt(s: &str, max_chars: usize) -> String {
    if max_chars <= 40 {
        return truncate_arbiter_excerpt_head_tail(s, max_chars, 0);
    }
    // Preserve opening summary (40%) AND trailing @mentions / contract questions / choices (60%).
    let head = (max_chars * 2) / 5;
    let tail = max_chars.saturating_sub(head);
    truncate_arbiter_excerpt_head_tail(s, head, tail)
}

/// Conservative detector for explicit user-blocking replies (in addition to `contains_choice_block`)
/// that warrant a mid-batch direct stop-loss check while sibling vendors are still running.
/// Strips fenced code blocks, blockquotes, and inline code spans via `blank_markdown_non_prose`
/// and ignores negated phrasing (e.g. `"没有无法继续的问题"`, `"not blocked pending"`).
fn looks_like_explicit_blocker(md: &str) -> bool {
    let prose = blank_markdown_non_prose(md);
    let lower = prose.to_ascii_lowercase();

    const EN_CUES: [&str; 7] = [
        "cannot proceed",
        "can't proceed",
        "blocked pending",
        "blocked on user",
        "need your decision",
        "please confirm before",
        "please choose between",
    ];
    const EN_NEGATIONS: [&str; 8] = [
        "no ",
        "not ",
        "never ",
        "without ",
        "doesn't ",
        "does not ",
        "don't ",
        "resolved ",
    ];
    for cue in EN_CUES {
        for (idx, _) in lower.match_indices(cue) {
            let line_start = lower[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
            let mut win_start = idx.saturating_sub(24).max(line_start);
            while win_start < idx && !lower.is_char_boundary(win_start) {
                win_start += 1;
            }
            let prefix = &lower[win_start..idx];
            if !EN_NEGATIONS.iter().any(|neg| prefix.contains(neg)) {
                return true;
            }
        }
    }

    const ZH_CUES: [&str; 7] = [
        "无法继续",
        "需要先确认",
        "请先确认",
        "需要先决定",
        "请先决定",
        "等您确认",
        "等你确认",
    ];
    const ZH_NEGATIONS: [&str; 9] = [
        "没有",
        "并非",
        "不是",
        "无需",
        "不需要",
        "不用",
        "不存在",
        "并未",
        "不再",
    ];
    for cue in ZH_CUES {
        for (idx, _) in prose.match_indices(cue) {
            let line_start = prose[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
            let clause_prefix = &prose[line_start..idx];
            let clause_tail: String = clause_prefix
                .chars()
                .rev()
                .take_while(|&c| !matches!(c, '。' | '！' | '？' | '；' | '.' | '!' | '?' | ';'))
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if !ZH_NEGATIONS.iter().any(|neg| clause_tail.contains(neg)) {
                return true;
            }
        }
    }
    false
}

fn entry_action_label_zh(action: EntryAction, allow_write: bool) -> &'static str {
    match action {
        EntryAction::Discuss => "并行讨论",
        EntryAction::ParallelDev => "并行开发",
        EntryAction::SequentialDev => "顺序接力",
        EntryAction::Single => {
            if allow_write {
                "单人开发"
            } else {
                "单人只读"
            }
        }
        EntryAction::AskUser => "等待用户确认",
    }
}

/// Build the deterministic auto-chat handoff queue from a completed initial batch when Arbiter
/// is disabled (or falls back).
///
/// `completed_in_finish_order` lists completed messages in actual completion order:
/// - Freshness first: iterate from the freshest finished reply backward (tie-breaking by larger
///   `msg_id`), so a fresher handoff runs ahead of a stale earlier mention.
/// - Serial initial (`serial_initial == true`): skip peers that already answered after the speaker.
/// - Parallel mutual-`@` anti-rework (`!serial_initial`): if sibling A finished earlier and tagged
///   `@B`, while sibling B finished fresher in the same batch and tagged `@A`, drop the stale
///   `A -> @B` half so `B` is not redundantly woken right after completing its own turn; `A` wakes
///   once with full visibility of both replies and can re-tag `B` only if still needed.
fn build_deterministic_batch_handoff_queue(
    completed_in_finish_order: &[RoomMessageRecord],
    serial_initial: bool,
    stopped_through: i64,
    enabled: &[Vendor],
    batch_max_display_seq: i64,
) -> VecDeque<(Vendor, i64, i64)> {
    let mut queue: VecDeque<(Vendor, i64, i64)> = VecDeque::new();
    let entries: Vec<(usize, &RoomMessageRecord, Vendor, Vec<Vendor>)> = completed_in_finish_order
        .iter()
        .enumerate()
        .filter_map(|(finish_idx, msg)| {
            if msg.status != RoomMessageStatus::Done || msg.msg_id <= stopped_through {
                return None;
            }
            let speaker = msg.sender.as_vendor()?;
            let mentions = resolve_auto_chat_targets(&msg.content_md, speaker, enabled);
            Some((finish_idx, msg, speaker, mentions))
        })
        .collect();

    let mut ordered_indices: Vec<usize> = (0..entries.len()).collect();
    ordered_indices.sort_by(|&a, &b| {
        let (fa, ma, _, _) = entries[a];
        let (fb, mb, _, _) = entries[b];
        (fb, mb.display_seq.unwrap_or(mb.msg_id), mb.msg_id)
            .cmp(&(fa, ma.display_seq.unwrap_or(ma.msg_id), ma.msg_id))
    });

    for idx in ordered_indices {
        let (finish_idx, msg, speaker, ref mentions) = entries[idx];
        let msg_seq = msg.display_seq.unwrap_or(msg.msg_id);
        for &next_v in mentions {
            let already_answered = serial_initial
                && completed_in_finish_order.iter().any(|later| {
                    later.sender.as_vendor() == Some(next_v)
                        && later.display_seq.unwrap_or(later.msg_id) > msg_seq
                        && later.status == RoomMessageStatus::Done
                });
            if already_answered {
                continue;
            }
            let superseded_by_fresher_mutual = !serial_initial
                && entries.iter().any(|(other_idx, other_msg, other_speaker, other_mentions)| {
                    *other_speaker == next_v
                        && (
                            *other_idx,
                            other_msg.display_seq.unwrap_or(other_msg.msg_id),
                            other_msg.msg_id,
                        ) > (finish_idx, msg_seq, msg.msg_id)
                        && other_mentions.contains(&speaker)
                });
            if superseded_by_fresher_mutual {
                continue;
            }
            if !queue.iter().any(|(v, _, _)| *v == next_v) {
                queue.push_back((next_v, msg.msg_id, batch_max_display_seq));
            }
        }
    }
    queue
}

/// Drop-safe countdown barrier that synchronizes pre-turn workspace snapshots across parallel
/// read-only siblings sharing one repository/folder, so no sibling's AI process can mutate the
/// workspace while another sibling is still capturing its pre-turn baseline.
struct BatchSnapshotGate {
    remaining: AtomicUsize,
    notify: Notify,
}

impl BatchSnapshotGate {
    fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            remaining: AtomicUsize::new(count),
            notify: Notify::new(),
        })
    }
}

struct BatchSnapshotParticipant {
    gate: Arc<BatchSnapshotGate>,
    arrived: bool,
}

impl BatchSnapshotParticipant {
    fn new(gate: Arc<BatchSnapshotGate>) -> Self {
        Self {
            gate,
            arrived: false,
        }
    }

    fn mark_arrived(&mut self) {
        if !self.arrived {
            self.arrived = true;
            if self.gate.remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.gate.notify.notify_waiters();
            }
        }
    }

    async fn arrive_and_wait(mut self, cancel: &AtomicBool, max_wait: Duration) {
        self.mark_arrived();
        let deadline = Instant::now() + max_wait;
        loop {
            if self.gate.remaining.load(Ordering::SeqCst) == 0 || cancel.load(Ordering::SeqCst) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let notified = self.gate.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.gate.remaining.load(Ordering::SeqCst) == 0 || cancel.load(Ordering::SeqCst) {
                return;
            }
            let step = (deadline - now).min(Duration::from_millis(25));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }
}

impl Drop for BatchSnapshotParticipant {
    fn drop(&mut self) {
        self.mark_arrived();
    }
}

/// Optional locks / barrier pre-acquired by `run_room_orchestration` in strict canonical order
/// (`member_lock` -> `restricted_exec_sem` -> `FolderAccessLock(ReadShared)`) for a parallel
/// Read-Only batch on a shared folder so an exclusive writer cannot wedge between siblings.
#[derive(Default)]
struct PreAcquiredTurnResources {
    member_guard: Option<OwnedMutexGuard<()>>,
    restricted_permit: Option<OwnedSemaphorePermit>,
    direct_read_guard: Option<Arc<FolderAccessGuard>>,
    snapshot_gate: Option<BatchSnapshotParticipant>,
}

/// Human-readable explanation for typed native-session failures surfaced on the message card.
fn describe_session_error(
    vendor: Vendor,
    kind: Option<&SessionErrorKind>,
    session_id: &str,
) -> Option<String> {
    let name = vendor.display_name();
    match kind? {
        SessionErrorKind::SessionInUse => Some(format!(
            "{name} native session `{session_id}` is currently locked by another active writer (for example an open CLI window). Parley kept the session intact; close the other writer and retry."
        )),
        SessionErrorKind::RateLimited { reset_hint } => Some(match reset_hint
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            Some(hint) => format!(
                "{name} rate limit reached (resets {hint}). Parley kept the native session; retry after the reset."
            ),
            None => format!(
                "{name} rate limit reached. Parley kept the native session; retry later."
            ),
        }),
        SessionErrorKind::SessionMissing | SessionErrorKind::SessionArchived => Some(format!(
            "{name} native session is no longer available; Parley cleared it and the next turn starts a fresh session seeded with room history."
        )),
        SessionErrorKind::ContextFull => Some(format!(
            "{name} context window is full. Compact this member to continue in a fresh session with a room handoff."
        )),
        SessionErrorKind::AuthRequired => Some(match vendor {
            Vendor::Claude => {
                "Claude Code is not signed in. Click Sign in or run `claude auth login`."
                    .to_string()
            }
            Vendor::Codex => {
                "Codex CLI is not signed in. Run `codex login` or check your provider in `~/.codex/config.toml`."
                    .to_string()
            }
            Vendor::Agy => {
                "Antigravity CLI is not signed in. Run `agy login` to re-authenticate."
                    .to_string()
            }
        }),
        SessionErrorKind::Other => None,
    }
}

fn remove_empty_parents(root: &Path, file: &Path) {
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

/// Revert ONLY the files this turn created/modified/deleted relative to its own pre-turn
/// snapshot (never blindly wiping the shared workspace while sibling turns may be running).
fn revert_dir_to_baseline(root: &Path, before: &HashMap<String, Vec<u8>>) -> Vec<String> {
    let after = dir_fingerprint(root);
    let mut touched = Vec::new();
    for (rel, bytes) in &after {
        match before.get(rel) {
            Some(orig) if orig == bytes => {}
            Some(orig) => {
                let _ = std::fs::write(root.join(rel), orig);
                touched.push(rel.clone());
            }
            None => {
                let p = root.join(rel);
                let _ = std::fs::remove_file(&p);
                remove_empty_parents(root, &p);
                touched.push(rel.clone());
            }
        }
    }
    for (rel, orig) in before {
        if !after.contains_key(rel) {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&p, orig);
            touched.push(rel.clone());
        }
    }
    touched.sort();
    touched
}

/// Content hash of a reported file (`None` = unreadable or too large to hash).
type ReportedHash = Option<String>;

/// Recent read-only Direct-mode findings per repository
/// (`repo_slug` -> rel path -> (when reported, content hash at that moment)).
fn direct_ro_report_log() -> &'static Mutex<HashMap<String, HashMap<String, (Instant, ReportedHash)>>> {
    static LOG: std::sync::OnceLock<Mutex<HashMap<String, HashMap<String, (Instant, ReportedHash)>>>> =
        std::sync::OnceLock::new();
    LOG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Files a parallel read-only sibling already reported after `since`, with the content it saw.
fn direct_ro_reported_since(repo_key: &str, since: Instant) -> HashMap<String, ReportedHash> {
    let log = direct_ro_report_log().lock().expect("direct report log lock");
    log.get(repo_key)
        .map(|m| {
            m.iter()
                .filter(|(_, (at, _))| *at >= since)
                .map(|(rel, (_, hash))| (rel.clone(), hash.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn record_direct_ro_reports(repo_key: &str, reports: &[(String, ReportedHash)]) {
    let now = Instant::now();
    let mut log = direct_ro_report_log().lock().expect("direct report log lock");
    let entry = log.entry(repo_key.to_string()).or_default();
    entry.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(3600));
    for (rel, hash) in reports {
        entry.insert(rel.clone(), (now, hash.clone()));
    }
}

const MAX_REVERT_HASH_BYTES: u64 = 50 * 1024 * 1024;

fn disk_file_hash_or_missing(path: &Path) -> Option<String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some("<missing>".to_string()),
        Err(_) => None,
        Ok(meta) => {
            if !meta.is_file() || meta.len() > MAX_REVERT_HASH_BYTES {
                return None;
            }
            let bytes = std::fs::read(path).ok()?;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            Some(format!("{:x}", hasher.finalize()))
        }
    }
}

fn check_direct_revert_conflicts(manifest: &DirectRevertManifest) -> Vec<String> {
    let repo = Path::new(&manifest.repo_path);
    let mut conflicts = Vec::new();
    for entry in &manifest.entries {
        let Some(expected) = entry.after_hash.as_deref() else {
            continue;
        };
        if expected.is_empty() {
            continue;
        }
        let target = repo.join(&entry.rel);
        if let Some(current) = disk_file_hash_or_missing(&target) {
            if current != expected {
                conflicts.push(entry.rel.clone());
            }
        }
    }
    conflicts.sort();
    conflicts.dedup();
    conflicts
}

fn build_direct_revert_entries(
    repo_path: &Path,
    touched: &[String],
    baseline: &std::collections::BTreeMap<String, String>,
    pre_tracked: &BTreeSet<String>,
    pre_backups: &HashMap<String, String>,
) -> Vec<DirectRevertEntry> {
    touched
        .iter()
        .map(|rel| {
            let was_tracked = pre_tracked.contains(rel);
            // A tracked file the user had already deleted (`<missing>`) did NOT exist pre-turn.
            let existed_before = baseline
                .get(rel)
                .map(|h| h != "<missing>")
                .unwrap_or(was_tracked);
            let after_hash = disk_file_hash_or_missing(&repo_path.join(rel));
            DirectRevertEntry {
                rel: rel.clone(),
                existed_before,
                was_tracked,
                pre_backup_path: pre_backups.get(rel).cloned().unwrap_or_default(),
                was_dirty_before: baseline.contains_key(rel),
                after_hash,
                before_rev: String::new(),
            }
        })
        .collect()
}

/// Detach every vendor worktree slot from each branch, then force-delete the branches.
/// Returns `(deleted_branches, warnings)`.
pub(crate) fn delete_branches_detaching_slots(
    cfg: &ParleyConfig,
    repo: &Path,
    branches: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut deleted = Vec::new();
    let mut warnings = Vec::new();
    for br in branches {
        for v in Vendor::ALL {
            let wt = WorktreeManager::worktree_path_for(cfg, repo, v.as_str());
            if let Err(e) = detach_worktree_from_branch(&wt, br) {
                warnings.push(format!("detach {} from `{br}`: {e}", wt.display()));
            }
        }
        match delete_branch_if_exists(repo, br) {
            Ok(true) => deleted.push(br.clone()),
            Ok(false) => {}
            Err(e) => warnings.push(format!("delete `{br}`: {e}")),
        }
    }
    (deleted, warnings)
}

fn plain_folder_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".venv"
            | "venv"
            | "__pycache__"
            | "dist"
            | "build"
            | ".next"
            | ".turbo"
            | ".cache"
    )
}

const PLAIN_FOLDER_MAX_FILES: usize = 10_000;

/// Content fingerprint of files inside a plain (non-Git) workspace folder, skipping heavy build
/// artifact directories and symlinks. Capped so gigantic directories never stall turn start/end.
fn plain_folder_fingerprint(root: &Path) -> BTreeMap<String, String> {
    const MAX_FILES: usize = PLAIN_FOLDER_MAX_FILES;
    let mut out = BTreeMap::new();
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        if out.len() >= MAX_FILES {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_FILES {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                let name = entry.file_name();
                if plain_folder_skip_dir(&name.to_string_lossy()) {
                    continue;
                }
                walk(base, &path, out);
            } else if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(base) {
                    let key = to_posix_string(rel);
                    let hash = disk_file_hash_or_missing(&path).unwrap_or_else(|| {
                        let meta = std::fs::metadata(&path).ok();
                        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                        let mtime = meta
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        format!("<large:{len}:{mtime}>")
                    });
                    out.insert(key, hash);
                }
            }
        }
    }
    walk(root, root, &mut out);
    out
}

/// Snapshot a plain (non-Git) folder before a turn: baseline hashes plus copies of the files, so
/// diffs and the conflict-guarded one-click revert work without Git. Copies stay within the
/// repository config's `backup_max_file_mb` / `backup_max_total_mb`: read-only paths first (they
/// are put back automatically), then small files, so a tight budget still covers most files.
fn snapshot_plain_folder_pre(
    root: &Path,
    snap_dir: &Path,
    repo_cfg: &RepoConfig,
) -> Result<DirectPreTurn> {
    const MAX_BACKUP_FILES: usize = 5_000;
    const MIB: u64 = 1024 * 1024;
    let max_file = repo_cfg.backup_max_file_mb.saturating_mul(MIB);
    let max_total = repo_cfg.backup_max_total_mb.saturating_mul(MIB);

    let fp = plain_folder_fingerprint(root);
    let mut candidates: Vec<(bool, u64, &String)> = fp
        .keys()
        .filter_map(|rel| {
            let meta = std::fs::metadata(root.join(rel)).ok()?;
            meta.is_file().then(|| {
                let editable = !is_readonly_path(rel, &repo_cfg.readonly_paths);
                (editable, meta.len(), rel)
            })
        })
        .collect();
    candidates.sort();

    let mut backups = HashMap::new();
    let mut without_backup: Vec<(String, u64)> = Vec::new();
    let mut total = 0u64;
    let pre_dir = snap_dir.join("pre");
    if !candidates.is_empty() {
        std::fs::create_dir_all(&pre_dir)?;
    }
    for (_, len, rel) in candidates {
        let fits = len <= max_file
            && backups.len() < MAX_BACKUP_FILES
            && total.saturating_add(len) <= max_total;
        let dst = pre_dir.join(rel);
        if let Some(parent) = dst.parent().filter(|_| fits) {
            let _ = std::fs::create_dir_all(parent);
        }
        if fits && std::fs::copy(root.join(rel), &dst).is_ok() {
            total += len;
            backups.insert(rel.clone(), dst.to_string_lossy().to_string());
        } else {
            without_backup.push((rel.clone(), len));
        }
    }
    without_backup.sort_by(|a, b| b.1.cmp(&a.1));
    Ok(DirectPreTurn {
        plain_baseline: Some(fp),
        backups,
        without_backup,
        snap_dir: snap_dir.to_path_buf(),
        ..Default::default()
    })
}

/// Snapshot a Git working tree that is edited in place: dirty files, refs, HEAD and branch.
fn snapshot_direct_repo_pre(
    rp: &Path,
    snap_dir: &Path,
    repo_cfg: &RepoConfig,
) -> Result<DirectPreTurn> {
    let max_file = repo_cfg.backup_max_file_mb.saturating_mul(1024 * 1024);
    let head = resolve_commit(rp, "HEAD");
    let refs = capture_ref_snapshot(rp);
    let branch = get_symbolic_branch(rp);
    let fp = worktree_fingerprint(rp);
    let tracked = list_git_tracked_set(rp);
    let mut backups = HashMap::new();
    let mut warnings = Vec::new();
    if !fp.is_empty() {
        let pre_dir = snap_dir.join("pre");
        std::fs::create_dir_all(&pre_dir)?;
        for rel in fp.keys() {
            let src = rp.join(rel);
            let Ok(meta) = std::fs::metadata(&src) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta.len() > max_file {
                warnings.push(format!(
                    "{rel} 有没提交的改动，又超过 {} MB，没有改前备份，撤回时不会恢复它。",
                    repo_cfg.backup_max_file_mb
                ));
                continue;
            }
            let dst = pre_dir.join(rel);
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&src, &dst).is_ok() {
                backups.insert(rel.clone(), dst.to_string_lossy().to_string());
            }
        }
    }
    Ok(DirectPreTurn {
        baseline: Some(fp),
        tracked,
        backups,
        head,
        branch,
        refs,
        warnings,
        snap_dir: snap_dir.to_path_buf(),
        ..Default::default()
    })
}

/// State of a folder edited in place, taken before the turn (or before a whole parallel batch).
#[derive(Default)]
struct DirectPreTurn {
    /// Every file of a plain folder.
    plain_baseline: Option<BTreeMap<String, String>>,
    /// Dirty files of a Git working tree.
    baseline: Option<BTreeMap<String, String>>,
    tracked: BTreeSet<String>,
    backups: HashMap<String, String>,
    /// Plain folder: files over the backup limits, biggest first.
    without_backup: Vec<(String, u64)>,
    head: Option<String>,
    branch: Option<String>,
    refs: DirectRefSnapshot,
    warnings: Vec<String>,
    snap_dir: PathBuf,
    /// How many members' turns this snapshot covers (more than one: a parallel batch).
    members: usize,
}

struct ParallelEditSession {
    active: usize,
    pre: DirectPreTurn,
}

fn parallel_edit_sessions() -> &'static Mutex<HashMap<String, ParallelEditSession>> {
    static SESSIONS: std::sync::OnceLock<Mutex<HashMap<String, ParallelEditSession>>> =
        std::sync::OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One member's part in a parallel batch that edits the same folder. The first member in takes
/// the snapshot, the last one out gets it back and accounts for everything the batch changed.
struct ParallelEditTicket {
    key: String,
    left: bool,
}

impl ParallelEditTicket {
    /// Join a session that is already running.
    fn join(key: &str) -> Option<Self> {
        let mut sessions = parallel_edit_sessions().lock().expect("parallel edit lock");
        sessions.get_mut(key).map(|s| {
            s.active += 1;
            s.pre.members += 1;
            Self {
                key: key.to_string(),
                left: false,
            }
        })
    }

    /// Start a session. Callers serialize `join` + `open` per folder.
    fn open(key: &str, mut pre: DirectPreTurn) -> Self {
        pre.members = 1;
        parallel_edit_sessions()
            .lock()
            .expect("parallel edit lock")
            .insert(key.to_string(), ParallelEditSession { active: 1, pre });
        Self {
            key: key.to_string(),
            left: false,
        }
    }

    /// `Some` for the last member out.
    fn leave(&mut self) -> Option<DirectPreTurn> {
        if std::mem::replace(&mut self.left, true) {
            return None;
        }
        let mut sessions = parallel_edit_sessions().lock().expect("parallel edit lock");
        let session = sessions.get_mut(&self.key)?;
        session.active = session.active.saturating_sub(1);
        if session.active > 0 {
            return None;
        }
        sessions.remove(&self.key).map(|s| s.pre)
    }
}

/// Whether `dir` holds the snapshot of a parallel batch that is still running (not garbage).
pub(crate) fn is_live_batch_snapshot(dir: &Path) -> bool {
    parallel_edit_sessions()
        .lock()
        .expect("parallel edit lock")
        .values()
        .any(|s| s.pre.snap_dir == dir)
}

/// Move a batch's snapshot under the message that carries its card, so deleting or cleaning up
/// another member's message cannot take the backups away.
fn adopt_batch_snapshot(pre: &mut DirectPreTurn, own_dir: &Path) {
    if pre.snap_dir == own_dir || !pre.snap_dir.is_dir() {
        return;
    }
    let _ = std::fs::remove_dir_all(own_dir);
    if std::fs::rename(&pre.snap_dir, own_dir).is_err() {
        return;
    }
    for path in pre.backups.values_mut() {
        if let Ok(rest) = Path::new(path.as_str()).strip_prefix(&pre.snap_dir) {
            *path = own_dir.join(rest).to_string_lossy().to_string();
        }
    }
    pre.snap_dir = own_dir.to_path_buf();
}

impl Drop for ParallelEditTicket {
    fn drop(&mut self) {
        if let Some(pre) = self.leave() {
            let _ = std::fs::remove_dir_all(&pre.snap_dir);
        }
    }
}

/// A fingerprint stops at [`PLAIN_FOLDER_MAX_FILES`], so in a bigger folder one deleted file lets
/// an older file slide into view. Without this it would count as created by the turn, and a
/// revert would delete it.
fn reconcile_capped_fingerprint(
    root: &Path,
    baseline: &BTreeMap<String, String>,
    after: &mut BTreeMap<String, String>,
    turn_started: std::time::SystemTime,
    cap: usize,
) {
    if baseline.len() < cap && after.len() < cap {
        return;
    }
    after.retain(|rel, _| {
        baseline.contains_key(rel)
            || std::fs::metadata(root.join(rel))
                .and_then(|m| m.created())
                .is_ok_and(|t| t >= turn_started)
    });
    for rel in baseline.keys() {
        if !after.contains_key(rel) {
            if let Some(hash) = disk_file_hash_or_missing(&root.join(rel)) {
                if hash != "<missing>" {
                    after.insert(rel.clone(), hash);
                }
            }
        }
    }
}

/// Undo what a write turn did under `readonly_paths` in a folder edited in place, and make
/// `after` look as if it never happened. The changed versions are copied to `copies_dir` first:
/// the folder is shared with the user, so the edit may have been theirs. Returns the paths put back.
#[allow(clippy::too_many_arguments)]
fn undo_direct_readonly_changes(
    root: &Path,
    after: &mut BTreeMap<String, String>,
    baseline: &BTreeMap<String, String>,
    tracked: &BTreeSet<String>,
    backups: &HashMap<String, String>,
    committed: &[String],
    readonly_paths: &[String],
    copies_dir: &Path,
) -> Vec<String> {
    if readonly_paths.is_empty() {
        return Vec::new();
    }
    let changed: Vec<String> = after
        .iter()
        .filter(|(rel, hash)| baseline.get(*rel) != Some(*hash))
        .map(|(rel, _)| rel)
        .chain(baseline.keys().filter(|rel| !after.contains_key(*rel)))
        .filter(|rel| is_readonly_path(rel, readonly_paths) && !committed.contains(rel))
        .cloned()
        .collect();
    let mut undone = Vec::new();
    for entry in build_direct_revert_entries(root, &changed, baseline, tracked, backups) {
        let rel = entry.rel.clone();
        let current = root.join(&rel);
        if current.is_file() {
            let copy = copies_dir.join(&rel);
            let saved = copy
                .parent()
                .is_some_and(|p| std::fs::create_dir_all(p).is_ok())
                && std::fs::copy(&current, &copy).is_ok();
            if !saved {
                continue;
            }
        }
        let (restored, deleted, _) = apply_direct_revert_manifest(&DirectRevertManifest {
            repo_path: root.to_string_lossy().to_string(),
            entries: vec![entry],
            ..Default::default()
        });
        if restored.is_empty() && deleted.is_empty() {
            continue;
        }
        match baseline.get(&rel) {
            Some(hash) => after.insert(rel.clone(), hash.clone()),
            None => after.remove(&rel),
        };
        undone.push(rel);
    }
    undone
}

/// Findings that would hold a single member's change. For a whole parallel batch they are only
/// reported: holding it would undo everybody's work over one member's file.
fn batch_findings(hard_blocks: &mut Vec<String>) -> Vec<String> {
    std::mem::take(hard_blocks)
        .into_iter()
        .map(|b| format!("安全扫描：{b}（同时开发不自动撤回，请自己看一下）"))
        .collect()
}

/// Warning for files a turn changed although there is no copy to restore them from.
fn no_backup_warning(entries: &[DirectRevertEntry]) -> Option<String> {
    let lost: Vec<&str> = entries
        .iter()
        .filter(|e| e.existed_before && e.pre_backup_path.is_empty() && !e.was_tracked)
        .map(|e| e.rel.as_str())
        .collect();
    if lost.is_empty() {
        return None;
    }
    let names = lost.iter().take(5).copied().collect::<Vec<_>>().join("、");
    let more = if lost.len() > 5 { "…" } else { "" };
    Some(format!(
        "{} 个改过的文件超出了备份上限，撤回时不会恢复：{names}{more}",
        lost.len()
    ))
}

/// Keep only the backups the saved revert manifest points to: the rest were not changed.
fn prune_unused_backups(manifest_path: &Path, backups: &HashMap<String, String>) {
    let Some(manifest) = std::fs::read(manifest_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<DirectRevertManifest>(&b).ok())
    else {
        return;
    };
    let used: HashSet<&str> = manifest
        .entries
        .iter()
        .map(|e| e.pre_backup_path.as_str())
        .collect();
    for path in backups.values().filter(|p| !used.contains(p.as_str())) {
        let _ = std::fs::remove_file(path);
    }
}

/// Exit code shown when Parley stopped `test_cmd` itself (what `timeout` reports elsewhere).
pub(crate) const TEST_TIMED_OUT_EXIT_CODE: i32 = 124;

/// Exit code and output tail of a finished `test_cmd` run. A run that Parley stopped says so;
/// it used to look like an ordinary failure.
pub(crate) fn repo_test_report(res: &ProcessResult, timeout_sec: u64) -> (i32, String) {
    let mut combined = res.stdout_lines.join("\n");
    let mut add = |text: &str| {
        if !text.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(text);
        }
    };
    add(res.stderr_text.trim());
    let code = if res.timed_out {
        add(&format!(
            "[Parley] test_cmd 跑了 {timeout_sec} 秒还没结束，已停止。要更久就在 .parley.toml 里调大 test_timeout_sec。"
        ));
        TEST_TIMED_OUT_EXIT_CODE
    } else {
        if res.cancelled {
            add("[Parley] 你停止了这一轮，test_cmd 没有跑完。");
        }
        res.exit_code
    };
    (code, tail_chars(&combined, 12_000))
}
fn dir_fingerprint(root: &Path) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    fn walk(base: &Path, dir: &Path, out: &mut HashMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                if let Ok(rel) = path.strip_prefix(base) {
                    if let Ok(bytes) = std::fs::read(&path) {
                        out.insert(to_posix_string(rel), bytes);
                    }
                }
            }
        }
    }
    walk(root, root, &mut out);
    out
}

fn list_git_tracked_set(repo_path: &Path) -> BTreeSet<String> {
    let Ok(res) = run_git(repo_path, &["ls-files", "-z"], false) else {
        return BTreeSet::new();
    };
    if res.exit_code != 0 {
        return BTreeSet::new();
    }
    res.stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Paths committed in current `HEAD` (excludes newly staged uncommitted files).
fn list_git_head_tracked_set(repo_path: &Path) -> BTreeSet<String> {
    let Ok(res) = run_git(
        repo_path,
        &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
        false,
    ) else {
        return BTreeSet::new();
    };
    if res.exit_code != 0 {
        return BTreeSet::new();
    }
    res.stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse a Git C-quoted string starting at `"` up to its closing `"`, decoding escape sequences
/// (`\"`, `\\`, `\t`, `\n`, `\r`, `\a`, `\b`, `\v`, `\f`, and 3-digit octal `\NNN`) into bytes.
/// Returns `(unquoted, trailing_slice_after_closing_quote)`.
fn unquote_git_c_string(input: &str) -> Option<(String, &str)> {
    let b = input.as_bytes();
    if b.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::with_capacity(b.len());
    let mut i = 1usize;
    while i < b.len() {
        match b[i] {
            b'"' => {
                return Some((
                    String::from_utf8_lossy(&out).into_owned(),
                    &input[i + 1..],
                ));
            }
            b'\\' => {
                i += 1;
                if i >= b.len() {
                    return None;
                }
                match b[i] {
                    b'a' => {
                        out.push(0x07);
                        i += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'v' => {
                        out.push(0x0b);
                        i += 1;
                    }
                    b'f' => {
                        out.push(0x0c);
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        i += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val: u32 = 0;
                        let mut digits = 0usize;
                        while i < b.len() && digits < 3 && (b'0'..=b'7').contains(&b[i]) {
                            val = val * 8 + u32::from(b[i] - b'0');
                            i += 1;
                            digits += 1;
                        }
                        out.push((val & 0xff) as u8);
                    }
                    other => {
                        out.push(other);
                        i += 1;
                    }
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    None
}

/// Extract the repo-relative path from the remainder of a `--no-renames` `diff --git <rest>` line,
/// supporting both unquoted (`a/<p> b/<p>`) and Git C-quoted (`"a/<p>" "b/<p>"`) headers.
fn parse_diff_git_header_path(rest: &str) -> Option<String> {
    if rest.starts_with('"') {
        let (left, after_left) = unquote_git_c_string(rest)?;
        let after_sp = after_left.strip_prefix(' ')?;
        let right = if after_sp.starts_with('"') {
            unquote_git_c_string(after_sp)?.0
        } else {
            after_sp.to_string()
        };
        let lp = left.strip_prefix("a/")?;
        let rp = right.strip_prefix("b/")?;
        return if lp == rp {
            Some(rp.to_string())
        } else {
            None
        };
    }
    let after_a = rest.strip_prefix("a/")?;
    if after_a.len() >= 3 && (after_a.len() - 3) % 2 == 0 {
        let mid = (after_a.len() - 3) / 2;
        if after_a.is_char_boundary(mid)
            && after_a.is_char_boundary(mid + 3)
            && &after_a[mid..mid + 3] == " b/"
            && &after_a[..mid] == &after_a[mid + 3..]
        {
            return Some(after_a[..mid].to_string());
        }
    }
    None
}

/// Drop file sections from a `--no-renames` unified diff whose path is already covered by
/// `excluded`, preventing duplicate or contradictory hunks when combining worktree & commit diffs.
fn filter_unified_diff_excluding_paths(raw_diff: &str, excluded: &BTreeSet<String>) -> String {
    if raw_diff.trim().is_empty() || excluded.is_empty() {
        return raw_diff.to_string();
    }
    let mut out = String::new();
    let mut skip = false;
    for line in raw_diff.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if let Some(rest) = trimmed.strip_prefix("diff --git ") {
            skip = parse_diff_git_header_path(rest)
                .map(|p| excluded.contains(&p))
                .unwrap_or(false);
        }
        if !skip {
            out.push_str(line);
        }
    }
    out
}

fn is_all_zero_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}

/// Parse NUL-delimited `git diff/log --raw --no-abbrev --no-renames -z` output, collecting
/// added/modified paths, deleted paths, and non-gitlink destination blob OIDs to inspect directly
/// via `git cat-file` (immune to `.gitattributes` `-diff`/`binary` and `textconv`).
fn parse_raw_diff_z_into(
    stdout: &str,
    added_or_mod: &mut BTreeSet<String>,
    deleted: &mut BTreeSet<String>,
    blobs_to_check: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let mut tokens = stdout.split('\0');
    while let Some(raw_meta) = tokens.next() {
        let meta = raw_meta.trim_matches(|c| c == '\n' || c == '\r');
        let Some(rest) = meta.strip_prefix(':') else {
            continue;
        };
        let mut fields = rest.split_ascii_whitespace();
        let Some(_src_mode) = fields.next() else {
            continue;
        };
        let Some(dst_mode) = fields.next() else {
            continue;
        };
        let Some(_src_oid) = fields.next() else {
            continue;
        };
        let Some(dst_oid) = fields.next() else {
            continue;
        };
        let Some(status) = fields.next() else {
            continue;
        };
        let track_blob = |blobs: &mut BTreeMap<String, BTreeSet<String>>, path: &str| {
            // Skip deleted entries (`000000`) and submodule gitlinks (`160000`, whose commit OIDs
            // live in the submodule object store, not the parent repository).
            if dst_mode != "000000" && dst_mode != "160000" && !is_all_zero_oid(dst_oid) {
                blobs
                    .entry(dst_oid.to_string())
                    .or_default()
                    .insert(path.to_string());
            }
        };
        if status == "D" {
            if let Some(path) = tokens.next() {
                if !path.is_empty() {
                    deleted.insert(path.to_string());
                }
            }
        } else if status.starts_with('R') || status.starts_with('C') {
            let old_path = tokens.next();
            let new_path = tokens.next();
            if status.starts_with('R') {
                if let Some(old) = old_path.filter(|s| !s.is_empty()) {
                    deleted.insert(old.to_string());
                }
            }
            if let Some(new) = new_path.filter(|s| !s.is_empty()) {
                added_or_mod.insert(new.to_string());
                track_blob(blobs_to_check, new);
            }
        } else if matches!(status.as_bytes().first(), Some(b'A' | b'M' | b'T' | b'U')) {
            if let Some(path) = tokens.next() {
                if !path.is_empty() {
                    added_or_mod.insert(path.to_string());
                    track_blob(blobs_to_check, path);
                }
            }
        }
    }
}

/// Snapshot of every ref (`refs/*` -> objectname) plus `HEAD` at turn start.
/// `tips` is the deduplicated set of pre-existing object IDs for [`list_new_commits`];
/// `refs` lets us detect newly created or moved non-HEAD refs (two-turn side-branch evasion).
#[derive(Debug, Clone, Default)]
struct DirectRefSnapshot {
    refs: BTreeMap<String, String>,
    tips: Vec<String>,
}

fn list_refs_map(repo_path: &Path) -> Result<BTreeMap<String, String>> {
    let r = run_git(
        repo_path,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        false,
    )?;
    if r.exit_code != 0 {
        return Err(ParleyError::Git(format!(
            "git for-each-ref failed (rc={}): {}",
            r.exit_code,
            r.stderr.trim()
        )));
    }
    let mut refs = BTreeMap::new();
    for line in r.stdout.lines() {
        let line = line.trim();
        if let Some((name, oid)) = line.split_once(' ') {
            let oid = oid.trim();
            if !name.is_empty() && !oid.is_empty() {
                refs.insert(name.to_string(), oid.to_string());
            }
        }
    }
    Ok(refs)
}

fn capture_ref_snapshot(repo_path: &Path) -> DirectRefSnapshot {
    // Pre-turn: swallowing `for-each-ref` failure is fail-closed (fewer excluded tips).
    let refs = list_refs_map(repo_path).unwrap_or_default();
    let mut tips: BTreeSet<String> = refs.values().cloned().collect();
    if let Some(h) = resolve_commit(repo_path, "HEAD") {
        tips.insert(h);
    }
    DirectRefSnapshot {
        refs,
        tips: tips.into_iter().collect(),
    }
}

fn short_ref_label(ref_name: &str) -> String {
    let short = ref_name
        .strip_prefix("refs/heads/")
        .or_else(|| ref_name.strip_prefix("refs/tags/"))
        .or_else(|| ref_name.strip_prefix("refs/remotes/"))
        .or_else(|| ref_name.strip_prefix("refs/"))
        .unwrap_or(ref_name);
    format!("`{short}`")
}

/// The commits reachable from `after_head` that no ref (nor `HEAD`) reached before the turn:
/// the commits made during it, by the AI or by the user. Switching to a branch, resetting, or
/// fast-forwarding onto commits that already existed yields none. Fails closed (`Err`) if
/// `after_head` cannot be resolved or `git rev-list` fails.
fn list_new_commits(
    repo_path: &Path,
    after_head: &str,
    pre_ref_tips: &[String],
    pre_head: Option<&str>,
) -> Result<Vec<String>> {
    // Verify `after_head` resolves before passing `--ignore-missing` (which would otherwise exit 0
    // with empty output if `after_head` were corrupt or missing).
    if resolve_commit(repo_path, after_head).is_none() {
        return Err(ParleyError::Git(format!(
            "cannot resolve commit `{after_head}` for turn commit scan"
        )));
    }
    let parse = |stdout: &str| -> Vec<String> {
        stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    // On stdin: a repo can have more refs than fit on a command line.
    let mut input = format!("{after_head}\n");
    for tip in pre_ref_tips {
        input.push('^');
        input.push_str(tip);
        input.push('\n');
    }
    if let Ok(r) = run_git_with_stdin(
        repo_path,
        &["rev-list", "--ignore-missing", "--stdin"],
        input.as_bytes(),
    ) {
        if r.exit_code == 0 {
            return Ok(parse(&r.stdout));
        }
    }
    let not_pre = pre_head.map(|ph| format!("^{ph}"));
    let mut args = vec!["rev-list", "--ignore-missing", after_head];
    if let Some(np) = not_pre.as_deref() {
        args.push(np);
    }
    let r = run_git(repo_path, &args, false)?;
    if r.exit_code == 0 {
        return Ok(parse(&r.stdout));
    }
    Err(ParleyError::Git(format!(
        "git rev-list failed (rc={}): {}",
        r.exit_code,
        r.stderr.trim()
    )))
}

/// The last commit on `after_head`'s first-parent line that is not in `new_commits` (it existed
/// before the turn): diffing from it to `after_head` shows what the turn's commits changed on
/// the current line. `Ok(None)` when the whole line is new (an unborn repo's first commits or
/// an orphan branch): diff from the empty tree.
fn pre_existing_base(
    repo_path: &Path,
    after_head: &str,
    new_commits: &[String],
) -> Result<Option<String>> {
    let new_set: BTreeSet<&str> = new_commits.iter().map(String::as_str).collect();
    let n = (new_commits.len() + 1).to_string();
    let r = run_git(
        repo_path,
        &["rev-list", "--first-parent", "-n", &n, after_head],
        false,
    )?;
    if r.exit_code != 0 {
        return Err(ParleyError::Git(format!(
            "git rev-list --first-parent failed (rc={}): {}",
            r.exit_code,
            r.stderr.trim()
        )));
    }
    Ok(r.stdout
        .lines()
        .map(str::trim)
        .find(|c| !c.is_empty() && !new_set.contains(c))
        .map(str::to_string))
}

fn commit_parents(repo_path: &Path, commit: &str) -> Option<Vec<String>> {
    let r = run_git(repo_path, &["rev-list", "--parents", "-n", "1", commit], false).ok()?;
    if r.exit_code != 0 {
        return None;
    }
    let mut parts = r.stdout.split_whitespace();
    parts.next()?; // skip `commit` itself
    Some(parts.map(str::to_string).collect())
}

/// Detect a same-branch `git commit --amend` (including amending a 0-parent root commit, or
/// amending and stacking follow-up commits on top). Returns the earliest new commit on
/// `after_head`'s first-parent line that replaced `pre_head` with the same parent list, while
/// distinguishing `git reset --hard HEAD~1 && git commit` via HEAD's reflog when available.
fn detect_same_branch_amend(
    repo_path: &Path,
    pre_head: &str,
    after_head: &str,
    new_commits: &[String],
) -> Option<String> {
    if new_commits.is_empty() {
        return None;
    }
    let new_set: BTreeSet<&str> = new_commits.iter().map(String::as_str).collect();
    let n = (new_commits.len() + 1).to_string();
    let r = run_git(
        repo_path,
        &["rev-list", "--first-parent", "-n", &n, after_head],
        false,
    )
    .ok()?;
    if r.exit_code != 0 {
        return None;
    }
    let mut earliest_new: Option<String> = None;
    for c in r.stdout.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if new_set.contains(c) {
            earliest_new = Some(c.to_string());
        } else {
            break;
        }
    }
    let earliest = earliest_new?;
    let pre_parents = commit_parents(repo_path, pre_head)?;
    let new_parents = commit_parents(repo_path, &earliest)?;
    if pre_parents != new_parents {
        return None;
    }
    // Distinguish `git commit --amend` from `reset`/`checkout -B`/detached rewind + new commit via
    // HEAD reflog (all share the exact same parent list). If reflog is disabled/empty or truncated,
    // default to anchoring against `pre_head`.
    if let Ok(rl) = run_git(
        repo_path,
        &["log", "-g", "-n", "32", "--format=%H %gs", "HEAD"],
        false,
    ) {
        if rl.exit_code == 0 {
            let mut saw_earliest_msg: Option<&str> = None;
            let mut saw_move_before_pre = false;
            for line in rl.stdout.lines() {
                let line = line.trim();
                let Some((sha, msg)) = line.split_once(' ') else {
                    continue;
                };
                if sha == earliest && saw_earliest_msg.is_none() {
                    saw_earliest_msg = Some(msg);
                } else if saw_earliest_msg.is_some() {
                    if sha == pre_head {
                        break;
                    }
                    if msg.starts_with("reset:")
                        || msg.starts_with("checkout:")
                        || msg.starts_with("branch:")
                    {
                        saw_move_before_pre = true;
                    }
                }
            }
            if let Some(msg) = saw_earliest_msg {
                if msg.starts_with("commit (amend):") {
                    return Some(earliest);
                }
                if msg.starts_with("commit:")
                    || msg.starts_with("commit (initial):")
                    || saw_move_before_pre
                {
                    return None;
                }
            }
        }
    }
    Some(earliest)
}

/// Filter `worktree_fingerprint` after `HEAD` became unborn (e.g. `git checkout --orphan newbr`
/// without committing yet) so unchanged files staged from `pre_head` are not reported as newly
/// added changes.
fn filter_after_for_orphan_unborn(
    repo_path: &Path,
    pre_head: &str,
    raw_after: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut keep = BTreeSet::<String>::new();
    if let Ok(r) = run_git(
        repo_path,
        &["diff", "--name-only", "--no-renames", "-z", pre_head],
        false,
    ) {
        if r.exit_code == 0 {
            keep.extend(
                r.stdout
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
        }
    }
    if let Ok(r) = run_git(
        repo_path,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
        false,
    ) {
        if r.exit_code == 0 {
            let mut entries = r.stdout.split('\0');
            while let Some(entry) = entries.next() {
                if entry.len() < 4 {
                    continue;
                }
                let code = &entry[..2];
                let rel = &entry[3..];
                if code.contains('R') || code.contains('C') {
                    let _ = entries.next();
                }
                if code == "??" {
                    keep.insert(rel.to_string());
                }
            }
        }
    }
    raw_after
        .into_iter()
        .filter(|(rel, _)| keep.contains(rel))
        .collect()
}

/// Scan the commits made during a Direct turn (`new_commits`, from [`list_new_commits`]) using
/// raw tree diffs + `git cat-file --batch-check` / `--batch`, failing closed (`Err`) on git errors.
///
/// - Merge commits are diffed strictly against their first parent (`--diff-merges=first-parent`),
///   immune to user `log.diffMerges` configuration.
/// - If `amend_anchor = Some((amended_sha, pre_head_sha))`, `amended_sha` is diffed against
///   `pre_head_sha` instead of its parent so amending a normal or root commit does not re-scan
///   unchanged pre-turn files, while any other commits in `new_commits` are still scanned
///   individually against their (first) parent.
/// - Inspects committed blob objects directly via `git cat-file`, immune to `.gitattributes`
///   (`-diff`/`binary`), `diff.<driver>.textconv`, and cross-commit patch-size truncation, and
///   enforces `max_file_size_mb` on both text and binary committed blobs.
fn scan_kept_commit_history(
    repo_path: &Path,
    new_commits: &[String],
    amend_anchor: Option<(&str, &str)>,
    repo_cfg: &RepoConfig,
) -> Result<Vec<String>> {
    if new_commits.is_empty() {
        return Ok(Vec::new());
    }

    let mut hist_added_or_mod = BTreeSet::<String>::new();
    let mut hist_deleted = BTreeSet::<String>::new();
    let mut blobs_to_check = BTreeMap::<String, BTreeSet<String>>::new();

    if let Some((amended_sha, pre_head_sha)) = amend_anchor {
        let r = run_git(
            repo_path,
            &[
                "diff",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-z",
                pre_head_sha,
                amended_sha,
            ],
            false,
        )?;
        if r.exit_code != 0 {
            return Err(ParleyError::Git(format!(
                "git diff --raw failed for amended commit (rc={}): {}",
                r.exit_code,
                r.stderr.trim()
            )));
        }
        parse_raw_diff_z_into(
            &r.stdout,
            &mut hist_added_or_mod,
            &mut hist_deleted,
            &mut blobs_to_check,
        );
    }

    let regular_commits: Vec<&str> = new_commits
        .iter()
        .map(String::as_str)
        .filter(|c| amend_anchor.map(|(a, _)| *c != a).unwrap_or(true))
        .collect();

    if !regular_commits.is_empty() {
        let input: String = regular_commits.iter().map(|c| format!("{c}\n")).collect();
        for merges in [false, true] {
            // `--no-walk`: exactly the listed commits, each diffed against its (first) parent.
            // `--diff-merges=first-parent` overrides any user `log.diffMerges` config (e.g. `off`).
            let mut args: Vec<&str> = vec!["log", "--no-walk=unsorted", "--stdin", "--format="];
            if merges {
                args.extend(["--merges", "--diff-merges=first-parent"]);
            } else {
                args.push("--no-merges");
            }
            args.extend(["--raw", "--no-abbrev", "--no-renames", "-z"]);
            let r = run_git_with_stdin(repo_path, &args, input.as_bytes())?;
            if r.exit_code != 0 {
                return Err(ParleyError::Git(format!(
                    "git log --raw failed (rc={}): {}",
                    r.exit_code,
                    r.stderr.trim()
                )));
            }
            parse_raw_diff_z_into(
                &r.stdout,
                &mut hist_added_or_mod,
                &mut hist_deleted,
                &mut blobs_to_check,
            );
        }
    }

    if hist_added_or_mod.is_empty() && hist_deleted.is_empty() {
        return Ok(Vec::new());
    }

    let mut blocks = Vec::new();

    for rel in &hist_added_or_mod {
        let norm = rel.replace('\\', "/");
        if is_sensitive_path(&norm) {
            blocks.push(format!("Sensitive file modified: {norm}"));
        }
    }

    for rel in &hist_deleted {
        let norm = rel.replace('\\', "/");
        if is_protected_config_path(&norm) {
            blocks.push(format!("Protected config file deleted: {norm}"));
        }
    }

    if hist_deleted.len() > repo_cfg.max_deleted_files {
        blocks.push(format!(
            "Deleted {} files (threshold: {})",
            hist_deleted.len(),
            repo_cfg.max_deleted_files
        ));
    }

    if !blobs_to_check.is_empty() {
        let max_bytes = (repo_cfg.max_file_size_mb * 1024.0 * 1024.0) as u64;
        let secret_scan_cap = max_bytes.min(64 * 1024 * 1024);

        let mut oid_input = String::with_capacity(blobs_to_check.len() * 42);
        for oid in blobs_to_check.keys() {
            oid_input.push_str(oid);
            oid_input.push('\n');
        }
        let check = run_git_with_stdin(
            repo_path,
            &["cat-file", "--batch-check=%(objectname) %(objectsize) %(objecttype)"],
            oid_input.as_bytes(),
        )?;
        if check.exit_code != 0 {
            return Err(ParleyError::Git(format!(
                "git cat-file --batch-check failed (rc={}): {}",
                check.exit_code,
                check.stderr.trim()
            )));
        }

        let mut oids_to_scan: Vec<(String, u64)> = Vec::new();
        for line in check.stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line.ends_with(" missing") {
                return Err(ParleyError::Git(format!(
                    "git cat-file --batch-check reported missing object: {line}"
                )));
            }
            let mut parts = line.split_ascii_whitespace();
            let (Some(oid), Some(size_s), Some(obj_type)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(ParleyError::Git(format!(
                    "unexpected git cat-file --batch-check line: `{line}`"
                )));
            };
            if obj_type != "blob" {
                continue;
            }
            let size: u64 = size_s.parse().map_err(|_| {
                ParleyError::Git(format!(
                    "invalid blob size `{size_s}` for object `{oid}`"
                ))
            })?;
            if size > max_bytes {
                let mb = size as f64 / (1024.0 * 1024.0);
                if let Some(paths) = blobs_to_check.get(oid) {
                    for rel in paths {
                        blocks.push(format!(
                            "File exceeds {:.1} MB limit: {} ({:.2} MB)",
                            repo_cfg.max_file_size_mb, rel, mb
                        ));
                    }
                }
            } else if size > 0 && size <= secret_scan_cap {
                oids_to_scan.push((oid.to_string(), size));
            }
        }

        // Stream non-oversized blobs in <= 8 MiB batches to bound peak memory while scanning every
        // line of every unique blob without any cross-commit truncation.
        const BATCH_BYTES_LIMIT: u64 = 8 * 1024 * 1024;
        let mut idx = 0usize;
        while idx < oids_to_scan.len() {
            let mut chunk_bytes = 0u64;
            let start = idx;
            while idx < oids_to_scan.len() {
                let sz = oids_to_scan[idx].1;
                if idx > start && chunk_bytes.saturating_add(sz) > BATCH_BYTES_LIMIT {
                    break;
                }
                chunk_bytes = chunk_bytes.saturating_add(sz);
                idx += 1;
            }
            let chunk = &oids_to_scan[start..idx];
            let mut batch_in = String::with_capacity(chunk.len() * 42);
            for (oid, _) in chunk {
                batch_in.push_str(oid);
                batch_in.push('\n');
            }
            let (rc, raw_stdout, stderr) =
                run_git_bytes_with_stdin(repo_path, &["cat-file", "--batch"], batch_in.as_bytes())?;
            if rc != 0 {
                return Err(ParleyError::Git(format!(
                    "git cat-file --batch failed (rc={rc}): {}",
                    stderr.trim()
                )));
            }
            let mut pos = 0usize;
            for (expected_oid, _) in chunk {
                let Some(nl_rel) = raw_stdout[pos..].iter().position(|&b| b == b'\n') else {
                    return Err(ParleyError::Git(format!(
                        "unexpected EOF in git cat-file --batch for `{expected_oid}`"
                    )));
                };
                let header = std::str::from_utf8(&raw_stdout[pos..pos + nl_rel])
                    .unwrap_or("")
                    .trim_end_matches('\r');
                pos += nl_rel + 1;
                let mut parts = header.split_ascii_whitespace();
                let oid = parts.next().unwrap_or("");
                let kind = parts.next().unwrap_or("");
                let size: usize = parts.next().and_then(|s| s.parse().ok()).ok_or_else(|| {
                    ParleyError::Git(format!(
                        "unexpected git cat-file --batch header for `{expected_oid}`: `{header}`"
                    ))
                })?;
                if kind != "blob" || pos.saturating_add(size) > raw_stdout.len() {
                    return Err(ParleyError::Git(format!(
                        "malformed git cat-file --batch payload for `{expected_oid}`"
                    )));
                }
                let blob = &raw_stdout[pos..pos + size];
                pos += size;
                if raw_stdout.get(pos) == Some(&b'\n') {
                    pos += 1;
                }
                // Skip true binary blobs (same NUL-byte check as `safety::scan_direct_paths`).
                if !blob.contains(&0u8) {
                    let text = String::from_utf8_lossy(blob);
                    let mut found_label: Option<&'static str> = None;
                    for line in text.lines() {
                        if let Some(label) = scan_secret_line(line) {
                            found_label = Some(label);
                            break;
                        }
                    }
                    if let Some(label) = found_label {
                        if let Some(paths) = blobs_to_check.get(oid) {
                            for rel in paths {
                                blocks.push(format!(
                                    "Potential secret ({label}) detected in {}",
                                    rel.replace('\\', "/")
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut deduped = Vec::new();
    for b in blocks {
        if !deduped.contains(&b) {
            deduped.push(b);
        }
    }
    Ok(deduped)
}

/// Build diff entries when a non-blocked card also carries a `commit_diff` (unborn initial commit,
/// branch switch, or history rewrite): paths present in BOTH `entries` (uncommitted edits) and
/// `committed_set` are diffed once from `commit_diff_base` -> disk (so they are excluded from
/// `commit_diff` without duplicating hunks or leaking cross-branch diffs).
fn build_diff_entries_for_commit_overlap(
    entries: &[DirectRevertEntry],
    committed_set: &BTreeSet<&str>,
    commit_diff_base: Option<&Option<String>>,
    direct_pre_head: Option<&str>,
    direct_pre_backups: &HashMap<String, String>,
) -> Vec<DirectRevertEntry> {
    let Some(base_opt) = commit_diff_base else {
        return entries.to_vec();
    };
    entries
        .iter()
        .map(|e| {
            let mut de = e.clone();
            if committed_set.contains(de.rel.as_str()) {
                match base_opt {
                    None => {
                        // Commit diff starts from the empty tree (unborn initial commit or orphan
                        // branch). Only reuse a pre-turn backup when the repo itself started unborn.
                        if direct_pre_head.is_none() {
                            if let Some(backup) = direct_pre_backups.get(&de.rel) {
                                de.existed_before = true;
                                de.pre_backup_path = backup.clone();
                                de.before_rev.clear();
                                return de;
                            }
                        }
                        de.existed_before = false;
                        de.was_tracked = false;
                        de.pre_backup_path.clear();
                        de.before_rev.clear();
                    }
                    Some(base_sha) => {
                        // Reuse a pre-turn dirty backup only when `commit_diff` is anchored on the
                        // exact same pre-turn commit (`direct_pre_head == base_sha`, e.g. amend).
                        if direct_pre_head == Some(base_sha.as_str()) {
                            if let Some(backup) = direct_pre_backups.get(&de.rel) {
                                de.existed_before = true;
                                de.pre_backup_path = backup.clone();
                                de.before_rev.clear();
                                return de;
                            }
                        }
                        // Anchor directly to `base_sha`: `build_direct_turn_diff` runs
                        // `git show <base_sha>:<rel>` and treats missing paths as `/dev/null`,
                        // handling added, modified, and uncommitted-deleted paths uniformly.
                        de.existed_before = true;
                        de.was_tracked = true;
                        de.pre_backup_path.clear();
                        de.before_rev = base_sha.clone();
                    }
                }
            }
            de
        })
        .collect()
}

#[derive(Debug, Default)]
struct DirectPostTurnGit {
    after: BTreeMap<String, String>,
    /// Files covered by committed changes on the card (full `ph..ah` for kept FF ranges, or
    /// `base..ah` for Arm 3 / unborn / Direct RO).
    committed_files: Vec<String>,
    /// Subset of `committed_files` belonging to commits made during this turn (fed to
    /// `scan_direct_paths`, excluding pre-existing commits skipped by `list_new_commits`).
    scan_committed_files: Vec<String>,
    commit_diff: String,
    /// Exact base commit used to build `commit_diff` (`Some(Some(sha))` = commit `sha`,
    /// `Some(None)` = empty tree, `None` = no `commit_diff`).
    commit_diff_base: Option<Option<String>>,
    head_moved_sha: Option<String>,
    direct_head_hard_block: Option<String>,
    direct_head_warning: Option<String>,
    kept_commits: Option<KeptTurnCommits>,
    post_head_tracked: Option<BTreeSet<String>>,
    commit_scan_blocks: Vec<String>,
    extra_warnings: Vec<String>,
    /// Non-HEAD refs created or moved to new commits during a Direct Read-Only turn
    /// (`(ref_name, post_oid)`), deduplicated across parallel RO siblings.
    side_ref_moves: Vec<(String, String)>,
    became_unborn: bool,
}

fn run_single_file_diff(
    repo_path: &Path,
    rel_posix: &str,
    before_path: Option<&Path>,
    after_path: Option<&Path>,
    empty_file: &Path,
) -> String {
    let left = before_path.unwrap_or(empty_file);
    let right = after_path.unwrap_or(empty_file);
    let left_s = left.to_string_lossy().to_string();
    let right_s = right.to_string_lossy().to_string();
    let Ok(out) = run_git(
        repo_path,
        &[
            "diff",
            "--no-index",
            "--no-color",
            "--binary",
            "--",
            &left_s,
            &right_s,
        ],
        false,
    ) else {
        return String::new();
    };
    // `git diff --no-index` returns exit code 1 when files differ, 0 when identical.
    if out.stdout.trim().is_empty() {
        return String::new();
    }

    let mut rewritten = Vec::new();
    let mut lines = out.stdout.lines();
    if let Some(first) = lines.next() {
        if first.starts_with("diff --git ") {
            rewritten.push(format!("diff --git a/{rel_posix} b/{rel_posix}"));
        } else {
            rewritten.push(first.to_string());
        }
    }
    let mut seen_minus = false;
    let mut seen_plus = false;
    for line in lines {
        if !seen_minus && line.starts_with("--- ") {
            seen_minus = true;
            if before_path.is_some() {
                rewritten.push(format!("--- a/{rel_posix}"));
            } else {
                rewritten.push("--- /dev/null".to_string());
            }
            continue;
        }
        if !seen_plus && line.starts_with("+++ ") {
            seen_plus = true;
            if after_path.is_some() {
                rewritten.push(format!("+++ b/{rel_posix}"));
            } else {
                rewritten.push("+++ /dev/null".to_string());
            }
            continue;
        }
        rewritten.push(line.to_string());
    }
    let mut joined = rewritten.join("\n");
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn build_direct_turn_diff(
    repo_path: &Path,
    entries: &[DirectRevertEntry],
    scratch_dir: &Path,
) -> Result<String> {
    std::fs::create_dir_all(scratch_dir)?;
    let empty_file = scratch_dir.join("__empty__.tmp");
    std::fs::write(&empty_file, b"")?;

    let mut combined = String::new();
    for (idx, entry) in entries.iter().enumerate() {
        let rel_posix = entry.rel.replace('\\', "/");
        let after_disk = repo_path.join(&entry.rel);
        let after_opt = if after_disk.is_file() {
            Some(after_disk.as_path())
        } else {
            None
        };

        let temp_head = scratch_dir.join(format!("head_{idx}.tmp"));
        let before_opt: Option<PathBuf> = if !entry.existed_before {
            None
        } else if !entry.pre_backup_path.is_empty() && Path::new(&entry.pre_backup_path).is_file() {
            Some(PathBuf::from(&entry.pre_backup_path))
        } else if entry.was_tracked {
            let rev = if entry.before_rev.is_empty() { "HEAD" } else { entry.before_rev.as_str() };
            let spec = format!("{rev}:{rel_posix}");
            if let Ok((0, stdout, _)) = run_git_bytes(repo_path, &["show", &spec], false) {
                let _ = std::fs::write(&temp_head, &stdout);
                Some(temp_head.clone())
            } else {
                None
            }
        } else {
            None
        };

        let chunk = run_single_file_diff(
            repo_path,
            &rel_posix,
            before_opt.as_deref(),
            after_opt,
            &empty_file,
        );
        combined.push_str(&chunk);
        let _ = std::fs::remove_file(&temp_head);
    }
    let _ = std::fs::remove_file(&empty_file);
    Ok(combined)
}

fn apply_direct_revert_manifest(manifest: &DirectRevertManifest) -> (Vec<String>, Vec<String>, Vec<String>) {
    let repo = Path::new(&manifest.repo_path);
    let mut restored = Vec::new();
    let mut deleted = Vec::new();
    let mut warnings = Vec::new();

    for entry in &manifest.entries {
        let target = repo.join(&entry.rel);
        if entry.existed_before {
            if !entry.pre_backup_path.is_empty() && Path::new(&entry.pre_backup_path).is_file() {
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::copy(&entry.pre_backup_path, &target) {
                    Ok(_) => restored.push(entry.rel.clone()),
                    Err(e) => warnings.push(format!("Failed to restore {}: {e}", entry.rel)),
                }
            } else if entry.was_tracked && !entry.was_dirty_before {
                // Working tree only when restoring from an older commit: clear any uncommitted
                // staged edit on this path first (leaving unrelated staged files untouched),
                // then restore worktree content from `before_rev`.
                let res = if entry.before_rev.is_empty() {
                    run_git(
                        repo,
                        &["-c", "core.autocrlf=false", "checkout", "HEAD", "--", &entry.rel],
                        true,
                    )
                } else {
                    let _ = run_git(repo, &["reset", "-q", "HEAD", "--", &entry.rel], false);
                    let source = format!("--source={}", entry.before_rev);
                    run_git(
                        repo,
                        &[
                            "-c",
                            "core.autocrlf=false",
                            "restore",
                            &source,
                            "--worktree",
                            "--",
                            &entry.rel,
                        ],
                        true,
                    )
                };
                match res {
                    Ok(_) => restored.push(entry.rel.clone()),
                    Err(e) => warnings.push(format!("Failed to git checkout {}: {e}", entry.rel)),
                }
            } else if entry.was_dirty_before {
                warnings.push(format!(
                    "No pre-turn backup for pre-existing uncommitted edit {}; left as-is to avoid clobbering it",
                    entry.rel
                ));
            } else {
                warnings.push(format!(
                    "No pre-turn backup available for untracked file {}",
                    entry.rel
                ));
            }
        } else {
            if target.symlink_metadata().is_ok() {
                match std::fs::remove_file(&target) {
                    Ok(_) => {
                        deleted.push(entry.rel.clone());
                        // Remove empty parent directories up to repo root.
                        let mut cur = target.parent();
                        while let Some(dir) = cur {
                            if dir == repo || !dir.starts_with(repo) {
                                break;
                            }
                            if std::fs::remove_dir(dir).is_err() {
                                break;
                            }
                            cur = dir.parent();
                        }
                    }
                    Err(e) => warnings.push(format!("Failed to delete {}: {e}", entry.rel)),
                }
            }
            if !entry.was_dirty_before && is_git_repo(repo) {
                // If the turn staged the new path (e.g. `git mv a b` or `git add b`), also
                // remove it from the index so revert leaves git status completely clean.
                let unstage = run_git(repo, &["reset", "-q", "HEAD", "--", &entry.rel], false);
                if !matches!(unstage, Ok(ref r) if r.exit_code == 0) {
                    let _ = run_git(
                        repo,
                        &["rm", "--cached", "-q", "--ignore-unmatch", "--", &entry.rel],
                        false,
                    );
                }
            }
        }
    }

    (restored, deleted, warnings)
}

/// Before reverting a direct-edit card whose turn left commits in place, move the branch back
/// over them (soft: the files are restored afterwards from the manifest). Returns a warning
/// instead when the branch moved on since the turn; then only the files are restored.
fn undo_direct_turn_commits(manifest: &DirectRevertManifest) -> Option<String> {
    if manifest.commit_from.is_empty() || manifest.commit_to.is_empty() {
        return None;
    }
    let repo = Path::new(&manifest.repo_path);
    let short = |s: &str| s[..s.len().min(10)].to_string();
    let range = format!("{}..{}", short(&manifest.commit_from), short(&manifest.commit_to));
    let head = resolve_commit(repo, "HEAD");
    let branch = get_symbolic_branch(repo).unwrap_or_default();
    if head.as_deref() != Some(manifest.commit_to.as_str()) || branch != manifest.commit_branch {
        return Some(format!(
            "这一轮期间多出来的提交（{range}）没有撤销：之后分支又变了。文件已经恢复成这一轮之前的样子，作为未提交的改动留着。"
        ));
    }
    let reset_ok = run_git(repo, &["reset", "--soft", "-q", &manifest.commit_from], false)
        .map(|r| r.exit_code == 0)
        .unwrap_or(false);
    if !reset_ok {
        return Some(format!(
            "这一轮期间多出来的提交（{range}）没能撤销。文件已经恢复成这一轮之前的样子，作为未提交的改动留着。"
        ));
    }
    // The index still holds the undone commits' content: put those paths back to `HEAD`.
    for p in &manifest.commit_paths {
        let _ = run_git(repo, &["reset", "-q", "--", p], false);
    }
    None
}

/// What merging an isolated change card merges: the card's own commit (plus any earlier
/// unmerged turns beneath it on the member's branch), never later turns stacked on top.
/// Cards without a recorded commit fall back to the whole branch.
fn isolated_card_merge_ref(att: &RoomAttachment) -> Result<String> {
    if att.commit_sha.is_empty() {
        return Ok(att.branch_name.clone());
    }
    let repo = Path::new(&att.repo_path);
    if !branch_exists(repo, &att.branch_name) || !is_ancestor(repo, &att.commit_sha, &att.branch_name) {
        return Err(ParleyError::Conflict(format!(
            "This turn's change is no longer on `{}` (already merged, discarded or deleted).",
            att.branch_name
        )));
    }
    Ok(att.commit_sha.clone())
}

pub(crate) fn tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    let skip = total - max_chars;
    let start = s.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(0);
    format!("…(truncated {skip} chars)…\n{}", &s[start..])
}

/// A thinking step is stored whole (it can be opened in the chat); only a runaway one loses its start.
const MAX_THINKING_CHARS: usize = 20_000;
const MAX_NARRATION_CHARS: usize = 20_000;

fn narration_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let end = trimmed
        .char_indices()
        .nth(keep)
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());
    format!("{}…", &trimmed[..end])
}

/// Narration steps whose text the finished reply starts with. A draft becomes narration as soon as
/// a tool runs, but only the end of the turn tells whether it was the answer after all.
fn narration_repeated_in_reply(drafts: &[(i64, String)], reply: &str) -> Vec<i64> {
    for first in 0..drafts.len() {
        let mut rest = reply.trim_start();
        let mut ids = Vec::new();
        for (id, draft) in &drafts[first..] {
            let Some(after) = rest.strip_prefix(draft.trim()) else {
                break;
            };
            ids.push(*id);
            rest = after.trim_start();
        }
        if !ids.is_empty() {
            return ids;
        }
    }
    Vec::new()
}

/// True when a finished member message produced real, non-reverted repository changes.
fn message_made_code_progress(m: &RoomMessageRecord) -> bool {
    m.status == RoomMessageStatus::Done
        && m.attachment.as_ref().is_some_and(|att| {
            att.kind == "code_change"
                && !att.reverted
                && (att.total_files > 0
                    || !att.changed_files.is_empty()
                    || !att.commit_sha.is_empty())
        })
}

/// Sent into the same session when a member finished its turn without writing anything.
const EMPTY_REPLY_PROMPT: &str = "Your last turn ended without any visible text: the user sees an empty reply. Write your complete reply to the latest messages now, in the user's language. Build on what you already read and worked out; run tools again only if something is really missing.";

/// The reply of the second attempt with the usage of both.
fn merge_second_attempt(first: TurnResult, second: TurnResult) -> TurnResult {
    let base = if second.ok { second.clone() } else { first.clone() };
    TurnResult {
        input_tokens: first.input_tokens + second.input_tokens,
        cache_read_tokens: first.cache_read_tokens + second.cache_read_tokens,
        output_tokens: first.output_tokens + second.output_tokens,
        duration_sec: first.duration_sec + second.duration_sec,
        api_calls: match (first.api_calls, second.api_calls) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        },
        ..base
    }
}

fn batch_made_code_progress(batch: &[RoomMessageRecord]) -> bool {
    batch.iter().any(message_made_code_progress)
}

fn batch_ran_tools(batch: &[RoomMessageRecord]) -> bool {
    batch.iter().any(|m| {
        m.steps.iter().any(|s| {
            matches!(
                s.kind.as_str(),
                "tool" | "command" | "skill" | crate::rooms::subagents::SUBAGENT_STEP
            )
        })
    })
}

/// Guard unlimited (`auto_chat_max_rounds == 0`) relays against fruitless loops:
/// - 3 consecutive self-handoffs (`A-A-A`) without code progress;
/// - Pure talk-only alternating ping-pong (`A-B-A-B-A`, 4 prior handoffs, zero tools & zero code);
/// - Sustained read-only tool alternating loop (8 prior handoffs = 4 full exchanges with zero code).
/// Callers clear `history` whenever a batch commits real non-reverted code changes, so legitimate
/// multi-stage 2-AI dev workflows (`Reviewer <-> Executor`) never get falsely interrupted.
fn should_trigger_ping_pong_guard(
    history: &[(Vendor, bool)],
    next_vendor: Vendor,
    current_batch_ran_tools: bool,
) -> bool {
    let n = history.len();
    let is_self_loop =
        n >= 2 && history[n - 1].0 == next_vendor && history[n - 2].0 == next_vendor;
    if is_self_loop {
        return true;
    }
    let is_alternating = |window: usize| -> bool {
        n >= window
            && next_vendor != history[n - 1].0
            && (0..window).all(|k| {
                let expected = if k % 2 == 0 {
                    next_vendor
                } else {
                    history[n - 1].0
                };
                history[n - window + k].0 == expected
            })
    };
    let is_pure_chat_ping_pong = is_alternating(4)
        && !current_batch_ran_tools
        && history[n - 4..].iter().all(|&(_, ran_tools)| !ran_tools);
    let is_readonly_tool_ping_pong = is_alternating(8);
    is_pure_chat_ping_pong || is_readonly_tool_ping_pong
}

fn thinking_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let total = trimmed.chars().count();
    if total <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let skip = total - keep;
    let start = trimmed
        .char_indices()
        .nth(skip)
        .map(|(i, _)| i)
        .unwrap_or(0);
    format!("…{}", &trimmed[start..])
}

fn strip_porcelain_prefix(line: &str) -> &str {
    if line.len() >= 3 && line.as_bytes()[2] == b' ' {
        line[3..].trim()
    } else {
        line.trim()
    }
}

impl ParleyEngine {
    pub(crate) fn room_control(&self, room_id: &str) -> Arc<RoomControl> {
        let mut map = self
            .inner
            .room_controls
            .lock()
            .expect("room_controls lock");
        map.entry(room_id.to_string())
            .or_insert_with(|| Arc::new(RoomControl::new()))
            .clone()
    }

    fn supersede_auto_chat_round(&self, room_id: &str, ctrl: &RoomControl) {
        if ctrl.auto_chat_round.swap(0, Ordering::SeqCst) > 0 {
            self.inner.events.emit(
                "room.auto_chat.state",
                json!({
                    "room_id": room_id,
                    "active": false,
                    "round": 0,
                    "reason": "superseded",
                }),
                room_id,
            );
        }
    }

    fn cancel_aborted_placeholders(
        &self,
        room_id: &str,
        ctrl: &RoomControl,
        pairs: &[(Vendor, i64)],
    ) {
        for &(v, mid) in pairs {
            let flag = ctrl.get_or_register_cancel(mid, v);
            flag.store(true, Ordering::SeqCst);
            ctrl.unregister_cancel(mid);
            if let Ok(finished) = self.inner.storage.finish_room_message(
                mid,
                &RoomMessageFinish {
                    status: RoomMessageStatus::Cancelled,
                    content_md: String::new(),
                    mentions: Vec::new(),
                    attachment: None,
                    duration_sec: 0.0,
                    input_tokens: 0,
                    cache_read_tokens: 0,
                    output_tokens: 0,
                    error: "Cancelled".to_string(),
                },
            ) {
                self.inner.events.emit(
                    "room.message.finished",
                    json!({ "room_id": room_id, "message": finished }),
                    room_id,
                );
            }
        }
    }

    pub(crate) fn resource_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self
            .inner
            .resource_locks
            .lock()
            .expect("resource_locks lock");
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub(crate) fn slot_resource_lock(&self, repo_path: &Path, vendor: Vendor) -> Arc<AsyncMutex<()>> {
        self.resource_lock(&format!("slot:{}:{}", repo_slug(repo_path), vendor.as_str()))
    }

    pub(crate) fn direct_repo_rwlock(&self, repo_path: &Path) -> Arc<FolderAccessLock> {
        let key = repo_slug(repo_path);
        let mut map = self
            .inner
            .direct_repo_rwlocks
            .lock()
            .expect("direct_repo_rwlocks lock");
        map.entry(key)
            .or_insert_with(|| Arc::new(FolderAccessLock::new()))
            .clone()
    }

    /// Acquire an async mutex cooperatively checking `cancel` every 25ms so Stop / Delete /
    /// Shutdown never stall behind another room's `slot_lock` or `entry_route_lock`.
    pub(crate) async fn acquire_mutex_cancellable(
        lock: &Arc<AsyncMutex<()>>,
        cancel: &AtomicBool,
    ) -> Result<OwnedMutexGuard<()>> {
        if cancel.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }
        if let Ok(guard) = lock.clone().try_lock_owned() {
            return Ok(guard);
        }
        let fut = lock.clone().lock_owned();
        tokio::pin!(fut);
        loop {
            tokio::select! {
                biased;
                guard = &mut fut => {
                    if cancel.load(Ordering::SeqCst) {
                        drop(guard);
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                    return Ok(guard);
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                }
            }
        }
    }

    /// Global per-engine shared execution semaphore for `Claude` + `Codex`
    /// (`MAX_CONCURRENT_RESTRICTED_WORKERS = 3` permits) shared across all rooms, turns, jobs,
    /// and compactions so up to 3 local `Claude`/`Codex` worker subprocesses run concurrently
    /// while additional requests queue cleanly. `Vendor::Agy` is unconstrained.
    pub fn restricted_exec_semaphore(&self) -> Arc<Semaphore> {
        self.inner.restricted_exec_sem.clone()
    }

    /// Backward-compatible alias for [`Self::restricted_exec_semaphore`].
    pub fn claude_exec_semaphore(&self) -> Arc<Semaphore> {
        self.restricted_exec_semaphore()
    }

    /// Acquire the global `Claude`/`Codex` worker permit with cooperative cancellation support so
    /// Stop / room deletion / shutdown never hang behind another room's in-flight turn.
    ///
    /// Strict cycle-free global lock order:
    /// `member_lock` -> `restricted_exec_sem` -> `slot_lock` -> `direct_repo_rwlock`.
    /// Always acquired BEFORE `slot_lock` / `direct_repo_rwlock` (and before pre-turn snapshots),
    /// held across any 1-shot in-turn retry, moved into `spawn_blocking` while the CLI runs,
    /// and dropped immediately after the runner loop exits.
    async fn acquire_restricted_permit(&self, cancel: &AtomicBool) -> Result<OwnedSemaphorePermit> {
        if cancel.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }
        let sem = self.restricted_exec_semaphore();
        if let Ok(permit) = sem.clone().try_acquire_owned() {
            return Ok(permit);
        }
        let acquire_fut = sem.acquire_owned();
        tokio::pin!(acquire_fut);
        loop {
            tokio::select! {
                biased;
                res = &mut acquire_fut => {
                    let permit = res.map_err(|_| {
                        ParleyError::Runner("Restricted execution semaphore closed".to_string())
                    })?;
                    if cancel.load(Ordering::SeqCst) {
                        drop(permit);
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                    return Ok(permit);
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                }
            }
        }
    }

    fn decorate_room(&self, mut room: RoomRecord) -> RoomRecord {
        let map = self
            .inner
            .room_controls
            .lock()
            .expect("room_controls lock");
        if let Some(ctrl) = map.get(&room.room_id) {
            room.active_run_count = ctrl.active_run_count();
            room.auto_chat_round = ctrl.auto_chat_round.load(Ordering::SeqCst);
        }
        drop(map);
        if !room.repo_path.trim().is_empty() {
            let (is_git, has_head) = fast_git_workspace_status(Path::new(&room.repo_path));
            room.is_git_repo = is_git;
            room.has_git_head = has_head;
        } else {
            room.is_git_repo = false;
            room.has_git_head = false;
        }
        room
    }

    fn room_model_and_effort(
        &self,
        member: &RoomMemberRecord,
        repo_cfg: &RepoConfig,
    ) -> (String, String) {
        let cfg = self.config_snapshot();
        let vkey = member.vendor.as_str();
        let global_opts = cfg.default_vendor_models.get(vkey);
        let repo_opts = repo_cfg.vendor_models.get(vkey);

        let model = if !member.model.trim().is_empty() {
            member.model.trim().to_string()
        } else if let Some(m) = repo_opts.and_then(|o| o.get("model")).filter(|s| !s.is_empty()) {
            m.clone()
        } else {
            global_opts
                .and_then(|o| o.get("model"))
                .cloned()
                .unwrap_or_default()
        };

        let effort = if !member.effort.trim().is_empty() {
            member.effort.trim().to_string()
        } else if let Some(e) = repo_opts
            .and_then(|o| o.get("effort"))
            .filter(|s| !s.is_empty())
        {
            e.clone()
        } else {
            global_opts
                .and_then(|o| o.get("effort"))
                .cloned()
                .unwrap_or_default()
        };

        (model, effort)
    }

    pub(crate) async fn shutdown_rooms(&self, deadline: Instant) {
        let controls: Vec<Arc<RoomControl>> = {
            let map = self
                .inner
                .room_controls
                .lock()
                .expect("room_controls lock");
            map.values().cloned().collect()
        };
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        for ctrl in controls {
            ctrl.cancel_all_runs();
            handles.extend(ctrl.drain_tasks());
        }
        for mut h in handles {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if tokio::time::timeout(remaining, &mut h).await.is_err() {
                h.abort();
            }
        }
    }

    // --- Public Room Management API ---

    pub fn create_room(&self, req: CreateRoomRequest) -> Result<RoomDetail> {
        let room_id = short_room_id();
        let (repo_path_str, base_branch) = if req.repo_path.trim().is_empty() {
            (String::new(), String::new())
        } else {
            let resolved = validate_workspace_dir(Path::new(req.repo_path.trim()))?;
            let base = if req.base_branch.trim().is_empty() {
                if is_git_repo(&resolved) {
                    get_branch_or_symbolic(&resolved)
                } else {
                    String::new()
                }
            } else {
                req.base_branch.trim().to_string()
            };
            (resolved.to_string_lossy().to_string(), base)
        };

        let title = if !req.title.trim().is_empty() {
            req.title.trim().to_string()
        } else if !repo_path_str.is_empty() {
            Path::new(&repo_path_str)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("新群聊")
                .to_string()
        } else {
            "新群聊".to_string()
        };

        let title_is_default =
            req.title.trim().is_empty() || is_default_room_title(&title, &repo_path_str);
        let max_rounds = req.auto_chat_max_rounds.unwrap_or(0);
        let new_rec = NewRoomRecord {
            room_id: room_id.clone(),
            title,
            repo_path: repo_path_str.clone(),
            base_branch,
            edit_mode: req.edit_mode,
            auto_chat_enabled: req.auto_chat_enabled,
            auto_chat_max_rounds: max_rounds,
            write_lock_sticky: req.write_lock_sticky,
            custom_system_prompt: req
                .custom_system_prompt
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_string(),
            title_is_default,
            collab_mode: req.collab_mode.unwrap_or_else(|| {
                if self.config_snapshot().arbiter.is_enabled() {
                    RoomCollabMode::Auto
                } else {
                    RoomCollabMode::Discuss
                }
            }),
        };
        let room = self.inner.storage.create_room(&new_rec, &req.members)?;

        // Ensure pure-discussion workspace folder exists immediately.
        if repo_path_str.is_empty() {
            let ws = self.config_snapshot().rooms_dir().join(&room_id).join("workspace");
            std::fs::create_dir_all(&ws)?;
        }

        let members = self.inner.storage.list_room_members(&room_id)?;
        let decorated = self.decorate_room(room);
        self.inner.events.emit(
            "room.created",
            json!({ "room": decorated, "members": members }),
            &room_id,
        );

        Ok(RoomDetail {
            room: decorated,
            members,
            messages: Vec::new(),
        })
    }

    pub fn list_rooms(
        &self,
        include_archived: bool,
        repo_path: Option<&str>,
    ) -> Result<Vec<RoomRecord>> {
        let norm_repo = match repo_path {
            Some(p) if !p.trim().is_empty() => {
                Some(normalize_path(Path::new(p.trim())).to_string_lossy().to_string())
            }
            _ => None,
        };
        let rooms = self
            .inner
            .storage
            .list_rooms(include_archived, norm_repo.as_deref())?;
        Ok(rooms.into_iter().map(|r| self.decorate_room(r)).collect())
    }

    pub fn get_room_detail(
        &self,
        room_id: &str,
        message_limit: usize,
        before_msg_id: Option<i64>,
    ) -> Result<RoomDetail> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let members = self.inner.storage.list_room_members(room_id)?;
        let limit = if message_limit == 0 { 100 } else { message_limit };
        let messages = self
            .inner
            .storage
            .list_room_messages(room_id, limit, before_msg_id)?;
        Ok(RoomDetail {
            room: self.decorate_room(room),
            members,
            messages,
        })
    }

    pub fn get_room_messages_around(
        &self,
        room_id: &str,
        target_msg_id: i64,
        before: usize,
        after: usize,
    ) -> Result<RoomMessageWindow> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        self.inner
            .storage
            .list_room_messages_around(room_id, target_msg_id, before, after)
    }

    pub fn get_room_messages_after(
        &self,
        room_id: &str,
        after_msg_id: i64,
        limit: usize,
    ) -> Result<RoomMessageWindow> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        self.inner
            .storage
            .list_room_messages_after(room_id, after_msg_id, limit)
    }

    pub fn update_room(&self, room_id: &str, req: UpdateRoomRequest) -> Result<RoomRecord> {
        let ctrl = self.room_control(room_id);
        if ctrl.is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }
        let Some(existing) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };

        let new_title = req
            .title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut patch = RoomUpdateFields {
            title: new_title.clone(),
            edit_mode: req.edit_mode,
            auto_chat_enabled: req.auto_chat_enabled,
            auto_chat_max_rounds: req.auto_chat_max_rounds,
            write_lock_sticky: req.write_lock_sticky,
            archived: req.archived,
            custom_system_prompt: req.custom_system_prompt.map(|s| s.trim().to_string()),
            title_is_default: new_title.as_ref().map(|_| false),
            collab_mode: req.collab_mode,
            ..Default::default()
        };
        let archiving = req.archived == Some(true) && !existing.archived;

        let mut repo_changed = false;
        if let Some(rp) = req.repo_path {
            let trimmed = rp.trim();
            if trimmed.is_empty() {
                patch.repo_path = Some(String::new());
                patch.base_branch = Some(String::new());
                repo_changed = !existing.repo_path.is_empty();
            } else {
                let resolved = validate_workspace_dir(Path::new(trimmed))?;
                let resolved_s = resolved.to_string_lossy().to_string();
                let base = match req.base_branch.as_deref().map(str::trim) {
                    Some(b) if !b.is_empty() => b.to_string(),
                    _ if is_git_repo(&resolved) => get_branch_or_symbolic(&resolved),
                    _ => String::new(),
                };
                repo_changed = resolved_s != existing.repo_path;
                patch.repo_path = Some(resolved_s);
                patch.base_branch = Some(base);
            }
        } else if let Some(bb) = req.base_branch {
            let trimmed = bb.trim();
            if !trimmed.is_empty() {
                patch.base_branch = Some(trimmed.to_string());
            }
        }

        let edit_mode_changed = req.edit_mode.is_some_and(|em| em != existing.edit_mode);
        if (repo_changed || edit_mode_changed) && ctrl.is_busy() {
            return Err(ParleyError::Conflict(
                "Cannot change repository binding or edit mode while replies are running; stop active turns first."
                    .to_string(),
            ));
        }

        let updated = self.inner.storage.update_room(room_id, &patch)?;
        if repo_changed {
            for v in Vendor::ALL {
                let branch_name = if updated.repo_path.is_empty() {
                    String::new()
                } else {
                    format!("parley/{}-{}", room_id, v.as_str())
                };
                let _ = self.inner.storage.update_room_member(
                    room_id,
                    v,
                    &RoomMemberUpdateFields {
                        branch_name: Some(branch_name),
                        ..Default::default()
                    },
                );
            }
            if updated.repo_path.is_empty() {
                let ws = self.config_snapshot().rooms_dir().join(room_id).join("workspace");
                let _ = std::fs::create_dir_all(&ws);
            }
        }

        if req.auto_chat_enabled == Some(false) {
            self.clear_auto_relay_cap_pause(room_id);
        }
        if archiving {
            // Archive: stop active runs and immediately release all native CLI sessions while
            // keeping Parley's own transcript; unarchive + send rebuilds context via handoff.
            self.archive_room_sessions(room_id)?;
        }
        let decorated = self.decorate_room(updated);
        let payload = if archiving {
            json!({
                "room_id": room_id,
                "room": decorated,
                "sessions_reset": true,
                "reason": "archived",
            })
        } else {
            json!({ "room": decorated })
        };
        self.inner.events.emit("room.updated", payload, room_id);
        Ok(decorated)
    }

    /// Optional helper: initialize the room's bound folder as a Git repository (and create an
    /// empty initial commit if needed) so isolated worktree branches can be enabled.
    pub fn init_room_git_repo(&self, room_id: &str) -> Result<RoomRecord> {
        let ctrl = self.room_control(room_id);
        if ctrl.is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }
        if ctrl.is_busy() {
            return Err(ParleyError::Conflict(
                "Cannot initialize Git while replies are running; stop active turns first."
                    .to_string(),
            ));
        }
        let Some(existing) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if existing.repo_path.trim().is_empty() {
            return Err(ParleyError::InvalidInput(
                "Choose a local folder for this room before initializing Git.".to_string(),
            ));
        }
        let repo = PathBuf::from(&existing.repo_path);
        let branch = init_git_repo_with_initial_commit(&repo)?;
        let updated = self.inner.storage.update_room(
            room_id,
            &RoomUpdateFields {
                base_branch: Some(branch),
                ..Default::default()
            },
        )?;
        let decorated = self.decorate_room(updated);
        self.inner
            .events
            .emit("room.updated", json!({ "room": decorated }), room_id);
        self.inner.events.emit(
            "repo.updated",
            json!({ "action": "git_initialized", "path": decorated.repo_path }),
            "",
        );
        Ok(decorated)
    }

    pub fn update_room_member(
        &self,
        room_id: &str,
        vendor: Vendor,
        req: UpdateRoomMemberRequest,
    ) -> Result<RoomMemberRecord> {
        let updated = self.inner.storage.update_room_member(
            room_id,
            vendor,
            &RoomMemberUpdateFields {
                enabled: req.enabled,
                model: req.model.map(|s| s.trim().to_string()),
                effort: req.effort.map(|s| s.trim().to_string()),
                ..Default::default()
            },
        )?;
        if vendor == Vendor::Claude && req.enabled == Some(false) {
            self.clear_auto_relay_cap_pause(room_id);
            self.clear_quota_pause(room_id);
        }
        self.inner.events.emit(
            "room.member.updated",
            json!({ "room_id": room_id, "member": updated }),
            room_id,
        );
        Ok(updated)
    }

    pub async fn stop_room(&self, room_id: &str) -> Result<usize> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        Ok(self.stop_room_now(room_id))
    }

    /// Stop only one member's active run(s) in a room without bumping room generation or
    /// interrupting sibling vendors streaming in parallel.
    pub async fn stop_room_member(&self, room_id: &str, vendor: Vendor) -> Result<usize> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        let ctrl = self.room_control(room_id);
        let cancelled = ctrl.cancel_vendor_runs(vendor);
        self.notify_state_change();
        Ok(cancelled)
    }

    /// Stop a single active message turn in a room without interrupting sibling streaming turns.
    pub async fn stop_room_message(&self, room_id: &str, msg_id: i64) -> Result<bool> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        if self.stop_room_task(msg_id) {
            return Ok(true);
        }
        let ctrl = self.room_control(room_id);
        let cancelled = ctrl.cancel_message_run(msg_id);
        self.notify_state_change();
        Ok(cancelled)
    }

    /// Synchronous stop: raise the stop fence to the room's current max `msg_id`, cancel every
    /// in-flight run, and invalidate queued auto-chat rounds.
    fn stop_room_now(&self, room_id: &str) -> usize {
        let ctrl = self.room_control(room_id);
        if let Ok(max_id) = self.inner.storage.max_room_msg_id(room_id) {
            ctrl.raise_stop_fence(max_id);
        }
        let cancelled = ctrl.cancel_all_runs();
        self.inner.events.emit(
            "room.auto_chat.state",
            json!({
                "room_id": room_id,
                "active": false,
                "round": 0,
                "reason": "stopped_by_user",
            }),
            room_id,
        );
        self.notify_state_change();
        cancelled
    }

    fn archive_room_sessions(&self, room_id: &str) -> Result<()> {
        let _ = self.stop_room_now(room_id);
        self.clear_quota_pause(room_id);
        self.clear_auto_relay_cap_pause(room_id);
        let ctrl = self.room_control(room_id);
        // Any turn still in flight now belongs to a stale epoch and will not re-persist sessions.
        ctrl.bump_all_session_epochs();
        let members = self.inner.storage.list_room_members(room_id)?;
        let vendors: Vec<Vendor> = members.iter().map(|m| m.vendor).collect();
        let targets: Vec<(Vendor, String, String)> = members
            .iter()
            .filter(|m| !m.native_session_id.is_empty())
            .map(|m| (m.vendor, m.native_session_id.clone(), m.session_cwd.clone()))
            .collect();
        self.inner
            .storage
            .reset_room_member_sessions(room_id, &vendors)?;
        if targets.is_empty() {
            return Ok(());
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // Native cleanup waits for each member's turn lock so it never races a
                // still-exiting CLI child holding the session files open.
                let eng = self.clone();
                let rid = room_id.to_string();
                let h = handle.spawn(async move {
                    for (vendor, sid, cwd) in targets {
                        let lock = eng.resource_lock(&format!("room:{rid}:{}", vendor.as_str()));
                        let _guard = lock.lock().await;
                        let _ = eng.cleanup_native_session(vendor, &sid, &cwd).await;
                    }
                });
                ctrl.push_task(h);
            }
            Err(_) => {
                for (vendor, sid, cwd) in targets {
                    let cwd_opt = if cwd.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(&cwd))
                    };
                    let _ = self.inner.runners[&vendor].cleanup_session(&sid, cwd_opt.as_deref());
                }
            }
        }
        Ok(())
    }

    pub async fn reset_room_sessions(
        &self,
        room_id: &str,
        vendor_filter: Option<Vendor>,
    ) -> Result<RoomResetResult> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        if vendor_filter.is_none() || vendor_filter == Some(Vendor::Claude) {
            self.clear_auto_relay_cap_pause(room_id);
        }
        let ctrl = self.room_control(room_id);
        if let Some(target_vendor) = vendor_filter {
            ctrl.cancel_vendor_runs(target_vendor);
            ctrl.bump_session_epoch(target_vendor);
        } else {
            let _ = self.stop_room(room_id).await;
            ctrl.bump_all_session_epochs();
        }

        let mut cleanups = Vec::new();
        for vendor in Vendor::ALL {
            if vendor_filter.map(|vf| vf != vendor).unwrap_or(false) {
                continue;
            }
            // Serialize with any (cancelled) in-flight turn of this member, then re-read the
            // member so a session written just before the turn released its lock is cleaned too.
            let lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
            let _guard = lock.lock().await;
            if let Some(m) = self.inner.storage.get_room_member(room_id, vendor)? {
                if let Some(res) = self
                    .cleanup_native_session(vendor, &m.native_session_id, &m.session_cwd)
                    .await
                {
                    cleanups.push(res);
                }
            }
            self.inner
                .storage
                .reset_room_member_sessions(room_id, &[vendor])?;
        }
        self.inner.events.emit(
            "room.updated",
            json!({ "room_id": room_id, "sessions_reset": true }),
            room_id,
        );

        Ok(RoomResetResult {
            room_id: room_id.to_string(),
            cleanups,
        })
    }

    pub async fn delete_room(&self, room_id: &str) -> Result<RoomDeleteResult> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let ctrl = self.room_control(room_id);
        if ctrl.deleting.swap(true, Ordering::SeqCst) {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is already being deleted"
            )));
        }
        let mut del_guard = DeletingFlagGuard::new(ctrl.clone());
        self.clear_quota_pause(room_id);
        self.clear_auto_relay_cap_pause(room_id);

        self.stop_tasks_for_cleanup(room_id, None).await;
        let reset = self.reset_room_sessions(room_id, None).await?;
        let tasks = ctrl.drain_tasks();
        let deadline = Instant::now() + Duration::from_secs(5);
        for mut h in tasks {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if tokio::time::timeout(remaining, &mut h).await.is_err() {
                h.abort();
            }
        }

        // Remove every `parley/<room_id>-*` branch (merged or not) from the bound repository.
        let cfg = self.config_snapshot();
        let mut deleted_branches = Vec::new();
        if !room.repo_path.is_empty() && is_git_repo(Path::new(&room.repo_path)) {
            let repo = PathBuf::from(&room.repo_path);
            let mut guards = Vec::new();
            for v in Vendor::ALL {
                let lock =
                    self.resource_lock(&format!("slot:{}:{}", repo_slug(&repo), v.as_str()));
                guards.push(lock.lock_owned().await);
            }
            let prefix = format!("parley/{room_id}-");
            let cfg_c = cfg.clone();
            let (deleted, _warns) = tokio::task::spawn_blocking(move || {
                let mut branches: BTreeSet<String> = list_parley_branches(&repo)
                    .into_iter()
                    .filter(|b| b.starts_with(&prefix))
                    .collect();
                for v in Vendor::ALL {
                    branches.insert(format!("{prefix}{}", v.as_str()));
                }
                let list: Vec<String> = branches.into_iter().collect();
                delete_branches_detaching_slots(&cfg_c, &repo, &list)
            })
            .await
            .unwrap_or_default();
            drop(guards);
            deleted_branches = deleted;
        }

        let mut cleanups = reset.cleanups;
        let mut cleaned_sids: HashSet<String> = cleanups
            .iter()
            .filter(|c| !c.session_id.trim().is_empty())
            .map(|c| c.session_id.trim().to_string())
            .collect();

        // Sweep EVERY historical native session recorded in this room's `msg_*_<vendor>.jsonl`
        // logs (including earlier reset/failed/cancelled turns and Antigravity child subagents)
        // BEFORE removing `room_data_dir`, plus Claude's dedicated Parley room-workspace project
        // directory (`memory/`, stranded `.jsonl`, `history.jsonl`, `paste-cache`).
        let room_data_dir = cfg.room_data_dir(room_id);
        let hist_log_files = collect_room_jsonl_files(&room_data_dir);
        if !hist_log_files.is_empty() {
            let historical_sessions = tokio::task::spawn_blocking(move || {
                discover_sessions_from_room_log_files(&hist_log_files)
            })
            .await
            .unwrap_or_default();
            let mut hist_handles = Vec::new();
            for (vendor, sid) in historical_sessions {
                if !cleaned_sids.insert(sid.clone()) {
                    continue;
                }
                let runner_cleanup = self.inner.runners[&vendor].clone();
                hist_handles.push(tokio::task::spawn_blocking(move || {
                    runner_cleanup.cleanup_session(&sid, None)
                }));
            }
            for h in hist_handles {
                if let Ok(res) = h.await {
                    cleanups.push(res);
                }
            }
        }
        let cfg_claude_ws = cfg.clone();
        let rid_claude_ws = room_id.to_string();
        if let Ok(ws_cleanup) = tokio::task::spawn_blocking(move || {
            cleanup_parley_room_workspace_claude_artifacts(&cfg_claude_ws, &rid_claude_ws)
        })
        .await
        {
            if !ws_cleanup.removed.is_empty() || !ws_cleanup.errors.is_empty() {
                cleanups.push(ws_cleanup);
            }
        }

        let deleted = self.inner.storage.delete_room(room_id)?;
        del_guard.disarm();
        {
            self.inner
                .room_controls
                .lock()
                .expect("room_controls lock")
                .remove(room_id);
        }
        let _ = std::fs::remove_dir_all(cfg.rooms_dir().join(room_id));
        let _ = std::fs::remove_dir_all(&room_data_dir);
        let _ = std::fs::remove_dir_all(cfg.spills_dir().join(room_id));
        let pruned_events = self
            .inner
            .storage
            .prune_events_for_room(room_id)
            .unwrap_or(0);

        self.inner.events.emit(
            "room.deleted",
            json!({ "room_id": room_id, "deleted": deleted, "deleted_branches": deleted_branches }),
            room_id,
        );
        self.notify_state_change();

        Ok(RoomDeleteResult {
            room_id: room_id.to_string(),
            deleted,
            cleanups,
            deleted_branches,
            pruned_events,
        })
    }

    /// Delete a single message (or a user message + its descendant turn replies) safely:
    /// refuses while any member in the room is actively running (so no in-flight turn can retain
    /// deleted messages in a newly persisted native session) and refuses unsettled code cards
    /// unless `allow_unsettled == true`, cleans FTS5/steps/cursors atomically, resets affected
    /// members' native sessions so their next turn rebuilds strictly from surviving history,
    /// removes per-message disk artifacts, and emits `room.messages.deleted`.
    /// Rewind/withdraw a user message and everything after it (`DeleteMessageScope::FromHere`):
    /// automatically reverts unsettled Direct/folder file edits and discards unmerged Isolated
    /// branch edits in reverse chronological order, removes all affected messages, synchronously
    /// cleans up affected Claude/Codex/Antigravity native sessions on disk, and returns the
    /// withdrawn user message text so the UI can restore it into the composer.
    pub async fn rewind_room_message(
        &self,
        room_id: &str,
        msg_id: i64,
    ) -> Result<DeleteRoomMessageResult> {
        self.delete_room_message_inner(
            DeleteRoomMessageRequest {
                room_id: room_id.to_string(),
                msg_id,
                scope: DeleteMessageScope::FromHere,
                allow_unsettled: false,
            },
            true,
        )
        .await
    }

    pub async fn delete_room_message(
        &self,
        req: DeleteRoomMessageRequest,
    ) -> Result<DeleteRoomMessageResult> {
        self.delete_room_message_inner(req, false).await
    }

    async fn delete_room_message_inner(
        &self,
        req: DeleteRoomMessageRequest,
        auto_revert_changes: bool,
    ) -> Result<DeleteRoomMessageResult> {
        let room_id = req.room_id.trim().to_string();
        let ctrl = self.room_control(&room_id);
        if ctrl.is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }
        if self.inner.storage.get_room(&room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }

        // Fast fail if any member, arbiter routing, or handoff/orchestration in this room is
        // actively running, then acquire per-member locks in canonical `Vendor::ALL` order via
        // `try_lock_owned` so no concurrent turn can start or overwrite a reset native session
        // while we delete messages.
        if ctrl.has_active_entry_route() {
            return Err(ParleyError::InvalidInput(
                "Cannot delete messages while the arbiter is planning a turn in this room; stop it first."
                    .to_string(),
            ));
        }
        let mut member_guards = Vec::new();
        for v in Vendor::ALL {
            if ctrl.has_active_vendor_run(v) {
                return Err(ParleyError::InvalidInput(format!(
                    "Cannot delete messages while {} is currently replying in this room; stop it first.",
                    v.display_name()
                )));
            }
            let lock = self.resource_lock(&format!("room:{room_id}:{}", v.as_str()));
            match lock.try_lock_owned() {
                Ok(g) => member_guards.push(g),
                Err(_) => {
                    return Err(ParleyError::InvalidInput(format!(
                        "Cannot delete messages while {} is currently busy in this room; stop it first.",
                        v.display_name()
                    )));
                }
            }
        }
        if ctrl.is_busy() {
            return Err(ParleyError::InvalidInput(
                "Cannot delete messages while this room is still running or deciding the next handoff; stop it first."
                    .to_string(),
            ));
        }
        let _member_guards = member_guards;

        if ctrl.is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }
        if self.inner.storage.get_room(&room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        // Deleting / rewinding messages also takes back the relay that the pause was holding.
        self.clear_quota_pause(&room_id);
        self.clear_auto_relay_cap_pause(&room_id);
        let Some(target) = self.inner.storage.get_room_message(req.msg_id)? else {
            return Err(ParleyError::NotFound(format!(
                "Message `{}` not found",
                req.msg_id
            )));
        };
        if target.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{}` does not belong to room `{room_id}`",
                req.msg_id
            )));
        }
        let (restored_text, target_restore_images) = if target.sender == RoomSender::User {
            (target.content_md.clone(), target.images.clone())
        } else {
            (String::new(), Vec::new())
        };

        let targets: Vec<RoomMessageRecord> = match req.scope {
            DeleteMessageScope::Single => vec![target],
            DeleteMessageScope::Turn => {
                if target.sender == RoomSender::User {
                    self.inner
                        .storage
                        .list_room_turn_descendants(&room_id, target.msg_id)?
                } else {
                    vec![target]
                }
            }
            DeleteMessageScope::FromHere => self
                .inner
                .storage
                .list_room_messages_from(&room_id, target.msg_id)?,
        };

        for m in &targets {
            if m.status.is_active() || ctrl.has_active_msg_run(m.msg_id) {
                return Err(ParleyError::InvalidInput(format!(
                    "Cannot delete message #{}: it is still queued or streaming; stop it first.",
                    m.msg_id
                )));
            }
        }

        let target_ids: Vec<i64> = targets.iter().map(|m| m.msg_id).collect();
        self.stop_tasks_for_cleanup(&room_id, Some(&target_ids)).await;

        let mut reverted_msg_ids: Vec<i64> = Vec::new();
        if auto_revert_changes {
            let cfg_rev = self.config_snapshot();
            // Revert in reverse chronological order so stacked file edits unwind cleanly to the
            // exact pre-message state on disk (and isolated branches roll back without noise).
            for m in targets.iter().rev() {
                let Some(att) = m.attachment.as_ref() else {
                    continue;
                };
                if att.edit_mode == RoomEditMode::Direct
                    && !att.reverted
                    && !att.direct_snapshot_path.is_empty()
                    && Path::new(&att.direct_snapshot_path).is_file()
                {
                    let res = self
                        .revert_room_message_with_options(&room_id, m.msg_id, true)
                        .await?;
                    if res.reverted {
                        reverted_msg_ids.push(m.msg_id);
                    }
                } else if att.kind == "code_change"
                    && att.edit_mode == RoomEditMode::Isolated
                    && !att.merged
                    && att.unblocked_action != "discard"
                    && !att.branch_name.is_empty()
                {
                    if let Some(vendor) = m.sender.as_vendor() {
                        let rp = PathBuf::from(&att.repo_path);
                        let slot_lock = self.slot_resource_lock(&rp, vendor);
                        let _slot_guard = slot_lock.lock().await;
                        let wt = WorktreeManager::worktree_path_for(&cfg_rev, &rp, vendor.as_str());
                        let att_c = att.clone();
                        let rp_c = rp.clone();
                        let moved = tokio::task::spawn_blocking(move || -> Result<bool> {
                            let br = att_c.branch_name.as_str();
                            if !branch_exists(&rp_c, br) {
                                return Ok(false);
                            }
                            if !att_c.commit_sha.is_empty()
                                && !is_ancestor(&rp_c, &att_c.commit_sha, br)
                            {
                                return Ok(false);
                            }
                            let target_sha = if !att_c.turn_base_sha.is_empty() {
                                att_c.turn_base_sha.clone()
                            } else if !att_c.commit_sha.is_empty() {
                                resolve_commit(&rp_c, &format!("{}^", att_c.commit_sha))
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            if target_sha.is_empty() {
                                return Ok(false);
                            }
                            detach_worktree_from_branch(&wt, br)?;
                            let base = if att_c.base_branch.is_empty() {
                                get_current_branch(&rp_c)?
                            } else {
                                att_c.base_branch.clone()
                            };
                            if branch_ahead_count_checked(&rp_c, &base, &target_sha)? == 0 {
                                let _ = run_git(&rp_c, &["branch", "-D", br], false);
                            } else {
                                let _ = run_git(&rp_c, &["branch", "-f", br, &target_sha], false);
                            }
                            Ok(true)
                        })
                        .await
                        .map_err(|e| ParleyError::Git(format!("rewind discard join error: {e}")))??;
                        if moved {
                            reverted_msg_ids.push(m.msg_id);
                        }
                    }
                }
            }
        } else if !req.allow_unsettled {
            for m in &targets {
                if has_unsettled_code_card(m) {
                    return Err(ParleyError::InvalidInput(format!(
                        "Cannot delete message #{}: it carries an unsettled code change or blocked patch; merge/discard/revert it first or pass allow_unsettled=true.",
                        m.msg_id
                    )));
                }
            }
        }

        let min_deleted_seq = targets
            .iter()
            .filter_map(|m| m.display_seq)
            .min();
        let stale_members: Vec<(Vendor, String, String)> = self
            .inner
            .storage
            .list_room_members(&room_id)?
            .into_iter()
            .filter(|m| {
                !m.native_session_id.is_empty()
                    && (min_deleted_seq.is_some_and(|s| m.last_seen_display_seq >= s)
                        || targets
                            .iter()
                            .any(|t| t.sender == RoomSender::Vendor(m.vendor)))
            })
            .map(|m| (m.vendor, m.native_session_id, m.session_cwd))
            .collect();
        let stale_session_vendors: Vec<Vendor> =
            stale_members.iter().map(|(v, _, _)| *v).collect();

        let target_ids: Vec<i64> = targets.iter().map(|m| m.msg_id).collect();
        let (deleted_msg_ids, updated_room) = self
            .inner
            .storage
            .delete_room_messages(&room_id, &target_ids)?;

        // Reset every member whose warm native session had seen (or authored) any deleted message
        // and AWAIT full native session cleanup on disk (Claude .jsonl + Antigravity .db/brain/lock)
        // before returning so deleted room transcripts never linger inside vendor CLIs.
        let mut already_cleaned_sids: HashSet<String> = HashSet::new();
        let mut cleanup_handles = Vec::new();
        for (vendor, old_sid, old_cwd) in stale_members {
            already_cleaned_sids.insert(old_sid.clone());
            self.inner
                .storage
                .clear_room_member_session(&room_id, vendor)?;
            ctrl.set_pending_handoff(vendor, HandoffReason::HistoryEdited);
            if let Some(updated_member) = self.inner.storage.get_room_member(&room_id, vendor)? {
                self.inner.events.emit(
                    "room.member.updated",
                    json!({
                        "room_id": room_id,
                        "member": updated_member,
                        "session_reset": "history_edited",
                    }),
                    &room_id,
                );
            }
            let runner_cleanup = self.inner.runners[&vendor].clone();
            let old_cwd_opt = (!old_cwd.is_empty()).then(|| PathBuf::from(&old_cwd));
            cleanup_handles.push(tokio::task::spawn_blocking(move || {
                runner_cleanup.cleanup_session(&old_sid, old_cwd_opt.as_deref())
            }));
        }
        for h in cleanup_handles {
            let _ = h.await;
        }

        // Clean up per-message disk artifacts strictly inside `room_data_dir`.
        let cfg = self.config_snapshot();
        let room_data_dir = cfg.room_data_dir(&room_id);

        // Before unlinking the deleted messages' `msg_<id>_<vendor>.jsonl` logs, sweep any
        // historical/orphaned native sessions (and Agy child subagents) referenced inside them
        // that are not currently active on a surviving unaffected room member.
        if room_data_dir.is_dir() {
            let surviving_active_sids: HashSet<String> = self
                .inner
                .storage
                .list_room_members(&room_id)?
                .into_iter()
                .filter(|m| !m.native_session_id.trim().is_empty())
                .map(|m| m.native_session_id.trim().to_string())
                .collect();
            let mut deleted_log_files = Vec::new();
            for m in &targets {
                let id = m.msg_id;
                for v in Vendor::ALL {
                    let p = room_data_dir.join(format!("msg_{id}_{}.jsonl", v.as_str()));
                    if p.is_file() {
                        deleted_log_files.push((v, p));
                    }
                }
            }
            if !deleted_log_files.is_empty() {
                let extra_sessions = tokio::task::spawn_blocking(move || {
                    discover_sessions_from_room_log_files(&deleted_log_files)
                })
                .await
                .unwrap_or_default();
                let mut extra_handles = Vec::new();
                for (vendor, sid) in extra_sessions {
                    if surviving_active_sids.contains(&sid) || !already_cleaned_sids.insert(sid.clone()) {
                        continue;
                    }
                    let runner_cleanup = self.inner.runners[&vendor].clone();
                    extra_handles.push(tokio::task::spawn_blocking(move || {
                        runner_cleanup.cleanup_session(&sid, None)
                    }));
                }
                for h in extra_handles {
                    let _ = h.await;
                }
            }
        }
        // On rewind (`auto_revert_changes`), stage copies of the withdrawn user message's
        // surviving images into `staging_dir` BEFORE unlinking the room's attachment files.
        let restored_images = if auto_revert_changes && !target_restore_images.is_empty() {
            let rd = room_data_dir.clone();
            let sd = cfg.staging_dir();
            let imgs = target_restore_images;
            tokio::task::spawn_blocking(move || stage_existing_room_attachments(&rd, &sd, &imgs))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if room_data_dir.is_dir() {
            let norm_data_dir = normalize_path(&room_data_dir);
            let remove_file_if_jailed = |p: &Path| {
                if p.is_file() && normalize_path(p).starts_with(&norm_data_dir) {
                    let _ = std::fs::remove_file(p);
                }
            };
            for m in &targets {
                let id = m.msg_id;
                remove_file_if_jailed(&room_data_dir.join(format!("msg_{id}.diff")));
                remove_file_if_jailed(&room_data_dir.join(format!("msg_{id}_blocked.patch")));
                remove_file_if_jailed(&room_data_dir.join(format!("msg_{id}_revert.json")));
                remove_file_if_jailed(&room_data_dir.join(format!("msg_{id}_retry_agy.jsonl")));
                for v in Vendor::ALL {
                    remove_file_if_jailed(
                        &room_data_dir.join(format!("msg_{id}_{}.jsonl", v.as_str())),
                    );
                }
                let task_dir = room_data_dir.join("tasks").join(format!("msg_{id}"));
                if task_dir.is_dir() {
                    let repo = self
                        .inner
                        .storage
                        .get_room(&room_id)?
                        .map(|r| PathBuf::from(r.repo_path));
                    remove_task_dir(&task_dir, repo.as_deref());
                }
                for snap_dir in [
                    room_data_dir.join("snapshots").join(format!("msg_{id}")),
                    room_data_dir.join(format!("msg_{id}_readonly")),
                    subagent_dir(&room_data_dir, id),
                ] {
                    if snap_dir.is_dir() && normalize_path(&snap_dir).starts_with(&norm_data_dir) {
                        let _ = std::fs::remove_dir_all(&snap_dir);
                    }
                }
                if let Some(att) = &m.attachment {
                    if !att.diff_path.is_empty() {
                        remove_file_if_jailed(Path::new(&att.diff_path));
                    }
                    if !att.blocked_patch_path.is_empty() {
                        remove_file_if_jailed(Path::new(&att.blocked_patch_path));
                    }
                    if !att.direct_snapshot_path.is_empty() {
                        remove_file_if_jailed(Path::new(&att.direct_snapshot_path));
                    }
                }
                if !m.images.is_empty() {
                    cleanup_ingested_room_images(&room_data_dir, &m.images);
                }
            }
        }

        let decorated = self.decorate_room(updated_room);
        self.inner.events.emit(
            "room.messages.deleted",
            json!({
                "room_id": room_id,
                "deleted_msg_ids": deleted_msg_ids,
                "reverted_msg_ids": reverted_msg_ids,
                "stale_session_vendors": stale_session_vendors,
                "room": decorated,
            }),
            &room_id,
        );
        self.notify_state_change();

        Ok(DeleteRoomMessageResult {
            room_id,
            deleted_msg_ids,
            stale_session_vendors,
            reverted_msg_ids,
            restored_text,
            restored_images,
            room: decorated,
        })
    }

    /// Compact (or roll over) a single room member's native session without touching peers.
    pub async fn compact_room_member(
        &self,
        room_id: &str,
        vendor: Vendor,
        force_rollover: bool,
    ) -> Result<CompactMemberResult> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        let member_lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
        let _member_guard = member_lock.lock().await;
        // A request that queued behind a turn may find the room deleted or archived by now.
        if self.room_control(room_id).is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }
        if self.inner.storage.get_room(room_id)?.map_or(true, |r| r.archived) {
            return Err(ParleyError::InvalidInput(format!(
                "Room `{room_id}` is archived or gone; nothing to compact"
            )));
        }
        self.clear_auto_relay_cap_pause(room_id);
        self.compact_room_member_locked(room_id, vendor, force_rollover, false)
            .await
    }

    /// [`Self::compact_room_member`] body; the caller holds the `room:{id}:{vendor}` lock.
    /// `idle_sweep`: called by the background idle sweep. It then never falls back to a rollover
    /// when native compaction fails (the next turn's cold check decides, and a session the user
    /// comes back to within the hour stays warm), and the event is tagged as automatic.
    async fn compact_room_member_locked(
        &self,
        room_id: &str,
        vendor: Vendor,
        force_rollover: bool,
        idle_sweep: bool,
    ) -> Result<CompactMemberResult> {
        let started = Instant::now();
        let res = self
            .compact_room_member_locked_inner(room_id, vendor, force_rollover, idle_sweep)
            .await;
        if let Ok(r) = &res {
            // `busy` = not attempted (shared worktree slot in use): nothing happened to log.
            if r.previous_session_id.is_some() && r.mode != "busy" {
                let after = self
                    .inner
                    .storage
                    .get_room_member(room_id, vendor)
                    .ok()
                    .flatten()
                    .map(|m| m.last_turn_context_tokens);
                // Claude's account-wide reading means nothing for another vendor's compaction.
                let quota = if vendor == Vendor::Claude {
                    let _ = self.sync_claude_quota_from_cache();
                    *self.inner.claude_quota.lock().expect("claude_quota lock")
                } else {
                    None
                };
                crate::usage_log::append_usage_event(
                    &self.config_snapshot(),
                    "compaction",
                    json!({
                        "room_id": room_id,
                        "vendor": vendor.as_str(),
                        "trigger": if idle_sweep { "idle" } else if force_rollover { "forced" } else { "manual" },
                        "mode": r.mode,
                        "freed_tokens": r.cleared_context_tokens,
                        "context_after": after,
                        "message": r.message.chars().take(200).collect::<String>(),
                        "duration_sec": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                        "quota_five_hour": quota.map(|q| q.five_hour_end),
                    }),
                );
            }
        }
        res
    }

    /// Inspect Claude's session `.jsonl` for a native `compact_boundary` newer than SQLite's
    /// `member.last_active_at` (e.g. InteractivePty's native 54-min auto-compaction). When found,
    /// refreshes `member.last_active_at` and `member.last_turn_context_tokens` in memory and SQLite
    /// so warm natively-compacted sessions are never mistakenly destroyed as cold at T >= 60 min.
    fn sync_claude_member_native_compact_boundary(
        &self,
        room_id: &str,
        cfg: &ParleyConfig,
        cwd: &Path,
        member: &mut RoomMemberRecord,
    ) {
        if member.vendor != Vendor::Claude || member.native_session_id.is_empty() {
            return;
        }
        let Some(active_claude_dir) = crate::claude_sync::resolve_active_claude_dir(
            &cfg.claude_home(),
            cfg.isolate_claude_home,
        ) else {
            return;
        };
        let Some((boundary_ts, post_tokens)) =
            crate::runners::claude_pty::latest_jsonl_compact_boundary(
                &active_claude_dir,
                cwd,
                &member.native_session_id,
            )
        else {
            return;
        };
        if boundary_ts == 0 {
            return;
        }
        let last_ts = member
            .last_active_at
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(member.updated_at.as_str());
        let member_last_unix = crate::engine::parse_iso_utc(last_ts.trim())
            .map(|t| t.timestamp().max(0) as u64)
            .unwrap_or(0);
        if boundary_ts <= member_last_unix {
            return;
        }
        let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(boundary_ts as i64, 0)
        else {
            return;
        };
        let iso = dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let prev_ctx = member.last_turn_context_tokens;
        member.last_active_at = Some(iso.clone());
        member.last_turn_context_tokens = post_tokens;
        let _ = self.inner.storage.update_room_member(
            room_id,
            Vendor::Claude,
            &RoomMemberUpdateFields {
                last_turn_context_tokens: Some(post_tokens),
                last_active_at: Some(iso.clone()),
                ..Default::default()
            },
        );
        crate::usage_log::append_usage_event(
            cfg,
            "compaction",
            json!({
                "room_id": room_id,
                "vendor": "claude",
                "trigger": "native_idle",
                "mode": "native",
                "context_before": prev_ctx,
                "context_after": post_tokens,
                "freed_tokens": prev_ctx.saturating_sub(post_tokens),
                "session_id": member.native_session_id,
                "boundary_at": iso,
            }),
        );
    }

    async fn compact_room_member_locked_inner(
        &self,
        room_id: &str,
        vendor: Vendor,
        force_rollover: bool,
        idle_sweep: bool,
    ) -> Result<CompactMemberResult> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let Some(mut member) = self.inner.storage.get_room_member(room_id, vendor)? else {
            return Err(ParleyError::NotFound(format!(
                "Member `{vendor}` missing in room `{room_id}`"
            )));
        };
        let sid = member.native_session_id.clone();
        let prev_ctx = member.last_turn_context_tokens;
        if sid.is_empty() {
            return Ok(CompactMemberResult {
                room_id: room_id.to_string(),
                vendor,
                mode: "noop".to_string(),
                previous_session_id: None,
                cleared_context_tokens: 0,
                message: "No active native session; the next turn starts fresh with room history."
                    .to_string(),
            });
        }

        let cfg = self.config_snapshot();
        if vendor == Vendor::Claude
            && !member.session_cwd.is_empty()
            && member_idle_minutes(&member, chrono::Utc::now())
                .is_some_and(|mins| mins >= CLAUDE_IDLE_COMPACT_FROM_MIN)
        {
            let session_cwd = PathBuf::from(&member.session_cwd);
            self.sync_claude_member_native_compact_boundary(
                room_id,
                &cfg,
                &session_cwd,
                &mut member,
            );
        }

        // All agents use native context management: unless `force_rollover == true`, always
        // attempt native compaction first (falling back to rollover only if unsupported/failed).
        if !force_rollover {
            {
                let runner = self.inner.runners[&vendor].clone();
                let sid_c = sid.clone();
                // Same model / effort as the member's turns: the prompt cache is per model.
                let repo_cfg = if room.repo_path.is_empty() {
                    RepoConfig::default()
                } else {
                    RepoConfig::load_for_run(&cfg, Path::new(&room.repo_path)).0
                };
                let (model, effort) = self.room_model_and_effort(&member, &repo_cfg);
                // A session living in a shared isolated worktree slot: hold the slot like a turn
                // does, so a sibling room's checkout / reset / slot removal never races this process.
                let in_slot = !member.session_cwd.is_empty()
                    && !room.repo_path.is_empty()
                    && normalize_path(Path::new(&member.session_cwd))
                        .starts_with(normalize_path(&cfg.worktrees_dir()));
                let ctrl = self.room_control(room_id);
                let epoch = ctrl.session_epoch(vendor);

                // Strict cycle-free global lock order:
                // `member_lock` (held by caller) -> `restricted_exec_sem` -> `slot_lock`.
                let (run, restricted_permit, _slot_guard) = if idle_sweep {
                    // Non-blocking acquisition for background idle sweeps so user turns, rewind,
                    // delete, update_room, and git ops are never starved behind another room.
                    let restricted_permit = if is_restricted_concurrency_vendor(vendor) {
                        match self.restricted_exec_semaphore().try_acquire_owned() {
                            Ok(p) => Some(p),
                            Err(_) => {
                                return Ok(CompactMemberResult {
                                    room_id: room_id.to_string(),
                                    vendor,
                                    mode: "busy".to_string(),
                                    previous_session_id: Some(sid),
                                    cleared_context_tokens: 0,
                                    message: "All Claude/Codex execution slots are busy; skipped."
                                        .to_string(),
                                });
                            }
                        }
                    } else {
                        None
                    };
                    let slot_guard = if in_slot {
                        let slot_lock =
                            self.slot_resource_lock(&PathBuf::from(&room.repo_path), vendor);
                        match slot_lock.try_lock_owned() {
                            Ok(g) => Some(g),
                            Err(_) => {
                                return Ok(CompactMemberResult {
                                    room_id: room_id.to_string(),
                                    vendor,
                                    mode: "busy".to_string(),
                                    previous_session_id: Some(sid),
                                    cleared_context_tokens: 0,
                                    message: "The worktree slot is busy; skipped.".to_string(),
                                });
                            }
                        }
                    } else {
                        None
                    };
                    // Re-check mode, quota brake, and warm idle window AFTER acquiring permit +
                    // slot lock (before registering CompactionRun or spawning compaction).
                    if vendor == Vendor::Claude {
                        let fresh_cfg = self.config_snapshot();
                        if fresh_cfg.claude_execution_mode == ClaudeExecutionMode::InteractivePty {
                            return Ok(CompactMemberResult {
                                room_id: room_id.to_string(),
                                vendor,
                                mode: "noop".to_string(),
                                previous_session_id: None,
                                cleared_context_tokens: 0,
                                message: "InteractivePty mode manages idle compaction natively; skipped."
                                    .to_string(),
                            });
                        }
                        let _ = self.sync_claude_quota_from_cache();
                        let quota = *self.inner.claude_quota.lock().expect("claude_quota lock");
                        if claude_quota_brake_engaged(
                            quota,
                            crate::runners::claude::unix_now_secs(),
                        ) {
                            return Ok(CompactMemberResult {
                                room_id: room_id.to_string(),
                                vendor,
                                mode: "noop".to_string(),
                                previous_session_id: None,
                                cleared_context_tokens: 0,
                                message: "Claude quota brake engaged; skipped idle compaction."
                                    .to_string(),
                            });
                        }
                        let Some(mut fresh_member) =
                            self.inner.storage.get_room_member(room_id, vendor)?
                        else {
                            return Ok(CompactMemberResult {
                                room_id: room_id.to_string(),
                                vendor,
                                mode: "noop".to_string(),
                                previous_session_id: None,
                                cleared_context_tokens: 0,
                                message: "Member removed; skipped idle compaction.".to_string(),
                            });
                        };
                        if !fresh_member.session_cwd.is_empty()
                            && member_idle_minutes(&fresh_member, chrono::Utc::now())
                                .is_some_and(|mins| mins >= CLAUDE_IDLE_COMPACT_FROM_MIN)
                        {
                            let session_cwd = PathBuf::from(&fresh_member.session_cwd);
                            self.sync_claude_member_native_compact_boundary(
                                room_id,
                                &fresh_cfg,
                                &session_cwd,
                                &mut fresh_member,
                            );
                        }
                        if fresh_member.native_session_id != sid
                            || !claude_needs_idle_compact(&fresh_member, chrono::Utc::now())
                        {
                            return Ok(CompactMemberResult {
                                room_id: room_id.to_string(),
                                vendor,
                                mode: "noop".to_string(),
                                previous_session_id: None,
                                cleared_context_tokens: 0,
                                message:
                                    "Session no longer eligible for warm idle compaction; skipped."
                                        .to_string(),
                            });
                        }
                    }
                    let run = CompactionRun::register(ctrl.clone(), vendor);
                    (run, restricted_permit, slot_guard)
                } else {
                    // Manual `/compact`: register `CompactionRun` first so Stop / room delete /
                    // shutdown can cancel while waiting on the shared semaphore or worktree slot.
                    let run = CompactionRun::register(ctrl.clone(), vendor);
                    let cancel_flag = run.flag.clone();
                    let restricted_permit = if is_restricted_concurrency_vendor(vendor) {
                        match self.acquire_restricted_permit(&cancel_flag).await {
                            Ok(p) => Some(p),
                            Err(ParleyError::Cancelled(_)) => {
                                drop(run);
                                return Ok(CompactMemberResult {
                                    room_id: room_id.to_string(),
                                    vendor,
                                    mode: "cancelled".to_string(),
                                    previous_session_id: Some(sid),
                                    cleared_context_tokens: 0,
                                    message: "Compaction cancelled.".to_string(),
                                });
                            }
                            Err(e) => {
                                drop(run);
                                return Err(e);
                            }
                        }
                    } else {
                        None
                    };
                    let slot_guard = if in_slot {
                        let slot_lock =
                            self.slot_resource_lock(&PathBuf::from(&room.repo_path), vendor);
                        let slot_fut = slot_lock.lock_owned();
                        tokio::pin!(slot_fut);
                        let acquired = loop {
                            tokio::select! {
                                biased;
                                g = &mut slot_fut => break Some(g),
                                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                                    if cancel_flag.load(Ordering::SeqCst) {
                                        break None;
                                    }
                                }
                            }
                        };
                        match acquired {
                            Some(g) => Some(g),
                            None => {
                                drop(restricted_permit);
                                drop(run);
                                return Ok(CompactMemberResult {
                                    room_id: room_id.to_string(),
                                    vendor,
                                    mode: "cancelled".to_string(),
                                    previous_session_id: Some(sid),
                                    cleared_context_tokens: 0,
                                    message: "Compaction cancelled.".to_string(),
                                });
                            }
                        }
                    } else {
                        None
                    };
                    if cancel_flag.load(Ordering::SeqCst) {
                        drop(restricted_permit);
                        drop(slot_guard);
                        drop(run);
                        return Ok(CompactMemberResult {
                            room_id: room_id.to_string(),
                            vendor,
                            mode: "cancelled".to_string(),
                            previous_session_id: Some(sid),
                            cleared_context_tokens: 0,
                            message: "Compaction cancelled.".to_string(),
                        });
                    }
                    (run, restricted_permit, slot_guard)
                };

                let attachments_dir = cfg.room_attachments_dir(room_id);
                let _ = std::fs::create_dir_all(&attachments_dir);
                let ctx = CompactContext {
                    cwd: (!member.session_cwd.is_empty())
                        .then(|| PathBuf::from(&member.session_cwd)),
                    model,
                    effort,
                    system_prompt: (!member.frozen_system_prompt.trim().is_empty())
                        .then(|| member.frozen_system_prompt.clone()),
                    add_dirs: vec![attachments_dir],
                    cancel: Some(run.flag.clone()),
                };
                let cancel_flag = run.flag.clone();
                let claude_epoch = self.claude_config_epoch();
                // Move `restricted_permit` into `spawn_blocking` so an aborted async task cannot
                // release the global permit before the CLI actually exits.
                let res = tokio::task::spawn_blocking(move || {
                    let _permit_guard = restricted_permit;
                    runner.compact_session(&sid_c, &ctx)
                })
                .await
                .map_err(|e| ParleyError::Runner(format!("compact join error: {e}")))?;
                // Read before `drop(run)`, which raises the flag itself (to stop a still-running
                // process when the awaiting task is aborted).
                let user_cancelled = cancel_flag.load(Ordering::SeqCst);
                drop(run);
                if user_cancelled {
                    // Stopped by the user (or shutdown): leave the session exactly as it was.
                    return Ok(CompactMemberResult {
                        room_id: room_id.to_string(),
                        vendor,
                        mode: "cancelled".to_string(),
                        previous_session_id: Some(sid),
                        cleared_context_tokens: 0,
                        message: "Compaction cancelled.".to_string(),
                    });
                }
                if vendor == Vendor::Claude {
                    // Same bookkeeping as turns: monotonic per window, clears pauses, tells windows.
                    self.note_claude_reading_for_epoch(res.quota, res.compacted, claude_epoch);
                    if self.claude_config_epoch() == claude_epoch {
                        let _ = self.sync_claude_quota_from_cache();
                    }
                }
                // The room may have been archived / deleted, or the session reset, while compacting:
                // never write the result back onto a member that moved on.
                let still_current = ctrl.session_epoch(vendor) == epoch
                    && !ctrl.is_deleting()
                    && matches!(self.inner.storage.get_room(room_id)?, Some(ref r) if !r.archived)
                    && matches!(
                        self.inner.storage.get_room_member(room_id, vendor)?,
                        Some(ref m) if m.native_session_id == sid
                    );
                if !still_current {
                    return Ok(CompactMemberResult {
                        room_id: room_id.to_string(),
                        vendor,
                        mode: "noop".to_string(),
                        previous_session_id: Some(sid),
                        cleared_context_tokens: 0,
                        message: "The session changed while compacting; result discarded."
                            .to_string(),
                    });
                }
                if res.supported && res.compacted {
                    let updated = self.inner.storage.update_room_member(
                        room_id,
                        vendor,
                        &RoomMemberUpdateFields {
                            last_turn_context_tokens: Some(res.post_tokens.unwrap_or(0)),
                            // The compacted session was just used, so its new cache is warm.
                            last_active_at: Some(utc_now_iso()),
                            ..Default::default()
                        },
                    )?;
                    self.inner.events.emit(
                        "room.member.updated",
                        json!({
                            "room_id": room_id,
                            "member": updated,
                            "compacted": "native",
                            "idle": idle_sweep,
                        }),
                        room_id,
                    );
                    return Ok(CompactMemberResult {
                        room_id: room_id.to_string(),
                        vendor,
                        mode: "native_compact".to_string(),
                        previous_session_id: Some(sid),
                        cleared_context_tokens: prev_ctx
                            .saturating_sub(res.post_tokens.unwrap_or(0)),
                        message: format!(
                            "Compacted {} native session in place.",
                            vendor.display_name()
                        ),
                    });
                }
                if idle_sweep {
                    return Ok(CompactMemberResult {
                        room_id: room_id.to_string(),
                        vendor,
                        mode: "native_failed".to_string(),
                        previous_session_id: Some(sid),
                        cleared_context_tokens: 0,
                        message: res.reason,
                    });
                }
            }
        }
        if idle_sweep {
            // Never reached by the sweep's own filter (cold sessions are outside its window).
            return Ok(CompactMemberResult {
                room_id: room_id.to_string(),
                vendor,
                mode: "noop".to_string(),
                previous_session_id: Some(sid),
                cleared_context_tokens: 0,
                message: "Left for the next turn to roll over.".to_string(),
            });
        }

        let _ = self
            .cleanup_native_session(vendor, &sid, &member.session_cwd)
            .await;
        self.inner.storage.clear_room_member_session(room_id, vendor)?;
        self.room_control(room_id)
            .set_pending_handoff(vendor, HandoffReason::ManualCompact);
        let updated = self.inner.storage.get_room_member(room_id, vendor)?;
        self.inner.events.emit(
            "room.member.updated",
            json!({ "room_id": room_id, "member": updated, "compacted": "rollover" }),
            room_id,
        );
        Ok(CompactMemberResult {
            room_id: room_id.to_string(),
            vendor,
            mode: "rollover".to_string(),
            previous_session_id: Some(sid),
            cleared_context_tokens: prev_ctx,
            message: format!(
                "Started a fresh {} session; the next turn carries a budgeted room handoff.",
                vendor.display_name()
            ),
        })
    }

    /// Start the background sweep that compacts idle Claude sessions the way native Claude Code
    /// does: once a large session has sat idle for ~50 minutes, just before its 1-hour prompt cache
    /// expires, run Claude Code's own `/compact` on it while the cache is still warm. Without this,
    /// coming back to a room later rewrote the whole context into the cache. Call once from inside
    /// a Tokio runtime; `shutdown()` stops it.
    pub fn spawn_idle_compactor(&self) {
        let eng = self.clone();
        let handle = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let _ = eng.compact_idle_claude_sessions().await;
            }
        });
        if let Some(old) = self
            .inner
            .bg_tasks
            .lock()
            .expect("bg_tasks lock")
            .insert(crate::engine::IDLE_COMPACTOR_TASK.to_string(), handle)
        {
            old.abort();
        }
    }

    /// One sweep of [`Self::spawn_idle_compactor`]: compact every enabled Claude member whose large
    /// session is inside the idle window and not in a turn. Members are compacted concurrently, so
    /// one slow compaction cannot push the others past the cache lifetime. Returns the room ids
    /// it compacted (sorted).
    pub async fn compact_idle_claude_sessions(&self) -> Vec<String> {
        // In InteractivePty mode, native Claude Code runs its own 54-minute idle auto-compaction;
        // never spawn a headless `claude -p -r` compaction against an interactive session.
        if self.config_snapshot().claude_execution_mode == ClaudeExecutionMode::InteractivePty {
            return Vec::new();
        }
        // At >= 90% of the five-hour quota (the auto-relay brake), don't spend more of it on
        // background compactions: an expired session rolls over to a fresh one for free.
        let _ = self.sync_claude_quota_from_cache();
        let quota = *self.inner.claude_quota.lock().expect("claude_quota lock");
        if claude_quota_brake_engaged(quota, crate::runners::claude::unix_now_secs()) {
            return Vec::new();
        }
        let Ok(rooms) = self.inner.storage.list_rooms(false, None) else {
            return Vec::new();
        };
        let mut compacted = Vec::new();
        // Compact eligible idle sessions one at a time (each using non-blocking try_lock /
        // try_acquire_owned) so multiple idle rooms never pile up holding `member_lock` /
        // `slot_lock` / `CompactionRun` behind the single global Claude semaphore, and each
        // subsequent room re-checks the 90% quota brake and cache lifetime before running.
        'sweep: for room in rooms {
            if self.room_control(&room.room_id).is_deleting() {
                continue;
            }
            let Ok(members) = self.inner.storage.list_room_members(&room.room_id) else {
                continue;
            };
            for m in members
                .into_iter()
                .filter(|m| claude_needs_idle_compact(m, chrono::Utc::now()))
            {
                if self.config_snapshot().claude_execution_mode
                    == ClaudeExecutionMode::InteractivePty
                {
                    break 'sweep;
                }
                let _ = self.sync_claude_quota_from_cache();
                let quota = *self.inner.claude_quota.lock().expect("claude_quota lock");
                if claude_quota_brake_engaged(quota, crate::runners::claude::unix_now_secs()) {
                    break 'sweep;
                }
                let eng = self.clone();
                let room_id = room.room_id.clone();
                let vendor = m.vendor;
                let (done_tx, done_rx) = tokio::sync::oneshot::channel::<bool>();
                let handle = tokio::spawn(async move {
                    let ok = eng.idle_compact_member(&room_id, vendor).await;
                    let _ = done_tx.send(ok);
                });
                // Tracked as a room task: shutdown / room deletion wait for it briefly and then
                // abort it, which (via CompactionRun's drop) also kills a running claude.exe.
                self.room_control(&room.room_id).push_task(handle);
                if matches!(done_rx.await, Ok(true)) {
                    compacted.push(room.room_id.clone());
                }
            }
        }
        compacted.sort();
        compacted
    }

    /// Compact one idle member if nothing is using it; true when it was compacted natively.
    async fn idle_compact_member(&self, room_id: &str, vendor: Vendor) -> bool {
        let lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
        // A running turn holds this lock; never wait on it (the session is in use).
        let Ok(_guard) = lock.try_lock() else {
            return false;
        };
        let Ok(Some(fresh)) = self.inner.storage.get_room_member(room_id, vendor) else {
            return false;
        };
        if !claude_needs_idle_compact(&fresh, chrono::Utc::now()) {
            return false;
        }
        // One attempt per idle period: a failed compaction is not retried every minute (each
        // try is a real Claude request); the period changes once the session is used.
        let key = idle_attempt_key(&fresh);
        if !self.note_idle_attempt(&key) {
            return false;
        }
        let res = self
            .compact_room_member_locked(room_id, vendor, false, true)
            .await;
        // Not attempted at all (the shared worktree slot was busy, or the session changed):
        // leave this idle period open for the next sweep minute.
        if res.as_ref().map_or(true, |r| r.mode == "busy" || r.mode == "noop") {
            self.forget_idle_attempt(&key);
        }
        let Ok(res) = res else {
            return false;
        };
        if res.mode != "native_compact" {
            return false;
        }
        // A compaction that left the session still large would qualify again ~50 minutes later
        // and loop all night; mark its new idle period as tried, so it is left to the cold
        // rollover instead.
        if let Ok(Some(after)) = self.inner.storage.get_room_member(room_id, vendor) {
            if after.last_turn_context_tokens >= CLAUDE_IDLE_COMPACT_MIN_TOKENS {
                self.note_idle_attempt(&idle_attempt_key(&after));
            }
        }
        true
    }

    fn forget_idle_attempt(&self, key: &str) {
        self.inner
            .idle_compact_attempts
            .lock()
            .expect("idle_compact_attempts lock")
            .remove(key);
    }

    /// Record an idle-compaction attempt; false when that idle period was already tried.
    fn note_idle_attempt(&self, key: &str) -> bool {
        let mut tried = self
            .inner
            .idle_compact_attempts
            .lock()
            .expect("idle_compact_attempts lock");
        if tried.len() > 4096 {
            tried.clear();
        }
        tried.insert(key.to_string())
    }
    async fn cleanup_native_session(
        &self,
        vendor: Vendor,
        session_id: &str,
        session_cwd: &str,
    ) -> Option<CleanupResult> {
        if session_id.is_empty() {
            return None;
        }
        let runner = self.inner.runners[&vendor].clone();
        let sid = session_id.to_string();
        let cwd = if session_cwd.is_empty() {
            None
        } else {
            Some(PathBuf::from(session_cwd))
        };
        tokio::task::spawn_blocking(move || runner.cleanup_session(&sid, cwd.as_deref()))
            .await
            .ok()
    }

    fn push_room_step(
        &self,
        room_id: &str,
        msg_id: i64,
        vendor: Vendor,
        counter: &AtomicU64,
        kind: &str,
        label: &str,
        detail: &str,
    ) -> Option<RoomStepRecord> {
        let step_no = (counter.fetch_add(1, Ordering::SeqCst) + 1) as i64;
        if let Ok(step) = self
            .inner
            .storage
            .append_room_step(msg_id, step_no, kind, label, detail)
        {
            self.inner.events.emit_ephemeral(
                "room.message.step",
                json!({
                    "room_id": room_id,
                    "msg_id": msg_id,
                    "vendor": vendor.as_str(),
                    "step": step,
                }),
                room_id,
            );
            Some(step)
        } else {
            None
        }
    }

    fn push_info_step(
        &self,
        room_id: &str,
        msg_id: i64,
        vendor: Vendor,
        counter: &AtomicU64,
        label: &str,
        detail: &str,
    ) -> Option<RoomStepRecord> {
        self.push_room_step(room_id, msg_id, vendor, counter, "info", label, detail)
    }

    /// Run the repository's `test_cmd`, shown as a step while it runs.
    #[allow(clippy::too_many_arguments)]
    async fn run_repo_test_cmd(
        &self,
        room_id: &str,
        msg_id: i64,
        vendor: Vendor,
        counter: &AtomicU64,
        cfg: &ParleyConfig,
        repo_cfg: &RepoConfig,
        port: u16,
        cwd: &Path,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(i32, String)> {
        let env =
            build_seat_env_with_options(&cfg.hooks_dir(), vendor.as_str(), port, None, false)?;
        let cmd = repo_cfg.test_cmd.clone();
        let step = self.push_info_step(room_id, msg_id, vendor, counter, "正在运行测试…", &cmd);
        let timeout_sec = repo_cfg.test_timeout_sec;
        let (cmd_c, cwd_c, cancel_c) = (cmd.clone(), cwd.to_path_buf(), cancel.clone());
        let res = tokio::task::spawn_blocking(move || {
            run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Shell(cmd_c),
                cwd: &cwd_c,
                env: &env,
                stdin_text: None,
                timeout_sec: timeout_sec as f64,
                log_path: None,
                cancel: Some(cancel_c),
                on_stdout_line: None,
            })
        })
        .await
        .map_err(|e| ParleyError::Runner(format!("room test join error: {e}")))??;
        let (code, output) = repo_test_report(&res, timeout_sec);
        if let Some(step) = step {
            let label = match code {
                0 => format!("测试通过（{:.0} 秒）", res.duration_sec),
                TEST_TIMED_OUT_EXIT_CODE => format!("测试超时（{timeout_sec} 秒）"),
                _ => format!("测试没通过（退出码 {code}）"),
            };
            self.update_info_step(room_id, msg_id, vendor, step.id, &label, &cmd);
        }
        Ok((code, output))
    }

    fn update_info_step(
        &self,
        room_id: &str,
        msg_id: i64,
        vendor: Vendor,
        step_id: i64,
        label: &str,
        detail: &str,
    ) {
        if let Ok(Some(step)) = self.inner.storage.update_room_step(step_id, label, detail) {
            self.inner.events.emit_ephemeral(
                "room.message.step",
                json!({
                    "room_id": room_id,
                    "msg_id": msg_id,
                    "vendor": vendor.as_str(),
                    "step": step,
                }),
                room_id,
            );
        }
    }

    /// For every message after `after_msg_id` that replies to a `code_change` card, make sure the
    /// card's saved `.diff` exists on disk (materializing it via the diff helper if needed) so
    /// `format_incremental_deltas` can attach a fair-budget diff excerpt for blind review.
    /// Returns the newest referenced diff text.
    fn materialize_referenced_diffs(
        &self,
        room_id: &str,
        room_data_dir: &Path,
        msgs: &mut [RoomMessageRecord],
        after_display_seq: i64,
    ) -> Option<String> {
        let ref_ids: Vec<i64> = msgs
            .iter()
            .filter(|m| {
                m.display_seq.unwrap_or(m.msg_id) > after_display_seq
                    && m.sender != RoomSender::System
            })
            .filter_map(|m| m.reply_to_msg_id)
            .collect();
        let mut latest: Option<(i64, String)> = None;
        for rid in ref_ids {
            let Some(idx) = msgs.iter().position(|m| m.msg_id == rid) else {
                continue;
            };
            let Some(att) = msgs[idx].attachment.clone() else {
                continue;
            };
            if att.kind != "code_change" || att.unblocked_action == "discard" || att.reverted {
                continue;
            }
            let mut raw = if !att.diff_path.is_empty() && Path::new(&att.diff_path).is_file() {
                std::fs::read_to_string(&att.diff_path).unwrap_or_default()
            } else {
                String::new()
            };
            if raw.trim().is_empty() {
                raw = self.get_room_message_raw_diff(room_id, rid).unwrap_or_default();
                if !raw.trim().is_empty() {
                    let p = room_data_dir.join(format!("msg_{rid}.diff"));
                    if std::fs::write(&p, raw.as_bytes()).is_ok() {
                        if let Some(a) = msgs[idx].attachment.as_mut() {
                            a.diff_path = p.to_string_lossy().to_string();
                        }
                    }
                }
            }
            if !raw.trim().is_empty() && latest.as_ref().map(|(id, _)| rid > *id).unwrap_or(true) {
                latest = Some((rid, raw));
            }
        }
        latest.map(|(_, d)| d)
    }

    /// Latest relevant diff for a recovery handoff: the member's unmerged isolated branch diff,
    /// else the newest un-reverted/un-merged saved code-change diff in the room.
    fn latest_room_diff(
        &self,
        room: &RoomRecord,
        repo_path: &Path,
        branch_name: &str,
        msgs: &[RoomMessageRecord],
    ) -> Option<String> {
        if !room.repo_path.is_empty()
            && room.edit_mode == RoomEditMode::Isolated
            && is_git_repo(repo_path)
            && !branch_name.is_empty()
            && branch_exists(repo_path, branch_name)
        {
            let base = if room.base_branch.is_empty() {
                "HEAD"
            } else {
                room.base_branch.as_str()
            };
            let (txt, _) = self
                .inner
                .worktrees
                .get_diff_text(repo_path, base, branch_name, 64_000);
            if !txt.trim().is_empty() {
                return Some(txt);
            }
        }
        for m in msgs.iter().rev() {
            let Some(att) = &m.attachment else {
                continue;
            };
            if att.kind == "code_change"
                && !att.reverted
                && !att.merged
                && att.unblocked_action != "discard"
                && !att.diff_path.is_empty()
            {
                if let Ok(raw) = std::fs::read_to_string(&att.diff_path) {
                    if !raw.trim().is_empty() {
                        return Some(raw);
                    }
                }
            }
        }
        None
    }

    fn append_arbiter_card_step(
        &self,
        room_id: &str,
        msg_id: i64,
        vendor: Vendor,
        label: &str,
        detail: &str,
    ) {
        let next_step_no = self
            .inner
            .storage
            .get_room_message(msg_id)
            .ok()
            .flatten()
            .and_then(|m| m.steps.iter().map(|s| s.step_no).max())
            .unwrap_or(0)
            + 1;
        if let Ok(step) = self
            .inner
            .storage
            .append_room_step(msg_id, next_step_no, "info", label, detail)
        {
            self.inner.events.emit_ephemeral(
                "room.message.step",
                json!({
                    "room_id": room_id,
                    "msg_id": msg_id,
                    "vendor": vendor.as_str(),
                    "step": step,
                }),
                room_id,
            );
        }
    }

    fn emit_arbiter_decision(
        &self,
        room_id: &str,
        payload: serde_json::Value,
        timeline_capsule: Option<(&str, String)>,
    ) {
        self.inner
            .events
            .emit("room.arbiter.decision", payload, room_id);
        if let Some((phase_tag, capsule_md)) = timeline_capsule {
            if let Ok(sys_msg) = self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: room_id.to_string(),
                sender: RoomSender::System,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: capsule_md,
                mentions: Vec::new(),
                reply_to_msg_id: None,
                auto_round: 0,
                attachment: Some(RoomAttachment {
                    kind: "arbiter_decision".to_string(),
                    summary: phase_tag.to_string(),
                    ..Default::default()
                }),
                images: Vec::new(),
            }) {
                self.inner.events.emit(
                    "room.message.created",
                    json!({ "room_id": room_id, "message": sys_msg }),
                    room_id,
                );
            }
        }
    }

    fn build_inflight_summaries(&self, metas: &[ActiveTurnMeta]) -> Vec<InflightTurnSummary> {
        metas
            .iter()
            .map(|meta| {
                let recent_steps: Vec<String> = self
                    .inner
                    .storage
                    .get_room_message(meta.msg_id)
                    .ok()
                    .flatten()
                    .map(|m| {
                        let start = m.steps.len().saturating_sub(5);
                        m.steps[start..]
                            .iter()
                            .map(|s| {
                                let src = if s.kind == "narration" && !s.detail.trim().is_empty() {
                                    s.detail.as_str()
                                } else {
                                    s.label.as_str()
                                };
                                truncate_arbiter_excerpt(src, 120)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let partial_output = meta
                    .streamed_buf
                    .as_ref()
                    .and_then(|b| b.lock().ok().map(|s| truncate_arbiter_excerpt(&s, 240)))
                    .unwrap_or_default();
                InflightTurnSummary {
                    vendor: meta.vendor,
                    msg_id: meta.msg_id,
                    mode: meta.mode,
                    elapsed_sec: meta.started_at.elapsed().as_secs(),
                    prompt_excerpt: meta.prompt_excerpt.clone(),
                    recent_steps,
                    partial_output,
                }
            })
            .collect()
    }

    fn arbiter_backend_label_from_cfg(&self) -> String {
        let arb_cfg = self.config_snapshot().arbiter.sanitized();
        match arb_cfg.mode {
            crate::config::ArbiterMode::Off => "off".to_string(),
            crate::config::ArbiterMode::Cli => {
                if arb_cfg.cli.model.trim().is_empty() {
                    format!("cli:{}", arb_cfg.cli.vendor.as_str())
                } else {
                    format!(
                        "cli:{}:{}",
                        arb_cfg.cli.vendor.as_str(),
                        arb_cfg.cli.model.trim()
                    )
                }
            }
            crate::config::ArbiterMode::Api => {
                let m = if arb_cfg.api.model.trim().is_empty() {
                    arb_cfg.api.provider.default_model()
                } else {
                    arb_cfg.api.model.trim()
                };
                format!("api:{}:{}", arb_cfg.api.provider.as_str(), m)
            }
        }
    }

    fn build_recent_message_summaries(
        &self,
        msgs: &[RoomMessageRecord],
        enabled: &[Vendor],
        head_chars: usize,
        tail_chars: usize,
    ) -> Vec<RecentMessageSummary> {
        // A card is open until the user writes again, whatever they wrote.
        let last_user = msgs.iter().rposition(|m| m.sender == RoomSender::User);
        msgs.iter()
            .enumerate()
            .filter(|(_, m)| {
                !(m.sender == RoomSender::System
                    && m.attachment.as_ref().is_some_and(|a| {
                        a.kind == "context_compact"
                            || (a.kind == "arbiter_decision"
                                && !contains_choice_block(&m.content_md))
                    }))
            })
            .map(|(idx, m)| {
                let mentions = if let Some(speaker) = m.sender.as_vendor() {
                    resolve_auto_chat_targets(&m.content_md, speaker, enabled)
                } else {
                    m.mentions.clone()
                };
                let content_with_images =
                    message_text_with_image_markers(&m.content_md, &m.images);
                RecentMessageSummary {
                    msg_id: m.msg_id,
                    sender: m.sender.as_str().to_string(),
                    mode: m.mode,
                    status: m.status,
                    content_excerpt: truncate_arbiter_excerpt_head_tail(
                        &content_with_images,
                        head_chars,
                        tail_chars,
                    ),
                    mentions,
                    has_choice_block: last_user.is_none_or(|u| idx > u)
                        && contains_choice_block(&m.content_md),
                    changed_files: m
                        .attachment
                        .as_ref()
                        .map(|a| a.changed_files.clone())
                        .unwrap_or_default(),
                }
            })
            .collect()
    }

    // --- Sending Messages & Orchestrating Multi-AI Turns ---

    pub async fn send_room_message(
        &self,
        req: SendRoomMessageRequest,
    ) -> Result<SendRoomMessageResult> {
        let room_id = req.room_id.trim().to_string();
        let text = req.text.trim().to_string();
        if text.is_empty() && req.images.is_empty() {
            return Err(ParleyError::InvalidInput(
                "Message text or at least one image attachment is required".to_string(),
            ));
        }

        let Some(room) = self.inner.storage.get_room(&room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if room.archived {
            return Err(ParleyError::InvalidInput(
                "Room is archived; unarchive it before sending messages.".to_string(),
            ));
        }
        // Any message the user sends (window, CLI or IPC) answers a quota or auto-relay pause.
        self.clear_quota_pause(&room_id);
        self.clear_auto_relay_cap_pause(&room_id);

        let members = self.inner.storage.list_room_members(&room_id)?;
        let enabled_members: Vec<Vendor> = members
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.vendor)
            .collect();
        if enabled_members.is_empty() {
            return Err(ParleyError::InvalidInput(
                "No enabled AI members in this room".to_string(),
            ));
        }

        let (default_targets, parsed_mentions) =
            resolve_user_targets(&text, &req.targets, &enabled_members);
        if default_targets.is_empty() {
            return Err(ParleyError::InvalidInput(
                "None of the mentioned or selected AI members are enabled in this room".to_string(),
            ));
        }

        let ctrl = self.room_control(&room_id);
        if ctrl.is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }

        let use_arbiter_entry = match req.collab_mode {
            Some(RoomCollabMode::Auto) => true,
            Some(
                RoomCollabMode::Discuss
                | RoomCollabMode::ParallelDev
                | RoomCollabMode::SequentialDev,
            ) => false,
            None => room.collab_mode == RoomCollabMode::Auto && !req.allow_write,
        };

        let explicit_targets: Vec<Vendor> = if !req.targets.is_empty() {
            req.targets
                .iter()
                .copied()
                .filter(|v| enabled_members.contains(v))
                .collect()
        } else {
            parsed_mentions
                .iter()
                .copied()
                .filter(|v| enabled_members.contains(v))
                .collect()
        };

        let should_auto_title = (room.title_is_default
            || is_default_room_title(&room.title, &room.repo_path))
            && self.inner.storage.count_room_user_messages(&room_id)? == 0;

        let room_data_dir = self.config_snapshot().room_data_dir(&room_id);
        let ingested_images = if req.images.is_empty() {
            Vec::new()
        } else {
            let data_dir_c = room_data_dir.clone();
            let raw_images = req.images.clone();
            tokio::task::spawn_blocking(move || ingest_room_images(&data_dir_c, &raw_images))
                .await
                .map_err(|e| ParleyError::InvalidInput(format!("Image ingest task failed: {e}")))??
        };

        // Async Auto entry routing: persist user_msg & return promptly so UI/IPC never block
        // for 1-15s behind `decide_entry`, while `stop_room`/`delete_room`/`shutdown_rooms` can
        // immediately cancel in-flight routing and concurrent sends serialize via `entry_route_lock`.
        if use_arbiter_entry && self.inner.arbiter.is_enabled() {
            let user_msg = match self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: room_id.clone(),
                sender: RoomSender::User,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: text,
                mentions: parsed_mentions,
                reply_to_msg_id: req.reply_to_msg_id,
                auto_round: 0,
                attachment: None,
                images: ingested_images.clone(),
            }) {
                Ok(msg) => msg,
                Err(e) => {
                    cleanup_ingested_room_images(&room_data_dir, &ingested_images);
                    return Err(e);
                }
            };
            self.inner.events.emit(
                "room.message.created",
                json!({ "room_id": room_id, "message": user_msg }),
                &room_id,
            );

            if should_auto_title {
                if let Some(derived) = derive_room_title_from_message_or_images(
                    &user_msg.content_md,
                    &user_msg.images,
                ) {
                    if let Ok(updated_room) = self.inner.storage.update_room(
                        &room_id,
                        &RoomUpdateFields {
                            title: Some(derived),
                            title_is_default: Some(false),
                            ..Default::default()
                        },
                    ) {
                        let decorated = self.decorate_room(updated_room);
                        self.inner.events.emit(
                            "room.updated",
                            json!({ "room": decorated }),
                            &room_id,
                        );
                    }
                }
            }

            let route_cancel = ctrl.register_entry_route(user_msg.msg_id);
            ctrl.active_orchestrations.fetch_add(1, Ordering::SeqCst);
            let routing_backend = self.arbiter_backend_label_from_cfg();
            self.inner.events.emit(
                "room.arbiter.decision",
                json!({
                    "room_id": room_id,
                    "phase": "routing",
                    "active": true,
                    "user_msg_id": user_msg.msg_id,
                    "summary": "裁判正在规划本轮调度…",
                    "reason": "",
                    "used_fallback": false,
                    "backend_label": routing_backend,
                    "latency_ms": 0,
                }),
                &room_id,
            );

            let eng = self.clone();
            let ctrl_bg = ctrl.clone();
            let room_id_bg = room_id.clone();
            let user_msg_bg = user_msg.clone();
            let files_bg = req.files;
            let timeout_bg = req.timeout_sec;

            let handle = tokio::spawn(async move {
                eng.run_arbiter_entry_and_orchestration(
                    room_id_bg,
                    ctrl_bg,
                    user_msg_bg,
                    default_targets,
                    explicit_targets,
                    files_bg,
                    timeout_bg,
                    route_cancel,
                )
                .await;
            });
            ctrl.push_task(handle);

            return Ok(SendRoomMessageResult {
                room_id,
                user_message: user_msg,
                triggered_messages: Vec::new(),
                targets: Vec::new(),
                mode: RoomTurnMode::Readonly,
            });
        }

        let targets = default_targets;
        let initial_focus_notes: HashMap<Vendor, String> = HashMap::new();
        let serial_override = false;
        let effective_collab_mode: Option<RoomCollabMode> = req.collab_mode;

        let (mode, parallel_shared_write) = match req.collab_mode {
            Some(RoomCollabMode::Auto) => (RoomTurnMode::Readonly, false),
            Some(RoomCollabMode::Discuss) => (RoomTurnMode::Readonly, false),
            Some(RoomCollabMode::ParallelDev) => (RoomTurnMode::Write, true),
            Some(RoomCollabMode::SequentialDev) => (RoomTurnMode::Write, false),
            None => (
                if req.allow_write {
                    RoomTurnMode::Write
                } else {
                    RoomTurnMode::Readonly
                },
                false,
            ),
        };

        // Interrupt any queued auto-chat rounds from prior turns without killing an in-flight reply.
        let my_generation = ctrl.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.supersede_auto_chat_round(&room_id, &ctrl);

        // 1. Persist user message.
        let user_msg = match self.inner.storage.insert_room_message(&NewRoomMessage {
            room_id: room_id.clone(),
            sender: RoomSender::User,
            status: RoomMessageStatus::Done,
            mode,
            content_md: text,
            mentions: parsed_mentions,
            reply_to_msg_id: req.reply_to_msg_id,
            auto_round: 0,
            attachment: None,
            images: ingested_images.clone(),
        }) {
            Ok(msg) => msg,
            Err(e) => {
                cleanup_ingested_room_images(&room_data_dir, &ingested_images);
                return Err(e);
            }
        };
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": user_msg }),
            &room_id,
        );

        // Auto-title placeholder/default-named rooms from the first user message (zero LLM cost).
        if should_auto_title {
            if let Some(derived) =
                derive_room_title_from_message_or_images(&user_msg.content_md, &user_msg.images)
            {
                if let Ok(updated_room) = self.inner.storage.update_room(
                    &room_id,
                    &RoomUpdateFields {
                        title: Some(derived),
                        title_is_default: Some(false),
                        ..Default::default()
                    },
                ) {
                    let decorated = self.decorate_room(updated_room);
                    self.inner.events.emit(
                        "room.updated",
                        json!({ "room": decorated }),
                        &room_id,
                    );
                }
            }
        }

        // 2. Create queued placeholder messages for every target vendor so UI shows them immediately,
        //    and pre-register cancel handles before `tokio::spawn` so instant Stop never races.
        let user_excerpt_src =
            message_text_with_image_markers(&user_msg.content_md, &user_msg.images);
        let user_excerpt = truncate_arbiter_excerpt_head_tail(&user_excerpt_src, 1_200, 800);
        let user_requested_readonly = crate::arbiter::user_request_forbids_write(&user_msg.content_md);
        let mut triggered_messages = Vec::new();
        for vendor in &targets {
            let placeholder = self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: room_id.clone(),
                sender: RoomSender::Vendor(*vendor),
                status: RoomMessageStatus::Queued,
                mode,
                content_md: String::new(),
                mentions: Vec::new(),
                reply_to_msg_id: Some(user_msg.msg_id),
                auto_round: 0,
                attachment: None,
                images: Vec::new(),
            })?;
            ctrl.get_or_register_cancel(placeholder.msg_id, *vendor);
            self.inner.events.emit(
                "room.message.created",
                json!({ "room_id": room_id, "message": placeholder }),
                &room_id,
            );
            triggered_messages.push(placeholder);
        }

        // 3. Spawn background room orchestrator (parallel initial turn + bounded auto-chat).
        //    Manual mode / Arbiter-Off sets `arbiter_managed = false` so `decide_stop_loss` and
        //    `decide_handoff` never hijack explicitly configured Discuss/ParallelDev/SequentialDev turns.
        ctrl.active_orchestrations.fetch_add(1, Ordering::SeqCst);
        let eng = self.clone();
        let ctrl_bg = ctrl.clone();
        let room_id_bg = room_id.clone();
        let user_msg_seq = user_msg.display_seq.unwrap_or(user_msg.msg_id);
        let initial_pairs: Vec<(Vendor, i64)> = triggered_messages
            .iter()
            .filter_map(|m| m.sender.as_vendor().map(|v| (v, m.msg_id)))
            .collect();
        let files_bg = req.files;
        let timeout_bg = req.timeout_sec;

        let handle = tokio::spawn(async move {
            eng.run_room_orchestration(
                room_id_bg,
                ctrl_bg,
                my_generation,
                user_msg_seq,
                user_excerpt,
                None,
                None,
                initial_pairs,
                mode,
                parallel_shared_write,
                serial_override,
                effective_collab_mode,
                initial_focus_notes,
                files_bg,
                timeout_bg,
                false,
                user_requested_readonly,
            )
            .await;
        });
        ctrl.push_task(handle);

        Ok(SendRoomMessageResult {
            room_id,
            user_message: user_msg,
            triggered_messages,
            targets,
            mode,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_arbiter_entry_and_orchestration(
        &self,
        room_id: String,
        ctrl: Arc<RoomControl>,
        user_msg: RoomMessageRecord,
        default_targets: Vec<Vendor>,
        explicit_targets: Vec<Vendor>,
        focus_files: Vec<String>,
        timeout_sec: Option<u64>,
        route_cancel: Arc<AtomicBool>,
    ) {
        struct EntryRouteCleanupGuard {
            ctrl: Arc<RoomControl>,
            user_msg_id: i64,
            armed: bool,
        }
        impl EntryRouteCleanupGuard {
            fn disarm(&mut self) {
                if self.armed {
                    self.armed = false;
                    self.ctrl.unregister_entry_route(self.user_msg_id);
                }
            }
        }
        impl Drop for EntryRouteCleanupGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.armed = false;
                    self.ctrl.unregister_entry_route(self.user_msg_id);
                }
            }
        }

        struct OrchestrationDropGuard {
            engine: ParleyEngine,
            ctrl: Arc<RoomControl>,
            armed: bool,
        }
        impl Drop for OrchestrationDropGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.armed = false;
                    self.ctrl.active_orchestrations.fetch_sub(1, Ordering::SeqCst);
                    self.engine.notify_state_change();
                }
            }
        }

        let mut route_guard = EntryRouteCleanupGuard {
            ctrl: ctrl.clone(),
            user_msg_id: user_msg.msg_id,
            armed: true,
        };
        let mut orch_guard = OrchestrationDropGuard {
            engine: self.clone(),
            ctrl: ctrl.clone(),
            armed: true,
        };

        let emit_routing_cancelled = |eng: &ParleyEngine, rid: &str, uid: i64| {
            eng.inner.events.emit(
                "room.arbiter.decision",
                json!({
                    "room_id": rid,
                    "phase": "routing_cancelled",
                    "active": false,
                    "user_msg_id": uid,
                    "summary": "",
                    "reason": "cancelled",
                    "used_fallback": false,
                    "backend_label": "",
                    "latency_ms": 0,
                }),
                rid,
            );
        };

        // 1. Serialize per-room entry routing cooperatively so concurrent sends never race out
        //    of order and Stop/Delete/Shutdown immediately cancels queued routing.
        let Ok(entry_route_guard) =
            Self::acquire_mutex_cancellable(&ctrl.entry_route_lock, &route_cancel).await
        else {
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        };

        if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        }

        let Ok(Some(room)) = self.inner.storage.get_room(&room_id) else {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        };
        if room.archived {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        }
        let enabled_members: Vec<Vendor> = self
            .inner
            .storage
            .list_room_members(&room_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.enabled)
            .map(|m| m.vendor)
            .collect();
        if enabled_members.is_empty() {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        }

        let effective_explicit: Vec<Vendor> = explicit_targets
            .into_iter()
            .filter(|v| enabled_members.contains(v))
            .collect();

        // 2. Snapshot actually running turns and prior messages (excluding the just-persisted user_msg).
        let routed_done_max_seq = self.latest_done_room_display_seq(&room_id);
        let inflight_metas = ctrl.snapshot_active_turns(None);
        let inflight_turns = self.build_inflight_summaries(&inflight_metas);
        let recent_raw: Vec<RoomMessageRecord> = slice_after_context_clear(
            self.inner
                .storage
                .list_room_messages(&room_id, 30, None)
                .unwrap_or_default()
                .into_iter()
                .filter(|m| m.msg_id != user_msg.msg_id && m.display_seq.is_some())
                .collect(),
            None,
        );
        let recent_messages =
            self.build_recent_message_summaries(&recent_raw, &enabled_members, 180, 240);
        let has_repo = !room.repo_path.trim().is_empty();
        let is_git = if has_repo {
            fast_git_workspace_status(Path::new(&room.repo_path)).0
        } else {
            false
        };

        let active_skill_hint =
            if let Some(inv) = crate::skills::parse_skill_invocation(&user_msg.content_md) {
                let registry = self.inner.skill_registry.clone();
                let cfg_snap = self.config_snapshot();
                let repo_opt = has_repo.then(|| PathBuf::from(room.repo_path.trim()));
                let pref_vendor = if effective_explicit.len() == 1 {
                    Some(effective_explicit[0])
                } else {
                    None
                };
                let effective_args = if inv.arguments.trim().is_empty() && !user_msg.images.is_empty() {
                    format_image_markers(&user_msg.images).unwrap_or_default()
                } else {
                    inv.arguments.clone()
                };
                tokio::task::spawn_blocking(move || {
                    let desc = registry.resolve_skill(
                        &cfg_snap,
                        &inv.raw_name,
                        repo_opt.as_deref(),
                        pref_vendor,
                        false,
                    )?;
                    crate::skills::expand_skill_prompt(
                        &desc,
                        &effective_args,
                        pref_vendor.unwrap_or(Vendor::Claude),
                        repo_opt.as_deref(),
                    )
                    .ok()
                    .map(|exp| exp.arbiter_summary)
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };

        let snap = EntrySnapshot {
            room_id: room_id.clone(),
            room_title: room.title.clone(),
            has_repo,
            is_git_repo: is_git,
            edit_mode: room.edit_mode,
            auto_chat_enabled: room.auto_chat_enabled,
            enabled_vendors: enabled_members.clone(),
            user_message: message_text_with_image_markers(&user_msg.content_md, &user_msg.images),
            explicit_targets: effective_explicit.clone(),
            inflight_turns,
            recent_messages,
            active_skill_hint,
        };

        // 3. Run `decide_entry` cooperatively cancellably (dropping future triggers CancelOnDrop).
        let decide_fut = self.inner.arbiter.decide_entry(&snap);
        tokio::pin!(decide_fut);
        let outcome = loop {
            tokio::select! {
                biased;
                out = &mut decide_fut => break Some(out),
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
                        break None;
                    }
                }
            }
        };
        let Some(outcome) = outcome else {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        };
        if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        }

        let decision = outcome.decision;
        let meta = outcome.meta;
        let base_allow_write = decision.allows_write();
        crate::usage_log::append_usage_event(
            &self.config_snapshot(),
            "arbiter",
            json!({
                "phase": "entry",
                "room_id": room_id,
                "user_msg_id": user_msg.msg_id,
                "backend_label": meta.backend_label,
                "latency_ms": meta.latency_ms,
                "used_fallback": meta.used_fallback,
                "action": decision.action.as_str(),
                "decision": decision.action.as_str(),
                "allow_write": base_allow_write,
                "targets": decision.targets.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                "error": meta.error,
            }),
        );

        // Enforce non-empty `explicit_targets` as a HARD set constraint so arbiter can never
        // drop or substitute user `@mention` / `req.targets`, while allowing dependency-driven
        // reordering of that exact set for `SequentialDev`.
        let mut targets: Vec<Vendor> = if !effective_explicit.is_empty() {
            if decision.action == EntryAction::SequentialDev && effective_explicit.len() > 1 {
                let mut reordered: Vec<Vendor> = Vec::with_capacity(effective_explicit.len());
                for &v in &decision.targets {
                    if effective_explicit.contains(&v) && !reordered.contains(&v) {
                        reordered.push(v);
                    }
                }
                if reordered.len() == effective_explicit.len() {
                    reordered
                } else {
                    effective_explicit.clone()
                }
            } else {
                effective_explicit.clone()
            }
        } else {
            let routed: Vec<Vendor> = decision
                .targets
                .iter()
                .copied()
                .filter(|v| enabled_members.contains(v))
                .collect();
            if !routed.is_empty() {
                routed
            } else {
                default_targets
                    .into_iter()
                    .filter(|v| enabled_members.contains(v))
                    .collect()
            }
        };

        let mut cancelled_vendors: Vec<Vendor> = Vec::new();
        let mut cancelled_msg_ids: Vec<i64> = Vec::new();
        for (&inflight_vendor, &inflight_act) in &decision.inflight_actions {
            match inflight_act {
                InflightAction::CancelAndRestart => {
                    let mut cand_ids: BTreeSet<i64> = inflight_metas
                        .iter()
                        .filter(|m| m.vendor == inflight_vendor)
                        .map(|m| m.msg_id)
                        .collect();
                    for mid in ctrl.active_vendor_msg_ids_before(inflight_vendor, user_msg.msg_id) {
                        cand_ids.insert(mid);
                    }
                    for active_mid in cand_ids {
                        // Atomic TOCTOU-free cancel: only cancels & records cancel step if the turn
                        // has NOT yet started committing `Done`/`Error`. Never raises room-wide
                        // `stopped_through` fence (which would clobber lower-ID kept siblings).
                        if ctrl.try_cancel_active_msg_run(active_mid) {
                            let detail = if decision.reason.is_empty() {
                                "Arbiter cancelled superseded in-flight turn.".to_string()
                            } else {
                                format!("Arbiter cancel_and_restart: {}", decision.reason)
                            };
                            self.append_arbiter_card_step(
                                &room_id,
                                active_mid,
                                inflight_vendor,
                                "裁判中断：新指令已覆盖当前任务",
                                &detail,
                            );
                            if !cancelled_vendors.contains(&inflight_vendor) {
                                cancelled_vendors.push(inflight_vendor);
                            }
                            cancelled_msg_ids.push(active_mid);
                            // Also cancel any still-queued downstream legs in the same serial batch
                            // so superseded `SequentialDev` Leg 2+ never launches after Leg 1 cancels.
                            for (tail_vendor, tail_mid) in ctrl.subsequent_serial_legs(active_mid) {
                                if ctrl.try_cancel_active_msg_run(tail_mid) {
                                    self.append_arbiter_card_step(
                                        &room_id,
                                        tail_mid,
                                        tail_vendor,
                                        "裁判中断：前置接力已取消，同步取消后续阶段",
                                        &detail,
                                    );
                                    if !cancelled_vendors.contains(&tail_vendor) {
                                        cancelled_vendors.push(tail_vendor);
                                    }
                                    cancelled_msg_ids.push(tail_mid);
                                }
                            }
                        }
                    }
                }
                InflightAction::KeepAndSkip => {
                    // Explicit user targets are exempt from `KeepAndSkip`.
                    if !effective_explicit.contains(&inflight_vendor) && targets.len() > 1 {
                        targets.retain(|&v| v != inflight_vendor);
                    }
                }
                InflightAction::KeepAndQueue => {}
            }
        }
        if decision.action == EntryAction::AskUser {
            if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
                drop(entry_route_guard);
                route_guard.disarm();
                emit_routing_cancelled(self, &room_id, user_msg.msg_id);
                return;
            }
            ctrl.generation.fetch_add(1, Ordering::SeqCst);
            self.supersede_auto_chat_round(&room_id, &ctrl);

            let cancel_note = if !cancelled_vendors.is_empty() {
                let cv = cancelled_vendors
                    .iter()
                    .map(|v| v.display_name())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("（已中断 {cv} 旧任务）")
            } else {
                String::new()
            };
            let summary = if decision.reason.is_empty() {
                format!("裁判等待用户确认{cancel_note}")
            } else {
                format!("裁判等待用户确认{cancel_note} — {}", decision.reason)
            };
            let system_content = if let Some(ref block) = decision.choices {
                format!("{summary}\n\n{}", block.to_fenced_markdown())
            } else {
                summary.clone()
            };
            let ev_payload = json!({
                "room_id": room_id,
                "phase": "entry",
                "active": false,
                "user_msg_id": user_msg.msg_id,
                "summary": summary,
                "reason": decision.reason,
                "used_fallback": meta.used_fallback,
                "backend_label": meta.backend_label,
                "latency_ms": meta.latency_ms,
                "action": EntryAction::AskUser.as_str(),
                "allow_write": false,
                "targets": [],
                "cancel_vendors": cancelled_vendors.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                "cancelled_msg_ids": cancelled_msg_ids,
                "focus_notes": {},
                "has_choices": decision.choices.is_some(),
            });
            self.emit_arbiter_decision(&room_id, ev_payload, Some(("entry", system_content)));
            drop(entry_route_guard);
            route_guard.disarm();
            return;
        }

        if targets.is_empty() {
            targets = if !effective_explicit.is_empty() {
                effective_explicit.clone()
            } else {
                enabled_members.clone()
            };
        }

        // Normalize 1-target `ParallelDev` / `SequentialDev` (e.g. after `KeepAndSkip`) to writable
        // `Single` so a single-vendor write turn never emits a misleading multi-vendor banner.
        let effective_action = if targets.len() == 1
            && matches!(
                decision.action,
                EntryAction::ParallelDev | EntryAction::SequentialDev
            ) {
            EntryAction::Single
        } else {
            decision.action
        };
        let allow_write = match effective_action {
            EntryAction::Discuss | EntryAction::AskUser => false,
            EntryAction::ParallelDev | EntryAction::SequentialDev => true,
            EntryAction::Single => base_allow_write,
        };
        let eff_collab = match effective_action {
            EntryAction::Discuss | EntryAction::AskUser => RoomCollabMode::Discuss,
            EntryAction::ParallelDev => RoomCollabMode::ParallelDev,
            EntryAction::SequentialDev => RoomCollabMode::SequentialDev,
            EntryAction::Single => {
                if allow_write {
                    RoomCollabMode::SequentialDev
                } else {
                    RoomCollabMode::Discuss
                }
            }
        };

        let initial_focus_notes = decision.focus_notes.clone();
        let mut serial_override = false;
        let (mode, parallel_shared_write) = match effective_action {
            EntryAction::Discuss | EntryAction::AskUser => (RoomTurnMode::Readonly, false),
            EntryAction::ParallelDev => (RoomTurnMode::Write, true),
            EntryAction::SequentialDev => {
                serial_override = true;
                (RoomTurnMode::Write, false)
            }
            EntryAction::Single => (
                if allow_write {
                    RoomTurnMode::Write
                } else {
                    RoomTurnMode::Readonly
                },
                false,
            ),
        };

        if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
            drop(entry_route_guard);
            route_guard.disarm();
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        }

        // 4. Bump generation (stopping stale prior auto-chat rounds without killing kept turns),
        //    emit `phase: "entry"`, create queued placeholders, and hand off to orchestration.
        let my_generation = ctrl.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.supersede_auto_chat_round(&room_id, &ctrl);

        let target_labels = targets
            .iter()
            .map(|v| v.display_name())
            .collect::<Vec<_>>()
            .join(", ");
        let action_label = entry_action_label_zh(effective_action, allow_write);
        let cancel_note = if !cancelled_vendors.is_empty() {
            let cv = cancelled_vendors
                .iter()
                .map(|v| v.display_name())
                .collect::<Vec<_>>()
                .join(", ");
            format!("，已中断 {cv} 旧任务")
        } else {
            String::new()
        };
        let summary = if decision.reason.is_empty() {
            format!("裁判路由：{action_label}（{target_labels}）{cancel_note}")
        } else {
            format!(
                "裁判路由：{action_label}（{target_labels}）{cancel_note} — {}",
                decision.reason
            )
        };
        let focus_notes_json: serde_json::Map<String, serde_json::Value> = decision
            .focus_notes
            .iter()
            .map(|(v, n)| (v.as_str().to_string(), json!(n)))
            .collect();
        let ev_payload = json!({
            "room_id": room_id,
            "phase": "entry",
            "active": false,
            "user_msg_id": user_msg.msg_id,
            "summary": summary,
            "reason": decision.reason,
            "used_fallback": meta.used_fallback,
            "backend_label": meta.backend_label,
            "latency_ms": meta.latency_ms,
            "action": effective_action.as_str(),
            "allow_write": allow_write,
            "targets": targets.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
            "cancel_vendors": cancelled_vendors.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
            "cancelled_msg_ids": cancelled_msg_ids,
            "focus_notes": focus_notes_json,
        });
        self.emit_arbiter_decision(&room_id, ev_payload, Some(("entry", summary)));

        let mut initial_pairs: Vec<(Vendor, i64)> = Vec::new();
        for vendor in &targets {
            if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
                break;
            }
            let Ok(placeholder) = self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: room_id.clone(),
                sender: RoomSender::Vendor(*vendor),
                status: RoomMessageStatus::Queued,
                mode,
                content_md: String::new(),
                mentions: Vec::new(),
                reply_to_msg_id: Some(user_msg.msg_id),
                auto_round: 0,
                attachment: None,
                images: Vec::new(),
            }) else {
                continue;
            };
            let flag = ctrl.get_or_register_cancel(placeholder.msg_id, *vendor);
            if route_cancel.load(Ordering::SeqCst) || ctrl.is_deleting() {
                flag.store(true, Ordering::SeqCst);
            }
            self.inner.events.emit(
                "room.message.created",
                json!({ "room_id": room_id, "message": placeholder }),
                &room_id,
            );
            initial_pairs.push((*vendor, placeholder.msg_id));
        }

        // Release routing state & `entry_route_lock` BEFORE running the batch so subsequent
        // user messages can route cleanly while this batch executes.
        route_guard.disarm();
        drop(entry_route_guard);

        if initial_pairs.is_empty() {
            emit_routing_cancelled(self, &room_id, user_msg.msg_id);
            return;
        }

        let user_excerpt_src =
            message_text_with_image_markers(&user_msg.content_md, &user_msg.images);
        let user_excerpt = truncate_arbiter_excerpt_head_tail(&user_excerpt_src, 1_200, 800);
        let user_requested_readonly = crate::arbiter::user_request_forbids_write(&user_msg.content_md);
        // Transfer the `active_orchestrations` count to `run_room_orchestration`.
        orch_guard.armed = false;
        self.run_room_orchestration(
            room_id,
            ctrl,
            my_generation,
            user_msg.display_seq.unwrap_or(user_msg.msg_id),
            user_excerpt,
            None,
            Some(routed_done_max_seq),
            initial_pairs,
            mode,
            parallel_shared_write,
            serial_override,
            Some(eff_collab),
            initial_focus_notes,
            focus_files,
            timeout_sec,
            true,
            user_requested_readonly,
        )
        .await;
    }

    /// Retry a failed, cancelled, or finished vendor reply in-place without inserting a duplicate
    /// user message into the room timeline.
    pub async fn retry_room_message(
        &self,
        room_id: &str,
        msg_id: i64,
    ) -> Result<SendRoomMessageResult> {
        self.retry_room_message_with_options(room_id, msg_id, false).await
    }

    /// Like [`Self::retry_room_message`], optionally forcing a fresh-session rollover first
    /// (`compact_before_retry = true`) so retrying after a rate-limit account switch never pays
    /// a huge cold cache-creation bill on a stale 400k+ session.
    pub async fn retry_room_message_with_options(
        &self,
        room_id: &str,
        msg_id: i64,
        compact_before_retry: bool,
    ) -> Result<SendRoomMessageResult> {
        let room_id = room_id.trim().to_string();
        let Some(room) = self.inner.storage.get_room(&room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if room.archived {
            return Err(ParleyError::InvalidInput(
                "Room is archived; unarchive it before retrying messages.".to_string(),
            ));
        }
        let Some(orig) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if orig.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(vendor) = orig.sender.as_vendor() else {
            return Err(ParleyError::InvalidInput(
                "Only AI member replies can be retried".to_string(),
            ));
        };
        if matches!(
            orig.status,
            RoomMessageStatus::Queued | RoomMessageStatus::Streaming
        ) {
            return Err(ParleyError::InvalidInput(
                "Message is still running; stop it before retrying".to_string(),
            ));
        }
        let Some(member) = self.inner.storage.get_room_member(&room_id, vendor)? else {
            return Err(ParleyError::NotFound(format!(
                "Member `{vendor}` missing in room `{room_id}`"
            )));
        };
        if !member.enabled {
            return Err(ParleyError::InvalidInput(format!(
                "Member `{}` is currently disabled in this room",
                vendor.display_name()
            )));
        }
        let mode = orig.mode;

        // Locate the triggering user message (walk reply chain, else latest user msg before `orig`).
        let mut cursor = orig.reply_to_msg_id;
        let mut trigger_user: Option<RoomMessageRecord> = None;
        for _ in 0..8 {
            let Some(cid) = cursor else {
                break;
            };
            let Some(candidate) = self.inner.storage.get_room_message(cid)? else {
                break;
            };
            if candidate.room_id != room_id {
                break;
            }
            if candidate.sender == RoomSender::User {
                trigger_user = Some(candidate);
                break;
            }
            cursor = candidate.reply_to_msg_id;
        }
        let orig_seq = orig.display_seq.unwrap_or(orig.msg_id);
        let user_msg = match trigger_user {
            Some(m) => m,
            None => {
                let prior = self
                    .inner
                    .storage
                    .list_room_delta_messages(&room_id, 0, orig_seq.saturating_sub(1))?;
                prior
                    .into_iter()
                    .rev()
                    .find(|m| m.sender == RoomSender::User)
                    .ok_or_else(|| {
                        ParleyError::NotFound(
                            "Could not locate the triggering user message to retry".to_string(),
                        )
                    })?
            }
        };

        // Do not mutate `member.last_seen_display_seq` down in SQLite (that would permanently regress
        // the cursor if the retry fails or targets an older message). Instead pass a one-shot
        // `retry_since_display_seq` override, and preserve Leg 1 / peer replies for auto-chat &
        // serial/write retries (e.g. `SequentialDev` Leg 2 whose `auto_round == 0`).
        let user_seq = user_msg.display_seq.unwrap_or(user_msg.msg_id);
        let reply_target_id = if orig.auto_round > 0 {
            orig.reply_to_msg_id.unwrap_or(user_msg.msg_id)
        } else {
            user_msg.msg_id
        };
        let reply_target_seq = if reply_target_id == user_msg.msg_id {
            user_seq
        } else {
            self.inner
                .storage
                .room_message_display_seq(&room_id, reply_target_id)?
                .unwrap_or(user_seq)
        };
        let retry_since_display_seq = Some(reply_target_seq.saturating_sub(1));
        let ceiling_seq = if orig.auto_round > 0 || mode == RoomTurnMode::Write {
            orig_seq.saturating_sub(1).max(user_seq)
        } else {
            user_seq
        };

        let ctrl = self.room_control(&room_id);
        if ctrl.is_deleting() {
            return Err(ParleyError::Conflict(format!(
                "Room `{room_id}` is currently being deleted"
            )));
        }
        self.clear_quota_pause(&room_id);
        self.clear_auto_relay_cap_pause(&room_id);
        // Destructive, so only roll over when the caller explicitly asked for `compact_before_retry`.
        if compact_before_retry {
            let _ = self.compact_room_member(&room_id, vendor, true).await?;
        }
        let my_generation = ctrl.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.supersede_auto_chat_round(&room_id, &ctrl);

        let placeholder = self.inner.storage.insert_room_message(&NewRoomMessage {
            room_id: room_id.clone(),
            sender: RoomSender::Vendor(vendor),
            status: RoomMessageStatus::Queued,
            mode,
            content_md: String::new(),
            mentions: Vec::new(),
            reply_to_msg_id: Some(reply_target_id),
            auto_round: orig.auto_round,
            attachment: None,
            images: Vec::new(),
        })?;
        ctrl.get_or_register_cancel(placeholder.msg_id, vendor);
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": placeholder }),
            &room_id,
        );

        ctrl.active_orchestrations.fetch_add(1, Ordering::SeqCst);
        let eng = self.clone();
        let ctrl_bg = ctrl.clone();
        let room_id_bg = room_id.clone();
        let initial_pairs = vec![(vendor, placeholder.msg_id)];
        let user_excerpt_src =
            message_text_with_image_markers(&user_msg.content_md, &user_msg.images);
        let user_excerpt = truncate_arbiter_excerpt_head_tail(&user_excerpt_src, 1_200, 800);
        let user_requested_readonly = crate::arbiter::user_request_forbids_write(&user_msg.content_md);
        let retry_arbiter_managed =
            room.collab_mode == RoomCollabMode::Auto && self.inner.arbiter.is_enabled();

        let handle = tokio::spawn(async move {
            eng.run_room_orchestration(
                room_id_bg,
                ctrl_bg,
                my_generation,
                ceiling_seq,
                user_excerpt,
                retry_since_display_seq,
                None,
                initial_pairs,
                mode,
                false,
                false,
                None,
                HashMap::new(),
                Vec::new(),
                None,
                retry_arbiter_managed,
                user_requested_readonly,
            )
            .await;
        });
        ctrl.push_task(handle);

        Ok(SendRoomMessageResult {
            room_id,
            user_message: user_msg,
            triggered_messages: vec![placeholder],
            targets: vec![vendor],
            mode,
        })
    }

    /// Soft-clear native context (`/clear`): cleans underlying CLI sessions and records a visible
    /// timeline divider so future turns start completely fresh without deleting visible chat history.
    pub async fn clear_room_context(
        &self,
        room_id: &str,
        vendor: Option<Vendor>,
    ) -> Result<RoomClearResult> {
        let reset = self.reset_room_sessions(room_id, vendor).await?;
        self.clear_quota_pause(room_id);
        self.clear_auto_relay_cap_pause(room_id);
        let summary = match vendor {
            Some(v) => format!("已清空 {} 上下文 — 新会话开始", v.display_name()),
            None => "已清空全部成员上下文 — 新会话开始".to_string(),
        };
        let divider = self.inner.storage.insert_room_message(&NewRoomMessage {
            room_id: room_id.to_string(),
            sender: RoomSender::System,
            status: RoomMessageStatus::Done,
            mode: RoomTurnMode::Readonly,
            content_md: summary.clone(),
            mentions: vendor.into_iter().collect(),
            reply_to_msg_id: None,
            auto_round: 0,
            attachment: Some(RoomAttachment {
                kind: "context_clear".to_string(),
                summary,
                ..Default::default()
            }),
            images: Vec::new(),
        })?;
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": divider }),
            room_id,
        );
        Ok(RoomClearResult {
            room_id: room_id.to_string(),
            vendor,
            divider_message: divider,
            cleanups: reset.cleanups,
        })
    }

    /// Compact native context (`/compact`) for one vendor or all active room members, keeping
    /// prior room history eligible for the next turn's budgeted recovery handoff while recording
    /// a visible timeline divider.
    pub async fn compact_room_context(
        &self,
        room_id: &str,
        vendor: Option<Vendor>,
    ) -> Result<RoomCompactResult> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        self.clear_auto_relay_cap_pause(room_id);
        let targets: Vec<Vendor> = match vendor {
            Some(v) => vec![v],
            None => self
                .inner
                .storage
                .list_room_members(room_id)?
                .into_iter()
                .filter(|m| m.enabled || !m.native_session_id.is_empty())
                .map(|m| m.vendor)
                .collect(),
        };
        let mut results = Vec::with_capacity(targets.len());
        for v in targets {
            let r = self.compact_room_member(room_id, v, false).await?;
            let stopped = r.mode == "cancelled";
            results.push(r);
            // Stop cancels the member being compacted; don't go on with the others.
            if stopped {
                break;
            }
        }
        // Nothing was compacted (stopped, nothing to compact, busy): no divider, which would
        // otherwise be a permanent "compacted" note for something that did not happen.
        if !results
            .iter()
            .any(|r| r.mode == "native_compact" || r.mode == "rollover")
        {
            return Ok(RoomCompactResult {
                room_id: room_id.to_string(),
                vendor,
                divider_message: None,
                results,
            });
        }
        let total_cleared: u64 = results.iter().map(|r| r.cleared_context_tokens).sum();
        let cleared_label = if total_cleared >= 1_000_000 {
            format!("{:.2}M", total_cleared as f64 / 1_000_000.0)
        } else if total_cleared >= 1_000 {
            format!("{:.1}k", total_cleared as f64 / 1_000.0)
        } else if total_cleared > 0 {
            format!("{total_cleared}")
        } else {
            String::new()
        };
        // Native compaction keeps the session (no handoff); only rollovers continue via a summary.
        let tail = if results.iter().any(|r| r.mode == "rollover") {
            "下轮带摘要交接继续"
        } else {
            "原会话接着用"
        };
        let summary = match (vendor, cleared_label.is_empty()) {
            (Some(v), false) => format!(
                "已压缩 {} 上下文（释放 {}）— {tail}",
                v.display_name(),
                cleared_label
            ),
            (Some(v), true) => format!("已压缩 {} 上下文 — {tail}", v.display_name()),
            (None, false) => format!("已压缩全部成员上下文（共释放 {}）— {tail}", cleared_label),
            (None, true) => format!("已压缩全部成员上下文 — {tail}"),
        };
        let divider = self.inner.storage.insert_room_message(&NewRoomMessage {
            room_id: room_id.to_string(),
            sender: RoomSender::System,
            status: RoomMessageStatus::Done,
            mode: RoomTurnMode::Readonly,
            content_md: summary.clone(),
            mentions: vendor.into_iter().collect(),
            reply_to_msg_id: None,
            auto_round: 0,
            attachment: Some(RoomAttachment {
                kind: "context_compact".to_string(),
                summary,
                ..Default::default()
            }),
            images: Vec::new(),
        })?;
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": divider }),
            room_id,
        );
        Ok(RoomCompactResult {
            room_id: room_id.to_string(),
            vendor,
            divider_message: Some(divider),
            results,
        })
    }

    /// Fork an existing room into a clean new topic room, optionally carrying a deterministic
    /// budgeted `<parley-history>` summary of prior messages as the opening system card.
    pub fn fork_room(&self, req: ForkRoomRequest) -> Result<ForkRoomResult> {
        let source_id = req.source_room_id.trim();
        let Some(source) = self.inner.storage.get_room(source_id)? else {
            return Err(ParleyError::NotFound(format!(
                "Source room `{source_id}` not found"
            )));
        };
        let source_members = self.inner.storage.list_room_members(source_id)?;
        let enabled_source: Vec<Vendor> = source_members
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.vendor)
            .collect();
        let new_members = req
            .members
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| {
                if enabled_source.is_empty() {
                    Vendor::ALL.to_vec()
                } else {
                    enabled_source.clone()
                }
            });
        let title = req
            .title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{} (Fork)", source.title));

        let detail = self.create_room(CreateRoomRequest {
            title,
            repo_path: source.repo_path.clone(),
            base_branch: source.base_branch.clone(),
            edit_mode: req.edit_mode.unwrap_or(source.edit_mode),
            members: new_members.clone(),
            auto_chat_enabled: source.auto_chat_enabled,
            auto_chat_max_rounds: Some(source.auto_chat_max_rounds),
            write_lock_sticky: source.write_lock_sticky,
            custom_system_prompt: if source.custom_system_prompt.is_empty() {
                None
            } else {
                Some(source.custom_system_prompt.clone())
            },
            collab_mode: Some(source.collab_mode),
        })?;

        // Carry per-member model / effort overrides from source room.
        for sm in &source_members {
            if !sm.model.is_empty() || !sm.effort.is_empty() {
                let _ = self.inner.storage.update_room_member(
                    &detail.room.room_id,
                    sm.vendor,
                    &RoomMemberUpdateFields {
                        model: Some(sm.model.clone()),
                        effort: Some(sm.effort.clone()),
                        ..Default::default()
                    },
                );
            }
        }
        let members = self.inner.storage.list_room_members(&detail.room.room_id)?;

        let ceiling_seq = match req.up_to_msg_id {
            Some(mid) => self
                .inner
                .storage
                .room_message_display_seq(source_id, mid)?
                .unwrap_or(mid),
            None => self
                .inner
                .storage
                .max_room_display_seq(source_id)
                .unwrap_or(0),
        };
        let history = if ceiling_seq > 0 {
            slice_after_context_clear(
                self.inner
                    .storage
                    .list_room_delta_messages(source_id, 0, ceiling_seq)?,
                None,
            )
        } else {
            Vec::new()
        };
        let carried_message_count = history.len();

        let seed_message = if req.include_summary && !history.is_empty() {
            let cfg = self.config_snapshot();
            let spill_dir = cfg.spills_dir().join(&detail.room.room_id);
            let latest_diff = if !source.repo_path.is_empty() {
                self.latest_room_diff(&source, Path::new(&source.repo_path), "", &history)
            } else {
                None
            };
            // Target Agy's compact budget so all 3 vendors (including short-context Agy) digest
            // the forked room cleanly on Turn 1.
            let handoff = build_recovery_handoff(&HandoffInput {
                room: &source,
                enabled_members: &new_members,
                messages: &history,
                latest_diff: latest_diff.as_deref(),
                spill_dir: Some(spill_dir.as_path()),
                target_can_read_files: !source.repo_path.is_empty(),
                target_vendor: Vendor::Agy,
                reason: HandoffReason::RoomFork,
                room_data_dir: None,
                active_images: &[],
            });
            let summary_line = format!(
                "Forked from `{}` ({} messages, ~{} tokens)",
                source.title, carried_message_count, handoff.estimated_tokens
            );
            let msg = self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: detail.room.room_id.clone(),
                sender: RoomSender::System,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: handoff.text,
                mentions: Vec::new(),
                reply_to_msg_id: None,
                auto_round: 0,
                attachment: Some(RoomAttachment {
                    kind: "fork_summary".to_string(),
                    summary: summary_line,
                    ..Default::default()
                }),
                images: Vec::new(),
            })?;
            self.inner.events.emit(
                "room.message.created",
                json!({ "room_id": detail.room.room_id, "message": msg }),
                &detail.room.room_id,
            );
            Some(msg)
        } else {
            None
        };

        let room = self
            .inner
            .storage
            .get_room(&detail.room.room_id)?
            .unwrap_or(detail.room);

        Ok(ForkRoomResult {
            source_room_id: source_id.to_string(),
            room,
            members,
            seed_message,
            carried_message_count,
        })
    }

    /// Jailed read-only file preview for a room's bound repository (or pure-chat workspace).
    /// Blocks path traversal, symlinks/junctions escaping root, sensitive secrets (`.env`, `.git`,
    /// keys/certs), oversized (>2 MiB) and binary files.
    pub fn read_room_file(&self, req: ReadRoomFileRequest) -> Result<RoomFilePreview> {
        let room_id = req.room_id.trim();
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let cfg = self.config_snapshot();
        let allow_external_abs = room.repo_path.is_empty();
        let root = if allow_external_abs {
            cfg.rooms_dir().join(room_id).join("workspace")
        } else {
            PathBuf::from(&room.repo_path)
        };
        read_jailed_file_blocking(
            room_id,
            &root,
            &req.rel_path,
            req.start_line,
            req.end_line,
            allow_external_abs,
        )
    }

    pub fn search_room_messages(&self, req: RoomSearchRequest) -> Result<RoomSearchResult> {
        self.inner.storage.search_room_messages(&req)
    }

    pub async fn wait_for_room(&self, req: RoomWaitRequest) -> Result<RoomWaitResult> {
        if self.inner.storage.get_room(&req.room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!(
                "Room `{}` not found",
                req.room_id
            )));
        }
        let ctrl = self.room_control(&req.room_id);
        let deadline = if req.timeout_sec > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(req.timeout_sec))
        } else {
            None
        };

        let timed_out = loop {
            if !ctrl.is_busy() {
                break false;
            }
            let notified = self.inner.state_notify.notified();
            if !ctrl.is_busy() {
                break false;
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    break true;
                }
                let wait = (dl - now).min(Duration::from_millis(500));
                let _ = tokio::time::timeout(wait, notified).await;
            } else {
                let _ = tokio::time::timeout(Duration::from_millis(500), notified).await;
            }
        };

        let latest_messages = self
            .inner
            .storage
            .list_room_messages(&req.room_id, 20, None)?;
        let active_run_count = ctrl.active_run_count();
        Ok(RoomWaitResult {
            room_id: req.room_id,
            settled: !ctrl.is_busy(),
            timed_out,
            active_run_count,
            latest_messages,
        })
    }

    fn latest_done_room_display_seq(&self, room_id: &str) -> i64 {
        self.inner
            .storage
            .max_done_room_display_seq(room_id)
            .unwrap_or(0)
    }

    /// Execute a single batch of vendor turns (either sequentially or in parallel with shared-folder
    /// read lock pre-acquisition and mid-batch arbiter stop-loss). Shared by both the initial batch
    /// and handoff-triggered autonomous `StartParallelDev` / `StartSequentialDev` dev batches.
    ///
    /// Returns `(completed_messages, ran_serially)`.
    #[allow(clippy::too_many_arguments)]
    async fn run_room_batch(
        &self,
        room_id: &str,
        ctrl: &Arc<RoomControl>,
        my_generation: u64,
        ceiling_display_seq: i64,
        user_msg_excerpt: &str,
        retry_since_display_seq: Option<i64>,
        routed_done_max_seq: Option<i64>,
        batch_pairs: Vec<(Vendor, i64)>,
        mode: RoomTurnMode,
        parallel_shared_write: bool,
        serial_override: bool,
        auto_round: u8,
        effective_collab_mode: Option<RoomCollabMode>,
        focus_notes: &HashMap<Vendor, String>,
        fallback_focus_note: Option<&str>,
        focus_files: &[String],
        timeout_sec: Option<u64>,
        arbiter_managed: bool,
    ) -> (Vec<RoomMessageRecord>, bool) {
        let mut completed: Vec<RoomMessageRecord> = Vec::new();
        let concurrent_shared_write = parallel_shared_write && batch_pairs.len() > 1;
        let run_serial = serial_override
            || (mode == RoomTurnMode::Write
                && !parallel_shared_write
                && self
                    .inner
                    .storage
                    .get_room(room_id)
                    .ok()
                    .flatten()
                    .map(|r| {
                        if r.repo_path.is_empty() || r.edit_mode == RoomEditMode::Direct {
                            true
                        } else {
                            let (is_git, has_head) =
                                fast_git_workspace_status(Path::new(&r.repo_path));
                            !(is_git && has_head)
                        }
                    })
                    .unwrap_or(false));

        if run_serial {
            struct SerialBatchGuard {
                ctrl: Arc<RoomControl>,
                pairs: Vec<(Vendor, i64)>,
            }
            impl Drop for SerialBatchGuard {
                fn drop(&mut self) {
                    self.ctrl.unregister_serial_batch(&self.pairs);
                }
            }
            ctrl.register_serial_batch(&batch_pairs);
            let _serial_batch_guard = SerialBatchGuard {
                ctrl: ctrl.clone(),
                pairs: batch_pairs.clone(),
            };

            let cancel_remaining_serial = |rem: &[(Vendor, i64)],
                                           skipped: &mut HashSet<i64>,
                                           step_label: Option<&str>,
                                           step_detail: Option<&str>,
                                           err_reason: &str| {
                for &(rem_v, rem_mid) in rem {
                    if !skipped.insert(rem_mid) {
                        continue;
                    }
                    let _ = ctrl.try_cancel_active_msg_run(rem_mid);
                    if let (Some(lbl), Some(det)) = (step_label, step_detail) {
                        self.append_arbiter_card_step(room_id, rem_mid, rem_v, lbl, det);
                    }
                    ctrl.unregister_cancel(rem_mid);
                    if let Ok(finished) = self.inner.storage.finish_room_message(
                        rem_mid,
                        &RoomMessageFinish {
                            status: RoomMessageStatus::Cancelled,
                            error: err_reason.to_string(),
                            ..Default::default()
                        },
                    ) {
                        self.inner.events.emit(
                            "room.message.finished",
                            json!({ "room_id": room_id, "message": finished }),
                            room_id,
                        );
                    }
                }
            };

            let mut running_ceiling = ceiling_display_seq;
            let mut skipped_serial_mids: HashSet<i64> = HashSet::new();
            let empty_stop_set: HashSet<i64> = HashSet::new();
            let total_legs = batch_pairs.len();
            let mut leg_mode = mode;
            // Set once a leg left the user a choice card: later legs still speak, read-only.
            let mut choice_note: Option<String> = None;
            for idx in 0..total_legs {
                let (vendor, msg_id) = batch_pairs[idx];
                if skipped_serial_mids.contains(&msg_id) {
                    continue;
                }
                // Only skip queued serial items when THIS message was explicitly cancelled
                // (e.g. `stop_room`, `stop_room_member`, `CancelAndRestart`, `delete_room`),
                // NOT when a subsequent `KeepAndQueue` send merely bumped `ctrl.generation`.
                if ctrl.is_msg_cancelled(msg_id) || ctrl.is_deleting() {
                    skipped_serial_mids.insert(msg_id);
                    ctrl.unregister_cancel(msg_id);
                    if let Ok(finished) = self.inner.storage.finish_room_message(
                        msg_id,
                        &RoomMessageFinish {
                            status: RoomMessageStatus::Cancelled,
                            error: "Cancelled before starting".to_string(),
                            ..Default::default()
                        },
                    ) {
                        self.inner.events.emit(
                            "room.message.finished",
                            json!({ "room_id": room_id, "message": finished }),
                            room_id,
                        );
                    }
                    continue;
                }
                let focus_note = focus_notes
                    .get(&vendor)
                    .map(String::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or(fallback_focus_note);
                let leg_focus = match (&choice_note, focus_note) {
                    (Some(note), Some(focus)) => Some(format!("{note} Your part once that is settled: {focus}")),
                    (Some(note), None) => Some(note.clone()),
                    (None, focus) => focus.map(str::to_string),
                };
                let serial_origin_seq = (idx > 0).then_some(ceiling_display_seq);
                let Some(done_msg) = self
                    .execute_single_room_turn(
                        room_id,
                        ctrl,
                        vendor,
                        msg_id,
                        running_ceiling,
                        retry_since_display_seq,
                        routed_done_max_seq,
                        serial_origin_seq,
                        &empty_stop_set,
                        leg_mode,
                        false,
                        auto_round,
                        effective_collab_mode,
                        leg_focus.as_deref(),
                        user_msg_excerpt,
                        focus_files,
                        timeout_sec,
                        PreAcquiredTurnResources::default(),
                    )
                    .await
                else {
                    if idx + 1 < total_legs {
                        cancel_remaining_serial(
                            &batch_pairs[idx + 1..],
                            &mut skipped_serial_mids,
                            None,
                            None,
                            "Cancelled: previous serial step did not complete.",
                        );
                    }
                    break;
                };

                let done_status = done_msg.status;
                let done_mid = done_msg.msg_id;
                let done_seq = done_msg.display_seq.unwrap_or(done_msg.msg_id);
                let has_choice = contains_choice_block(&done_msg.content_md);
                let has_blocker = looks_like_explicit_blocker(&done_msg.content_md);
                let done_content_for_sl = done_msg.content_md.clone();
                if done_status == RoomMessageStatus::Done {
                    // Advance ONLY to Leg `idx`'s `display_seq` (never blindly to room-wide latest
                    // done, which would leak concurrent unrelated newer user messages into Leg 2).
                    running_ceiling = running_ceiling.max(done_seq);
                }
                completed.push(done_msg);

                if idx + 1 >= total_legs {
                    continue;
                }
                let remaining: Vec<(Vendor, i64)> = batch_pairs[idx + 1..]
                    .iter()
                    .copied()
                    .filter(|(_, rmid)| !skipped_serial_mids.contains(rmid))
                    .collect();
                if remaining.is_empty() {
                    break;
                }

                // P1 #1(b): Abort remaining dependent serial legs if Leg `idx` ended Error/Cancelled
                // or was stopped/deleted.
                if done_status != RoomMessageStatus::Done
                    || ctrl.is_deleting()
                    || done_mid <= ctrl.stopped_through()
                {
                    let reason = if done_status == RoomMessageStatus::Error {
                        format!(
                            "Cancelled: previous serial step {} #{done_mid} failed.",
                            vendor.display_name()
                        )
                    } else {
                        format!(
                            "Cancelled: previous serial step {} #{done_mid} was cancelled.",
                            vendor.display_name()
                        )
                    };
                    cancel_remaining_serial(
                        &remaining,
                        &mut skipped_serial_mids,
                        Some("顺序接力已中止：前置阶段未完成"),
                        Some(&reason),
                        &reason,
                    );
                    break;
                }

                // A choice card holds back edits, not voices (user, 2026-12-22): with the arbiter
                // running the room, the remaining legs go on read-only. Manual relays pause.
                if has_choice && arbiter_managed {
                    if leg_mode == RoomTurnMode::Write {
                        leg_mode = RoomTurnMode::Readonly;
                        for &(_, rmid) in &remaining {
                            let _ = self.inner.storage.set_room_message_mode(rmid, leg_mode);
                        }
                    }
                    choice_note = Some(format!(
                        "{} left the user a choice card and waits for the answer. Do not edit files in this turn: check what was done so far and give your own view on the open questions.",
                        vendor.display_name()
                    ));
                } else if has_choice {
                    let detail = format!(
                        "{} #{done_mid} 发起了用户选项确认，已暂停后续顺序接力。",
                        vendor.display_name()
                    );
                    cancel_remaining_serial(
                        &remaining,
                        &mut skipped_serial_mids,
                        Some("顺序接力已暂停：等待用户确认"),
                        Some(&detail),
                        "Paused: previous serial step requested user confirmation.",
                    );
                    break;
                } else if has_blocker {
                    if arbiter_managed
                        && self.inner.arbiter.is_enabled()
                        && ctrl.generation.load(Ordering::SeqCst) == my_generation
                        && !ctrl.has_active_entry_route()
                    {
                        let queued_siblings: Vec<InflightTurnSummary> = remaining
                            .iter()
                            .map(|&(rv, rmid)| InflightTurnSummary {
                                vendor: rv,
                                msg_id: rmid,
                                mode,
                                elapsed_sec: 0,
                                prompt_excerpt: focus_notes
                                    .get(&rv)
                                    .cloned()
                                    .unwrap_or_else(|| user_msg_excerpt.to_string()),
                                recent_steps: Vec::new(),
                                partial_output: "(queued serial leg)".to_string(),
                            })
                            .collect();
                        let sl_snap = StopLossSnapshot {
                            room_id: room_id.to_string(),
                            trigger_vendor: vendor,
                            trigger_msg_id: done_mid,
                            trigger_has_choice_block: false,
                            trigger_content_excerpt: truncate_arbiter_excerpt_head_tail(
                                &done_content_for_sl,
                                500,
                                700,
                            ),
                            inflight_siblings: queued_siblings,
                            user_message_excerpt: user_msg_excerpt.to_string(),
                        };
                        let sl_fut = self.inner.arbiter.decide_stop_loss(&sl_snap);
                        tokio::pin!(sl_fut);
                        let sl_outcome = loop {
                            tokio::select! {
                                biased;
                                out = &mut sl_fut => break Some(out),
                                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                                    if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                        || ctrl.is_deleting()
                                        || ctrl.has_active_entry_route()
                                    {
                                        break None;
                                    }
                                }
                            }
                        };
                        if let Some(sl_outcome) = sl_outcome {
                            if !sl_outcome.decision.cancel_vendors.is_empty()
                                && ctrl.generation.load(Ordering::SeqCst) == my_generation
                                && !ctrl.is_deleting()
                                && !ctrl.has_active_entry_route()
                            {
                                let detail = if sl_outcome.decision.reason.is_empty() {
                                    format!(
                                        "{} #{done_mid} 报告阻塞，已暂停后续顺序接力。",
                                        vendor.display_name()
                                    )
                                } else {
                                    format!("裁判止损：{}", sl_outcome.decision.reason)
                                };
                                let mut cancelled_vs: Vec<&str> = Vec::new();
                                let mut cancelled_mids: Vec<i64> = Vec::new();
                                for &(rv, rmid) in &remaining {
                                    if sl_outcome.decision.cancel_vendors.contains(&rv) {
                                        cancel_remaining_serial(
                                            &[(rv, rmid)],
                                            &mut skipped_serial_mids,
                                            Some("裁判直接止损：已取消后续阶段"),
                                            Some(&detail),
                                            "Cancelled: arbiter stop-loss after blocker.",
                                        );
                                        cancelled_vs.push(rv.as_str());
                                        cancelled_mids.push(rmid);
                                    }
                                }
                                if !cancelled_mids.is_empty() {
                                    let summary = format!("裁判止损：{detail}");
                                    self.emit_arbiter_decision(
                                        room_id,
                                        json!({
                                            "room_id": room_id,
                                            "phase": "stop_loss",
                                            "active": false,
                                            "decision": "cancel",
                                            "summary": summary,
                                            "reason": sl_outcome.decision.reason,
                                            "used_fallback": sl_outcome.meta.used_fallback,
                                            "backend_label": sl_outcome.meta.backend_label,
                                            "latency_ms": sl_outcome.meta.latency_ms,
                                            "trigger_vendor": vendor.as_str(),
                                            "trigger_msg_id": done_mid,
                                            "cancel_vendors": cancelled_vs,
                                            "cancelled_msg_ids": cancelled_mids,
                                        }),
                                        Some(("stop_loss", summary.clone())),
                                    );
                                }
                            }
                        }
                    } else {
                        let detail = format!(
                            "{} #{done_mid} 报告阻塞待确认，已暂停后续顺序接力。",
                            vendor.display_name()
                        );
                        cancel_remaining_serial(
                            &remaining,
                            &mut skipped_serial_mids,
                            Some("顺序接力已暂停：前置阶段遇阻"),
                            Some(&detail),
                            "Paused: previous serial step reported an explicit blocker.",
                        );
                        break;
                    }
                }
            }
        } else {
            // For shared-folder Read-Only batches, acquire a single shared `Arc<FolderAccessGuard>`
            // (`ReadShared`) ONCE BEFORE grabbing restricted worker permits so we NEVER pin global
            // Claude/Codex permits idle while waiting behind an `Agy` exclusive writer.
            let mut pre_resources: HashMap<Vendor, PreAcquiredTurnResources> = HashMap::new();
            let shared_ro_folder: Option<PathBuf> =
                if batch_pairs.len() > 1 && mode == RoomTurnMode::Readonly {
                    self.inner
                        .storage
                        .get_room(room_id)
                        .ok()
                        .flatten()
                        .and_then(|r| {
                            let is_default_ws = r.repo_path.is_empty();
                            let rp = PathBuf::from(&r.repo_path);
                            let (ws_is_git, ws_has_head) = if is_default_ws {
                                (false, false)
                            } else {
                                let is_git = is_git_repo(&rp);
                                let has_head = is_git && resolve_commit(&rp, "HEAD").is_some();
                                (is_git, has_head)
                            };
                            let is_plain_folder = is_default_ws || !ws_is_git;
                            let effective_isolated_git = !is_plain_folder
                                && ws_has_head
                                && r.edit_mode == RoomEditMode::Isolated;
                            if effective_isolated_git {
                                None
                            } else if is_default_ws {
                                Some(
                                    self.config_snapshot()
                                        .rooms_dir()
                                        .join(room_id)
                                        .join("workspace"),
                                )
                            } else {
                                Some(rp)
                            }
                        })
                } else {
                    None
                };

            if let Some(folder_path) = shared_ro_folder {
                // 1. Non-blocking per-member locks in canonical `Vendor::ALL` order.
                let mut eligible_members: HashMap<Vendor, (OwnedMutexGuard<()>, Arc<AtomicBool>)> =
                    HashMap::new();
                for v in Vendor::ALL {
                    let Some(&(_, mid)) = batch_pairs.iter().find(|(iv, _)| *iv == v) else {
                        continue;
                    };
                    let cancel_flag = ctrl.get_or_register_cancel(mid, v);
                    if cancel_flag.load(Ordering::SeqCst) {
                        continue;
                    }
                    let lock = self.resource_lock(&format!("room:{room_id}:{}", v.as_str()));
                    if let Ok(guard) = lock.try_lock_owned() {
                        eligible_members.insert(v, (guard, cancel_flag));
                    }
                }
                // 2. If >= 2 siblings are eligible, acquire ONE shared read lock FIRST (while
                //    holding ZERO `restricted_exec_sem` permits!), then non-blockingly try_acquire
                //    restricted permits in `batch_pairs` order.
                if eligible_members.len() >= 2 {
                    let direct_rw = self.direct_repo_rwlock(&folder_path);
                    let read_fut = direct_rw.acquire(FolderLockMode::ReadShared);
                    tokio::pin!(read_fut);
                    let shared_read: Option<Arc<FolderAccessGuard>> = loop {
                        tokio::select! {
                            biased;
                            guard = &mut read_fut => break Some(Arc::new(guard)),
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                    || eligible_members
                                        .values()
                                        .any(|(_, flag)| flag.load(Ordering::SeqCst))
                                {
                                    break None;
                                }
                            }
                        }
                    };
                    if let Some(shared_read) = shared_read {
                        let mut pre_restricted_permits: HashMap<Vendor, OwnedSemaphorePermit> =
                            HashMap::new();
                        for &(v, _) in &batch_pairs {
                            if is_restricted_concurrency_vendor(v)
                                && eligible_members.contains_key(&v)
                            {
                                match self.restricted_exec_semaphore().try_acquire_owned() {
                                    Ok(permit) => {
                                        pre_restricted_permits.insert(v, permit);
                                    }
                                    Err(_) => {
                                        eligible_members.remove(&v);
                                    }
                                }
                            }
                        }
                        if eligible_members.len() >= 2 {
                            let gate = BatchSnapshotGate::new(eligible_members.len());
                            for (vendor, (member_guard, _)) in eligible_members {
                                pre_resources.insert(
                                    vendor,
                                    PreAcquiredTurnResources {
                                        member_guard: Some(member_guard),
                                        restricted_permit: pre_restricted_permits.remove(&vendor),
                                        direct_read_guard: Some(Arc::clone(&shared_read)),
                                        snapshot_gate: Some(BatchSnapshotParticipant::new(
                                            gate.clone(),
                                        )),
                                    },
                                );
                            }
                        } else {
                            drop(pre_restricted_permits);
                            drop(eligible_members);
                        }
                        drop(shared_read);
                    } else {
                        drop(eligible_members);
                    }
                } else {
                    drop(eligible_members);
                }
            }

            let batch_sibling_ids: Arc<HashSet<i64>> = Arc::new(if batch_pairs.len() > 1 {
                batch_pairs.iter().map(|&(_, mid)| mid).collect()
            } else {
                HashSet::new()
            });
            let mut remaining_in_batch: HashMap<Vendor, i64> =
                batch_pairs.iter().copied().collect();
            let mut stop_loss_cancelled: HashSet<Vendor> = HashSet::new();
            let mut join_set: JoinSet<(Vendor, i64, Option<RoomMessageRecord>)> = JoinSet::new();
            for (vendor, msg_id) in batch_pairs {
                let eng = self.clone();
                let rid = room_id.to_string();
                let ctrl_c = ctrl.clone();
                let files_c = focus_files.to_vec();
                let focus_c = focus_notes
                    .get(&vendor)
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
                    .or_else(|| fallback_focus_note.map(str::to_string));
                let excerpt_c = user_msg_excerpt.to_string();
                let pre = pre_resources.remove(&vendor).unwrap_or_default();
                let sib_ids_c = batch_sibling_ids.clone();
                join_set.spawn(async move {
                    let msg = eng
                        .execute_single_room_turn(
                            &rid,
                            &ctrl_c,
                            vendor,
                            msg_id,
                            ceiling_display_seq,
                            retry_since_display_seq,
                            routed_done_max_seq,
                            None,
                            &sib_ids_c,
                            mode,
                            concurrent_shared_write,
                            auto_round,
                            effective_collab_mode,
                            focus_c.as_deref(),
                            &excerpt_c,
                            &files_c,
                            timeout_sec,
                            pre,
                        )
                        .await;
                    (vendor, msg_id, msg)
                });
            }
            drop(pre_resources);
            while let Some(res) = join_set.join_next().await {
                let Ok((finished_vendor, _finished_mid, maybe_done_msg)) = res else {
                    continue;
                };
                remaining_in_batch.remove(&finished_vendor);
                let Some(done_msg) = maybe_done_msg else {
                    continue;
                };

                // Mid-batch direct stop-loss ("直接止损"):
                // Only runs when this orchestration is `arbiter_managed` (Auto mode with arbiter on).
                // A choice card is a question to the user, not a reason to silence the others.
                let is_blocker = !contains_choice_block(&done_msg.content_md)
                    && looks_like_explicit_blocker(&done_msg.content_md);
                if arbiter_managed
                    && self.inner.arbiter.is_enabled()
                    && ctrl.generation.load(Ordering::SeqCst) == my_generation
                    && !ctrl.has_active_entry_route()
                    && !remaining_in_batch.is_empty()
                    && done_msg.status == RoomMessageStatus::Done
                    && is_blocker
                {
                    let active_metas = ctrl.snapshot_active_turns(Some(done_msg.msg_id));
                    let sibling_metas: Vec<ActiveTurnMeta> = active_metas
                        .into_iter()
                        .filter(|m| {
                            remaining_in_batch.get(&m.vendor) == Some(&m.msg_id)
                                && !stop_loss_cancelled.contains(&m.vendor)
                        })
                        .collect();
                    if !sibling_metas.is_empty() {
                        let inflight_siblings = self.build_inflight_summaries(&sibling_metas);
                        let sl_snap = StopLossSnapshot {
                            room_id: room_id.to_string(),
                            trigger_vendor: finished_vendor,
                            trigger_msg_id: done_msg.msg_id,
                            trigger_has_choice_block: false,
                            trigger_content_excerpt: truncate_arbiter_excerpt_head_tail(
                                &done_msg.content_md,
                                500,
                                700,
                            ),
                            inflight_siblings,
                            user_message_excerpt: user_msg_excerpt.to_string(),
                        };
                        self.inner.events.emit(
                            "room.arbiter.decision",
                            json!({
                                "room_id": room_id,
                                "phase": "stop_loss_checking",
                                "active": true,
                                "trigger_vendor": finished_vendor.as_str(),
                                "trigger_msg_id": done_msg.msg_id,
                                "summary": "裁判正在评估是否止损…",
                                "reason": "",
                                "used_fallback": false,
                                "backend_label": self.arbiter_backend_label_from_cfg(),
                                "latency_ms": 0,
                            }),
                            room_id,
                        );
                        let sl_fut = self.inner.arbiter.decide_stop_loss(&sl_snap);
                        tokio::pin!(sl_fut);
                        let sl_outcome = loop {
                            tokio::select! {
                                biased;
                                out = &mut sl_fut => break Some(out),
                                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                                    if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                        || ctrl.is_deleting()
                                        || ctrl.has_active_entry_route()
                                    {
                                        break None;
                                    }
                                }
                            }
                        };
                        let emit_stop_loss_cancelled = || {
                            self.inner.events.emit(
                                "room.arbiter.decision",
                                json!({
                                    "room_id": room_id,
                                    "phase": "stop_loss_cancelled",
                                    "active": false,
                                    "trigger_vendor": finished_vendor.as_str(),
                                    "trigger_msg_id": done_msg.msg_id,
                                    "summary": "",
                                    "reason": "cancelled",
                                    "used_fallback": false,
                                    "backend_label": "",
                                    "latency_ms": 0,
                                }),
                                room_id,
                            );
                        };
                        if let Some(sl_outcome) = sl_outcome {
                            crate::usage_log::append_usage_event(
                                &self.config_snapshot(),
                                "arbiter",
                                json!({
                                    "phase": "stop_loss",
                                    "room_id": room_id,
                                    "trigger_vendor": finished_vendor.as_str(),
                                    "trigger_msg_id": done_msg.msg_id,
                                    "backend_label": sl_outcome.meta.backend_label,
                                    "latency_ms": sl_outcome.meta.latency_ms,
                                    "used_fallback": sl_outcome.meta.used_fallback,
                                    "action": if sl_outcome.decision.cancel_vendors.is_empty() { "keep" } else { "cancel" },
                                    "decision": if sl_outcome.decision.cancel_vendors.is_empty() { "keep" } else { "cancel" },
                                    "cancel_vendors": sl_outcome.decision.cancel_vendors.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                                    "error": sl_outcome.meta.error,
                                }),
                            );
                            if ctrl.generation.load(Ordering::SeqCst) == my_generation
                                && !ctrl.is_deleting()
                                && !ctrl.has_active_entry_route()
                            {
                                let mut cancelled_vendors: Vec<Vendor> = Vec::new();
                                let mut cancelled_msg_ids: Vec<i64> = Vec::new();
                                for &cancel_v in &sl_outcome.decision.cancel_vendors {
                                    if let Some(&sib_mid) = remaining_in_batch.get(&cancel_v) {
                                        // Atomic TOCTOU-free cancel: skips any sibling already
                                        // committing `Done` so a `Done` card never gets a bogus
                                        // cancel step or gets dropped from `last_batch`.
                                        if ctrl.try_cancel_active_msg_run(sib_mid)
                                            && stop_loss_cancelled.insert(cancel_v)
                                        {
                                            let detail = if sl_outcome.decision.reason.is_empty() {
                                                format!(
                                                    "Arbiter direct stop-loss cancelled {} #{sib_mid} after {} #{} requested user decision.",
                                                    cancel_v.display_name(),
                                                    finished_vendor.display_name(),
                                                    done_msg.msg_id
                                                )
                                            } else {
                                                format!(
                                                    "Arbiter direct stop-loss: {}",
                                                    sl_outcome.decision.reason
                                                )
                                            };
                                            self.append_arbiter_card_step(
                                                room_id,
                                                sib_mid,
                                                cancel_v,
                                                "裁判直接止损：已取消当前回合",
                                                &detail,
                                            );
                                            cancelled_vendors.push(cancel_v);
                                            cancelled_msg_ids.push(sib_mid);
                                        }
                                    }
                                }

                                let summary = if !cancelled_vendors.is_empty() {
                                    let names = cancelled_vendors
                                        .iter()
                                        .zip(cancelled_msg_ids.iter())
                                        .map(|(v, mid)| format!("{} #{mid}", v.display_name()))
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    if sl_outcome.decision.reason.is_empty() {
                                        format!("裁判止损：已取消 {names}")
                                    } else {
                                        format!(
                                            "裁判止损：已取消 {names} — {}",
                                            sl_outcome.decision.reason
                                        )
                                    }
                                } else if sl_outcome.decision.reason.is_empty() {
                                    "裁判止损：保留其余成员继续执行".to_string()
                                } else {
                                    format!("裁判止损：保留其余成员 — {}", sl_outcome.decision.reason)
                                };
                                let payload = json!({
                                    "room_id": room_id,
                                    "phase": "stop_loss",
                                    "active": false,
                                    "decision": if cancelled_msg_ids.is_empty() { "keep" } else { "cancel" },
                                    "summary": summary,
                                    "reason": sl_outcome.decision.reason,
                                    "used_fallback": sl_outcome.meta.used_fallback,
                                    "backend_label": sl_outcome.meta.backend_label,
                                    "latency_ms": sl_outcome.meta.latency_ms,
                                    "trigger_vendor": finished_vendor.as_str(),
                                    "trigger_msg_id": done_msg.msg_id,
                                    "cancel_vendors": cancelled_vendors.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                                    "cancelled_msg_ids": cancelled_msg_ids,
                                });
                                let capsule = (!cancelled_msg_ids.is_empty())
                                    .then(|| ("stop_loss", summary.clone()));
                                self.emit_arbiter_decision(room_id, payload, capsule);
                            } else {
                                emit_stop_loss_cancelled();
                            }
                        } else {
                            emit_stop_loss_cancelled();
                        }
                    }
                }

                completed.push(done_msg);
            }
        }
        (completed, run_serial)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_room_orchestration(
        &self,
        room_id: String,
        ctrl: Arc<RoomControl>,
        my_generation: u64,
        trigger_display_seq: i64,
        user_msg_excerpt: String,
        retry_since_display_seq: Option<i64>,
        routed_done_max_seq: Option<i64>,
        initial_pairs: Vec<(Vendor, i64)>,
        mode: RoomTurnMode,
        parallel_shared_write: bool,
        serial_override: bool,
        effective_collab_mode: Option<RoomCollabMode>,
        initial_focus_notes: HashMap<Vendor, String>,
        focus_files: Vec<String>,
        timeout_sec: Option<u64>,
        arbiter_managed: bool,
        user_requested_readonly: bool,
    ) {
        struct OrchExitGuard {
            engine: ParleyEngine,
            ctrl: Arc<RoomControl>,
        }
        impl Drop for OrchExitGuard {
            fn drop(&mut self) {
                self.ctrl
                    .active_orchestrations
                    .fetch_sub(1, Ordering::SeqCst);
                self.engine.notify_state_change();
            }
        }
        let _orch_exit_guard = OrchExitGuard {
            engine: self.clone(),
            ctrl: ctrl.clone(),
        };

        let mut current_mode = mode;
        let mut current_collab = effective_collab_mode;
        let mut dev_batch_transitions: u8 = 0;

        let (completed_initial, serial_initial) = self
            .run_room_batch(
                &room_id,
                &ctrl,
                my_generation,
                trigger_display_seq,
                &user_msg_excerpt,
                retry_since_display_seq,
                routed_done_max_seq,
                initial_pairs,
                current_mode,
                parallel_shared_write,
                serial_override,
                0,
                current_collab,
                &initial_focus_notes,
                None,
                &focus_files,
                timeout_sec,
                arbiter_managed,
            )
            .await;

        // Bounded auto-chat / arbiter handoff loop.
        // Every responder sees ALL completed replies up to the latest finished message in the
        // room, and replies at or below the stop fence never chain-wake auto-chat.
        // Only exclude genuinely non-`Done` (e.g. `Cancelled`) siblings — NEVER exclude a sibling
        // that committed `Done`.
        let mut batch_max_display_seq = completed_initial
            .iter()
            .filter_map(|m| m.display_seq)
            .max()
            .unwrap_or(trigger_display_seq)
            .max(trigger_display_seq);
        let done_initial_count = completed_initial
            .iter()
            .filter(|m| m.status == RoomMessageStatus::Done && m.msg_id > ctrl.stopped_through())
            .count();
        let waiting_for_user_choice = completed_initial.iter().any(|m| {
            if m.status != RoomMessageStatus::Done {
                return false;
            }
            if contains_choice_block(&m.content_md) {
                // The arbiter decides whether the members still have something to say to each
                // other (read-only while the card is open); without it the relay waits here.
                return !(arbiter_managed && self.inner.arbiter.is_enabled())
                    || crate::rooms::tasks::contains_task_block(&m.content_md);
            }
            if ends_relay(&m.content_md) {
                return true;
            }
            if arbiter_managed
                && looks_like_explicit_blocker(&m.content_md)
                && done_initial_count <= 1
            {
                let has_peer_mention = m.sender.as_vendor().is_some_and(|sp| {
                    let enabled: Vec<Vendor> = self
                        .inner
                        .storage
                        .list_room_members(&room_id)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|rm| rm.enabled)
                        .map(|rm| rm.vendor)
                        .collect();
                    !resolve_auto_chat_targets(&m.content_md, sp, &enabled).is_empty()
                });
                return !has_peer_mention;
            }
            false
        });

        let mut round: u8 = 0;
        let mut claude_auto_rounds: u32 = 0;
        let mut braked: Option<QuotaObservation> = None;
        let mut claude_relay_capped: Option<(u32, u32)> = None;
        let mut paused_mode: Option<RoomTurnMode> = None;

        if arbiter_managed && self.inner.arbiter.is_enabled() {
            // Arbiter-managed handoff, autonomous Discuss -> Write Dev upgrade, & anti-rework loop.
            // Hard guardrails (90% Claude 5h quota brake + `claude_auto_relay_max_rounds` cap +
            // `room.auto_chat_max_rounds` + user choice pause + `user_requested_readonly` +
            // stop fence + ping-pong / soft cap when `max_rounds == 0`) remain strictly enforced.
            const ARBITER_UNLIMITED_SOFT_CAP: u8 = 24;
            let mut handoff_history: Vec<(Vendor, bool)> = Vec::new();
            let mut last_batch: Vec<RoomMessageRecord> = completed_initial
                .into_iter()
                .filter(|m| {
                    m.status == RoomMessageStatus::Done && m.msg_id > ctrl.stopped_through()
                })
                .collect();

            if !waiting_for_user_choice && !last_batch.is_empty() {
                loop {
                    if ctrl.generation.load(Ordering::SeqCst) != my_generation
                        || ctrl.is_deleting()
                        || ctrl.has_active_entry_route()
                    {
                        break;
                    }
                    let Ok(Some(room)) = self.inner.storage.get_room(&room_id) else {
                        break;
                    };
                    if !room.auto_chat_enabled
                        || (room.auto_chat_max_rounds > 0 && round >= room.auto_chat_max_rounds)
                        || (room.auto_chat_max_rounds == 0 && round >= ARBITER_UNLIMITED_SOFT_CAP)
                        || round == u8::MAX
                    {
                        break;
                    }
                    let enabled: Vec<Vendor> = self
                        .inner
                        .storage
                        .list_room_members(&room_id)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|m| m.enabled)
                        .map(|m| m.vendor)
                        .collect();
                    if enabled.len() < 2 {
                        break;
                    }

                    // Evaluate hard Claude guardrails BEFORE asking arbiter so arbiter sees
                    // `blocked_vendors` accurately, AND re-verify before dispatching below.
                    let mut blocked_vendors: Vec<Vendor> = Vec::new();
                    let _ = self.sync_claude_quota_from_cache();
                    let cur_quota = *self.inner.claude_quota.lock().expect("claude_quota lock");
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let claude_quota_blocked = claude_quota_brake_engaged(cur_quota, now_unix);
                    let claude_cap = self.config_snapshot().claude_auto_relay_max_rounds;
                    let claude_cap_blocked = claude_cap > 0 && claude_auto_rounds >= claude_cap;
                    if claude_quota_blocked || claude_cap_blocked {
                        blocked_vendors.push(Vendor::Claude);
                    }

                    // Whole replies; the arbiter fits them into what its backend can take.
                    let batch_summaries =
                        self.build_recent_message_summaries(&last_batch, &enabled, usize::MAX, 0);
                    let raw_recent = slice_after_context_clear(
                        self.inner
                            .storage
                            .list_room_messages(&room_id, 30, None)
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|m| m.display_seq.is_some())
                            .collect(),
                        None,
                    );
                    let recent_summaries =
                        self.build_recent_message_summaries(&raw_recent, &enabled, 180, 240);
                    let has_raw_mentions = batch_summaries.iter().any(|m| !m.mentions.is_empty());
                    // While a choice card waits for the user, members talk but do not edit.
                    let choice_open = batch_summaries
                        .iter()
                        .chain(&recent_summaries)
                        .any(|m| m.has_choice_block);

                    let handoff_snap = HandoffSnapshot {
                        room_id: room_id.clone(),
                        has_repo: !room.repo_path.trim().is_empty(),
                        collab_mode: current_collab.unwrap_or(room.collab_mode),
                        current_mode,
                        user_requested_readonly,
                        enabled_vendors: enabled.clone(),
                        current_round: round,
                        max_rounds: room.auto_chat_max_rounds,
                        user_message_excerpt: user_msg_excerpt.clone(),
                        batch_messages: batch_summaries,
                        recent_messages: recent_summaries,
                        blocked_vendors: blocked_vendors.clone(),
                    };

                    if ctrl.generation.load(Ordering::SeqCst) != my_generation
                        || ctrl.is_deleting()
                        || ctrl.has_active_entry_route()
                    {
                        break;
                    }

                    let checking_round = round;
                    self.inner.events.emit(
                        "room.arbiter.decision",
                        json!({
                            "room_id": room_id,
                            "phase": "handoff_checking",
                            "active": true,
                            "round": checking_round,
                            "summary": "裁判正在决定下一步交接…",
                            "reason": "",
                            "used_fallback": false,
                            "backend_label": self.arbiter_backend_label_from_cfg(),
                            "latency_ms": 0,
                        }),
                        &room_id,
                    );
                    let emit_handoff_cancelled = |reason: &str| {
                        self.inner.events.emit(
                            "room.arbiter.decision",
                            json!({
                                "room_id": room_id,
                                "phase": "handoff_cancelled",
                                "active": false,
                                "round": checking_round,
                                "summary": "",
                                "reason": reason,
                                "used_fallback": false,
                                "backend_label": "",
                                "latency_ms": 0,
                            }),
                            &room_id,
                        );
                    };

                    let handoff_fut = self.inner.arbiter.decide_handoff(&handoff_snap);
                    tokio::pin!(handoff_fut);
                    let outcome = loop {
                        tokio::select! {
                            biased;
                            out = &mut handoff_fut => break Some(out),
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                    || ctrl.is_deleting()
                                    || ctrl.has_active_entry_route()
                                {
                                    break None;
                                }
                            }
                        }
                    };
                    let Some(outcome) = outcome else {
                        emit_handoff_cancelled("cancelled");
                        break;
                    };
                    let decision = outcome.decision;
                    let meta = outcome.meta;
                    crate::usage_log::append_usage_event(
                        &self.config_snapshot(),
                        "arbiter",
                        json!({
                            "phase": "handoff",
                            "room_id": room_id,
                            "round": checking_round,
                            "backend_label": meta.backend_label,
                            "latency_ms": meta.latency_ms,
                            "used_fallback": meta.used_fallback,
                            "action": decision.decision.as_str(),
                            "decision": decision.decision.as_str(),
                            "next_vendor": decision.next_vendor.map(|v| v.as_str()),
                            "next_vendors": decision.next_vendors.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                            "allow_write": decision.allow_write,
                            "error": meta.error,
                        }),
                    );
                    if ctrl.generation.load(Ordering::SeqCst) != my_generation
                        || ctrl.is_deleting()
                        || ctrl.has_active_entry_route()
                    {
                        emit_handoff_cancelled("cancelled");
                        break;
                    }

                    // Pick the most relevant reply_to_id for the next turn (or pause notice).
                    let latest_batch_msg_id = last_batch
                        .iter()
                        .max_by_key(|m| (m.display_seq.unwrap_or(m.msg_id), m.msg_id))
                        .map(|m| m.msg_id)
                        .unwrap_or(0);

                    let record_claude_pause = |is_quota: bool,
                                               reply_id: i64,
                                               pause_mode: RoomTurnMode,
                                               braked_slot: &mut Option<QuotaObservation>,
                                               cap_slot: &mut Option<(u32, u32)>,
                                               paused_mode_slot: &mut Option<RoomTurnMode>| {
                        *paused_mode_slot = Some(pause_mode);
                        if is_quota {
                            let q = cur_quota.unwrap_or_default();
                            *braked_slot = Some(q);
                            *cap_slot = None;
                            self.clear_auto_relay_cap_pause(&room_id);
                            self.set_quota_pause(
                                &room_id,
                                crate::engine::QuotaPause {
                                    util: q.five_hour_end,
                                    resets_at: q.resets_at,
                                    observed_at: now_unix,
                                    write: pause_mode == RoomTurnMode::Write,
                                },
                            );
                            crate::usage_log::append_usage_event(
                                &self.config_snapshot(),
                                "quota_brake",
                                json!({
                                    "room_id": room_id,
                                    "reply_to_msg_id": reply_id,
                                    "skipped_vendor": "claude",
                                    "quota_five_hour": q.five_hour_end,
                                    "quota_resets_at": q.resets_at,
                                }),
                            );
                            self.inner.events.emit(
                                "room.auto_chat.state",
                                json!({
                                    "room_id": room_id,
                                    "active": false,
                                    "paused_reason": "claude_quota",
                                    "five_hour": q.five_hour_end,
                                    "resets_at": q.resets_at,
                                    "skipped_vendor": "claude",
                                    "reply_to_msg_id": reply_id,
                                    "mode": pause_mode,
                                }),
                                &room_id,
                            );
                        } else {
                            *braked_slot = None;
                            *cap_slot = Some((claude_auto_rounds, claude_cap));
                            self.set_auto_relay_cap_pause(AutoRelayCapPauseState {
                                room_id: room_id.clone(),
                                rounds: claude_auto_rounds,
                                cap: claude_cap,
                                write: pause_mode == RoomTurnMode::Write,
                            });
                            self.inner.events.emit(
                                "room.auto_chat.state",
                                json!({
                                    "room_id": room_id,
                                    "active": false,
                                    "paused_reason": "claude_auto_relay_cap",
                                    "rounds": claude_auto_rounds,
                                    "cap": claude_cap,
                                    "skipped_vendor": "claude",
                                    "reply_to_msg_id": reply_id,
                                    "mode": pause_mode,
                                }),
                                &room_id,
                            );
                        }
                    };

                    match decision.decision {
                        HandoffAction::StartParallelDev | HandoffAction::StartSequentialDev
                            if !user_requested_readonly =>
                        {
                            if current_mode == RoomTurnMode::Write || dev_batch_transitions >= 1 {
                                let summary =
                                    "裁判收尾：已完成本轮开发切换，避免重复发起批量开发".to_string();
                                self.emit_arbiter_decision(
                                    &room_id,
                                    json!({
                                        "room_id": room_id,
                                        "phase": "handoff",
                                        "active": false,
                                        "summary": summary,
                                        "reason": "dev_batch_transition_cap",
                                        "used_fallback": meta.used_fallback,
                                        "backend_label": meta.backend_label,
                                        "latency_ms": meta.latency_ms,
                                        "decision": "done",
                                        "next_vendor": serde_json::Value::Null,
                                        "next_vendors": [],
                                        "allow_write": false,
                                        "focus_note": "",
                                        "round": round,
                                    }),
                                    Some(("handoff", summary)),
                                );
                                break;
                            }
                            let mut batch_targets: Vec<Vendor> = Vec::new();
                            for &v in &decision.next_vendors {
                                if enabled.contains(&v) && !batch_targets.contains(&v) {
                                    batch_targets.push(v);
                                }
                            }
                            if batch_targets.is_empty() {
                                if let Some(nv) = decision.next_vendor {
                                    if enabled.contains(&nv) {
                                        batch_targets.push(nv);
                                    }
                                }
                            }
                            if batch_targets.is_empty() {
                                let summary = if decision.reason.is_empty() {
                                    "裁判收尾：无可执行成员，已停止".to_string()
                                } else {
                                    format!("裁判收尾：{}", decision.reason)
                                };
                                self.emit_arbiter_decision(
                                    &room_id,
                                    json!({
                                        "room_id": room_id,
                                        "phase": "handoff",
                                        "active": false,
                                        "summary": summary,
                                        "reason": decision.reason,
                                        "used_fallback": meta.used_fallback,
                                        "backend_label": meta.backend_label,
                                        "latency_ms": meta.latency_ms,
                                        "decision": "done",
                                        "next_vendor": serde_json::Value::Null,
                                        "next_vendors": [],
                                        "allow_write": false,
                                        "focus_note": "",
                                        "round": round,
                                    }),
                                    Some(("handoff", summary)),
                                );
                                break;
                            }
                            if batch_targets.contains(&Vendor::Claude) {
                                if claude_quota_blocked {
                                    emit_handoff_cancelled("claude_quota");
                                    record_claude_pause(
                                        true,
                                        latest_batch_msg_id,
                                        RoomTurnMode::Write,
                                        &mut braked,
                                        &mut claude_relay_capped,
                                        &mut paused_mode,
                                    );
                                    break;
                                }
                                if claude_cap_blocked {
                                    emit_handoff_cancelled("claude_auto_relay_cap");
                                    record_claude_pause(
                                        false,
                                        latest_batch_msg_id,
                                        RoomTurnMode::Write,
                                        &mut braked,
                                        &mut claude_relay_capped,
                                        &mut paused_mode,
                                    );
                                    break;
                                }
                            }

                            let is_parallel_dev =
                                decision.decision == HandoffAction::StartParallelDev;
                            let next_round = round.saturating_add(1);
                            let effective_ceiling = batch_max_display_seq
                                .max(self.latest_done_room_display_seq(&room_id));
                            let names = batch_targets
                                .iter()
                                .map(|v| v.display_name())
                                .collect::<Vec<_>>()
                                .join(if is_parallel_dev { ", " } else { " → " });
                            let prefix = if is_parallel_dev {
                                format!("裁判转入并行开发（{names}）")
                            } else {
                                format!("裁判转入顺序接力开发（{names}）")
                            };
                            let summary = if decision.reason.is_empty() {
                                prefix
                            } else {
                                format!("{prefix} — {}", decision.reason)
                            };
                            let focus_notes_json: serde_json::Map<String, serde_json::Value> =
                                decision
                                    .focus_notes
                                    .iter()
                                    .map(|(v, n)| (v.as_str().to_string(), json!(n)))
                                    .collect();
                            let target_strs: Vec<&str> =
                                batch_targets.iter().map(|v| v.as_str()).collect();
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                emit_handoff_cancelled("cancelled");
                                break;
                            }
                            // Emit the arbiter handoff capsule BEFORE inserting the next-round
                            // vendor placeholders so the capsule stays above the replies in timeline order.
                            self.emit_arbiter_decision(
                                &room_id,
                                json!({
                                    "room_id": room_id,
                                    "phase": "handoff",
                                    "active": false,
                                    "summary": summary,
                                    "reason": decision.reason,
                                    "used_fallback": meta.used_fallback,
                                    "backend_label": meta.backend_label,
                                    "latency_ms": meta.latency_ms,
                                    "decision": decision.decision.as_str(),
                                    "next_vendor": batch_targets[0].as_str(),
                                    "next_vendors": target_strs,
                                    "allow_write": true,
                                    "focus_note": decision.focus_note,
                                    "focus_notes": focus_notes_json,
                                    "round": next_round,
                                }),
                                Some(("handoff", summary.clone())),
                            );
                            let mut batch_pairs: Vec<(Vendor, i64)> = Vec::new();
                            let mut aborted_mid_insert = false;
                            for &v in &batch_targets {
                                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                    || ctrl.is_deleting()
                                    || ctrl.has_active_entry_route()
                                {
                                    aborted_mid_insert = true;
                                    break;
                                }
                                let Ok(placeholder) =
                                    self.inner.storage.insert_room_message(&NewRoomMessage {
                                        room_id: room_id.clone(),
                                        sender: RoomSender::Vendor(v),
                                        status: RoomMessageStatus::Queued,
                                        mode: RoomTurnMode::Write,
                                        content_md: String::new(),
                                        mentions: Vec::new(),
                                        reply_to_msg_id: Some(latest_batch_msg_id),
                                        auto_round: next_round,
                                        attachment: None,
                                        images: Vec::new(),
                                    })
                                else {
                                    continue;
                                };
                                let flag = ctrl.get_or_register_cancel(placeholder.msg_id, v);
                                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                    || ctrl.is_deleting()
                                    || ctrl.has_active_entry_route()
                                {
                                    flag.store(true, Ordering::SeqCst);
                                    self.inner.events.emit(
                                        "room.message.created",
                                        json!({ "room_id": room_id, "message": placeholder }),
                                        &room_id,
                                    );
                                    batch_pairs.push((v, placeholder.msg_id));
                                    aborted_mid_insert = true;
                                    break;
                                }
                                self.inner.events.emit(
                                    "room.message.created",
                                    json!({ "room_id": room_id, "message": placeholder }),
                                    &room_id,
                                );
                                batch_pairs.push((v, placeholder.msg_id));
                            }
                            if aborted_mid_insert
                                || batch_pairs.is_empty()
                                || ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                self.cancel_aborted_placeholders(&room_id, &ctrl, &batch_pairs);
                                emit_handoff_cancelled("cancelled");
                                break;
                            }

                            round = next_round;
                            dev_batch_transitions = dev_batch_transitions.saturating_add(1);
                            handoff_history.clear();
                            if batch_targets.contains(&Vendor::Claude) {
                                braked = None;
                                claude_relay_capped = None;
                                paused_mode = None;
                                self.clear_auto_relay_cap_pause(&room_id);
                                self.clear_quota_pause(&room_id);
                                claude_auto_rounds = claude_auto_rounds.saturating_add(1);
                            }
                            current_mode = RoomTurnMode::Write;
                            current_collab = Some(if is_parallel_dev {
                                RoomCollabMode::ParallelDev
                            } else {
                                RoomCollabMode::SequentialDev
                            });
                            ctrl.auto_chat_round.store(round, Ordering::SeqCst);
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                let _ = ctrl.auto_chat_round.compare_exchange(
                                    round,
                                    0,
                                    Ordering::SeqCst,
                                    Ordering::SeqCst,
                                );
                                self.cancel_aborted_placeholders(&room_id, &ctrl, &batch_pairs);
                                emit_handoff_cancelled("cancelled");
                                break;
                            }
                            self.inner.events.emit(
                                "room.auto_chat.state",
                                json!({
                                    "room_id": room_id,
                                    "active": true,
                                    "round": round,
                                    "max_rounds": room.auto_chat_max_rounds,
                                    "next_vendor": batch_targets[0].as_str(),
                                    "next_vendors": batch_targets.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                                    "mode": current_mode,
                                }),
                                &room_id,
                            );
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                if ctrl.auto_chat_round.load(Ordering::SeqCst) == 0 {
                                    self.inner.events.emit(
                                        "room.auto_chat.state",
                                        json!({
                                            "room_id": room_id,
                                            "active": false,
                                            "round": 0,
                                            "reason": "superseded",
                                        }),
                                        &room_id,
                                    );
                                }
                                self.cancel_aborted_placeholders(&room_id, &ctrl, &batch_pairs);
                                break;
                            }

                            let fallback_focus = (!decision.focus_note.trim().is_empty())
                                .then_some(decision.focus_note.as_str());
                            let (batch_completed, _) = self
                                .run_room_batch(
                                    &room_id,
                                    &ctrl,
                                    my_generation,
                                    effective_ceiling,
                                    &user_msg_excerpt,
                                    None,
                                    Some(effective_ceiling),
                                    batch_pairs,
                                    RoomTurnMode::Write,
                                    is_parallel_dev,
                                    !is_parallel_dev,
                                    round,
                                    current_collab,
                                    &decision.focus_notes,
                                    fallback_focus,
                                    &[],
                                    timeout_sec,
                                    arbiter_managed,
                                )
                                .await;

                            for m in &batch_completed {
                                if let Some(seq) = m.display_seq {
                                    batch_max_display_seq = batch_max_display_seq.max(seq);
                                }
                            }
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                            {
                                break;
                            }
                            let done_msgs: Vec<RoomMessageRecord> = batch_completed
                                .into_iter()
                                .filter(|m| {
                                    m.status == RoomMessageStatus::Done
                                        && m.msg_id > ctrl.stopped_through()
                                })
                                .collect();
                            if done_msgs.is_empty()
                                || done_msgs.iter().any(|m| {
                                    crate::rooms::tasks::contains_task_block(&m.content_md)
                                        || (!contains_choice_block(&m.content_md)
                                            && looks_like_explicit_blocker(&m.content_md))
                                })
                            {
                                break;
                            }
                            last_batch = done_msgs;
                        }
                        HandoffAction::Handoff
                            if decision
                                .next_vendor
                                .is_some_and(|nv| enabled.contains(&nv)) =>
                        {
                            let next_vendor = decision.next_vendor.expect("checked above");
                            // Monotonic mode upgrade: allow `Readonly -> Write` when requested and
                            // not forbidden by user, NEVER downgrade an existing `Write` session.
                            let upgraded_to_write = current_mode == RoomTurnMode::Readonly
                                && decision.allow_write
                                && !choice_open
                                && !user_requested_readonly;
                            let next_mode = if choice_open {
                                RoomTurnMode::Readonly
                            } else if upgraded_to_write {
                                RoomTurnMode::Write
                            } else {
                                current_mode
                            };

                            // Hard guardrails re-checked in code right before dispatch.
                            if next_vendor == Vendor::Claude {
                                if claude_quota_blocked {
                                    emit_handoff_cancelled("claude_quota");
                                    record_claude_pause(
                                        true,
                                        latest_batch_msg_id,
                                        next_mode,
                                        &mut braked,
                                        &mut claude_relay_capped,
                                        &mut paused_mode,
                                    );
                                    break;
                                }
                                if claude_cap_blocked {
                                    emit_handoff_cancelled("claude_auto_relay_cap");
                                    record_claude_pause(
                                        false,
                                        latest_batch_msg_id,
                                        next_mode,
                                        &mut braked,
                                        &mut claude_relay_capped,
                                        &mut paused_mode,
                                    );
                                    break;
                                }
                            }

                            // Reset loop detection on a `Readonly -> Write` upgrade or whenever
                            // the just-completed batch produced real non-reverted code changes.
                            let last_batch_ran_tools = batch_ran_tools(&last_batch);
                            if upgraded_to_write || batch_made_code_progress(&last_batch) {
                                handoff_history.clear();
                            }

                            // When `auto_chat_max_rounds == 0` (unlimited), guard against fruitless
                            // ping-pong or self-loops without cutting off productive multi-stage
                            // 2-AI engineering chains.
                            if room.auto_chat_max_rounds == 0
                                && should_trigger_ping_pong_guard(
                                    &handoff_history,
                                    next_vendor,
                                    last_batch_ran_tools,
                                )
                            {
                                let summary = "裁判收尾：检测到循环接力，已自动停止".to_string();
                                self.emit_arbiter_decision(
                                    &room_id,
                                    json!({
                                        "room_id": room_id,
                                        "phase": "handoff",
                                        "active": false,
                                        "summary": summary,
                                        "reason": "ping_pong_guard",
                                        "used_fallback": meta.used_fallback,
                                        "backend_label": meta.backend_label,
                                        "latency_ms": meta.latency_ms,
                                        "decision": "done",
                                        "next_vendor": serde_json::Value::Null,
                                        "next_vendors": [],
                                        "allow_write": false,
                                        "focus_note": "",
                                        "round": round,
                                    }),
                                    Some(("handoff", summary)),
                                );
                                break;
                            }

                            let reply_to_id = last_batch
                                .iter()
                                .rev()
                                .find(|m| {
                                    m.sender.as_vendor().is_some_and(|sp| {
                                        resolve_auto_chat_targets(&m.content_md, sp, &enabled)
                                            .contains(&next_vendor)
                                    })
                                })
                                .map(|m| m.msg_id)
                                .unwrap_or(latest_batch_msg_id);

                            let next_round = round.saturating_add(1);
                            let auto_mode = next_mode;
                            // Always refresh ceiling to include the latest finished room message.
                            let effective_ceiling = batch_max_display_seq
                                .max(self.latest_done_room_display_seq(&room_id));
                            let summary = if upgraded_to_write {
                                if decision.reason.is_empty() {
                                    format!("裁判转入可写开发：交由 {}", next_vendor.display_name())
                                } else {
                                    format!(
                                        "裁判转入可写开发：交由 {} — {}",
                                        next_vendor.display_name(),
                                        decision.reason
                                    )
                                }
                            } else if decision.reason.is_empty() {
                                format!("裁判交接：转交 {}", next_vendor.display_name())
                            } else {
                                format!(
                                    "裁判交接：转交 {} — {}",
                                    next_vendor.display_name(),
                                    decision.reason
                                )
                            };
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                emit_handoff_cancelled("cancelled");
                                break;
                            }
                            // Emit the handoff system capsule BEFORE inserting the next vendor's
                            // placeholder so the timeline shows the capsule above the reply card.
                            self.emit_arbiter_decision(
                                &room_id,
                                json!({
                                    "room_id": room_id,
                                    "phase": "handoff",
                                    "active": false,
                                    "summary": summary,
                                    "reason": decision.reason,
                                    "used_fallback": meta.used_fallback,
                                    "backend_label": meta.backend_label,
                                    "latency_ms": meta.latency_ms,
                                    "decision": "handoff",
                                    "next_vendor": next_vendor.as_str(),
                                    "next_vendors": [next_vendor.as_str()],
                                    "allow_write": auto_mode == RoomTurnMode::Write,
                                    "focus_note": decision.focus_note,
                                    "round": next_round,
                                }),
                                Some(("handoff", summary.clone())),
                            );
                            let Ok(placeholder) =
                                self.inner.storage.insert_room_message(&NewRoomMessage {
                                    room_id: room_id.clone(),
                                    sender: RoomSender::Vendor(next_vendor),
                                    status: RoomMessageStatus::Queued,
                                    mode: auto_mode,
                                    content_md: String::new(),
                                    mentions: Vec::new(),
                                    reply_to_msg_id: Some(reply_to_id),
                                    auto_round: next_round,
                                    attachment: None,
                                    images: Vec::new(),
                                })
                            else {
                                emit_handoff_cancelled("cancelled");
                                break;
                            };
                            let flag = ctrl.get_or_register_cancel(placeholder.msg_id, next_vendor);
                            self.inner.events.emit(
                                "room.message.created",
                                json!({ "room_id": room_id, "message": placeholder }),
                                &room_id,
                            );
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                flag.store(true, Ordering::SeqCst);
                                self.cancel_aborted_placeholders(
                                    &room_id,
                                    &ctrl,
                                    &[(next_vendor, placeholder.msg_id)],
                                );
                                emit_handoff_cancelled("cancelled");
                                break;
                            }

                            handoff_history.push((next_vendor, last_batch_ran_tools));
                            round = next_round;
                            if next_vendor == Vendor::Claude {
                                braked = None;
                                claude_relay_capped = None;
                                paused_mode = None;
                                self.clear_auto_relay_cap_pause(&room_id);
                                self.clear_quota_pause(&room_id);
                                claude_auto_rounds = claude_auto_rounds.saturating_add(1);
                            }
                            if upgraded_to_write {
                                current_mode = RoomTurnMode::Write;
                                current_collab = Some(RoomCollabMode::SequentialDev);
                            }
                            ctrl.auto_chat_round.store(round, Ordering::SeqCst);
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                let _ = ctrl.auto_chat_round.compare_exchange(
                                    round,
                                    0,
                                    Ordering::SeqCst,
                                    Ordering::SeqCst,
                                );
                                self.cancel_aborted_placeholders(
                                    &room_id,
                                    &ctrl,
                                    &[(next_vendor, placeholder.msg_id)],
                                );
                                emit_handoff_cancelled("cancelled");
                                break;
                            }
                            self.inner.events.emit(
                                "room.auto_chat.state",
                                json!({
                                    "room_id": room_id,
                                    "active": true,
                                    "round": round,
                                    "max_rounds": room.auto_chat_max_rounds,
                                    "next_vendor": next_vendor.as_str(),
                                    "next_vendors": [next_vendor.as_str()],
                                    "mode": auto_mode,
                                }),
                                &room_id,
                            );
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || ctrl.is_deleting()
                                || ctrl.has_active_entry_route()
                            {
                                if ctrl.auto_chat_round.load(Ordering::SeqCst) == 0 {
                                    self.inner.events.emit(
                                        "room.auto_chat.state",
                                        json!({
                                            "room_id": room_id,
                                            "active": false,
                                            "round": 0,
                                            "reason": "superseded",
                                        }),
                                        &room_id,
                                    );
                                }
                                self.cancel_aborted_placeholders(
                                    &room_id,
                                    &ctrl,
                                    &[(next_vendor, placeholder.msg_id)],
                                );
                                break;
                            }

                            let focus_opt = (!decision.focus_note.trim().is_empty())
                                .then_some(decision.focus_note.as_str());
                            let turn_excerpt = if decision.focus_note.trim().is_empty() {
                                user_msg_excerpt.as_str()
                            } else {
                                decision.focus_note.as_str()
                            };
                            let empty_stop_set: HashSet<i64> = HashSet::new();
                            let Some(done_msg) = self
                                .execute_single_room_turn(
                                    &room_id,
                                    &ctrl,
                                    next_vendor,
                                    placeholder.msg_id,
                                    effective_ceiling,
                                    None,
                                    Some(effective_ceiling),
                                    None,
                                    &empty_stop_set,
                                    auto_mode,
                                    false,
                                    round,
                                    current_collab,
                                    focus_opt,
                                    turn_excerpt,
                                    &[],
                                    timeout_sec,
                                    PreAcquiredTurnResources::default(),
                                )
                                .await
                            else {
                                break;
                            };

                            if done_msg.status != RoomMessageStatus::Done {
                                break;
                            }
                            if ctrl.generation.load(Ordering::SeqCst) != my_generation
                                || done_msg.msg_id <= ctrl.stopped_through()
                            {
                                break;
                            }
                            if let Some(seq) = done_msg.display_seq {
                                batch_max_display_seq = batch_max_display_seq.max(seq);
                            }
                            // In a read-only discussion the arbiter judges "waits for you" itself.
                            if crate::rooms::tasks::contains_task_block(&done_msg.content_md)
                                || (auto_mode == RoomTurnMode::Write
                                    && !contains_choice_block(&done_msg.content_md)
                                    && looks_like_explicit_blocker(&done_msg.content_md))
                            {
                                break;
                            }
                            last_batch = vec![done_msg];
                        }
                        _ => {
                            // Trigger quota/cap pause strictly when the arbiter actually chose a
                            // blocked Claude target (`decision.blocked_target == Some(Vendor::Claude)`),
                            // avoiding both false-negatives (no literal `@Claude`) and false-positives
                            // (arbiter legitimately choosing `Done`/`AskUser` when `@Claude` was in text).
                            if decision.blocked_target == Some(Vendor::Claude) {
                                let pause_mode = if (decision.allow_write
                                    || decision.blocked_write_intent)
                                    && !user_requested_readonly
                                {
                                    RoomTurnMode::Write
                                } else {
                                    current_mode
                                };
                                if claude_quota_blocked {
                                    emit_handoff_cancelled("claude_quota");
                                    record_claude_pause(
                                        true,
                                        latest_batch_msg_id,
                                        pause_mode,
                                        &mut braked,
                                        &mut claude_relay_capped,
                                        &mut paused_mode,
                                    );
                                    break;
                                } else if claude_cap_blocked {
                                    emit_handoff_cancelled("claude_auto_relay_cap");
                                    record_claude_pause(
                                        false,
                                        latest_batch_msg_id,
                                        pause_mode,
                                        &mut braked,
                                        &mut claude_relay_capped,
                                        &mut paused_mode,
                                    );
                                    break;
                                }
                            }
                            let action_str = match decision.decision {
                                HandoffAction::AskUser => "ask_user",
                                _ => "done",
                            };
                            let summary = match decision.decision {
                                HandoffAction::AskUser => {
                                    if decision.reason.is_empty() {
                                        "裁判等待用户确认".to_string()
                                    } else {
                                        format!("裁判等待用户确认 — {}", decision.reason)
                                    }
                                }
                                _ => {
                                    if decision.reason.is_empty() {
                                        "裁判收尾：无需继续互聊".to_string()
                                    } else {
                                        format!("裁判收尾：{}", decision.reason)
                                    }
                                }
                            };
                            let system_content = if decision.decision == HandoffAction::AskUser {
                                if let Some(ref block) = decision.choices {
                                    format!("{summary}\n\n{}", block.to_fenced_markdown())
                                } else {
                                    summary.clone()
                                }
                            } else {
                                summary.clone()
                            };
                            // Only a real question gets a notice; a member's own card already asks.
                            let show_capsule = decision.choices.is_some()
                                || (has_raw_mentions && !choice_open);
                            self.emit_arbiter_decision(
                                &room_id,
                                json!({
                                    "room_id": room_id,
                                    "phase": "handoff",
                                    "active": false,
                                    "summary": summary,
                                    "reason": decision.reason,
                                    "used_fallback": meta.used_fallback,
                                    "backend_label": meta.backend_label,
                                    "latency_ms": meta.latency_ms,
                                    "decision": action_str,
                                    "next_vendor": serde_json::Value::Null,
                                    "next_vendors": [],
                                    "allow_write": false,
                                    "focus_note": "",
                                    "round": round,
                                    "has_choices": decision.choices.is_some(),
                                }),
                                show_capsule.then(|| ("handoff", system_content)),
                            );
                            break;
                        }
                    }
                }
            }
        } else {
            // Deterministic auto-chat handoff loop (Arbiter is Off or manual collab_mode).
            const DETERMINISTIC_UNLIMITED_SOFT_CAP: u8 = 24;
            let mut det_handoff_history: Vec<Vendor> = Vec::new();
            let mut queue: VecDeque<(Vendor, i64, i64)> = VecDeque::new();
            if let Ok(members) = self.inner.storage.list_room_members(&room_id) {
                let enabled: Vec<Vendor> = members
                    .iter()
                    .filter(|m| m.enabled)
                    .map(|m| m.vendor)
                    .collect();
                if !waiting_for_user_choice {
                    let surviving_initial: Vec<RoomMessageRecord> = completed_initial
                        .iter()
                        .filter(|m| m.status == RoomMessageStatus::Done)
                        .cloned()
                        .collect();
                    queue = build_deterministic_batch_handoff_queue(
                        &surviving_initial,
                        serial_initial,
                        ctrl.stopped_through(),
                        &enabled,
                        batch_max_display_seq,
                    );
                }
            }

            while let Some((next_vendor, reply_to_id, ceiling_seq)) = queue.pop_front() {
                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                    || ctrl.is_deleting()
                    || ctrl.has_active_entry_route()
                {
                    break;
                }
                let Ok(Some(room)) = self.inner.storage.get_room(&room_id) else {
                    break;
                };
                if !room.auto_chat_enabled
                    || (room.auto_chat_max_rounds > 0 && round >= room.auto_chat_max_rounds)
                    || (room.auto_chat_max_rounds == 0 && round >= DETERMINISTIC_UNLIMITED_SOFT_CAP)
                    || round == u8::MAX
                {
                    break;
                }
                if room.auto_chat_max_rounds == 0 {
                    let n = det_handoff_history.len();
                    let is_self_loop = n >= 2
                        && det_handoff_history[n - 1] == next_vendor
                        && det_handoff_history[n - 2] == next_vendor;
                    // Catch sustained 2-vendor ping-pong (`A-B-A-B-...` across 5 full exchanges)
                    // while still allowing legitimate multi-turn collaborative chains up to 10 hops
                    // (and capping all unlimited chains at `DETERMINISTIC_UNLIMITED_SOFT_CAP`).
                    let is_ping_pong = n >= 10
                        && next_vendor != det_handoff_history[n - 1]
                        && (0..10).all(|k| {
                            let expected = if k % 2 == 0 {
                                next_vendor
                            } else {
                                det_handoff_history[n - 1]
                            };
                            det_handoff_history[n - 10 + k] == expected
                        });
                    if is_self_loop || is_ping_pong {
                        break;
                    }
                }
                let enabled: Vec<Vendor> = self
                    .inner
                    .storage
                    .list_room_members(&room_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| m.enabled)
                    .map(|m| m.vendor)
                    .collect();
                if !enabled.contains(&next_vendor) {
                    continue;
                }
                if next_vendor == Vendor::Claude {
                    let _ = self.sync_claude_quota_from_cache();
                    let q = *self.inner.claude_quota.lock().expect("claude_quota lock");
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    if claude_quota_brake_engaged(q, now_unix) {
                        let q = q.unwrap_or_default();
                        braked = Some(q);
                        claude_relay_capped = None;
                        paused_mode = Some(mode);
                        self.clear_auto_relay_cap_pause(&room_id);
                        self.set_quota_pause(
                            &room_id,
                            crate::engine::QuotaPause {
                                util: q.five_hour_end,
                                resets_at: q.resets_at,
                                observed_at: now_unix,
                                write: mode == RoomTurnMode::Write,
                            },
                        );
                        crate::usage_log::append_usage_event(
                            &self.config_snapshot(),
                            "quota_brake",
                            json!({
                                "room_id": room_id,
                                "reply_to_msg_id": reply_to_id,
                                "skipped_vendor": "claude",
                                "quota_five_hour": q.five_hour_end,
                                "quota_resets_at": q.resets_at,
                            }),
                        );
                        self.inner.events.emit(
                            "room.auto_chat.state",
                            json!({
                                "room_id": room_id,
                                "active": false,
                                "paused_reason": "claude_quota",
                                "five_hour": q.five_hour_end,
                                "resets_at": q.resets_at,
                                "skipped_vendor": "claude",
                                "reply_to_msg_id": reply_to_id,
                                "mode": mode,
                            }),
                            &room_id,
                        );
                        // Only Claude's quota is at stake: other members queued in this relay go on.
                        continue;
                    }
                    let claude_cap = self.config_snapshot().claude_auto_relay_max_rounds;
                    if claude_cap > 0 && claude_auto_rounds >= claude_cap {
                        braked = None;
                        claude_relay_capped = Some((claude_auto_rounds, claude_cap));
                        paused_mode = Some(mode);
                        self.set_auto_relay_cap_pause(AutoRelayCapPauseState {
                            room_id: room_id.clone(),
                            rounds: claude_auto_rounds,
                            cap: claude_cap,
                            write: mode == RoomTurnMode::Write,
                        });
                        self.inner.events.emit(
                            "room.auto_chat.state",
                            json!({
                                "room_id": room_id,
                                "active": false,
                                "paused_reason": "claude_auto_relay_cap",
                                "rounds": claude_auto_rounds,
                                "cap": claude_cap,
                                "skipped_vendor": "claude",
                                "reply_to_msg_id": reply_to_id,
                                "mode": mode,
                            }),
                            &room_id,
                        );
                        // Only Claude's per-chain auto-relay cap is hit: other queued peers may continue.
                        continue;
                    }
                }

                let next_round = round.saturating_add(1);
                // Refresh ceiling_seq to include EVERY completed reply in the room so queued members
                // never miss a sibling's reply that finished while they waited (Bug 3 fix).
                let effective_ceiling = ceiling_seq.max(self.latest_done_room_display_seq(&room_id));
                let auto_mode = mode;
                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                    || ctrl.is_deleting()
                    || ctrl.has_active_entry_route()
                {
                    break;
                }
                let Ok(placeholder) = self.inner.storage.insert_room_message(&NewRoomMessage {
                    room_id: room_id.clone(),
                    sender: RoomSender::Vendor(next_vendor),
                    status: RoomMessageStatus::Queued,
                    mode: auto_mode,
                    content_md: String::new(),
                    mentions: Vec::new(),
                    reply_to_msg_id: Some(reply_to_id),
                    auto_round: next_round,
                    attachment: None,
                    images: Vec::new(),
                }) else {
                    break;
                };
                let flag = ctrl.get_or_register_cancel(placeholder.msg_id, next_vendor);
                self.inner.events.emit(
                    "room.message.created",
                    json!({ "room_id": room_id, "message": placeholder }),
                    &room_id,
                );
                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                    || ctrl.is_deleting()
                    || ctrl.has_active_entry_route()
                {
                    flag.store(true, Ordering::SeqCst);
                    self.cancel_aborted_placeholders(
                        &room_id,
                        &ctrl,
                        &[(next_vendor, placeholder.msg_id)],
                    );
                    break;
                }

                det_handoff_history.push(next_vendor);
                round = next_round;
                if next_vendor == Vendor::Claude {
                    braked = None;
                    claude_relay_capped = None;
                    paused_mode = None;
                    self.clear_auto_relay_cap_pause(&room_id);
                    self.clear_quota_pause(&room_id);
                    claude_auto_rounds = claude_auto_rounds.saturating_add(1);
                }
                ctrl.auto_chat_round.store(round, Ordering::SeqCst);
                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                    || ctrl.is_deleting()
                    || ctrl.has_active_entry_route()
                {
                    let _ = ctrl.auto_chat_round.compare_exchange(
                        round,
                        0,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                    self.cancel_aborted_placeholders(
                        &room_id,
                        &ctrl,
                        &[(next_vendor, placeholder.msg_id)],
                    );
                    break;
                }
                self.inner.events.emit(
                    "room.auto_chat.state",
                    json!({
                        "room_id": room_id,
                        "active": true,
                        "round": round,
                        "max_rounds": room.auto_chat_max_rounds,
                        "next_vendor": next_vendor.as_str(),
                    }),
                    &room_id,
                );
                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                    || ctrl.is_deleting()
                    || ctrl.has_active_entry_route()
                {
                    if ctrl.auto_chat_round.load(Ordering::SeqCst) == 0 {
                        self.inner.events.emit(
                            "room.auto_chat.state",
                            json!({
                                "room_id": room_id,
                                "active": false,
                                "round": 0,
                                "reason": "superseded",
                            }),
                            &room_id,
                        );
                    }
                    self.cancel_aborted_placeholders(
                        &room_id,
                        &ctrl,
                        &[(next_vendor, placeholder.msg_id)],
                    );
                    break;
                }

                let empty_stop_set: HashSet<i64> = HashSet::new();
                let Some(done_msg) = self
                    .execute_single_room_turn(
                        &room_id,
                        &ctrl,
                        next_vendor,
                        placeholder.msg_id,
                        effective_ceiling,
                        None,
                        None,
                        None,
                        &empty_stop_set,
                        auto_mode,
                        false,
                        round,
                        effective_collab_mode,
                        None,
                        &user_msg_excerpt,
                        &[],
                        timeout_sec,
                        PreAcquiredTurnResources::default(),
                    )
                    .await
                else {
                    break;
                };

                if done_msg.status != RoomMessageStatus::Done {
                    break;
                }
                if ctrl.generation.load(Ordering::SeqCst) != my_generation
                    || done_msg.msg_id <= ctrl.stopped_through()
                {
                    break;
                }
                if ends_relay(&done_msg.content_md) {
                    // Stop auto-chat cleanly once a peer asks the user to pick options.
                    break;
                }
                if message_made_code_progress(&done_msg) {
                    det_handoff_history.clear();
                }
                let next_ceiling = done_msg
                    .display_seq
                    .unwrap_or(done_msg.msg_id)
                    .max(effective_ceiling);
                for handoff in resolve_auto_chat_targets(&done_msg.content_md, next_vendor, &enabled)
                {
                    if let Some(existing) = queue.iter_mut().find(|(v, _, _)| *v == handoff) {
                        existing.1 = done_msg.msg_id;
                        existing.2 = existing.2.max(next_ceiling);
                    } else {
                        queue.push_back((handoff, done_msg.msg_id, next_ceiling));
                    }
                }
            }
        }

        if round > 0 && ctrl.generation.load(Ordering::SeqCst) == my_generation {
            ctrl.auto_chat_round.store(0, Ordering::SeqCst);
            // A relay that skipped Claude (quota brake or auto-relay cap) ended paused, not
            // completed — unless the user dismissed the pause (or quota reset) while a sibling ran.
            let active_braked =
                braked.filter(|_| self.quota_pauses().contains_key(&room_id));
            let active_capped = claude_relay_capped
                .filter(|_| self.auto_relay_cap_pauses().contains_key(&room_id));
            let ev = if let Some(q) = active_braked {
                json!({
                    "room_id": room_id,
                    "active": false,
                    "round": round,
                    "reason": "claude_quota",
                    "paused_reason": "claude_quota",
                    "five_hour": q.five_hour_end,
                    "resets_at": q.resets_at,
                    "mode": paused_mode.unwrap_or(current_mode),
                })
            } else if let Some((rounds, cap)) = active_capped {
                json!({
                    "room_id": room_id,
                    "active": false,
                    "round": round,
                    "reason": "claude_auto_relay_cap",
                    "paused_reason": "claude_auto_relay_cap",
                    "rounds": rounds,
                    "cap": cap,
                    "mode": paused_mode.unwrap_or(current_mode),
                })
            } else {
                json!({
                    "room_id": room_id,
                    "active": false,
                    "round": round,
                    "reason": "completed",
                    "mode": current_mode,
                })
            };
            self.inner.events.emit("room.auto_chat.state", ev, &room_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_room_turn(
        &self,
        room_id: &str,
        ctrl: &Arc<RoomControl>,
        vendor: Vendor,
        msg_id: i64,
        ceiling_display_seq: i64,
        retry_since_display_seq: Option<i64>,
        routed_done_max_seq: Option<i64>,
        serial_origin_seq: Option<i64>,
        stop_at_msg_ids: &HashSet<i64>,
        mode: RoomTurnMode,
        parallel_shared_write: bool,
        auto_round: u8,
        effective_collab_mode: Option<RoomCollabMode>,
        arbiter_focus_note: Option<&str>,
        turn_prompt_excerpt: &str,
        focus_files: &[String],
        timeout_sec: Option<u64>,
        pre: PreAcquiredTurnResources,
    ) -> Option<RoomMessageRecord> {
        let cancel_flag = ctrl.get_or_register_cancel(msg_id, vendor);

        let result = self
            .execute_single_room_turn_inner(
                room_id,
                vendor,
                msg_id,
                ceiling_display_seq,
                retry_since_display_seq,
                routed_done_max_seq,
                serial_origin_seq,
                stop_at_msg_ids,
                mode,
                parallel_shared_write,
                auto_round,
                effective_collab_mode,
                arbiter_focus_note,
                turn_prompt_excerpt,
                focus_files,
                timeout_sec,
                cancel_flag.clone(),
                pre,
            )
            .await;

        ctrl.unregister_cancel(msg_id);
        self.notify_state_change();

        match result {
            Ok(msg) => Some(msg),
            Err(err) => {
                let status = if cancel_flag.load(Ordering::SeqCst) {
                    RoomMessageStatus::Cancelled
                } else {
                    RoomMessageStatus::Error
                };
                if let Ok(finished) = self.inner.storage.finish_room_message(
                    msg_id,
                    &RoomMessageFinish {
                        status,
                        error: err.to_string(),
                        ..Default::default()
                    },
                ) {
                    self.inner.events.emit(
                        "room.message.finished",
                        json!({ "room_id": room_id, "message": finished }),
                        room_id,
                    );
                    Some(finished)
                } else {
                    None
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_room_turn_inner(
        &self,
        room_id: &str,
        vendor: Vendor,
        msg_id: i64,
        ceiling_display_seq: i64,
        retry_since_display_seq: Option<i64>,
        routed_done_max_seq: Option<i64>,
        serial_origin_seq: Option<i64>,
        stop_at_msg_ids: &HashSet<i64>,
        mode: RoomTurnMode,
        parallel_shared_write: bool,
        auto_round: u8,
        effective_collab_mode: Option<RoomCollabMode>,
        arbiter_focus_note: Option<&str>,
        turn_prompt_excerpt: &str,
        focus_files: &[String],
        timeout_sec: Option<u64>,
        cancel_flag: Arc<AtomicBool>,
        mut pre: PreAcquiredTurnResources,
    ) -> Result<RoomMessageRecord> {
        // Strict cycle-free global lock order:
        // `member_lock` -> `restricted_exec_sem` -> `slot_lock` -> `direct_repo_rwlock`.
        let ctrl = self.room_control(room_id);
        let step_counter = Arc::new(AtomicU64::new(0));
        let _member_guard = match pre.member_guard.take() {
            Some(g) => g,
            None => {
                if cancel_flag.load(Ordering::SeqCst) {
                    return Err(ParleyError::Cancelled("Cancelled".to_string()));
                }
                let member_lock =
                    self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
                match member_lock.clone().try_lock_owned() {
                    Ok(g) => g,
                    Err(_) => {
                        let prev_id = ctrl
                            .running_member_msg_id(vendor)
                            .filter(|&id| id != msg_id)
                            .or_else(|| ctrl.earliest_other_vendor_msg_id(vendor, msg_id));
                        let (wait_label, wait_detail) = match prev_id {
                            Some(pid) => (
                                format!("等待 {} 完成上一轮 #{}...", vendor.display_name(), pid),
                                format!(
                                    "Waiting for {} to finish previous turn #{pid}...",
                                    vendor.display_name()
                                ),
                            ),
                            None => (
                                format!("等待 {} 完成上一轮...", vendor.display_name()),
                                format!(
                                    "Waiting for {} to finish previous turn...",
                                    vendor.display_name()
                                ),
                            ),
                        };
                        let wait_started = Instant::now();
                        let wait_step = self.push_info_step(
                            room_id,
                            msg_id,
                            vendor,
                            &step_counter,
                            &wait_label,
                            &wait_detail,
                        );
                        let lock_fut = member_lock.lock_owned();
                        tokio::pin!(lock_fut);
                        let acquired = loop {
                            tokio::select! {
                                biased;
                                g = &mut lock_fut => break Some(g),
                                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                                    if cancel_flag.load(Ordering::SeqCst) {
                                        break None;
                                    }
                                }
                            }
                        };
                        match acquired {
                            Some(g) if !cancel_flag.load(Ordering::SeqCst) => {
                                if let Some(step) = wait_step {
                                    let waited_s = wait_started.elapsed().as_secs_f64();
                                    let (done_label, done_detail) = if waited_s >= 0.1 {
                                        (
                                            format!("上一轮已完成，开始执行（等待 {waited_s:.1}s）"),
                                            format!(
                                                "Previous turn finished after {waited_s:.1}s; starting turn."
                                            ),
                                        )
                                    } else {
                                        (
                                            "上一轮已完成，开始执行".to_string(),
                                            "Previous turn finished; starting turn.".to_string(),
                                        )
                                    };
                                    self.update_info_step(
                                        room_id,
                                        msg_id,
                                        vendor,
                                        step.id,
                                        &done_label,
                                        &done_detail,
                                    );
                                }
                                g
                            }
                            maybe_g => {
                                drop(maybe_g);
                                if let Some(step) = wait_step {
                                    self.update_info_step(
                                        room_id,
                                        msg_id,
                                        vendor,
                                        step.id,
                                        "排队已取消",
                                        "Cancelled while waiting for previous turn to finish.",
                                    );
                                }
                                return Err(ParleyError::Cancelled("Cancelled".to_string()));
                            }
                        }
                    }
                }
            }
        };
        let _running_guard = MemberRunGuard::new(ctrl.clone(), vendor, msg_id);
        let start_epoch = ctrl.session_epoch(vendor);

        if cancel_flag.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }

        // Register `active_turn_meta` only once this turn actually enters execution (never up
        // front for unstarted `serial_initial` / member-locked queued placeholders).
        ctrl.register_active_turn_meta(
            msg_id,
            vendor,
            mode,
            truncate_arbiter_excerpt(turn_prompt_excerpt, 180),
        );

        let Some(mut room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let Some(member) = self.inner.storage.get_room_member(room_id, vendor)? else {
            return Err(ParleyError::NotFound(format!(
                "Member `{vendor}` missing in room `{room_id}`"
            )));
        };
        let all_members = self.inner.storage.list_room_members(room_id)?;
        let enabled_members: Vec<Vendor> = all_members
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.vendor)
            .collect();

        let cfg = self.config_snapshot();
        let is_default_ws = room.repo_path.is_empty();
        let repo_path = PathBuf::from(&room.repo_path);
        let (ws_is_git, ws_has_head) = if is_default_ws {
            (false, false)
        } else {
            let is_git = is_git_repo(&repo_path);
            let has_head = is_git && resolve_commit(&repo_path, "HEAD").is_some();
            (is_git, has_head)
        };
        room.is_git_repo = ws_is_git;
        room.has_git_head = ws_has_head;
        let is_plain_folder = is_default_ws || !ws_is_git;
        let effective_isolated_git =
            !is_plain_folder && ws_has_head && room.edit_mode == RoomEditMode::Isolated;
        if effective_isolated_git {
            // Isolated worktree slots never share a cwd across parallel siblings.
            pre.snapshot_gate = None;
            pre.direct_read_guard = None;
        }
        let effective_folder_path = if is_default_ws {
            cfg.rooms_dir().join(room_id).join("workspace")
        } else {
            repo_path.clone()
        };
        let branch_name = if member.branch_name.is_empty() && effective_isolated_git {
            format!("parley/{}-{}", room_id, vendor.as_str())
        } else if effective_isolated_git {
            member.branch_name.clone()
        } else {
            String::new()
        };

        // Software only one agent may use at a time comes first: a turn may wait for hours here,
        // and must hold nothing that others need meanwhile.
        let mut _exclusive_use = None;
        if mode == RoomTurnMode::Write && !is_default_ws {
            let names = RepoConfig::load_for_run(&cfg, &repo_path).0.exclusive_resources;
            if !names.is_empty() {
                let mut wait_step: Option<RoomStepRecord> = None;
                let acquired = self
                    .acquire_exclusive(&names, vendor.display_name(), &cancel_flag, |what| {
                        let label = format!("排队等待 {what}");
                        let detail = format!("Waiting for {what}");
                        match &wait_step {
                            Some(s) => self
                                .update_info_step(room_id, msg_id, vendor, s.id, &label, &detail),
                            None => {
                                wait_step = self.push_info_step(
                                    room_id,
                                    msg_id,
                                    vendor,
                                    &step_counter,
                                    &label,
                                    &detail,
                                );
                            }
                        }
                    })
                    .await;
                if let Some(s) = &wait_step {
                    let (label, detail) = if acquired.is_ok() {
                        (format!("轮到使用 {}", names.join("、")), "Resource acquired")
                    } else {
                        ("排队已取消".to_string(), "Cancelled while queued")
                    };
                    self.update_info_step(room_id, msg_id, vendor, s.id, &label, detail);
                }
                _exclusive_use = Some(acquired?);
            }
        }

        // Acquire both `restricted_exec_sem` (for Claude/Codex) and the workspace lock
        // (`slot_lock` or `FolderAccessLock`) WITHOUT ever pinning a global Claude/Codex permit
        // idle behind an unconstrained `Agy` workspace lock AND without ever holding a workspace
        // lock while blocking on `restricted_exec_sem` (100% deadlock-free & starvation-free).
        let direct_rw = if !effective_isolated_git {
            Some(self.direct_repo_rwlock(&effective_folder_path))
        } else {
            None
        };
        let shared_parallel_edit =
            parallel_shared_write && !effective_isolated_git && mode == RoomTurnMode::Write;
        let folder_lock_mode = if shared_parallel_edit {
            FolderLockMode::ParallelWriteShared
        } else if mode == RoomTurnMode::Write {
            FolderLockMode::ExclusiveWrite
        } else {
            FolderLockMode::ReadShared
        };
        let mut restricted_permit: Option<OwnedSemaphorePermit> = pre.restricted_permit.take();
        let mut _slot_guard: Option<OwnedMutexGuard<()>> = None;
        let mut _folder_access_guard: Option<Arc<FolderAccessGuard>> = None;

        if mode == RoomTurnMode::Readonly && direct_rw.is_some() {
            if let Some(shared) = pre.direct_read_guard.take() {
                _folder_access_guard = Some(shared);
            }
        } else {
            pre.direct_read_guard = None;
        }

        let need_workspace_lock =
            (effective_isolated_git && _slot_guard.is_none())
                || (direct_rw.is_some() && _folder_access_guard.is_none());
        let mut sem_wait_step: Option<RoomStepRecord> = None;
        let mut sem_wait_started: Option<Instant> = None;
        let mut ws_wait_step: Option<RoomStepRecord> = None;
        let mut ws_wait_started: Option<Instant> = None;

        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                if let Some(step) = ws_wait_step.take() {
                    self.update_info_step(
                        room_id,
                        msg_id,
                        vendor,
                        step.id,
                        "排队已取消",
                        "Cancelled while waiting for workspace lock.",
                    );
                }
                return Err(ParleyError::Cancelled("Cancelled".to_string()));
            }
            if is_restricted_concurrency_vendor(vendor) && restricted_permit.is_none() {
                match self.restricted_exec_semaphore().try_acquire_owned() {
                    Ok(p) => {
                        restricted_permit = Some(p);
                    }
                    Err(_) => {
                        pre.snapshot_gate = None;
                        pre.direct_read_guard = None;
                        let limit = MAX_CONCURRENT_RESTRICTED_WORKERS;
                        if sem_wait_step.is_none() {
                            sem_wait_started = Some(Instant::now());
                            sem_wait_step = self.push_info_step(
                                room_id,
                                msg_id,
                                vendor,
                                &step_counter,
                                &format!(
                                    "排队等待空闲 Claude/Codex 槽位（当前 {limit}/{limit} 并发中）..."
                                ),
                                &format!(
                                    "Waiting for an available Claude/Codex slot ({limit}/{limit} busy)..."
                                ),
                            );
                        }
                        match self.acquire_restricted_permit(&cancel_flag).await {
                            Ok(permit) => {
                                restricted_permit = Some(permit);
                            }
                            Err(err) => {
                                if let Some(step) = sem_wait_step.take() {
                                    self.update_info_step(
                                        room_id,
                                        msg_id,
                                        vendor,
                                        step.id,
                                        "排队已取消",
                                        "Cancelled while waiting for an available Claude/Codex slot.",
                                    );
                                }
                                if let Some(step) = ws_wait_step.take() {
                                    self.update_info_step(
                                        room_id,
                                        msg_id,
                                        vendor,
                                        step.id,
                                        "排队已取消",
                                        "Cancelled while waiting for workspace lock.",
                                    );
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }

            if !need_workspace_lock {
                break;
            }

            // Try non-blocking acquisition of the workspace lock while holding `restricted_permit`.
            let got_ws_immediately = if effective_isolated_git {
                let slot_lock = self.slot_resource_lock(&repo_path, vendor);
                match slot_lock.clone().try_lock_owned() {
                    Ok(g) => {
                        _slot_guard = Some(g);
                        true
                    }
                    Err(_) => false,
                }
            } else if let Some(rw) = &direct_rw {
                match rw.try_acquire(folder_lock_mode) {
                    Some(g) => {
                        _folder_access_guard = Some(Arc::new(g));
                        true
                    }
                    None => false,
                }
            } else {
                true
            };
            if got_ws_immediately {
                break;
            }

            // Workspace lock is busy: DROP `restricted_permit` IMMEDIATELY so global Claude/Codex
            // permits are never pinned idle behind another vendor (e.g. Agy holding ExclusiveWrite).
            restricted_permit = None;
            pre.snapshot_gate = None;
            pre.direct_read_guard = None;

            if ws_wait_step.is_none() {
                ws_wait_started = Some(Instant::now());
                ws_wait_step = self.push_info_step(
                    room_id,
                    msg_id,
                    vendor,
                    &step_counter,
                    "等待工作区锁...",
                    "Waiting for workspace lock...",
                );
            }

            if effective_isolated_git {
                let slot_lock = self.slot_resource_lock(&repo_path, vendor);
                match Self::acquire_mutex_cancellable(&slot_lock, &cancel_flag).await {
                    Ok(g) => {
                        _slot_guard = Some(g);
                    }
                    Err(err) => {
                        if let Some(step) = ws_wait_step.take() {
                            self.update_info_step(
                                room_id,
                                msg_id,
                                vendor,
                                step.id,
                                "排队已取消",
                                "Cancelled while waiting for workspace lock.",
                            );
                        }
                        return Err(err);
                    }
                }
            } else if let Some(rw) = &direct_rw {
                match rw.acquire_cancellable(folder_lock_mode, &cancel_flag).await {
                    Ok(g) => {
                        _folder_access_guard = Some(Arc::new(g));
                    }
                    Err(err) => {
                        if let Some(step) = ws_wait_step.take() {
                            self.update_info_step(
                                room_id,
                                msg_id,
                                vendor,
                                step.id,
                                "排队已取消",
                                "Cancelled while waiting for workspace lock.",
                            );
                        }
                        return Err(err);
                    }
                }
            }

            if !is_restricted_concurrency_vendor(vendor) {
                break;
            }

            // Re-acquire restricted permit non-blockingly now that we hold the workspace lock.
            // If all restricted permits were taken while we waited, drop the workspace lock
            // immediately and retry to guarantee strict deadlock freedom.
            match self.restricted_exec_semaphore().try_acquire_owned() {
                Ok(p) => {
                    restricted_permit = Some(p);
                    break;
                }
                Err(_) => {
                    _slot_guard = None;
                    _folder_access_guard = None;
                }
            }
        }

        if let Some(step) = sem_wait_step.take() {
            let waited_s = sem_wait_started
                .map(|s| s.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let (done_label, done_detail) = if waited_s >= 0.1 {
                (
                    format!("已获得 Claude/Codex 槽位（排队 {waited_s:.1}s）"),
                    format!("Acquired Claude/Codex slot after {waited_s:.1}s; starting turn."),
                )
            } else {
                (
                    "已获得 Claude/Codex 槽位".to_string(),
                    "Acquired Claude/Codex slot; starting turn.".to_string(),
                )
            };
            self.update_info_step(room_id, msg_id, vendor, step.id, &done_label, &done_detail);
        }
        if let Some(step) = ws_wait_step.take() {
            let waited_s = ws_wait_started
                .map(|s| s.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let (done_label, done_detail) = if waited_s >= 0.1 {
                (
                    format!("已获得工作区锁（等待 {waited_s:.1}s）"),
                    format!("Acquired workspace lock after {waited_s:.1}s; starting turn."),
                )
            } else {
                (
                    "已获得工作区锁".to_string(),
                    "Acquired workspace lock; starting turn.".to_string(),
                )
            };
            self.update_info_step(room_id, msg_id, vendor, step.id, &done_label, &done_detail);
        }

        if cancel_flag.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }

        let (repo_cfg, untrusted_cfg_warning) = if is_default_ws {
            (RepoConfig::default(), None)
        } else {
            RepoConfig::load_for_run(&cfg, &repo_path)
        };
        let (model, effort) = self.room_model_and_effort(&member, &repo_cfg);

        // Mark streaming and prepare stable cwd + pre-turn snapshots.
        self.inner
            .storage
            .update_room_message_status(msg_id, RoomMessageStatus::Streaming)?;
        self.inner.events.emit(
            "room.message.status",
            json!({
                "room_id": room_id,
                "msg_id": msg_id,
                "vendor": vendor.as_str(),
                "status": "streaming",
            }),
            room_id,
        );

        let room_data_dir = cfg.room_data_dir(room_id);
        std::fs::create_dir_all(&room_data_dir)?;
        let attachments_dir = cfg.room_attachments_dir(room_id);
        std::fs::create_dir_all(&attachments_dir)?;
        let log_path = room_data_dir.join(format!("msg_{msg_id}_{}.jsonl", vendor.as_str()));

        let mut port = cfg.port_for_vendor(vendor.as_str());
        let mut isolated_readonly_baseline: Option<std::collections::BTreeMap<String, String>> = None;
        let mut isolated_readonly_had_overlay = false;
        let mut isolated_ro_pre_head: Option<String> = None;
        let mut pure_chat_baseline: Option<HashMap<String, Vec<u8>>> = None;
        let mut plain_folder_baseline: Option<std::collections::BTreeMap<String, String>> = None;
        let mut direct_baseline: Option<std::collections::BTreeMap<String, String>> = None;
        let mut direct_pre_tracked: BTreeSet<String> = BTreeSet::new();
        let mut direct_pre_backups: HashMap<String, String> = HashMap::new();
        let mut direct_pre_head: Option<String> = None;
        let mut direct_pre_branch: Option<String> = None;
        let mut direct_pre_refs: DirectRefSnapshot = DirectRefSnapshot::default();
        let mut direct_snap_dir: Option<PathBuf> = None;
        let mut pre_warnings: Vec<String> = Vec::new();
        // Isolated write turns: branch tip before the turn (the card's diff covers this turn only).
        let mut isolated_turn_base = String::new();
        // Isolated write turns: told to the agent when the user's main working tree has
        // uncommitted changes the branch (cut from committed history) does not contain.
        let mut isolated_dirty_note: Option<String> = None;

        let turn_started_at = Instant::now();
        let turn_started_wall = std::time::SystemTime::now();
        let folder_snap_dir = room_data_dir.join("snapshots").join(format!("msg_{msg_id}"));
        // Members of a parallel batch write to one folder at the same time, so nobody's own
        // before/after says anything. The batch shares one snapshot instead.
        let mut parallel_ticket: Option<ParallelEditTicket> = None;
        if shared_parallel_edit {
            std::fs::create_dir_all(&effective_folder_path)?;
            let key = repo_slug(&effective_folder_path);
            let gate = self.resource_lock(&format!("paralleledit:{key}"));
            let _gate = gate.lock().await;
            parallel_ticket = ParallelEditTicket::join(&key);
            if parallel_ticket.is_none() {
                let dir = effective_folder_path.clone();
                let snap = folder_snap_dir.clone();
                let rcfg = repo_cfg.clone();
                let pre_turn = tokio::task::spawn_blocking(move || {
                    if is_plain_folder {
                        snapshot_plain_folder_pre(&dir, &snap, &rcfg)
                    } else {
                        snapshot_direct_repo_pre(&dir, &snap, &rcfg)
                    }
                })
                .await
                .map_err(|e| ParleyError::Git(format!("batch snapshot join error: {e}")))??;
                parallel_ticket = Some(ParallelEditTicket::open(&key, pre_turn));
            }
        }
        let mut without_backup: Vec<(String, u64)> = Vec::new();
        let target_cwd: PathBuf = if is_plain_folder {
            std::fs::create_dir_all(&effective_folder_path)?;
            if is_default_ws && mode == RoomTurnMode::Readonly {
                pure_chat_baseline = Some(dir_fingerprint(&effective_folder_path));
            } else if !shared_parallel_edit {
                let dir_c = effective_folder_path.clone();
                let snap_dir = folder_snap_dir.clone();
                let rcfg = repo_cfg.clone();
                direct_snap_dir = Some(snap_dir.clone());
                let pre_turn = tokio::task::spawn_blocking(move || {
                    snapshot_plain_folder_pre(&dir_c, &snap_dir, &rcfg)
                })
                .await
                .map_err(|e| ParleyError::Git(format!("folder snapshot join error: {e}")))??;
                plain_folder_baseline = pre_turn.plain_baseline;
                direct_pre_backups = pre_turn.backups;
                without_backup = pre_turn.without_backup;
            }
            effective_folder_path.clone()
        } else if effective_isolated_git {
            let eng = self.clone();
            let cfg_c = cfg.clone();
            let rp = repo_path.clone();
            let br = branch_name.clone();
            let base = if room.base_branch.is_empty() {
                get_current_branch(&repo_path)?
            } else {
                room.base_branch.clone()
            };
            let rcfg = repo_cfg.clone();

            if mode == RoomTurnMode::Write {
                let base_c = base.clone();
                let cancel_c = cancel_flag.clone();
                let (prep, start_sha, main_dirty) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let prep = eng.inner.worktrees.prepare_branch_for_turn_with_cancel(
                        &cfg_c,
                        &rp,
                        vendor.as_str(),
                        &br,
                        &base_c,
                        false,
                        &rcfg,
                        Some(cancel_c),
                    )?;
                    let sha = run_git(&prep.worktree_path, &["rev-parse", "HEAD"], true)?
                        .stdout
                        .trim()
                        .to_string();
                    let dirty = get_dirty_files(&rp).unwrap_or_default();
                    Ok((prep, sha, dirty))
                })
                .await
                .map_err(|e| ParleyError::Git(format!("worktree join error: {e}")))??;
                port = prep.port;
                isolated_turn_base = start_sha;
                if !main_dirty.is_empty() {
                    // Read-only turns overlay the user's working tree into the slot; a write
                    // turn works on the branch alone, so those edits are invisible here.
                    let sample: Vec<&str> = main_dirty
                        .iter()
                        .take(5)
                        .map(|l| strip_porcelain_prefix(l))
                        .collect();
                    let more = if main_dirty.len() > 5 { ", …" } else { "" };
                    pre_warnings.push(format!(
                        "这一轮开始时，你的主仓库有 {} 个未提交改动（{}{more}）。隔离分支是从已提交的 `{base}` 切出来的，这一轮看不到它们。",
                        main_dirty.len(),
                        sample.join("、"),
                    ));
                    isolated_dirty_note = Some(format!(
                        "[Workspace note: this write turn runs on branch `{branch_name}`, cut from the committed `{base}`. The user's main working tree has {} uncommitted change(s) ({}{more}) that are NOT present here. If the task depends on them, say so instead of guessing their content.]",
                        main_dirty.len(),
                        sample.join(", "),
                    ));
                }
                prep.worktree_path
            } else {
                // Readonly in isolated mode: KEEP the exact same worktree slot cwd so native
                // sessions and prompt caches stay 100% warm between discuss and write turns!
                let (wt_path, wt_port, baseline, had_overlay, pre_head, warns) =
                    tokio::task::spawn_blocking(move || -> Result<_> {
                        let slot = eng.inner.worktrees.ensure_slot(
                            &cfg_c,
                            &rp,
                            vendor.as_str(),
                            &base,
                            &rcfg,
                        )?;
                        let wt = PathBuf::from(&slot.worktree_path);
                        let _ = recover_marked_ro_overlay_worktree(&wt);
                        let dirty = get_dirty_files(&wt)?;
                        if !dirty.is_empty() {
                            return Err(ParleyError::Git(format!(
                                "Worktree {} has unexpected uncommitted changes ({} entries).",
                                wt.display(),
                                dirty.len()
                            )));
                        }
                        if branch_exists(&rp, &br) {
                            run_git(&wt, &["switch", "--quiet", &br], true)?;
                            if branch_ahead_count_checked(&rp, &base, &br).ok() == Some(0) {
                                let _ = run_git(&wt, &["reset", "--hard", "--quiet", &base], false);
                            }
                        } else {
                            run_git(&wt, &["switch", "-c", &br, &base], true)?;
                        }
                        let pre_head = resolve_commit(&wt, "HEAD");

                        let mut warns = Vec::new();
                        let mut had_overlay = false;
                        if branch_ahead_count_checked(&rp, &base, &br).ok() == Some(0) {
                            write_ro_overlay_marker(&wt, msg_id);
                            eng.inner
                                .worktrees
                                .overlay_working_tree(&rp, &wt, &mut warns);
                            had_overlay = true;
                        }
                        let baseline = worktree_fingerprint(&wt);
                        Ok((wt, slot.port, baseline, had_overlay, pre_head, warns))
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("readonly worktree join error: {e}")))??;

                port = wt_port;
                isolated_readonly_baseline = Some(baseline);
                isolated_readonly_had_overlay = had_overlay;
                isolated_ro_pre_head = pre_head;
                pre_warnings.extend(warns);
                wt_path
            }
        } else if shared_parallel_edit {
            // Direct Git repo under parallel dev: multiple members edit concurrently without
            // racing single-writer pre-turn snapshots.
            repo_path.clone()
        } else {
            // Direct mode: cwd is always the bound repository path.
            let rp = repo_path.clone();
            let snap_dir = folder_snap_dir.clone();
            let rcfg = repo_cfg.clone();
            direct_snap_dir = Some(snap_dir.clone());
            // Pre-turn backups are taken for BOTH write and read-only turns so an unexpected
            // read-only mutation can be reverted precisely without touching the user's own edits.
            let pre_turn =
                tokio::task::spawn_blocking(move || snapshot_direct_repo_pre(&rp, &snap_dir, &rcfg))
                    .await
                    .map_err(|e| ParleyError::Git(format!("direct snapshot join error: {e}")))??;

            direct_baseline = pre_turn.baseline;
            direct_pre_tracked = pre_turn.tracked;
            direct_pre_backups = pre_turn.backups;
            direct_pre_head = pre_turn.head;
            direct_pre_refs = pre_turn.refs;
            direct_pre_branch = pre_turn.branch;
            pre_warnings.extend(pre_turn.warnings);
            repo_path.clone()
        };

        if mode == RoomTurnMode::Write && !without_backup.is_empty() {
            let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
            let total: u64 = without_backup.iter().map(|(_, len)| len).sum();
            let mut detail: Vec<String> = without_backup
                .iter()
                .take(20)
                .map(|(rel, len)| format!("{rel}（{:.1} MB）", mib(*len)))
                .collect();
            if without_backup.len() > 20 {
                detail.push(format!("……还有 {} 个", without_backup.len() - 20));
            }
            detail.push(
                "上限在 .parley.toml 里调：backup_max_file_mb、backup_max_total_mb。".to_string(),
            );
            self.push_info_step(
                room_id,
                msg_id,
                vendor,
                &step_counter,
                &format!(
                    "{} 个文件没有改前备份（共 {:.1} MB），改到它们的话无法一键撤回",
                    without_backup.len(),
                    mib(total)
                ),
                &detail.join("\n"),
            );
        }

        let mut isolated_ro_cleaned = false;
        let mut keep_direct_snap = false;

        let outcome: Result<RoomMessageRecord> = async {
            if let Some(gate) = pre.snapshot_gate.take() {
                gate.arrive_and_wait(&cancel_flag, Duration::from_secs(5)).await;
                if cancel_flag.load(Ordering::SeqCst) {
                    return Err(ParleyError::Cancelled("Cancelled".to_string()));
                }
            }
            // --- Native session lifecycle: cold reset, Agy auto-rollover, pending compaction handoffs ---
            let spill_dir = cfg.spills_dir().join(room_id);
            // Surface untrusted `.parley.toml` warnings on Write turns, and also on Read-only turns
            // when `review_extra_allowed_cmds`, a `.parley.toml` parse error, or a corrupted local
            // override affected the turn.
            if let Some(w) = untrusted_cfg_warning.as_ref() {
                let surface_on_ro = mode == RoomTurnMode::Readonly && {
                    let t = repo_config_trust(&cfg, &repo_path);
                    !t.review_extra_allowed_cmds.is_empty()
                        || t.parse_error.is_some()
                        || t.has_local_override
                };
                if mode == RoomTurnMode::Write || surface_on_ro {
                    pre_warnings.push(w.clone());
                    self.push_info_step(
                        room_id,
                        msg_id,
                        vendor,
                        &step_counter,
                        "Repo commands not trusted",
                        w,
                    );
                }
            }
            let mut member = member;
            let mut handoff_reason: Option<HandoffReason> = None;
            let mut rollover_info: Option<(String, u64, &'static str)> = None;
            let mut recovered_from: Option<String> = None;

            let target_cwd_str = normalize_path(&target_cwd).to_string_lossy().to_string();
            let prev_cwd_norm = if member.session_cwd.is_empty() {
                String::new()
            } else {
                normalize_path(Path::new(&member.session_cwd))
                    .to_string_lossy()
                    .to_string()
            };
            let cwd_changed = !member.native_session_id.is_empty()
                && !prev_cwd_norm.is_empty()
                && prev_cwd_norm != target_cwd_str;

            if cwd_changed {
                // Workspace switched (e.g. Isolated <-> Direct): retire the old session in background.
                let runner_cleanup = self.inner.runners[&vendor].clone();
                let old_sid = member.native_session_id.clone();
                let old_cwd = PathBuf::from(&member.session_cwd);
                tokio::task::spawn_blocking(move || {
                    let _ = runner_cleanup.cleanup_session(&old_sid, Some(&old_cwd));
                });
                self.inner.storage.clear_room_member_session(room_id, vendor)?;
                clear_member_session_local(&mut member);
                handoff_reason = Some(HandoffReason::ColdResetModeSwitch);
            }

            if vendor == Vendor::Claude && !member.native_session_id.is_empty() {
                let threshold = cfg.claude_autocompact_tokens;
                if member_idle_minutes(&member, chrono::Utc::now())
                    .is_some_and(|mins| mins >= CLAUDE_IDLE_COMPACT_FROM_MIN)
                    || (threshold > 0 && member.last_turn_context_tokens >= threshold)
                {
                    self.sync_claude_member_native_compact_boundary(
                        room_id,
                        &cfg,
                        &target_cwd,
                        &mut member,
                    );
                }
            }

            if !member.native_session_id.is_empty() {
                let threshold = match vendor {
                    Vendor::Agy => agy_rollover_threshold(&cfg),
                    Vendor::Claude => cfg.claude_autocompact_tokens,
                    Vendor::Codex => 0,
                };
                if threshold > 0 && member.last_turn_context_tokens >= threshold {
                    let old_sid = member.native_session_id.clone();
                    let old_ctx = member.last_turn_context_tokens;
                    let _ = self
                        .cleanup_native_session(vendor, &old_sid, &member.session_cwd)
                        .await;
                    self.inner.storage.clear_room_member_session(room_id, vendor)?;
                    clear_member_session_local(&mut member);
                    handoff_reason = Some(if vendor == Vendor::Agy {
                        HandoffReason::AgyAutoRollover
                    } else {
                        HandoffReason::ManualCompact
                    });
                    self.push_info_step(
                        room_id,
                        msg_id,
                        vendor,
                        &step_counter,
                        "Context rollover",
                        &format!(
                            "{} context reached {old_ctx} tokens (threshold {threshold}); continued in a fresh session with a budgeted room handoff.",
                            vendor.display_name()
                        ),
                    );
                    crate::usage_log::append_usage_event(
                        &cfg,
                        "rollover",
                        json!({
                            "room_id": room_id,
                            "msg_id": msg_id,
                            "vendor": vendor.as_str(),
                            "reason": "threshold",
                            "context_before": old_ctx,
                            "threshold": threshold,
                        }),
                    );
                    rollover_info = Some((old_sid, old_ctx, "threshold"));
                }
            }

            if member.native_session_id.is_empty() && handoff_reason.is_none() {
                handoff_reason = ctrl.take_pending_handoff(vendor);
            }

            let effective_last_seen_seq = retry_since_display_seq
                .map(|r| r.min(member.last_seen_display_seq))
                .unwrap_or(member.last_seen_display_seq);

            // Refresh `effective_ceiling_seq` at actual lock-acquired read time (for non-retry turns)
            // so a queued turn never misses a late-finishing peer reply whose `display_seq` landed
            // after the triggering user message, while stopping strictly before any newer user
            // message or blind same-batch parallel sibling.
            let effective_ceiling_seq = if retry_since_display_seq.is_some() {
                ceiling_display_seq
            } else {
                self.inner
                    .storage
                    .refresh_turn_ceiling_display_seq(room_id, ceiling_display_seq, stop_at_msg_ids)
                    .unwrap_or(ceiling_display_seq)
            };

            // Room history up to the ceiling: incremental delta source, reply-to diff lookup, and
            // recovery handoff source (Parley's own SQLite transcript is the source of truth).
            // Respect the latest `/clear` context divider matching this vendor so pre-clear clutter
            // is never re-injected into fresh sessions.
            let mut all_prior = slice_after_context_clear(
                self.inner
                    .storage
                    .list_room_delta_messages(room_id, 0, effective_ceiling_seq)?,
                Some(vendor),
            );
            let mut watermark_ceiling_seq = effective_ceiling_seq;
            if let Some(origin_seq) = serial_origin_seq {
                // Exclude concurrent unrelated newer user messages (and their replies) that arrived
                // after this serial batch's triggering turn while Leg 1 was running, without losing
                // them from this member's future watermark.
                let mut excluded_ids: HashSet<i64> = HashSet::new();
                let mut first_excluded_seq: Option<i64> = None;
                for m in &all_prior {
                    let mseq = m.display_seq.unwrap_or(m.msg_id);
                    if mseq <= origin_seq {
                        continue;
                    }
                    let is_newer_user_turn = m.sender == RoomSender::User
                        || m.reply_to_msg_id
                            .is_some_and(|pid| excluded_ids.contains(&pid));
                    if is_newer_user_turn {
                        excluded_ids.insert(m.msg_id);
                        first_excluded_seq =
                            Some(first_excluded_seq.map_or(mseq, |prev| prev.min(mseq)));
                    }
                }
                if !excluded_ids.is_empty() {
                    all_prior.retain(|m| !excluded_ids.contains(&m.msg_id));
                    if let Some(first_ex) = first_excluded_seq {
                        watermark_ceiling_seq =
                            watermark_ceiling_seq.min(first_ex.saturating_sub(1));
                    }
                }
            }
            let diff_scan_after = if member.native_session_id.is_empty() {
                0
            } else {
                effective_last_seen_seq
            };
            let referenced_diff = self.materialize_referenced_diffs(
                room_id,
                &room_data_dir,
                &mut all_prior,
                diff_scan_after,
            );

            // Live streaming state for deduplicating token deltas vs final assistant blocks + persisting steps.
            struct ActiveThinkingStep {
                step: RoomStepRecord,
                text: String,
                last_db_flush: Instant,
            }
            let saw_delta = Arc::new(AtomicBool::new(false));
            let streamed_buf = Arc::new(Mutex::new(String::new()));
            ctrl.attach_turn_stream_buf(msg_id, streamed_buf.clone());
            let active_thinking: Arc<Mutex<Option<ActiveThinkingStep>>> =
                Arc::new(Mutex::new(None));
            let in_flight_steps: Arc<Mutex<HashMap<String, RoomStepRecord>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let agy_cp_tracker: Arc<Mutex<crate::runners::agy::AgyCheckpointTracker>> =
                Arc::new(Mutex::new(Default::default()));
            let agy_checkpoints: Arc<Mutex<Vec<crate::runners::agy::AgyCheckpointCompaction>>> =
                Arc::new(Mutex::new(Vec::new()));

            let events_cb = self.inner.events.clone();
            let storage_cb = self.inner.storage.clone();
            let rid_cb = room_id.to_string();
            let saw_delta_cb = saw_delta.clone();
            let streamed_buf_cb = streamed_buf.clone();
            let step_counter_cb = step_counter.clone();
            let active_thinking_cb = active_thinking.clone();
            let in_flight_steps_cb = in_flight_steps.clone();
            // Streamed drafts that became narration: (step id, whole text).
            let promoted_drafts: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
            let promoted_drafts_cb = promoted_drafts.clone();
            let agy_cp_tracker_cb = agy_cp_tracker.clone();
            let agy_checkpoints_cb = agy_checkpoints.clone();
            let subagents = Arc::new(Mutex::new(SubagentBoard::new(
                self.inner.storage.clone(),
                self.inner.events.clone(),
                room_id,
                msg_id,
                vendor,
                step_counter.clone(),
                &room_data_dir,
            )));
            let subagents_cb = subagents.clone();
            // Subagents write to their own transcripts while the member itself may be silent.
            let _subagent_watch = SubagentWatch { board: subagents.clone(), poll: tokio::spawn({
                let board = subagents.clone();
                async move {
                    loop {
                        tokio::time::sleep(Duration::from_millis(1_500)).await;
                        let board = board.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let mut board = board.lock().expect("subagent board");
                            if !board.is_empty() {
                                board.poll();
                            }
                        })
                        .await;
                    }
                }
            }) };

            let on_line: Arc<dyn Fn(usize, &str) + Send + Sync> =
                Arc::new(move |_line_no, raw_line| {
                    if vendor == Vendor::Agy {
                        if let Some(comp) = agy_cp_tracker_cb
                            .lock()
                            .expect("agy_cp_tracker lock")
                            .observe_line(raw_line)
                        {
                            agy_checkpoints_cb
                                .lock()
                                .expect("agy_checkpoints lock")
                                .push(comp);
                        }
                    }
                    let flush_active_thinking =
                        |slot: &Arc<Mutex<Option<ActiveThinkingStep>>>,
                         storage: &crate::storage::Storage,
                         events: &crate::events::EventBus| {
                            let mut guard = slot.lock().expect("active_thinking lock");
                            if let Some(mut active) = guard.take() {
                                let preview = thinking_preview(&active.text, MAX_THINKING_CHARS);
                                if preview != active.step.detail {
                                    let _ = storage.update_room_step_detail(active.step.id, &preview);
                                    active.step.detail = preview;
                                    events.emit_ephemeral(
                                        "room.message.step",
                                        json!({
                                            "room_id": rid_cb,
                                            "msg_id": msg_id,
                                            "vendor": vendor.as_str(),
                                            "step": active.step,
                                        }),
                                        &rid_cb,
                                    );
                                }
                            }
                        };

                    let promote_streamed_to_narration = || {
                        let draft = {
                            let mut buf = streamed_buf_cb.lock().expect("streamed_buf lock");
                            if buf.trim().is_empty() {
                                return;
                            }
                            std::mem::take(&mut *buf)
                        };
                        let narration = narration_preview(&draft, MAX_NARRATION_CHARS);
                        if !narration.is_empty() {
                            let step_no =
                                (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                            if let Ok(step) = storage_cb.append_room_step(
                                msg_id,
                                step_no,
                                "narration",
                                "Narration",
                                &narration,
                            ) {
                                promoted_drafts_cb
                                    .lock()
                                    .expect("promoted_drafts lock")
                                    .push((step.id, draft));
                                events_cb.emit_ephemeral(
                                    "room.message.step",
                                    json!({
                                        "room_id": rid_cb,
                                        "msg_id": msg_id,
                                        "vendor": vendor.as_str(),
                                        "step": step,
                                    }),
                                    &rid_cb,
                                );
                            }
                        }
                        events_cb.emit_ephemeral(
                            "room.message.delta",
                            json!({
                                "room_id": rid_cb,
                                "msg_id": msg_id,
                                "vendor": vendor.as_str(),
                                "text_delta": "",
                                "reset": true,
                            }),
                            &rid_cb,
                        );
                    };

                    let step_progress_key = room_stream_step_key(vendor, raw_line);
                    let chunks = parse_room_stream_line(vendor, raw_line);
                    for chunk in chunks {
                        match chunk {
                            RoomStreamChunk::ThinkingDelta(delta) => {
                                promote_streamed_to_narration();
                                let mut guard =
                                    active_thinking_cb.lock().expect("active_thinking lock");
                                if let Some(active) = guard.as_mut() {
                                    let mut separated_block = false;
                                    if !active.text.is_empty() && !delta.is_empty() {
                                        if active.text.ends_with('\n') || delta.starts_with('\n') {
                                            separated_block = true;
                                        } else if !active.text.ends_with(char::is_whitespace)
                                            && !delta.starts_with(char::is_whitespace)
                                            && (active.text.ends_with([
                                                '.', '。', '!', '！', '?', '？', ':', '：', ';', '；',
                                            ]) || delta.chars().count() >= 12)
                                        {
                                            active.text.push('\n');
                                            separated_block = true;
                                        }
                                    }
                                    active.text.push_str(&delta);
                                    if active.text.len() > 128 * 1024 {
                                        let keep_from = active.text.len() - 96 * 1024;
                                        let cut = active
                                            .text
                                            .char_indices()
                                            .find(|(idx, _)| *idx >= keep_from)
                                            .map(|(idx, _)| idx)
                                            .unwrap_or(0);
                                        active.text.drain(..cut);
                                    }
                                    if (separated_block && !delta.trim().is_empty())
                                        || active.last_db_flush.elapsed()
                                            >= Duration::from_millis(400)
                                    {
                                        let preview = thinking_preview(&active.text, MAX_THINKING_CHARS);
                                        if preview != active.step.detail {
                                            let _ = storage_cb
                                                .update_room_step_detail(active.step.id, &preview);
                                            active.step.detail = preview;
                                            events_cb.emit_ephemeral(
                                                "room.message.step",
                                                json!({
                                                    "room_id": rid_cb,
                                                    "msg_id": msg_id,
                                                    "vendor": vendor.as_str(),
                                                    "step": active.step,
                                                }),
                                                &rid_cb,
                                            );
                                        }
                                        active.last_db_flush = Instant::now();
                                    }
                                } else if !delta.trim().is_empty() {
                                    let step_no =
                                        (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                                    let preview = thinking_preview(&delta, MAX_THINKING_CHARS);
                                    if let Ok(step) = storage_cb.append_room_step(
                                        msg_id,
                                        step_no,
                                        "thinking",
                                        "Thinking",
                                        &preview,
                                    ) {
                                        events_cb.emit_ephemeral(
                                            "room.message.step",
                                            json!({
                                                "room_id": rid_cb,
                                                "msg_id": msg_id,
                                                "vendor": vendor.as_str(),
                                                "step": step,
                                            }),
                                            &rid_cb,
                                        );
                                        *guard = Some(ActiveThinkingStep {
                                            step,
                                            text: delta,
                                            last_db_flush: Instant::now(),
                                        });
                                    }
                                }
                            }
                            RoomStreamChunk::Narration(text) => {
                                flush_active_thinking(&active_thinking_cb, &storage_cb, &events_cb);
                                let narration = narration_preview(&text, MAX_NARRATION_CHARS);
                                if !narration.is_empty() {
                                    // Avoid duplicating if the same text was already buffered via deltas.
                                    let cleared_dup = {
                                        let mut buf =
                                            streamed_buf_cb.lock().expect("streamed_buf lock");
                                        if buf.trim() == narration {
                                            buf.clear();
                                            true
                                        } else {
                                            false
                                        }
                                    };
                                    if cleared_dup {
                                        events_cb.emit_ephemeral(
                                            "room.message.delta",
                                            json!({
                                                "room_id": rid_cb,
                                                "msg_id": msg_id,
                                                "vendor": vendor.as_str(),
                                                "text_delta": "",
                                                "reset": true,
                                            }),
                                            &rid_cb,
                                        );
                                    }
                                    let step_no =
                                        (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                                    if let Ok(step) = storage_cb.append_room_step(
                                        msg_id,
                                        step_no,
                                        "narration",
                                        "Narration",
                                        &narration,
                                    ) {
                                        events_cb.emit_ephemeral(
                                            "room.message.step",
                                            json!({
                                                "room_id": rid_cb,
                                                "msg_id": msg_id,
                                                "vendor": vendor.as_str(),
                                                "step": step,
                                            }),
                                            &rid_cb,
                                        );
                                    }
                                }
                            }
                            RoomStreamChunk::TextDelta(delta) => {
                                flush_active_thinking(&active_thinking_cb, &storage_cb, &events_cb);
                                saw_delta_cb.store(true, Ordering::SeqCst);
                                {
                                    let mut buf =
                                        streamed_buf_cb.lock().expect("streamed_buf lock");
                                    buf.push_str(&delta);
                                }
                                events_cb.emit_ephemeral(
                                    "room.message.delta",
                                    json!({
                                        "room_id": rid_cb,
                                        "msg_id": msg_id,
                                        "vendor": vendor.as_str(),
                                        "text_delta": delta,
                                    }),
                                    &rid_cb,
                                );
                            }
                            RoomStreamChunk::AssistantBlockText(block) => {
                                flush_active_thinking(&active_thinking_cb, &storage_cb, &events_cb);
                                if !saw_delta_cb.load(Ordering::SeqCst) {
                                    let sep = {
                                        let mut buf =
                                            streamed_buf_cb.lock().expect("streamed_buf lock");
                                        let prefix = if buf.is_empty() { "" } else { "\n\n" };
                                        buf.push_str(prefix);
                                        buf.push_str(&block);
                                        format!("{prefix}{block}")
                                    };
                                    events_cb.emit_ephemeral(
                                        "room.message.delta",
                                        json!({
                                            "room_id": rid_cb,
                                            "msg_id": msg_id,
                                            "vendor": vendor.as_str(),
                                            "text_delta": sep,
                                        }),
                                        &rid_cb,
                                    );
                                }
                            }
                            RoomStreamChunk::StepProgress {
                                key,
                                kind,
                                label,
                                detail,
                            } => {
                                flush_active_thinking(&active_thinking_cb, &storage_cb, &events_cb);
                                promote_streamed_to_narration();
                                let mut map =
                                    in_flight_steps_cb.lock().expect("in_flight_steps lock");
                                let step_opt = if let Some(existing) = map.get(&key) {
                                    storage_cb
                                        .update_room_step(existing.id, &label, &detail)
                                        .ok()
                                        .flatten()
                                } else {
                                    let step_no =
                                        (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                                    storage_cb
                                        .append_room_step(msg_id, step_no, &kind, &label, &detail)
                                        .ok()
                                };
                                if let Some(step) = step_opt {
                                    map.insert(key, step.clone());
                                    events_cb.emit_ephemeral(
                                        "room.message.step",
                                        json!({
                                            "room_id": rid_cb,
                                            "msg_id": msg_id,
                                            "vendor": vendor.as_str(),
                                            "step": step,
                                        }),
                                        &rid_cb,
                                    );
                                }
                            }
                            RoomStreamChunk::Step {
                                kind,
                                label,
                                detail,
                            } => {
                                flush_active_thinking(&active_thinking_cb, &storage_cb, &events_cb);
                                let existing = step_progress_key.as_ref().and_then(|k| {
                                    in_flight_steps_cb
                                        .lock()
                                        .expect("in_flight_steps lock")
                                        .remove(k)
                                });
                                // A step that was already running only ends here; the text since
                                // then is not about it.
                                if kind != "info" && existing.is_none() {
                                    promote_streamed_to_narration();
                                }
                                let step_opt = if let Some(prev) = existing {
                                    storage_cb
                                        .update_room_step(prev.id, &label, &detail)
                                        .ok()
                                        .flatten()
                                } else {
                                    let step_no =
                                        (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                                    storage_cb
                                        .append_room_step(msg_id, step_no, &kind, &label, &detail)
                                        .ok()
                                };
                                if let Some(step) = step_opt {
                                    events_cb.emit_ephemeral(
                                        "room.message.step",
                                        json!({
                                            "room_id": rid_cb,
                                            "msg_id": msg_id,
                                            "vendor": vendor.as_str(),
                                            "step": step,
                                        }),
                                        &rid_cb,
                                    );
                                }
                            }
                            RoomStreamChunk::SessionId(_) => {}
                            RoomStreamChunk::Subagent { update, fallback } => {
                                // Only the call that starts one follows a piece of narration; news
                                // from a running subagent can arrive in the middle of the answer.
                                if !update.prompt.is_empty() {
                                    promote_streamed_to_narration();
                                }
                                let known = subagents_cb.lock().expect("subagent board").apply(update);
                                let Some((kind, label, detail)) = fallback.filter(|_| !known) else {
                                    continue;
                                };
                                let no = (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                                if let Ok(step) = storage_cb
                                    .append_room_step(msg_id, no, &kind, &label, &detail)
                                {
                                    events_cb.emit_ephemeral(
                                        "room.message.step",
                                        json!({
                                            "room_id": rid_cb,
                                            "msg_id": msg_id,
                                            "vendor": vendor.as_str(),
                                            "step": step,
                                        }),
                                        &rid_cb,
                                    );
                                }
                            }
                        }
                    }
                });

            let timeout = resolve_effective_req_timeout_sec(
                &cfg,
                if is_default_ws { None } else { Some(&repo_path) },
                &repo_cfg,
                untrusted_cfg_warning.as_deref(),
                timeout_sec,
                mode == RoomTurnMode::Write,
            );
            let activity_watch = ActivityWatch {
                process_names: repo_cfg.activity_processes.clone(),
                heartbeat_files: repo_cfg
                    .heartbeat_files
                    .iter()
                    .map(|f| target_cwd.join(f))
                    .collect(),
            };
            let mut workspace_notes: Vec<String> = isolated_dirty_note.iter().cloned().collect();
            if mode == RoomTurnMode::Write && !repo_cfg.readonly_paths.is_empty() {
                workspace_notes.push(format!(
                    "[Workspace note: the user marked these paths read-only: {}. Do not change them; Parley puts them back after the turn.]",
                    repo_cfg.readonly_paths.join(", ")
                ));
            }
            let extra_allowed_cmds = if mode == RoomTurnMode::Write {
                build_write_extra_allowed_cmds(&repo_cfg)
            } else {
                repo_cfg.review_extra_allowed_cmds.clone()
            };

            let custom_prompt =
                Some(room.custom_system_prompt.as_str()).filter(|s| !s.trim().is_empty());
            let claude_epoch = self.claude_config_epoch();

            // Resolve explicit `/skill [args]` invocation (strictly on initial user round
            // Expand an explicitly invoked `/skill` on the triggering user turn (`auto_round == 0`).
            // Ambient `<parley-project-skills>` catalog is built lazily below from `target_cwd`
            // on fresh turns (`!is_resume && !is_default_ws`) for ALL vendors including Claude,
            // so Claude freezes it into `member.frozen_system_prompt` and never mutates it mid-session.
            let trigger_skill_inv = if auto_round == 0 {
                let reply_to = self
                    .inner
                    .storage
                    .get_room_message(msg_id)
                    .ok()
                    .flatten()
                    .and_then(|m| m.reply_to_msg_id);
                let trigger_user_msg = match reply_to {
                    Some(rid) => all_prior
                        .iter()
                        .find(|m| m.msg_id == rid && m.sender == RoomSender::User)
                        .cloned()
                        .or_else(|| {
                            self.inner
                                .storage
                                .get_room_message(rid)
                                .ok()
                                .flatten()
                                .filter(|m| m.sender == RoomSender::User)
                        }),
                    None => all_prior
                        .iter()
                        .rev()
                        .find(|m| {
                            m.sender == RoomSender::User
                                && m.display_seq.unwrap_or(m.msg_id) == ceiling_display_seq
                        })
                        .cloned(),
                };
                trigger_user_msg.as_ref().and_then(|m| {
                    let mut inv = crate::skills::parse_skill_invocation(&m.content_md)?;
                    if inv.arguments.trim().is_empty() && !m.images.is_empty() {
                        if let Some(markers) = format_image_markers(&m.images) {
                            inv.arguments = markers;
                        }
                    }
                    Some(inv)
                })
            } else {
                None
            };
            let skill_repo_root: Option<PathBuf> = if is_default_ws {
                None
            } else {
                Some(repo_path.clone())
            };
            let (expanded_skill, skill_expand_warn) = if let Some(inv) = trigger_skill_inv {
                let registry = self.inner.skill_registry.clone();
                let cfg_for_skill = cfg.clone();
                let repo_for_skill = skill_repo_root.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(desc) = registry.resolve_skill(
                        &cfg_for_skill,
                        &inv.raw_name,
                        repo_for_skill.as_deref(),
                        Some(vendor),
                        false,
                    ) {
                        match crate::skills::expand_skill_prompt(
                            &desc,
                            &inv.arguments,
                            vendor,
                            repo_for_skill.as_deref(),
                        ) {
                            Ok(expanded) => (Some(expanded), None),
                            Err(err) => (
                                None,
                                Some((
                                    format!("Skill /{} unavailable", desc.invoke_name),
                                    err.to_string(),
                                )),
                            ),
                        }
                    } else {
                        (None, None)
                    }
                })
                .await
                .unwrap_or((None, None))
            } else {
                (None, None)
            };

            let (active_skill_invocation, active_skill_extra_read_dirs) =
                if let Some(expanded) = expanded_skill {
                    self.push_room_step(
                        room_id,
                        msg_id,
                        vendor,
                        &step_counter,
                        "skill",
                        &expanded.step_label,
                        &expanded.step_detail,
                    );
                    (Some(expanded.prompt_block), expanded.extra_read_dirs)
                } else {
                    if let Some((warn_label, warn_detail)) = skill_expand_warn {
                        self.push_info_step(
                            room_id,
                            msg_id,
                            vendor,
                            &step_counter,
                            &warn_label,
                            &warn_detail,
                        );
                    }
                    (None, Vec::new())
                };

            // Run the turn; on a resumed turn whose native session vanished (deleted externally,
            // archived) or overflowed, clear ONLY this member and retry ONCE in a fresh session
            // seeded with a budgeted recovery handoff.
            let mut retried = false;
            let mut cached_project_skills_catalog: Option<Option<String>> = None;
            let (t_res, next_fingerprint, effective_system_prompt): (
                TurnResult,
                RoomStateFingerprint,
                String,
            ) = loop {
                let is_resume = !member.native_session_id.is_empty();
                let turn_project_skills_catalog = if !is_resume && !is_default_ws {
                    if cached_project_skills_catalog.is_none() {
                        let registry = self.inner.skill_registry.clone();
                        let cwd_for_catalog = target_cwd.clone();
                        let built_cat = tokio::task::spawn_blocking(move || {
                            registry.build_project_skills_catalog_for_repo(&cwd_for_catalog)
                        })
                        .await
                        .ok()
                        .flatten();
                        cached_project_skills_catalog = Some(built_cat);
                    }
                    cached_project_skills_catalog.clone().flatten()
                } else {
                    None
                };
                // Unified invariant: a fresh native session joining a room that already has history
                // always receives a budgeted recovery handoff (covers recovery, rollover, compaction,
                // reset, and unarchive -> send).
                let effective_reason = if is_resume {
                    None
                } else {
                    handoff_reason.or(if all_prior.len() > 1 {
                        Some(HandoffReason::SessionRecovered)
                    } else {
                        None
                    })
                };
                let latest_diff = if effective_reason.is_some() {
                    referenced_diff.clone().or_else(|| {
                        self.latest_room_diff(&room, &repo_path, &branch_name, &all_prior)
                    })
                } else {
                    None
                };
                let unseen: Vec<RoomMessageRecord> = if is_resume {
                    all_prior
                        .iter()
                        .filter(|m| {
                            m.display_seq.unwrap_or(m.msg_id) > effective_last_seen_seq
                                && m.sender != RoomSender::Vendor(vendor)
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let active_image_candidates: Vec<&RoomMessageRecord> = if is_resume {
                    unseen
                        .iter()
                        .filter(|m| m.sender == RoomSender::User && !m.images.is_empty())
                        .collect()
                } else if effective_reason.is_none() {
                    all_prior
                        .iter()
                        .filter(|m| m.sender == RoomSender::User && !m.images.is_empty())
                        .collect()
                } else {
                    // Collect ALL unseen user image messages (`display_seq > effective_last_seen_seq`)
                    // so quota-pause / auto-relay resumes, cross-vendor handoffs, and multi-image
                    // bursts never drop earlier unseen images behind a newer text-only message.
                    let mut unseen_user_imgs: Vec<&RoomMessageRecord> = all_prior
                        .iter()
                        .filter(|m| {
                            m.sender == RoomSender::User
                                && !m.images.is_empty()
                                && m.display_seq.unwrap_or(m.msg_id) > effective_last_seen_seq
                        })
                        .collect();
                    if unseen_user_imgs.is_empty() {
                        if let Some(latest_user) = all_prior
                            .iter()
                            .rev()
                            .find(|m| m.sender == RoomSender::User)
                            .filter(|m| {
                                !m.images.is_empty()
                                    && (m.display_seq.unwrap_or(m.msg_id) == effective_ceiling_seq
                                        || auto_round == 0)
                            })
                        {
                            unseen_user_imgs.push(latest_user);
                        }
                    }
                    unseen_user_imgs
                };

                // P1 #3: If peer messages finished `Done` AFTER the arbiter drafted `arbiter_focus_note`
                // (e.g. queued turn unblocked after a peer finished, or `SequentialDev` Leg 2 after
                // Leg 1 finished), annotate the note so the agent incorporates newer peer handoffs
                // instead of treating the pre-baked focus note as a rigid exclusive ceiling.
                let effective_focus_note_owned: Option<String> =
                    arbiter_focus_note.map(|raw_note| {
                        let clean = raw_note.trim();
                        if clean.is_empty() {
                            return String::new();
                        }
                        if let Some(routed_seq) = routed_done_max_seq {
                            let newer_peers: Vec<String> = all_prior
                                .iter()
                                .filter(|m| {
                                    m.display_seq.unwrap_or(m.msg_id) > routed_seq
                                        && m.status == RoomMessageStatus::Done
                                        && m.sender.as_vendor().is_some_and(|v| v != vendor)
                                })
                                .filter_map(|m| {
                                    m.sender
                                        .as_vendor()
                                        .map(|v| format!("{} #{}", v.display_name(), m.msg_id))
                                })
                                .collect();
                            if !newer_peers.is_empty() {
                                return format!(
                                    "{clean}\n[Updated context: {} completed AFTER this routing note was drafted. Treat the original focus note as an initial scope hint rather than an exclusive boundary — read and incorporate any newer peer deliverables, changes, or handoff requests above.]",
                                    newer_peers.join(", ")
                                );
                            }
                        }
                        clean.to_string()
                    });
                let effective_focus_note_ref = effective_focus_note_owned
                    .as_deref()
                    .filter(|s| !s.is_empty());

                let mut active_images: Vec<(i64, String)> = Vec::new();
                let mut active_image_paths: Vec<PathBuf> = Vec::new();
                let mut seen_img_paths: HashSet<PathBuf> = HashSet::new();
                for m in active_image_candidates {
                    for img in &m.images {
                        if active_image_paths.len() >= MAX_ACTIVE_TURN_IMAGES {
                            break;
                        }
                        if let Some(abs) = resolve_room_image_path(&room_data_dir, img) {
                            if seen_img_paths.insert(abs.clone()) {
                                active_image_paths.push(abs);
                                active_images.push((m.msg_id, img.id.clone()));
                            }
                        }
                    }
                }

                let prev_fp = RoomStateFingerprint::from_json(&member.last_state_fingerprint);
                let mut prompt_room = room.clone();
                if let Some(cm) = effective_collab_mode {
                    prompt_room.collab_mode = cm;
                }
                let built = build_room_turn_prompt_v2(&RoomTurnPromptV2Input {
                    room: &prompt_room,
                    vendor,
                    enabled_members: &enabled_members,
                    branch_name: &branch_name,
                    mode,
                    auto_round,
                    is_resume,
                    custom_system_prompt: custom_prompt,
                    // All runners deliver `system_prompt` natively (Claude `--append-system-prompt`,
                    // Codex turn-1 `developer_instructions`, Agy turn-1 prepend).
                    inject_protocol_via_system_channel: true,
                    prev_state_fingerprint: prev_fp.as_ref(),
                    handoff_reason: effective_reason,
                    all_messages: &all_prior,
                    unseen_messages: &unseen,
                    latest_diff: latest_diff.as_deref(),
                    spill_dir: Some(spill_dir.as_path()),
                    focus_files,
                    arbiter_focus_note: effective_focus_note_ref,
                    room_data_dir: Some(room_data_dir.as_path()),
                    active_images: &active_images,
                    active_skill_invocation: active_skill_invocation.clone(),
                    project_skills_catalog: turn_project_skills_catalog.clone(),
                });
                // Freeze L1 system prompt per native session so `--append-system-prompt` stays
                // byte-identical across resumed turns and `/compact` even if room metadata,
                // members, or repo skills change mid-session.
                let effective_system_prompt =
                    if is_resume && !member.frozen_system_prompt.is_empty() {
                        member.frozen_system_prompt.clone()
                    } else if vendor == Vendor::Claude {
                        match turn_project_skills_catalog
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(cat)
                                if !built.system_protocol.contains("<parley-project-skills>") =>
                            {
                                format!("{}\n\n{cat}", built.system_protocol)
                            }
                            _ => built.system_protocol,
                        }
                    } else {
                        built.system_protocol
                    };

                let t_req = TurnRequest {
                    job_id: format!("{room_id}_m{msg_id}"),
                    turn_no: msg_id,
                    kind: if mode == RoomTurnMode::Write {
                        JobKind::Delegate
                    } else {
                        JobKind::Consult
                    },
                    vendor,
                    cwd: target_cwd.clone(),
                    prompt: if workspace_notes.is_empty() {
                        built.user_prompt
                    } else {
                        format!("{}\n\n{}", built.user_prompt, workspace_notes.join("\n\n"))
                    },
                    log_path: log_path.clone(),
                    port,
                    timeout_sec: timeout,
                    session_id: member.native_session_id.clone(),
                    ephemeral: false,
                    readonly: mode == RoomTurnMode::Readonly,
                    // Natural Markdown group chat — never force rigid JSON schemas.
                    schema: None,
                    model: model.clone(),
                    effort: effort.clone(),
                    extra_allowed_cmds: extra_allowed_cmds.clone(),
                    skip_git_repo_check: is_plain_folder,
                    stream_partial_text: true,
                    // Room turns always keep the native tools, MCP and skills, folder or not:
                    // a room without a folder is still asked to read files anywhere on disk,
                    // exactly like a native Claude Code / Antigravity session. Read-only turns
                    // are held by the read-only guard (and the pure-chat baseline cleanup).
                    disable_all_tools: false,
                    system_prompt: Some(effective_system_prompt.clone()),
                    ephemeral_session: false,
                    image_paths: active_image_paths,
                    add_dirs: {
                        let mut dirs = vec![attachments_dir.clone()];
                        if vendor == Vendor::Agy {
                            dirs.extend(active_skill_extra_read_dirs.iter().cloned());
                        }
                        dirs
                    },
                    extra_headless_read_dirs: active_skill_extra_read_dirs.clone(),
                    activity: activity_watch.clone(),
                    cancel: Some(cancel_flag.clone()),
                    on_stdout_line: Some(on_line.clone()),
                };

                let runner = self.inner.runners[&vendor].clone();
                let ask_again = (vendor == Vendor::Agy).then(|| (runner.clone(), t_req.clone()));
                // Move the shared worker permit into `spawn_blocking` so an aborted async task
                // cannot release the permit before the CLI exits, and return it to the loop
                // so any 1-shot in-turn retry keeps the permit without re-acquiring under workspace locks.
                let permit_for_blocking = restricted_permit.take();
                let run_outcome = tokio::task::spawn_blocking(move || {
                    let _permit_guard = permit_for_blocking;
                    let res = runner.run_turn(&t_req);
                    (res, _permit_guard)
                })
                .await;

                // Always flush any trailing coalesced thinking step, even when the runner errors.
                if let Some(mut active) = active_thinking.lock().expect("active_thinking lock").take()
                {
                    let preview = thinking_preview(&active.text, MAX_THINKING_CHARS);
                    if preview != active.step.detail {
                        let _ = self
                            .inner
                            .storage
                            .update_room_step_detail(active.step.id, &preview);
                        active.step.detail = preview;
                        self.inner.events.emit_ephemeral(
                            "room.message.step",
                            json!({
                                "room_id": room_id,
                                "msg_id": msg_id,
                                "vendor": vendor.as_str(),
                                "step": active.step,
                            }),
                            room_id,
                        );
                    }
                }

                let (run_res, returned_permit) = run_outcome
                    .map_err(|e| ParleyError::Runner(format!("room runner join error: {e}")))?;
                restricted_permit = returned_permit;
                let mut res = run_res?;

                // Antigravity sometimes thinks a turn through and ends it with no text at all
                // (2026-12-22: 7,286 thinking tokens, then a line break). The thinking is still in
                // its session, so ask once for the reply itself.
                let wrote_nothing = res.ok
                    && res.raw_text.trim().is_empty()
                    && streamed_buf.lock().expect("streamed_buf lock").trim().is_empty();
                if let Some((runner, mut again)) = ask_again.filter(|_| {
                    wrote_nothing
                        && !res.session_id.is_empty()
                        && !cancel_flag.load(Ordering::SeqCst)
                }) {
                    self.push_info_step(
                        room_id,
                        msg_id,
                        vendor,
                        &step_counter,
                        "没有写出正文，已让它补写",
                        "The reply came back empty; asked once more for the text.",
                    );
                    again.prompt = EMPTY_REPLY_PROMPT.to_string();
                    again.session_id = res.session_id.clone();
                    again.image_paths.clear();
                    again.log_path = room_data_dir.join(format!("msg_{msg_id}_retry_agy.jsonl"));
                    let second = tokio::task::spawn_blocking(move || runner.run_turn(&again))
                        .await
                        .map_err(|e| ParleyError::Runner(format!("room runner join error: {e}")))?;
                    // A second attempt that fails leaves the first, empty result as it was.
                    if let Ok(second) = second {
                        res = merge_second_attempt(res, second);
                    }
                }

                let can_retry = is_resume
                    && !retried
                    && !res.ok
                    && !res.timed_out
                    && !cancel_flag.load(Ordering::SeqCst);
                if can_retry {
                    // The discarded attempt still used quota: log it before retrying in-turn.
                    let log_discarded = |reason: &str, context_before: u64| {
                        crate::usage_log::append_usage_event(
                            &cfg,
                            "room_turn",
                            crate::usage_log::with_fields(
                                crate::usage_log::turn_usage_fields(&res),
                                json!({
                                    "room_id": room_id,
                                    "msg_id": msg_id,
                                    "vendor": vendor.as_str(),
                                    "model": model,
                                    "effort": effort,
                                    "mode": mode,
                                    "auto_round": auto_round,
                                    "status": "retried_in_turn",
                                    "retry_reason": reason,
                                    "resumed_session": true,
                                    "session_id": member.native_session_id,
                                }),
                            ),
                        );
                        crate::usage_log::append_usage_event(
                            &cfg,
                            "rollover",
                            json!({
                                "room_id": room_id,
                                "msg_id": msg_id,
                                "vendor": vendor.as_str(),
                                "reason": reason,
                                "context_before": context_before,
                            }),
                        );
                    };
                    match res.session_error_kind {
                        Some(SessionErrorKind::SessionMissing)
                        | Some(SessionErrorKind::SessionArchived) => {
                            log_discarded("session_missing", member.last_turn_context_tokens);
                            let old_sid = member.native_session_id.clone();
                            self.inner.storage.clear_room_member_session(room_id, vendor)?;
                            clear_member_session_local(&mut member);
                            handoff_reason = Some(HandoffReason::SessionRecovered);
                            recovered_from = Some(old_sid);
                            retried = true;
                            saw_delta.store(false, Ordering::SeqCst);
                            streamed_buf.lock().expect("streamed_buf lock").clear();
                            in_flight_steps.lock().expect("in_flight_steps lock").clear();
                            promoted_drafts.lock().expect("promoted_drafts lock").clear();
                            *agy_cp_tracker.lock().expect("agy_cp_tracker lock") =
                                Default::default();
                            agy_checkpoints.lock().expect("agy_checkpoints lock").clear();
                            self.push_info_step(
                                room_id,
                                msg_id,
                                vendor,
                                &step_counter,
                                "Session recovered",
                                "External session missing; recovered seamlessly into a new native session",
                            );
                            continue;
                        }
                        Some(SessionErrorKind::ContextFull) => {
                            let old_sid = member.native_session_id.clone();
                            let old_ctx = member
                                .last_turn_context_tokens
                                .max(res.last_turn_context_tokens.unwrap_or(0));
                            log_discarded("context_full", old_ctx);
                            let _ = self
                                .cleanup_native_session(vendor, &old_sid, &member.session_cwd)
                                .await;
                            self.inner.storage.clear_room_member_session(room_id, vendor)?;
                            clear_member_session_local(&mut member);
                            handoff_reason = Some(if vendor == Vendor::Agy {
                                HandoffReason::AgyAutoRollover
                            } else {
                                HandoffReason::ManualCompact
                            });
                            rollover_info = Some((old_sid, old_ctx, "context_full"));
                            retried = true;
                            saw_delta.store(false, Ordering::SeqCst);
                            streamed_buf.lock().expect("streamed_buf lock").clear();
                            in_flight_steps.lock().expect("in_flight_steps lock").clear();
                            promoted_drafts.lock().expect("promoted_drafts lock").clear();
                            *agy_cp_tracker.lock().expect("agy_cp_tracker lock") =
                                Default::default();
                            agy_checkpoints.lock().expect("agy_checkpoints lock").clear();
                            self.push_info_step(
                                room_id,
                                msg_id,
                                vendor,
                                &step_counter,
                                "Context rollover",
                                "Native context window was full; continued in a fresh session with a budgeted room handoff",
                            );
                            continue;
                        }
                        _ => {}
                    }
                }
                break (res, built.next_state_fingerprint, effective_system_prompt);
            };
            {
                let board = subagents.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    board.lock().expect("subagent board").finish();
                })
                .await;
            }

            // Release shared Claude/Codex permit immediately after the runner loop finishes,
            // before post-turn git diff/commit/safety/revert operations run.
            let _ = restricted_permit.take();

            let cancelled = cancel_flag.load(Ordering::SeqCst);
            let interrupted = cancelled || t_res.timed_out;

            // Post-turn workspace hygiene, safety scanning, tests, and card attachment building.
            let mut attachment: Option<RoomAttachment> = None;

            // The last member of a parallel batch accounts for the whole batch.
            let mut covers_batch = false;
            if !effective_isolated_git {
                let running = self.tasks_in_folder(&target_cwd);
                if !running.is_empty() {
                    pre_warnings.push(format!(
                        "后台任务「{}」也在这个文件夹里跑，下面的改动可能有它写的。",
                        running.join("」「")
                    ));
                }
            }
            let batch_pre = parallel_ticket.as_mut().and_then(ParallelEditTicket::leave);
            if let Some(mut pre_turn) = batch_pre {
                adopt_batch_snapshot(&mut pre_turn, &folder_snap_dir);
                covers_batch = pre_turn.members > 1;
                direct_snap_dir = Some(pre_turn.snap_dir);
                plain_folder_baseline = pre_turn.plain_baseline;
                direct_baseline = pre_turn.baseline;
                direct_pre_tracked = pre_turn.tracked;
                direct_pre_backups = pre_turn.backups;
                direct_pre_head = pre_turn.head;
                direct_pre_refs = pre_turn.refs;
                direct_pre_branch = pre_turn.branch;
                pre_warnings.extend(pre_turn.warnings);
                if covers_batch {
                    pre_warnings.push(
                        "同时开发：这张卡片包含这一批成员的全部改动，撤回会一起撤。".to_string(),
                    );
                }
            }

            if is_default_ws && mode == RoomTurnMode::Readonly {
                if let Some(before_files) = pure_chat_baseline {
                    // Serialize the short check+revert window per room and only revert files this
                    // turn changed relative to its own snapshot (parallel siblings share the folder).
                    let pure_lock = self.resource_lock(&format!("purechat:{room_id}"));
                    let _pure_guard = pure_lock.lock().await;
                    let ws_c = target_cwd.clone();
                    let touched = tokio::task::spawn_blocking(move || {
                        revert_dir_to_baseline(&ws_c, &before_files)
                    })
                    .await
                    .unwrap_or_default();
                    if !touched.is_empty() {
                        attachment = Some(RoomAttachment {
                            kind: "readonly_violation".to_string(),
                            edit_mode: RoomEditMode::Isolated,
                            changed_files: touched.clone(),
                            reverted: true,
                            warnings: vec![format!(
                                "只读讨论模式下 {} 尝试写入 {} 个文件，已自动清理。",
                                vendor.display_name(),
                                touched.len()
                            )],
                            ..Default::default()
                        });
                    }
                }
            } else if is_plain_folder {
                if let Some(baseline) = plain_folder_baseline {
                    let folder_key = repo_slug(&target_cwd);
                    let _folder_ro_guard = if mode == RoomTurnMode::Readonly {
                        Some(
                            self.resource_lock(&format!("directro:{folder_key}"))
                                .lock_owned()
                                .await,
                        )
                    } else {
                        None
                    };
                    let dir_c = target_cwd.clone();
                    let ro_paths = if mode == RoomTurnMode::Write {
                        repo_cfg.readonly_paths.clone()
                    } else {
                        Vec::new()
                    };
                    let baseline_c = baseline.clone();
                    let backups_c = direct_pre_backups.clone();
                    let copies_dir = room_data_dir.join(format!("msg_{msg_id}_readonly"));
                    let copies_c = copies_dir.clone();
                    let batch_edit = shared_parallel_edit;
                    let (after, undone) = tokio::task::spawn_blocking(move || {
                        let mut after = plain_folder_fingerprint(&dir_c);
                        // A batch snapshot is older than this member's own start.
                        if !batch_edit {
                            reconcile_capped_fingerprint(
                                &dir_c,
                                &baseline_c,
                                &mut after,
                                turn_started_wall,
                                PLAIN_FOLDER_MAX_FILES,
                            );
                        }
                        let undone = undo_direct_readonly_changes(
                            &dir_c,
                            &mut after,
                            &baseline_c,
                            &BTreeSet::new(),
                            &backups_c,
                            &[],
                            &ro_paths,
                            &copies_c,
                        );
                        (after, undone)
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("folder check join error: {e}")))?;
                    if !undone.is_empty() {
                        pre_warnings.push(readonly_undone_warning(&undone, Some(&copies_dir)));
                    }
                    let mut wt_added_or_modified = Vec::new();
                    let mut wt_deleted = Vec::new();
                    for (rel, hash) in &after {
                        if baseline.get(rel) != Some(hash) {
                            wt_added_or_modified.push(rel.clone());
                        }
                    }
                    for rel in baseline.keys() {
                        if !after.contains_key(rel) {
                            wt_deleted.push(rel.clone());
                        }
                    }
                    wt_added_or_modified.sort();
                    wt_deleted.sort();

                    let mut wt_touched = wt_added_or_modified.clone();
                    wt_touched.extend(wt_deleted.iter().cloned());
                    wt_touched.sort();
                    wt_touched.dedup();

                    let empty_tracked: BTreeSet<String> = BTreeSet::new();
                    if mode == RoomTurnMode::Readonly {
                        let reported = direct_ro_reported_since(&folder_key, turn_started_at);
                        wt_touched.retain(|rel| match reported.get(rel) {
                            Some(Some(prev_hash)) => {
                                disk_file_hash_or_missing(&target_cwd.join(rel)).as_deref()
                                    != Some(prev_hash.as_str())
                            }
                            _ => true,
                        });
                        if !wt_touched.is_empty() {
                            let entries = build_direct_revert_entries(
                                &target_cwd,
                                &wt_touched,
                                &baseline,
                                &empty_tracked,
                                &direct_pre_backups,
                            );
                            let log_pairs: Vec<(String, ReportedHash)> = entries
                                .iter()
                                .map(|e| (e.rel.clone(), e.after_hash.clone()))
                                .collect();
                            record_direct_ro_reports(&folder_key, &log_pairs);

                            let scratch = room_data_dir.join(format!("diff_tmp_{msg_id}"));
                            let dir_diff = target_cwd.clone();
                            let entries_c = entries.clone();
                            let raw_diff = tokio::task::spawn_blocking(move || {
                                let d = build_direct_turn_diff(&dir_diff, &entries_c, &scratch);
                                let _ = std::fs::remove_dir_all(&scratch);
                                d
                            })
                            .await
                            .ok()
                            .and_then(|r| r.ok())
                            .unwrap_or_default();
                            let parsed = parse_unified_diff(&raw_diff, 2000);

                            let diff_path_str = if !raw_diff.trim().is_empty() {
                                let diff_path = room_data_dir.join(format!("msg_{msg_id}.diff"));
                                if std::fs::write(&diff_path, raw_diff.as_bytes()).is_ok() {
                                    diff_path.to_string_lossy().to_string()
                                } else {
                                    String::new()
                                }
                            } else {
                                String::new()
                            };
                            let manifest_path =
                                room_data_dir.join(format!("msg_{msg_id}_revert.json"));
                            let has_backup_refs =
                                entries.iter().any(|e| !e.pre_backup_path.is_empty());
                            let manifest = DirectRevertManifest {
                                repo_path: target_cwd_str.clone(),
                                msg_id,
                                entries,
                                ..Default::default()
                            };
                            let manifest_saved = serde_json::to_vec_pretty(&manifest)
                                .ok()
                                .map(|bytes| std::fs::write(&manifest_path, bytes).is_ok())
                                .unwrap_or(false);
                            if manifest_saved && has_backup_refs {
                                keep_direct_snap = true;
                            }
                            let mut warns = pre_warnings.clone();
                            warns.push(format!(
                                "只读讨论期间工作目录里有 {} 个文件变了。可能是 {} 越权写入，也可能是你自己在编辑器里改的，Parley 没有自动撤回。确认是 AI 改的，再点「撤回这些改动」。",
                                wt_touched.len(),
                                vendor.display_name()
                            ));
                            attachment = Some(RoomAttachment {
                                kind: "readonly_violation".to_string(),
                                edit_mode: RoomEditMode::Direct,
                                repo_path: target_cwd_str.clone(),
                                diff_path: diff_path_str,
                                direct_snapshot_path: if manifest_saved {
                                    manifest_path.to_string_lossy().to_string()
                                } else {
                                    String::new()
                                },
                                total_files: parsed.total_files,
                                total_additions: parsed.total_additions,
                                total_deletions: parsed.total_deletions,
                                changed_files: wt_touched,
                                reverted: false,
                                warnings: warns,
                                ..Default::default()
                            });
                        }
                    } else if !wt_touched.is_empty() {
                        let (mut hard_blocks, mut scan_warnings) = scan_direct_paths(
                            &target_cwd,
                            &wt_added_or_modified,
                            &wt_deleted,
                            &repo_cfg,
                            SizeLimit::Warn,
                        );
                        if covers_batch {
                            scan_warnings.extend(batch_findings(&mut hard_blocks));
                        }
                        scan_warnings.extend(pre_warnings);

                        let entries = build_direct_revert_entries(
                            &target_cwd,
                            &wt_touched,
                            &baseline,
                            &empty_tracked,
                            &direct_pre_backups,
                        );
                        scan_warnings.extend(no_backup_warning(&entries));
                        let manifest = DirectRevertManifest {
                            repo_path: target_cwd_str.clone(),
                            msg_id,
                            entries: entries.clone(),
                            ..Default::default()
                        };
                        let scratch = room_data_dir.join(format!("diff_tmp_{msg_id}"));
                        let dir_diff = target_cwd.clone();
                        let entries_c = entries.clone();
                        let raw_diff = tokio::task::spawn_blocking(move || {
                            let d = build_direct_turn_diff(&dir_diff, &entries_c, &scratch);
                            let _ = std::fs::remove_dir_all(&scratch);
                            d
                        })
                        .await
                        .map_err(|e| ParleyError::Git(format!("folder diff join error: {e}")))??;

                        if !hard_blocks.is_empty() {
                            let blocked_path =
                                room_data_dir.join(format!("msg_{msg_id}_blocked.patch"));
                            let saved_blocked = if !raw_diff.is_empty() {
                                std::fs::write(&blocked_path, raw_diff.as_bytes()).is_ok()
                            } else {
                                false
                            };
                            if !manifest.entries.is_empty() {
                                let manifest_c = manifest.clone();
                                let (_, _, rev_warns) = tokio::task::spawn_blocking(move || {
                                    apply_direct_revert_manifest(&manifest_c)
                                })
                                .await
                                .unwrap_or_default();
                                scan_warnings.extend(rev_warns);
                            }
                            attachment = Some(RoomAttachment {
                                kind: "safety_blocked".to_string(),
                                edit_mode: RoomEditMode::Direct,
                                repo_path: target_cwd_str.clone(),
                                changed_files: wt_touched,
                                hard_blocks,
                                warnings: scan_warnings,
                                blocked_patch_path: if saved_blocked {
                                    blocked_path.to_string_lossy().to_string()
                                } else {
                                    String::new()
                                },
                                ..Default::default()
                            });
                        } else {
                            let diff_path_str = if !raw_diff.trim().is_empty() {
                                let diff_path = room_data_dir.join(format!("msg_{msg_id}.diff"));
                                std::fs::write(&diff_path, raw_diff.as_bytes())?;
                                diff_path.to_string_lossy().to_string()
                            } else {
                                String::new()
                            };
                            let manifest_path =
                                room_data_dir.join(format!("msg_{msg_id}_revert.json"));
                            std::fs::write(
                                &manifest_path,
                                serde_json::to_vec_pretty(&manifest)?,
                            )?;
                            if entries.iter().any(|e| !e.pre_backup_path.is_empty()) {
                                keep_direct_snap = true;
                            }
                            let parsed = parse_unified_diff(&raw_diff, 2000);
                            let total_files = if parsed.total_files > 0 {
                                parsed.total_files
                            } else {
                                wt_touched.len()
                            };
                            let mut test_exit_code = None;
                            let mut test_output = String::new();
                            if !repo_cfg.test_cmd.trim().is_empty() && !interrupted {
                                let (code, output) = self
                                    .run_repo_test_cmd(
                                        room_id,
                                        msg_id,
                                        vendor,
                                        &step_counter,
                                        &cfg,
                                        &repo_cfg,
                                        port,
                                        &target_cwd,
                                        &cancel_flag,
                                    )
                                    .await?;
                                test_exit_code = Some(code);
                                test_output = output;
                            }
                            let acceptance = if interrupted {
                                None
                            } else {
                                self.check_acceptance(
                                    room_id,
                                    &repo_cfg.acceptance,
                                    &target_cwd,
                                    turn_started_wall,
                                )
                            };
                            attachment = Some(RoomAttachment {
                                kind: "code_change".to_string(),
                                edit_mode: RoomEditMode::Direct,
                                repo_path: target_cwd_str.clone(),
                                diff_path: diff_path_str,
                                direct_snapshot_path: manifest_path.to_string_lossy().to_string(),
                                total_files,
                                total_additions: parsed.total_additions,
                                total_deletions: parsed.total_deletions,
                                changed_files: wt_touched,
                                warnings: scan_warnings,
                                test_exit_code,
                                test_output,
                                acceptance,
                                ..Default::default()
                            });
                        }
                    } else if !undone.is_empty() {
                        attachment = Some(RoomAttachment {
                            kind: "readonly_violation".to_string(),
                            edit_mode: RoomEditMode::Direct,
                            repo_path: target_cwd_str.clone(),
                            changed_files: undone,
                            reverted: true,
                            warnings: pre_warnings,
                            ..Default::default()
                        });
                    }
                }
            } else if effective_isolated_git && mode == RoomTurnMode::Readonly {
                if let Some(baseline) = isolated_readonly_baseline {
                    let wt_c = target_cwd.clone();
                    let br_c = branch_name.clone();
                    let pre_head_c = isolated_ro_pre_head.clone();
                    let (touched, head_moved) = tokio::task::spawn_blocking(move || {
                        let after = worktree_fingerprint(&wt_c);
                        let mut changed = BTreeSet::new();
                        for (rel, hash) in &after {
                            if baseline.get(rel) != Some(hash) {
                                changed.insert(rel.clone());
                            }
                        }
                        for rel in baseline.keys() {
                            if !after.contains_key(rel) {
                                changed.insert(rel.clone());
                            }
                        }
                        let after_head = resolve_commit(&wt_c, "HEAD");
                        let cur_branch = get_symbolic_branch(&wt_c);
                        let mut head_moved = false;
                        if let Some(ref ph) = pre_head_c {
                            if after_head.as_deref() != Some(ph.as_str())
                                || cur_branch.as_deref() != Some(br_c.as_str())
                            {
                                head_moved = true;
                                if let Some(ref ah) = after_head {
                                    let range = format!("{ph}..{ah}");
                                    if let Ok(diff_names) =
                                        run_git(&wt_c, &["diff", "--name-only", &range], false)
                                    {
                                        if diff_names.exit_code == 0 {
                                            for line in diff_names.stdout.lines() {
                                                let l = line.trim();
                                                if !l.is_empty() {
                                                    changed.insert(l.to_string());
                                                }
                                            }
                                        }
                                    }
                                }
                                // `checkout -f -B` restores `<br_c>` even if the agent deleted it,
                                // detached HEAD, switched branches, or unborned HEAD.
                                let _ = run_git(
                                    &wt_c,
                                    &["checkout", "--quiet", "-f", "-B", &br_c, ph],
                                    false,
                                );
                                let _ = run_git(&wt_c, &["clean", "-fdq"], false);
                            }
                        }
                        if !head_moved && (isolated_readonly_had_overlay || !changed.is_empty()) {
                            let _ = run_git(&wt_c, &["reset", "--hard", "--quiet"], false);
                            let _ = run_git(&wt_c, &["clean", "-fdq"], false);
                        }
                        if isolated_readonly_had_overlay {
                            clear_ro_overlay_marker(&wt_c);
                        }
                        (changed.into_iter().collect::<Vec<_>>(), head_moved)
                    })
                    .await
                    .unwrap_or_default();
                    isolated_ro_cleaned = true;

                    if !touched.is_empty() || head_moved {
                        let mut warns = pre_warnings.clone();
                        if head_moved {
                            warns.push(format!(
                                "只读讨论模式下 {} 尝试创建提交或切换分支，已自动回滚工作树至讨论前状态。",
                                vendor.display_name(),
                            ));
                        } else {
                            warns.push(format!(
                                "只读讨论模式下 {} 修改了 {} 个文件，已自动回滚工作树。",
                                vendor.display_name(),
                                touched.len()
                            ));
                        }
                        attachment = Some(RoomAttachment {
                            kind: "readonly_violation".to_string(),
                            edit_mode: RoomEditMode::Isolated,
                            repo_path: room.repo_path.clone(),
                            base_branch: room.base_branch.clone(),
                            branch_name: branch_name.clone(),
                            changed_files: touched,
                            reverted: true,
                            warnings: warns,
                            ..Default::default()
                        });
                    }
                }
            } else if effective_isolated_git && mode == RoomTurnMode::Write {
                let wt_c = target_cwd.clone();
                let job_tag = format!("{room_id}_m{msg_id}");
                let rcfg = repo_cfg.clone();
                let data_dir_c = room_data_dir.clone();
                let turn_base_c = isolated_turn_base.clone();
                let br_c = branch_name.clone();
                let verdict = tokio::task::spawn_blocking(move || -> Result<SafetyVerdict> {
                    if !turn_base_c.is_empty() {
                        let cur_branch = get_symbolic_branch(&wt_c);
                        let after_head = resolve_commit(&wt_c, "HEAD");
                        if cur_branch.as_deref() != Some(br_c.as_str()) {
                            let reset_ok = run_git(
                                &wt_c,
                                &["checkout", "--quiet", "-f", "-B", &br_c, &turn_base_c],
                                false,
                            )
                            .map(|r| r.exit_code == 0)
                            .unwrap_or(false);
                            let clean_ok = run_git(&wt_c, &["clean", "-fdq"], false)
                                .map(|r| r.exit_code == 0)
                                .unwrap_or(false);
                            return Ok(SafetyVerdict {
                                passed: false,
                                has_changes: false,
                                staged_files: Vec::new(),
                                deleted_files: Vec::new(),
                                commit_sha: String::new(),
                                hard_blocks: vec![format!(
                                    "Unauthorized branch switch detected in isolated worktree (expected `{br_c}`, found `{}`). Worktree reset.",
                                    cur_branch.as_deref().unwrap_or("detached"),
                                )],
                                warnings: Vec::new(),
                                blocked_patch_path: String::new(),
                                worktree_reset_ok: reset_ok && clean_ok,
                            });
                        }
                        match after_head {
                            Some(ah) if ah == turn_base_c => {}
                            Some(ah) if is_ancestor(&wt_c, &turn_base_c, &ah) => {
                                // Agent ran `git commit` directly: soft-reset back to turn_base
                                // so every committed file goes through safety scanning and one
                                // clean per-turn commit.
                                run_git(&wt_c, &["reset", "--soft", &turn_base_c], true)?;
                            }
                            other => {
                                let reset_ok = run_git(
                                    &wt_c,
                                    &["checkout", "--quiet", "-f", "-B", &br_c, &turn_base_c],
                                    false,
                                )
                                .map(|r| r.exit_code == 0)
                                .unwrap_or(false);
                                let clean_ok = run_git(&wt_c, &["clean", "-fdq"], false)
                                    .map(|r| r.exit_code == 0)
                                    .unwrap_or(false);
                                let after_label = other
                                    .as_deref()
                                    .map(|s| &s[..s.len().min(10)])
                                    .unwrap_or("unborn/none");
                                return Ok(SafetyVerdict {
                                    passed: false,
                                    has_changes: false,
                                    staged_files: Vec::new(),
                                    deleted_files: Vec::new(),
                                    commit_sha: String::new(),
                                    hard_blocks: vec![format!(
                                        "Unauthorized git history rewrite detected in isolated worktree (HEAD {} -> {after_label}). Worktree reset.",
                                        &turn_base_c[..turn_base_c.len().min(10)],
                                    )],
                                    warnings: Vec::new(),
                                    blocked_patch_path: String::new(),
                                    worktree_reset_ok: reset_ok && clean_ok,
                                });
                            }
                        }
                    }
                    stage_scan_and_commit(
                        &wt_c,
                        &job_tag,
                        msg_id,
                        vendor.as_str(),
                        interrupted,
                        &rcfg,
                        &[],
                        &data_dir_c,
                    )
                })
                .await
                .map_err(|e| ParleyError::Git(format!("room safety join error: {e}")))??;

                if !verdict.passed {
                    if !verdict.worktree_reset_ok {
                        let _ = self.inner.storage.upsert_slot(
                            &room.repo_path,
                            vendor.as_str(),
                            &target_cwd_str,
                            port,
                            None,
                            Some(true),
                            Some(&format!("{room_id}_m{msg_id}")),
                            Some("Failed to reset worktree after safety block"),
                        );
                    }
                    let blocked_dest = room_data_dir.join(format!("msg_{msg_id}_blocked.patch"));
                    let saved_blocked = if !verdict.blocked_patch_path.is_empty()
                        && Path::new(&verdict.blocked_patch_path).is_file()
                    {
                        std::fs::copy(&verdict.blocked_patch_path, &blocked_dest).is_ok()
                    } else {
                        false
                    };
                    attachment = Some(RoomAttachment {
                        kind: "safety_blocked".to_string(),
                        edit_mode: RoomEditMode::Isolated,
                        repo_path: room.repo_path.clone(),
                        base_branch: room.base_branch.clone(),
                        branch_name: branch_name.clone(),
                        turn_base_sha: isolated_turn_base.clone(),
                        changed_files: verdict.staged_files,
                        hard_blocks: verdict.hard_blocks,
                        warnings: verdict
                            .warnings
                            .into_iter()
                            .chain(pre_warnings.clone())
                            .collect(),
                        blocked_patch_path: if saved_blocked {
                            blocked_dest.to_string_lossy().to_string()
                        } else {
                            String::new()
                        },
                        ..Default::default()
                    });
                } else if verdict.has_changes {
                    let mut test_exit_code = None;
                    let mut test_output = String::new();
                    if !repo_cfg.test_cmd.trim().is_empty() && !interrupted {
                        let (code, output) = self
                            .run_repo_test_cmd(
                                room_id,
                                msg_id,
                                vendor,
                                &step_counter,
                                &cfg,
                                &repo_cfg,
                                port,
                                &target_cwd,
                                &cancel_flag,
                            )
                            .await?;
                        test_exit_code = Some(code);
                        test_output = output;
                    }
                    let acceptance = if interrupted {
                        None
                    } else {
                        self.check_acceptance(
                            room_id,
                            &repo_cfg.acceptance,
                            &target_cwd,
                            turn_started_wall,
                        )
                    };
                    if test_exit_code.is_some() {
                        // Test artifacts must not reach the next turn.
                        let wt = target_cwd.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = run_git(&wt, &["reset", "--hard", "--quiet"], false);
                            let _ = run_git(&wt, &["clean", "-fdq"], false);
                        })
                        .await;
                    }

                    let base = if room.base_branch.is_empty() {
                        get_current_branch(&repo_path)?
                    } else {
                        room.base_branch.clone()
                    };
                    // The member's branch accumulates its unmerged turns: diff THIS turn only
                    // (branch tip before the turn .. this turn's commit), not base...branch.
                    let (from, to) =
                        if !isolated_turn_base.is_empty() && !verdict.commit_sha.is_empty() {
                            (isolated_turn_base.clone(), verdict.commit_sha.clone())
                        } else {
                            (base.clone(), branch_name.clone())
                        };
                    let (raw_diff, _) =
                        self.inner
                            .worktrees
                            .get_diff_text(&repo_path, &from, &to, 500_000);
                    let diff_stat = self.inner.worktrees.get_diff_stat(&repo_path, &from, &to);
                    let parsed = parse_unified_diff(&raw_diff, 2000);
                    let diff_path = room_data_dir.join(format!("msg_{msg_id}.diff"));
                    let _ = std::fs::write(&diff_path, raw_diff.as_bytes());

                    attachment = Some(RoomAttachment {
                        kind: "code_change".to_string(),
                        edit_mode: RoomEditMode::Isolated,
                        repo_path: room.repo_path.clone(),
                        base_branch: base,
                        branch_name: branch_name.clone(),
                        commit_sha: verdict.commit_sha,
                        turn_base_sha: isolated_turn_base.clone(),
                        diff_path: diff_path.to_string_lossy().to_string(),
                        total_files: parsed.total_files,
                        total_additions: parsed.total_additions,
                        total_deletions: parsed.total_deletions,
                        changed_files: verdict.staged_files,
                        diff_stat,
                        warnings: verdict
                            .warnings
                            .into_iter()
                            .chain(pre_warnings.clone())
                            .collect(),
                        test_exit_code,
                        test_output,
                        acceptance,
                        ..Default::default()
                    });
                } else if !verdict.warnings.is_empty() {
                    // Nothing left to commit once the read-only paths were put back.
                    attachment = Some(RoomAttachment {
                        kind: "readonly_violation".to_string(),
                        edit_mode: RoomEditMode::Isolated,
                        repo_path: room.repo_path.clone(),
                        reverted: true,
                        warnings: verdict.warnings,
                        ..Default::default()
                    });
                }
            } else {
                if let Some(baseline) = direct_baseline {
                    // Read-only Direct turns run concurrently under the shared repo read lock:
                    // serialize the post-turn check+revert per repository.
                    let repo_key = repo_slug(&repo_path);
                    let _direct_ro_guard = if mode == RoomTurnMode::Readonly {
                        Some(
                            self.resource_lock(&format!("directro:{repo_key}"))
                                .lock_owned()
                                .await,
                        )
                    } else {
                        None
                    };
                    let rp = repo_path.clone();
                    let pre_head_c = direct_pre_head.clone();
                    let pre_branch_c = direct_pre_branch.clone();
                    let pre_refs_c = direct_pre_refs.refs.clone();
                    let pre_tips_c = direct_pre_refs.tips.clone();
                    let baseline_keys_c: BTreeSet<String> = baseline.keys().cloned().collect();
                    let is_direct_write = mode == RoomTurnMode::Write;
                    // Re-read the live setting at turn end so toggling "report only" while a turn
                    // is running takes effect immediately for that turn.
                    let report_only =
                        is_direct_write
                            && (covers_batch || !self.config_snapshot().direct_auto_undo_commits);
                    let repo_cfg_scan = repo_cfg.clone();
                    let DirectPostTurnGit {
                        mut after,
                        committed_files,
                        scan_committed_files,
                        commit_diff,
                        commit_diff_base,
                        head_moved_sha,
                        direct_head_hard_block,
                        direct_head_warning,
                        kept_commits,
                        post_head_tracked,
                        commit_scan_blocks,
                        extra_warnings,
                        side_ref_moves,
                        became_unborn,
                    } = tokio::task::spawn_blocking(move || {
                        let mut committed_files: Vec<String> = Vec::new();
                        let mut scan_committed_files: Vec<String> = Vec::new();
                        let mut commit_diff = String::new();
                        let mut commit_diff_base: Option<Option<String>> = None;
                        let mut head_moved_sha: Option<String> = None;
                        let mut head_hard_block: Option<String> = None;
                        let mut head_warning: Option<String> = None;
                        let mut kept_commits: Option<KeptTurnCommits> = None;
                        let mut commit_scan_blocks: Vec<String> = Vec::new();
                        let mut extra_warnings: Vec<String> = Vec::new();
                        let mut head_new_commits: Vec<String> = Vec::new();
                        let mut side_ref_moves: Vec<(String, String)> = Vec::new();
                        let mut became_unborn = false;

                        const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
                        let ah = resolve_commit(&rp, "HEAD");
                        let ab = get_symbolic_branch(&rp);
                        let short = |s: &str| s[..s.len().min(10)].to_string();
                        let branch_label = |b: &Option<String>| {
                            b.as_deref()
                                .map(|s| format!("`{s}`"))
                                .unwrap_or_else(|| "detached HEAD".to_string())
                        };
                        let diff_name_only_z = |from: &str, to: &str| -> Vec<String> {
                            run_git(
                                &rp,
                                &["diff", "--name-only", "--no-renames", "-z", from, to],
                                false,
                            )
                            .ok()
                            .filter(|r| r.exit_code == 0)
                            .map(|r| {
                                r.stdout
                                    .split('\0')
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default()
                        };
                        let diff_unified = |from: &str, to: &str| -> String {
                            run_git(
                                &rp,
                                &[
                                    "diff",
                                    "--no-color",
                                    "--binary",
                                    "--no-renames",
                                    from,
                                    to,
                                ],
                                false,
                            )
                            .ok()
                            .filter(|r| r.exit_code == 0)
                            .map(|r| r.stdout)
                            .unwrap_or_default()
                        };

                        if let Some(ref ph) = pre_head_c {
                            if ah.as_deref() != Some(ph.as_str()) || ab != pre_branch_c {
                                if report_only {
                                    match ah {
                                        Some(ref ah_sha)
                                            if ab == pre_branch_c && is_ancestor(&rp, ph, ah_sha) =>
                                        {
                                            let paths = diff_name_only_z(ph, ah_sha);
                                            committed_files = paths.clone();
                                            // Revert undoes the whole range (a fast-forward
                                            // included), but only commits made during the turn
                                            // are the turn's work to scan.
                                            match list_new_commits(
                                                &rp,
                                                ah_sha,
                                                &pre_tips_c,
                                                Some(ph),
                                            ) {
                                                Ok(nc) => {
                                                    head_new_commits = nc.clone();
                                                    if !nc.is_empty() {
                                                        match pre_existing_base(&rp, ah_sha, &nc) {
                                                            Ok(Some(ref b)) if b == ph => {
                                                                scan_committed_files =
                                                                    paths.clone();
                                                            }
                                                            Ok(b_opt) => {
                                                                let base_ref = b_opt
                                                                    .as_deref()
                                                                    .unwrap_or(EMPTY_TREE_SHA);
                                                                scan_committed_files =
                                                                    diff_name_only_z(
                                                                        base_ref, ah_sha,
                                                                    );
                                                            }
                                                            Err(e) => {
                                                                scan_committed_files =
                                                                    paths.clone();
                                                                commit_scan_blocks.push(format!(
                                                                    "无法解析本轮提交基线（安全扫描已拦截）：{e}"
                                                                ));
                                                            }
                                                        }
                                                        match scan_kept_commit_history(
                                                            &rp,
                                                            &nc,
                                                            None,
                                                            &repo_cfg_scan,
                                                        ) {
                                                            Ok(blocks) => {
                                                                commit_scan_blocks.extend(blocks)
                                                            }
                                                            Err(e) => commit_scan_blocks.push(
                                                                format!(
                                                                    "无法扫描本轮新提交（安全扫描已拦截）：{e}"
                                                                ),
                                                            ),
                                                        }
                                                    }
                                                }
                                                Err(e) => {
                                                    scan_committed_files = paths.clone();
                                                    commit_scan_blocks.push(format!(
                                                        "无法列出本轮新提交（安全扫描已拦截）：{e}"
                                                    ));
                                                }
                                            }
                                            kept_commits = Some(KeptTurnCommits {
                                                from: ph.clone(),
                                                to: ah_sha.clone(),
                                                branch: ab.clone().unwrap_or_default(),
                                                paths,
                                            });
                                            head_warning = Some(format!(
                                                "这一轮期间仓库多了新提交（{}..{}）。可能是 AI 自己提交的，也可能是你在别处提交的，Parley 分不出来，所以没有动它。",
                                                short(ph),
                                                short(ah_sha),
                                            ));
                                        }
                                        Some(ref ah_sha) if ah_sha == ph && ab != pre_branch_c => {
                                            head_warning = Some(format!(
                                                "这一轮期间仓库换了分支（{} → {}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会切回原分支，请自己确认。",
                                                branch_label(&pre_branch_c),
                                                branch_label(&ab),
                                            ));
                                        }
                                        Some(ref ah_sha) => {
                                            // Only commits made during the turn: switching to a
                                            // branch that already existed is not a change to
                                            // list, show or scan (its files differ, but nobody
                                            // wrote them now).
                                            match list_new_commits(
                                                &rp,
                                                ah_sha,
                                                &pre_tips_c,
                                                Some(ph),
                                            ) {
                                                Ok(nc) => {
                                                    head_new_commits = nc.clone();
                                                    if !nc.is_empty() {
                                                        let amend_target = if ab == pre_branch_c {
                                                            detect_same_branch_amend(
                                                                &rp, ph, ah_sha, &nc,
                                                            )
                                                        } else {
                                                            None
                                                        };
                                                        let (base_opt, amend_anchor) =
                                                            if let Some(ref amended_sha) =
                                                                amend_target
                                                            {
                                                                (
                                                                    Some(ph.clone()),
                                                                    Some((
                                                                        amended_sha.as_str(),
                                                                        ph.as_str(),
                                                                    )),
                                                                )
                                                            } else {
                                                                match pre_existing_base(
                                                                    &rp, ah_sha, &nc,
                                                                ) {
                                                                    Ok(b) => (b, None),
                                                                    Err(e) => {
                                                                        commit_scan_blocks.push(
                                                                            format!(
                                                                                "无法解析本轮提交基线（安全扫描已拦截）：{e}"
                                                                            ),
                                                                        );
                                                                        (None, None)
                                                                    }
                                                                }
                                                            };
                                                        let base_ref = base_opt
                                                            .as_deref()
                                                            .unwrap_or(EMPTY_TREE_SHA);
                                                        committed_files =
                                                            diff_name_only_z(base_ref, ah_sha);
                                                        scan_committed_files =
                                                            committed_files.clone();
                                                        commit_diff =
                                                            diff_unified(base_ref, ah_sha);
                                                        commit_diff_base = Some(base_opt);
                                                        match scan_kept_commit_history(
                                                            &rp,
                                                            &nc,
                                                            amend_anchor,
                                                            &repo_cfg_scan,
                                                        ) {
                                                            Ok(blocks) => {
                                                                commit_scan_blocks.extend(blocks)
                                                            }
                                                            Err(e) => commit_scan_blocks.push(
                                                                format!(
                                                                    "无法扫描本轮新提交（安全扫描已拦截）：{e}"
                                                                ),
                                                            ),
                                                        }
                                                    }
                                                }
                                                Err(e) => {
                                                    commit_scan_blocks.push(format!(
                                                        "无法列出本轮新提交（安全扫描已拦截）：{e}"
                                                    ));
                                                }
                                            }
                                            let branch_note = if ab != pre_branch_c {
                                                format!(
                                                    "分支 {} → {}，",
                                                    branch_label(&pre_branch_c),
                                                    branch_label(&ab),
                                                )
                                            } else {
                                                String::new()
                                            };
                                            head_warning = Some(format!(
                                                "这一轮期间仓库的分支或提交历史变了（{branch_note}HEAD {} → {}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会碰它，请自己确认。",
                                                short(ph),
                                                short(ah_sha),
                                            ));
                                        }
                                        None => {
                                            became_unborn = true;
                                            head_warning = Some(format!(
                                                "这一轮期间仓库切换到了未初始化的空分支（{} → {}），HEAD 暂无提交。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会碰它，请自己确认。",
                                                branch_label(&pre_branch_c),
                                                branch_label(&ab),
                                            ));
                                        }
                                    }
                                } else if is_direct_write {
                                    if let Some(ref ah_sha) = ah {
                                        let paths = diff_name_only_z(ph, ah_sha);
                                        if ab == pre_branch_c && is_ancestor(&rp, ph, ah_sha) {
                                            if run_git(&rp, &["reset", "--soft", ph], false)
                                                .map(|r| r.exit_code == 0)
                                                .unwrap_or(false)
                                            {
                                                for p in &paths {
                                                    if !baseline_keys_c.contains(p) {
                                                        let _ = run_git(
                                                            &rp,
                                                            &["reset", "-q", "HEAD", "--", p],
                                                            false,
                                                        );
                                                    }
                                                }
                                                head_warning = Some(format!(
                                                    "Direct 模式下 AI 尝试直接执行 git commit（{}..{}），已自动撤销提交并保留为未提交改动以进行安全扫描与一键撤回。",
                                                    short(ph),
                                                    short(ah_sha),
                                                ));
                                            } else {
                                                committed_files = paths.clone();
                                                scan_committed_files = paths;
                                                head_hard_block = Some(format!(
                                                    "Direct 模式下检测到未授权的 git commit（{} -> {}），且无法自动撤销提交。",
                                                    short(ph),
                                                    short(ah_sha),
                                                ));
                                            }
                                        } else {
                                            committed_files = paths.clone();
                                            scan_committed_files = paths;
                                            head_hard_block = Some(format!(
                                                "Direct 模式下检测到未授权的 Git 分支或历史变更（HEAD {} -> {}）。",
                                                short(ph),
                                                short(ah_sha),
                                            ));
                                        }
                                    } else {
                                        became_unborn = true;
                                        head_hard_block = Some(
                                            "Direct 模式下检测到未授权的 Git HEAD 变更。"
                                                .to_string(),
                                        );
                                    }
                                } else {
                                    // Direct Read-only: NEVER auto-reset HEAD (user may have
                                    // committed or switched branches in their own terminal).
                                    // Report only commits newly made during this turn (never
                                    // cross-branch whole diffs from an existing branch).
                                    match ah {
                                        Some(ref ah_sha) if ah_sha == ph && ab != pre_branch_c => {
                                            head_moved_sha = Some(format!(
                                                "branch:{}",
                                                ab.as_deref().unwrap_or("detached")
                                            ));
                                            head_warning = Some(format!(
                                                "只读讨论期间仓库换了分支（{} → {}），Parley 不会自动回滚，请确认是否由你自己操作。",
                                                branch_label(&pre_branch_c),
                                                branch_label(&ab),
                                            ));
                                        }
                                        Some(ref ah_sha) => {
                                            head_moved_sha = Some(ah_sha.clone());
                                            let nc = list_new_commits(
                                                &rp,
                                                ah_sha,
                                                &pre_tips_c,
                                                Some(ph),
                                            )
                                            .unwrap_or_default();
                                            head_new_commits = nc.clone();
                                            if !nc.is_empty() {
                                                let base_opt = if ab == pre_branch_c
                                                    && is_ancestor(&rp, ph, ah_sha)
                                                {
                                                    Some(
                                                        pre_existing_base(&rp, ah_sha, &nc)
                                                            .ok()
                                                            .flatten()
                                                            .unwrap_or_else(|| ph.clone()),
                                                    )
                                                } else if ab == pre_branch_c
                                                    && detect_same_branch_amend(
                                                        &rp, ph, ah_sha, &nc,
                                                    )
                                                    .is_some()
                                                {
                                                    Some(ph.clone())
                                                } else {
                                                    pre_existing_base(&rp, ah_sha, &nc)
                                                        .ok()
                                                        .flatten()
                                                };
                                                let base_ref =
                                                    base_opt.as_deref().unwrap_or(EMPTY_TREE_SHA);
                                                committed_files =
                                                    diff_name_only_z(base_ref, ah_sha);
                                                commit_diff = diff_unified(base_ref, ah_sha);
                                                commit_diff_base = Some(base_opt);
                                            }
                                            let branch_note = if ab != pre_branch_c {
                                                format!(
                                                    "分支 {} → {}，",
                                                    branch_label(&pre_branch_c),
                                                    branch_label(&ab),
                                                )
                                            } else {
                                                String::new()
                                            };
                                            head_warning = Some(format!(
                                                "只读讨论期间仓库状态变了（{branch_note}HEAD {} → {}），Parley 不会自动回滚你的提交或分支，请确认是否由你自己操作。",
                                                short(ph),
                                                short(ah_sha),
                                            ));
                                        }
                                        None => {
                                            became_unborn = true;
                                            head_moved_sha = Some(format!(
                                                "unborn:{}",
                                                ab.as_deref().unwrap_or("detached")
                                            ));
                                            head_warning = Some(format!(
                                                "只读讨论期间仓库切换到了未初始化的空分支（{} → {}），Parley 不会自动回滚。",
                                                branch_label(&pre_branch_c),
                                                branch_label(&ab),
                                            ));
                                        }
                                    }
                                }
                            }
                        } else if let Some(ref ah_sha) = ah {
                            // Started on an unborn/orphan branch (`pre_head == None`) and now on
                            // a commit: either a genuine first commit OR a switch to an existing
                            // branch (when the repo already had other refs in `pre_tips_c`).
                            if report_only {
                                match list_new_commits(&rp, ah_sha, &pre_tips_c, None) {
                                    Ok(nc) => {
                                        head_new_commits = nc.clone();
                                        if nc.is_empty() {
                                            head_warning = Some(format!(
                                                "这一轮期间仓库换了分支（{} → {}，HEAD → {}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会碰它，请自己确认。",
                                                branch_label(&pre_branch_c),
                                                branch_label(&ab),
                                                short(ah_sha),
                                            ));
                                        } else {
                                            let base_opt = match pre_existing_base(&rp, ah_sha, &nc)
                                            {
                                                Ok(b) => b,
                                                Err(e) => {
                                                    commit_scan_blocks.push(format!(
                                                        "无法解析本轮提交基线（安全扫描已拦截）：{e}"
                                                    ));
                                                    None
                                                }
                                            };
                                            let base_ref =
                                                base_opt.as_deref().unwrap_or(EMPTY_TREE_SHA);
                                            committed_files = diff_name_only_z(base_ref, ah_sha);
                                            scan_committed_files = committed_files.clone();
                                            commit_diff = diff_unified(base_ref, ah_sha);
                                            commit_diff_base = Some(base_opt.clone());
                                            match scan_kept_commit_history(
                                                &rp,
                                                &nc,
                                                None,
                                                &repo_cfg_scan,
                                            ) {
                                                Ok(blocks) => commit_scan_blocks.extend(blocks),
                                                Err(e) => commit_scan_blocks.push(format!(
                                                    "无法扫描本轮新提交（安全扫描已拦截）：{e}"
                                                )),
                                            }
                                            head_warning = if base_opt.is_none() {
                                                Some(format!(
                                                    "这一轮期间空仓库有了第一个提交（{}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会撤销它，请自己确认。",
                                                    short(ah_sha),
                                                ))
                                            } else {
                                                Some(format!(
                                                    "这一轮期间仓库的分支或提交历史变了（分支 {} → {}，HEAD → {}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会碰它，请自己确认。",
                                                    branch_label(&pre_branch_c),
                                                    branch_label(&ab),
                                                    short(ah_sha),
                                                ))
                                            };
                                        }
                                    }
                                    Err(e) => {
                                        commit_scan_blocks.push(format!(
                                            "无法列出本轮新提交（安全扫描已拦截）：{e}"
                                        ));
                                        head_warning = Some(format!(
                                            "这一轮期间空仓库有了第一个提交（{}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会撤销它，请自己确认。",
                                            short(ah_sha),
                                        ));
                                    }
                                }
                            } else if is_direct_write {
                                let paths = diff_name_only_z(EMPTY_TREE_SHA, ah_sha);
                                if ab == pre_branch_c
                                    && run_git(&rp, &["update-ref", "-d", "HEAD"], false)
                                        .map(|r| r.exit_code == 0)
                                        .unwrap_or(false)
                                {
                                    for p in &paths {
                                        if !baseline_keys_c.contains(p) {
                                            let _ = run_git(
                                                &rp,
                                                &[
                                                    "rm",
                                                    "--cached",
                                                    "-q",
                                                    "--ignore-unmatch",
                                                    "--",
                                                    p,
                                                ],
                                                false,
                                            );
                                        }
                                    }
                                    head_warning = Some(format!(
                                        "Direct 模式下 AI 在空仓库中尝试执行初始 git commit（{}），已自动撤销提交并保留为未提交改动以进行安全扫描与一键撤回。",
                                        short(ah_sha),
                                    ));
                                } else {
                                    committed_files = paths.clone();
                                    scan_committed_files = paths;
                                    head_hard_block = Some(format!(
                                        "Direct 模式下检测到未授权的初始提交或分支变更（HEAD -> {}）。",
                                        short(ah_sha),
                                    ));
                                }
                            } else {
                                // Direct Read-only: report only newly made commits (not a switch
                                // from an orphan branch onto an existing branch).
                                head_moved_sha = Some(ah_sha.clone());
                                let nc = list_new_commits(&rp, ah_sha, &pre_tips_c, None)
                                    .unwrap_or_default();
                                head_new_commits = nc.clone();
                                if nc.is_empty() {
                                    head_warning = Some(format!(
                                        "只读讨论期间仓库换了分支（{} → {}，HEAD → {}），Parley 不会自动回滚，请确认是否由你自己操作。",
                                        branch_label(&pre_branch_c),
                                        branch_label(&ab),
                                        short(ah_sha),
                                    ));
                                } else {
                                    let base_opt =
                                        pre_existing_base(&rp, ah_sha, &nc).ok().flatten();
                                    let base_ref =
                                        base_opt.as_deref().unwrap_or(EMPTY_TREE_SHA);
                                    committed_files = diff_name_only_z(base_ref, ah_sha);
                                    commit_diff = diff_unified(base_ref, ah_sha);
                                    commit_diff_base = Some(base_opt.clone());
                                    head_warning = if base_opt.is_none() {
                                        Some(format!(
                                            "只读讨论期间空仓库产生了初始提交 {}，Parley 不会自动回滚你的提交，请确认是否由你自己操作。",
                                            short(ah_sha),
                                        ))
                                    } else {
                                        Some(format!(
                                            "只读讨论期间仓库状态变了（分支 {} → {}，HEAD → {}），Parley 不会自动回滚，请确认是否由你自己操作。",
                                            branch_label(&pre_branch_c),
                                            branch_label(&ab),
                                            short(ah_sha),
                                        ))
                                    };
                                }
                            }
                        } else if ab != pre_branch_c {
                            if report_only {
                                head_warning = Some(format!(
                                    "这一轮期间仓库换了分支（{} → {}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，「撤回本轮」也不会切回原分支，请自己确认。",
                                    branch_label(&pre_branch_c),
                                    branch_label(&ab),
                                ));
                            } else if is_direct_write {
                                head_hard_block = Some(
                                    "Direct 模式下检测到未授权的 Git 分支切换。".to_string(),
                                );
                            } else {
                                head_moved_sha = Some(format!(
                                    "branch:{}",
                                    ab.as_deref().unwrap_or("detached")
                                ));
                                head_warning = Some(format!(
                                    "只读讨论期间仓库换了分支（{} → {}），Parley 不会自动回滚。",
                                    branch_label(&pre_branch_c),
                                    branch_label(&ab),
                                ));
                            }
                        }

                        // Detect non-HEAD refs created or moved to new commits during ANY Direct
                        // turn (write or read-only), closing the two-turn side-branch creation
                        // evasion (Turn 1 `checkout -b sneaky && commit && checkout main`, Turn 2
                        // `checkout sneaky` / `merge --ff-only sneaky`). Fail closed if post-turn
                        // `for-each-ref` fails on a Direct Write turn.
                        match list_refs_map(&rp) {
                            Ok(post_refs) => {
                                let final_branch_now = get_symbolic_branch(&rp);
                                let cur_head_ref = final_branch_now
                                    .as_deref()
                                    .map(|b| format!("refs/heads/{b}"));
                                let head_new_set: BTreeSet<&str> =
                                    head_new_commits.iter().map(String::as_str).collect();
                                let mut moved_side_refs: Vec<String> = Vec::new();
                                let mut side_commit_set: BTreeSet<String> = BTreeSet::new();
                                let mut side_commits: Vec<String> = Vec::new();

                                for (ref_name, post_oid) in &post_refs {
                                    if cur_head_ref.as_deref() == Some(ref_name.as_str()) {
                                        continue;
                                    }
                                    if pre_refs_c.get(ref_name).map(String::as_str)
                                        == Some(post_oid.as_str())
                                    {
                                        continue;
                                    }
                                    let Some(commit_oid) = resolve_commit(&rp, post_oid) else {
                                        continue;
                                    };
                                    match list_new_commits(
                                        &rp,
                                        &commit_oid,
                                        &pre_tips_c,
                                        pre_head_c.as_deref(),
                                    ) {
                                        Ok(nc) => {
                                            let unseen: Vec<String> = nc
                                                .into_iter()
                                                .filter(|c| !head_new_set.contains(c.as_str()))
                                                .collect();
                                            if !unseen.is_empty() {
                                                moved_side_refs.push(short_ref_label(ref_name));
                                                if !is_direct_write {
                                                    side_ref_moves.push((
                                                        ref_name.clone(),
                                                        post_oid.clone(),
                                                    ));
                                                }
                                                for c in unseen {
                                                    if side_commit_set.insert(c.clone()) {
                                                        side_commits.push(c);
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            if is_direct_write {
                                                commit_scan_blocks.push(format!(
                                                    "无法列出本轮新建或更新引用 {} 的新提交（安全扫描已拦截）：{e}",
                                                    short_ref_label(ref_name)
                                                ));
                                            }
                                        }
                                    }
                                }

                                if !side_commits.is_empty() {
                                    match scan_kept_commit_history(
                                        &rp,
                                        &side_commits,
                                        None,
                                        &repo_cfg_scan,
                                    ) {
                                        Ok(blocks) => commit_scan_blocks.extend(blocks),
                                        Err(e) => {
                                            if is_direct_write {
                                                commit_scan_blocks.push(format!(
                                                    "无法扫描本轮新建或更新引用（{}）的提交（安全扫描已拦截）：{e}",
                                                    moved_side_refs.join("、")
                                                ));
                                            }
                                        }
                                    }
                                    if is_direct_write {
                                        if report_only {
                                            extra_warnings.push(format!(
                                                "这一轮期间仓库另有其他分支或引用产生了新提交（{}）。可能是 AI 做的，也可能是你自己做的，Parley 没有动它，请自己确认。",
                                                moved_side_refs.join("、")
                                            ));
                                        } else if head_hard_block.is_none() {
                                            head_hard_block = Some(format!(
                                                "Direct 模式下检测到未授权的新建或更新分支/引用（{}）。",
                                                moved_side_refs.join("、")
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                if is_direct_write {
                                    commit_scan_blocks.push(format!(
                                        "无法枚举本轮结束后的仓库引用（安全扫描已拦截）：{e}"
                                    ));
                                }
                            }
                        }

                        // If HEAD or branch still differs from pre-turn (left in place), snapshot
                        // the files committed in current HEAD so reverting uncommitted work after
                        // a branch switch, history rewrite, or unborn initial commit restores
                        // tracked files on the new HEAD instead of deleting them.
                        let final_head = resolve_commit(&rp, "HEAD");
                        let final_branch = get_symbolic_branch(&rp);
                        let post_head_tracked =
                            if final_head != pre_head_c || final_branch != pre_branch_c {
                                final_head.as_ref().map(|_| list_git_head_tracked_set(&rp))
                            } else {
                                None
                            };

                        let raw_after = worktree_fingerprint(&rp);
                        let after = match (became_unborn, pre_head_c.as_deref()) {
                            (true, Some(ph)) => filter_after_for_orphan_unborn(&rp, ph, raw_after),
                            _ => raw_after,
                        };

                        DirectPostTurnGit {
                            after,
                            committed_files,
                            scan_committed_files,
                            commit_diff,
                            commit_diff_base,
                            head_moved_sha,
                            direct_head_hard_block: head_hard_block,
                            direct_head_warning: head_warning,
                            kept_commits,
                            post_head_tracked,
                            commit_scan_blocks,
                            extra_warnings,
                            side_ref_moves,
                            became_unborn,
                        }
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("direct post-turn scan join error: {e}")))?;

                    let undone_readonly = if is_direct_write {
                        let copies_dir = room_data_dir.join(format!("msg_{msg_id}_readonly"));
                        let undone = undo_direct_readonly_changes(
                            &repo_path,
                            &mut after,
                            &baseline,
                            post_head_tracked.as_ref().unwrap_or(&direct_pre_tracked),
                            &direct_pre_backups,
                            &committed_files,
                            &repo_cfg.readonly_paths,
                            &copies_dir,
                        );
                        if !undone.is_empty() {
                            pre_warnings.push(readonly_undone_warning(&undone, Some(&copies_dir)));
                        }
                        undone
                    } else {
                        Vec::new()
                    };

                    let committed_set: BTreeSet<&str> =
                        committed_files.iter().map(String::as_str).collect();
                    let mut wt_added_or_modified = Vec::new();
                    let mut wt_deleted = Vec::new();
                    for (rel, hash) in &after {
                        if baseline.get(rel) != Some(hash) {
                            if hash == "<missing>" {
                                wt_deleted.push(rel.clone());
                            } else {
                                wt_added_or_modified.push(rel.clone());
                            }
                        }
                    }
                    let head_or_branch_changed = post_head_tracked.is_some() || became_unborn;
                    for (rel, pre_hash) in &baseline {
                        if !after.contains_key(rel) && !committed_set.contains(rel.as_str()) {
                            // If HEAD/branch moved (e.g. switching from an orphan branch back to
                            // an existing branch) and a previously-staged file is now clean with
                            // the exact same bytes on disk, nothing actually changed on disk.
                            let unchanged_on_disk = head_or_branch_changed
                                && disk_file_hash_or_missing(&repo_path.join(rel)).as_deref()
                                    == Some(pre_hash.as_str());
                            if unchanged_on_disk {
                                continue;
                            }
                            if repo_path.join(rel).symlink_metadata().is_ok() {
                                wt_added_or_modified.push(rel.clone());
                            } else {
                                wt_deleted.push(rel.clone());
                            }
                        }
                    }

                    // Only scan worktree edits plus files touched by commits newly made during the
                    // turn (`scan_committed_files`), never pre-existing fast-forwarded ref commits.
                    let mut scan_added_or_modified = wt_added_or_modified.clone();
                    let mut scan_deleted = wt_deleted.clone();
                    for rel in &scan_committed_files {
                        if !scan_added_or_modified.contains(rel) && !scan_deleted.contains(rel) {
                            if repo_path.join(rel).symlink_metadata().is_ok() {
                                scan_added_or_modified.push(rel.clone());
                            } else {
                                scan_deleted.push(rel.clone());
                            }
                        }
                    }
                    scan_added_or_modified.sort();
                    scan_added_or_modified.dedup();
                    scan_deleted.sort();
                    scan_deleted.dedup();

                    let mut wt_touched: Vec<String> = Vec::new();
                    for (rel, hash) in &after {
                        if baseline.get(rel) != Some(hash) {
                            wt_touched.push(rel.clone());
                        }
                    }
                    for (rel, pre_hash) in &baseline {
                        // A pre-dirty file that disappeared from `after` because it was committed
                        // into a kept commit (or became clean on a switched branch with identical
                        // bytes on disk) has no uncommitted change left to revert on its own.
                        if !after.contains_key(rel) && !committed_set.contains(rel.as_str()) {
                            let unchanged_on_disk = head_or_branch_changed
                                && disk_file_hash_or_missing(&repo_path.join(rel)).as_deref()
                                    == Some(pre_hash.as_str());
                            if !unchanged_on_disk {
                                wt_touched.push(rel.clone());
                            }
                        }
                    }
                    wt_touched.sort();
                    wt_touched.dedup();

                    let mut all_touched = wt_added_or_modified;
                    all_touched.extend(wt_deleted);
                    all_touched.extend(committed_files.iter().cloned());
                    all_touched.sort();
                    all_touched.dedup();

                    if mode == RoomTurnMode::Readonly {
                        // The working tree is shared with the user: a file that changed while this
                        // turn ran may be the agent's write OR the user's own edit in their editor,
                        // and Parley cannot tell them apart. Never revert on its own (that silently
                        // destroyed the user's work); report the change with a saved diff and a
                        // conflict-guarded one-click revert instead.
                        //
                        // A parallel read-only sibling may already have reported the same change
                        // (same non-None content hash): skip it so one change yields one card.
                        let reported = direct_ro_reported_since(&repo_key, turn_started_at);
                        wt_touched.retain(|rel| match reported.get(rel) {
                            Some(Some(prev_hash)) => {
                                disk_file_hash_or_missing(&repo_path.join(rel)).as_deref()
                                    != Some(prev_hash.as_str())
                            }
                            _ => true,
                        });
                        let head_key = head_moved_sha
                            .as_ref()
                            .map(|sha| format!("__git_head__:{sha}"));
                        let report_head_move = match (&head_key, &head_moved_sha) {
                            (Some(k), Some(sha)) => {
                                reported.get(k).and_then(|h| h.as_deref()) != Some(sha.as_str())
                            }
                            _ => direct_head_warning.is_some(),
                        };

                        let unseen_side_refs: Vec<(String, String)> = side_ref_moves
                            .into_iter()
                            .filter(|(ref_name, oid)| {
                                let key = format!("__git_ref__:{ref_name}");
                                reported.get(&key).and_then(|h| h.as_deref()) != Some(oid.as_str())
                            })
                            .collect();

                        let mut reported_files = wt_touched.clone();
                        if report_head_move {
                            for rel in &committed_files {
                                if !reported_files.contains(rel) {
                                    reported_files.push(rel.clone());
                                }
                            }
                            reported_files.sort();
                        }

                        if !reported_files.is_empty()
                            || report_head_move
                            || !unseen_side_refs.is_empty()
                        {
                            let mut entries = if let Some(ht) = &post_head_tracked {
                                let mut eff_baseline = baseline.clone();
                                let mut eff_backups = direct_pre_backups.clone();
                                for cpath in &committed_files {
                                    eff_baseline.remove(cpath);
                                    eff_backups.remove(cpath);
                                }
                                build_direct_revert_entries(
                                    &repo_path,
                                    &wt_touched,
                                    &eff_baseline,
                                    ht,
                                    &eff_backups,
                                )
                            } else {
                                build_direct_revert_entries(
                                    &repo_path,
                                    &wt_touched,
                                    &baseline,
                                    &direct_pre_tracked,
                                    &direct_pre_backups,
                                )
                            };
                            if became_unborn {
                                if let Some(ref ph) = direct_pre_head {
                                    for e in &mut entries {
                                        if e.was_tracked && !e.was_dirty_before {
                                            e.before_rev = ph.clone();
                                        }
                                    }
                                }
                            }
                            let mut log_pairs: Vec<(String, ReportedHash)> = entries
                                .iter()
                                .map(|e| (e.rel.clone(), e.after_hash.clone()))
                                .collect();
                            if let (true, Some(k), Some(sha)) =
                                (report_head_move, head_key, head_moved_sha)
                            {
                                log_pairs.push((k, Some(sha)));
                            }
                            for (ref_name, oid) in &unseen_side_refs {
                                log_pairs.push((format!("__git_ref__:{ref_name}"), Some(oid.clone())));
                            }
                            record_direct_ro_reports(&repo_key, &log_pairs);

                            let diff_entries =
                                if report_head_move && !commit_diff.trim().is_empty() {
                                    build_diff_entries_for_commit_overlap(
                                        &entries,
                                        &committed_set,
                                        commit_diff_base.as_ref(),
                                        direct_pre_head.as_deref(),
                                        &direct_pre_backups,
                                    )
                                } else {
                                    entries.clone()
                                };
                            let mut raw_diff = if !diff_entries.is_empty() {
                                let scratch = room_data_dir.join(format!("diff_tmp_{msg_id}"));
                                let rp_diff = repo_path.clone();
                                let entries_c = diff_entries;
                                tokio::task::spawn_blocking(move || {
                                    let d = build_direct_turn_diff(&rp_diff, &entries_c, &scratch);
                                    let _ = std::fs::remove_dir_all(&scratch);
                                    d
                                })
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            if report_head_move && !commit_diff.trim().is_empty() {
                                let entry_paths: BTreeSet<String> = entries
                                    .iter()
                                    .map(|e| e.rel.replace('\\', "/"))
                                    .collect();
                                let filtered_commit_diff =
                                    filter_unified_diff_excluding_paths(&commit_diff, &entry_paths);
                                if !filtered_commit_diff.trim().is_empty() {
                                    if !raw_diff.is_empty() && !raw_diff.ends_with('\n') {
                                        raw_diff.push('\n');
                                    }
                                    raw_diff.push_str(&filtered_commit_diff);
                                }
                            }
                            let parsed = parse_unified_diff(&raw_diff, 2000);

                            let mut warns = pre_warnings.clone();
                            if !wt_touched.is_empty() {
                                warns.push(format!(
                                    "只读讨论期间工作区里有 {} 个文件变了。可能是 {} 越权写入，也可能是你自己在编辑器里改的，Parley 分不出来，所以没有自动撤回。确认是 AI 改的，再点「撤回这些改动」。",
                                    wt_touched.len(),
                                    vendor.display_name()
                                ));
                            }
                            if report_head_move {
                                if let Some(hw) = direct_head_warning {
                                    warns.push(hw);
                                }
                            }
                            if !unseen_side_refs.is_empty() {
                                let labels: Vec<String> = unseen_side_refs
                                    .iter()
                                    .map(|(r, _)| short_ref_label(r))
                                    .collect();
                                warns.push(format!(
                                    "只读讨论期间仓库另有其他分支或引用产生了新提交（{}），Parley 不会自动回滚，请确认是否由你自己操作。",
                                    labels.join("、")
                                ));
                            }
                            let ro_hard_blocks = if !unseen_side_refs.is_empty() {
                                commit_scan_blocks
                            } else {
                                Vec::new()
                            };
                            let diff_path_str = if !raw_diff.trim().is_empty() {
                                let diff_path = room_data_dir.join(format!("msg_{msg_id}.diff"));
                                if std::fs::write(&diff_path, raw_diff.as_bytes()).is_ok() {
                                    diff_path.to_string_lossy().to_string()
                                } else {
                                    String::new()
                                }
                            } else {
                                String::new()
                            };
                            let manifest_path =
                                room_data_dir.join(format!("msg_{msg_id}_revert.json"));
                            let has_backup_refs =
                                entries.iter().any(|e| !e.pre_backup_path.is_empty());
                            let manifest_saved = if !entries.is_empty() {
                                let manifest = DirectRevertManifest {
                                    repo_path: room.repo_path.clone(),
                                    msg_id,
                                    entries,
                                    ..Default::default()
                                };
                                let ok = serde_json::to_vec_pretty(&manifest)
                                    .ok()
                                    .map(|bytes| std::fs::write(&manifest_path, bytes).is_ok())
                                    .unwrap_or(false);
                                if !ok {
                                    warns.push(
                                        "撤回清单没能写入磁盘，这张卡片无法一键撤回。".to_string(),
                                    );
                                }
                                ok
                            } else {
                                false
                            };
                            if manifest_saved && has_backup_refs {
                                keep_direct_snap = true;
                            }
                            attachment = Some(RoomAttachment {
                                kind: "readonly_violation".to_string(),
                                edit_mode: RoomEditMode::Direct,
                                repo_path: room.repo_path.clone(),
                                base_branch: room.base_branch.clone(),
                                diff_path: diff_path_str,
                                direct_snapshot_path: if manifest_saved {
                                    manifest_path.to_string_lossy().to_string()
                                } else {
                                    String::new()
                                },
                                total_files: parsed.total_files,
                                total_additions: parsed.total_additions,
                                total_deletions: parsed.total_deletions,
                                changed_files: reported_files,
                                hard_blocks: ro_hard_blocks,
                                reverted: false,
                                warnings: warns,
                                ..Default::default()
                            });
                        }
                    } else if !all_touched.is_empty()
                        || direct_head_hard_block.is_some()
                        || direct_head_warning.is_some()
                        || !extra_warnings.is_empty()
                        || !commit_scan_blocks.is_empty()
                    {
                        let (mut hard_blocks, mut scan_warnings) = scan_direct_paths(
                            &repo_path,
                            &scan_added_or_modified,
                            &scan_deleted,
                            &repo_cfg,
                            SizeLimit::Block,
                        );
                        let had_commit_scan_blocks = !commit_scan_blocks.is_empty();
                        for cb in commit_scan_blocks {
                            if !hard_blocks.contains(&cb) {
                                hard_blocks.push(cb);
                            }
                        }
                        if let Some(hb) = direct_head_hard_block {
                            hard_blocks.insert(0, hb);
                        }
                        if covers_batch {
                            scan_warnings.extend(batch_findings(&mut hard_blocks));
                        }
                        if let Some(hw) = direct_head_warning {
                            scan_warnings.push(hw);
                        }
                        scan_warnings.extend(extra_warnings);
                        scan_warnings.extend(pre_warnings);

                        // Commits left in place ("report only"): the card covers them too, so
                        // its diff and revert start from the commit the turn began on. A held
                        // (blocked) turn only reverts uncommitted work and never moves the branch.
                        if kept_commits.is_some() {
                            scan_warnings.push(if hard_blocks.is_empty() {
                                "这些提交里的改动已经算进这张卡片。确认是 AI 做的，点「撤回本轮」会连提交一起撤销。"
                                    .to_string()
                            } else {
                                "这一轮被拦下时只撤回了没提交的改动，这些提交还在，被拦下的内容可能就在提交里，请自己检查。"
                                    .to_string()
                            });
                        } else if report_only
                            && (!committed_files.is_empty() || had_commit_scan_blocks)
                            && !hard_blocks.is_empty()
                        {
                            scan_warnings.push(
                                "这一轮被拦下时只撤回了没提交的改动，新提交或历史变更还在，被拦下的内容可能就在提交里，请自己检查。"
                                    .to_string(),
                            );
                        }
                        let kept_commits = kept_commits.filter(|_| hard_blocks.is_empty());
                        let mut touched_for_card = wt_touched.clone();
                        if let Some(k) = &kept_commits {
                            touched_for_card.extend(k.paths.iter().cloned());
                            touched_for_card.sort();
                            touched_for_card.dedup();
                        }
                        // When commits/branch switches are NOT undone by Revert (`kept_commits` is
                        // None while HEAD/branch moved), Revert restores uncommitted files against
                        // the current HEAD rather than the pre-turn branch/tree.
                        let mut entries: Vec<DirectRevertEntry> = if let Some(k) = &kept_commits {
                            let mut es = build_direct_revert_entries(
                                &repo_path,
                                &touched_for_card,
                                &baseline,
                                &direct_pre_tracked,
                                &direct_pre_backups,
                            );
                            let k_paths: BTreeSet<&str> =
                                k.paths.iter().map(String::as_str).collect();
                            for e in &mut es {
                                // Only paths modified by the kept commits need `before_rev`; pure
                                // worktree paths stay on `HEAD` so `git checkout HEAD --` also
                                // clears staged edits/renames cleanly without touching unrelated
                                // index entries.
                                if k_paths.contains(e.rel.as_str()) {
                                    e.before_rev = k.from.clone();
                                }
                            }
                            es
                        } else if let Some(ht) = &post_head_tracked {
                            let mut eff_baseline = baseline.clone();
                            let mut eff_backups = direct_pre_backups.clone();
                            // Files that were committed during the turn now belong to HEAD; do not
                            // revert post-commit edits back to stale pre-commit backups.
                            for cpath in &committed_files {
                                eff_baseline.remove(cpath);
                                eff_backups.remove(cpath);
                            }
                            build_direct_revert_entries(
                                &repo_path,
                                &touched_for_card,
                                &eff_baseline,
                                ht,
                                &eff_backups,
                            )
                        } else {
                            build_direct_revert_entries(
                                &repo_path,
                                &touched_for_card,
                                &baseline,
                                &direct_pre_tracked,
                                &direct_pre_backups,
                            )
                        };
                        if became_unborn {
                            if let Some(ref ph) = direct_pre_head {
                                for e in &mut entries {
                                    if e.was_tracked && !e.was_dirty_before {
                                        e.before_rev = ph.clone();
                                    }
                                }
                            }
                        }

                        let manifest = DirectRevertManifest {
                            repo_path: room.repo_path.clone(),
                            msg_id,
                            entries: entries.clone(),
                            commit_from: kept_commits
                                .as_ref()
                                .map(|k| k.from.clone())
                                .unwrap_or_default(),
                            commit_to: kept_commits
                                .as_ref()
                                .map(|k| k.to.clone())
                                .unwrap_or_default(),
                            commit_branch: kept_commits
                                .as_ref()
                                .map(|k| k.branch.clone())
                                .unwrap_or_default(),
                            commit_paths: kept_commits
                                .as_ref()
                                .map(|k| k.paths.clone())
                                .unwrap_or_default(),
                        };

                        // For non-blocked cards that also carry a `commit_diff` (unborn initial
                        // commit or branch-switch/history-rewrite), diff any path present in both
                        // `entries` and `committed_files` from `commit_diff_base` -> disk once and
                        // exclude it from `commit_diff` so the card never duplicates hunks or leaks
                        // cross-branch diffs. For blocked turns, keep `blocked.patch` based
                        // strictly on `entries` (against HEAD) so manual `ApplyPatch` applies
                        // cleanly after uncommitted work is reverted.
                        let diff_entries: Vec<DirectRevertEntry> =
                            if hard_blocks.is_empty() && !commit_diff.trim().is_empty() {
                                build_diff_entries_for_commit_overlap(
                                    &entries,
                                    &committed_set,
                                    commit_diff_base.as_ref(),
                                    direct_pre_head.as_deref(),
                                    &direct_pre_backups,
                                )
                            } else {
                                entries.clone()
                            };

                        let raw_diff = if !diff_entries.is_empty() {
                            let scratch = room_data_dir.join(format!("diff_tmp_{msg_id}"));
                            let rp_diff = repo_path.clone();
                            let entries_c = diff_entries;
                            tokio::task::spawn_blocking(move || {
                                let d = build_direct_turn_diff(&rp_diff, &entries_c, &scratch);
                                let _ = std::fs::remove_dir_all(&scratch);
                                d
                            })
                            .await
                            .map_err(|e| ParleyError::Git(format!("direct diff join error: {e}")))??
                        } else {
                            String::new()
                        };

                        if !hard_blocks.is_empty() {
                            let blocked_path =
                                room_data_dir.join(format!("msg_{msg_id}_blocked.patch"));
                            let saved_blocked = if !raw_diff.is_empty() {
                                std::fs::write(&blocked_path, raw_diff.as_bytes()).is_ok()
                            } else {
                                false
                            };
                            if !manifest.entries.is_empty() {
                                let manifest_c = manifest.clone();
                                let (_, _, rev_warns) = tokio::task::spawn_blocking(move || {
                                    apply_direct_revert_manifest(&manifest_c)
                                })
                                .await
                                .unwrap_or_default();
                                scan_warnings.extend(rev_warns);
                            }

                            attachment = Some(RoomAttachment {
                                kind: "safety_blocked".to_string(),
                                edit_mode: RoomEditMode::Direct,
                                repo_path: room.repo_path.clone(),
                                base_branch: room.base_branch.clone(),
                                changed_files: all_touched,
                                hard_blocks,
                                warnings: scan_warnings,
                                blocked_patch_path: if saved_blocked {
                                    blocked_path.to_string_lossy().to_string()
                                } else {
                                    String::new()
                                },
                                ..Default::default()
                            });
                        } else {
                            let mut raw_diff = raw_diff;
                            // Unborn repo initial commit or branch-switch/history-rewrite commit
                            // diff left in place: shown without duplicating paths already in
                            // `entries`.
                            if !commit_diff.trim().is_empty() {
                                let entry_paths: BTreeSet<String> = entries
                                    .iter()
                                    .map(|e| e.rel.replace('\\', "/"))
                                    .collect();
                                let filtered_commit_diff =
                                    filter_unified_diff_excluding_paths(&commit_diff, &entry_paths);
                                if !filtered_commit_diff.trim().is_empty() {
                                    if !raw_diff.is_empty() && !raw_diff.ends_with('\n') {
                                        raw_diff.push('\n');
                                    }
                                    raw_diff.push_str(&filtered_commit_diff);
                                }
                            }
                            let diff_path_str = if !raw_diff.trim().is_empty() {
                                let diff_path = room_data_dir.join(format!("msg_{msg_id}.diff"));
                                std::fs::write(&diff_path, raw_diff.as_bytes())?;
                                diff_path.to_string_lossy().to_string()
                            } else {
                                String::new()
                            };
                            let has_revert_target =
                                !manifest.entries.is_empty() || kept_commits.is_some();
                            let manifest_path_str = if has_revert_target {
                                let manifest_path =
                                    room_data_dir.join(format!("msg_{msg_id}_revert.json"));
                                std::fs::write(
                                    &manifest_path,
                                    serde_json::to_vec_pretty(&manifest)?,
                                )?;
                                if manifest
                                    .entries
                                    .iter()
                                    .any(|e| !e.pre_backup_path.is_empty())
                                {
                                    keep_direct_snap = true;
                                }
                                manifest_path.to_string_lossy().to_string()
                            } else {
                                String::new()
                            };

                            let parsed = parse_unified_diff(&raw_diff, 2000);
                            let mut test_exit_code = None;
                            let mut test_output = String::new();
                            if !all_touched.is_empty()
                                && !repo_cfg.test_cmd.trim().is_empty()
                                && !interrupted
                            {
                                let (code, output) = self
                            .run_repo_test_cmd(
                                room_id,
                                msg_id,
                                vendor,
                                &step_counter,
                                &cfg,
                                &repo_cfg,
                                port,
                                &repo_path,
                                &cancel_flag,
                            )
                            .await?;
                                test_exit_code = Some(code);
                                test_output = output;
                            }
                            let acceptance = if interrupted {
                                None
                            } else {
                                self.check_acceptance(
                                    room_id,
                                    &repo_cfg.acceptance,
                                    &repo_path,
                                    turn_started_wall,
                                )
                            };

                            let diff_stat = if parsed.total_files == 0 && all_touched.is_empty() {
                                String::new()
                            } else {
                                format!(
                                    "{} file(s) changed, +{} -{}",
                                    parsed.total_files,
                                    parsed.total_additions,
                                    parsed.total_deletions
                                )
                            };

                            attachment = Some(RoomAttachment {
                                kind: "code_change".to_string(),
                                edit_mode: RoomEditMode::Direct,
                                repo_path: room.repo_path.clone(),
                                base_branch: room.base_branch.clone(),
                                diff_path: diff_path_str,
                                direct_snapshot_path: manifest_path_str,
                                total_files: parsed.total_files,
                                total_additions: parsed.total_additions,
                                total_deletions: parsed.total_deletions,
                                changed_files: all_touched,
                                diff_stat,
                                warnings: scan_warnings,
                                test_exit_code,
                                test_output,
                                acceptance,
                                direct_commit_range: kept_commits
                                    .as_ref()
                                    .map(|k| {
                                        format!(
                                            "{}..{}",
                                            &k.from[..k.from.len().min(10)],
                                            &k.to[..k.to.len().min(10)]
                                        )
                                    })
                                    .unwrap_or_default(),
                                ..Default::default()
                            });
                        }
                    } else if !undone_readonly.is_empty() {
                        attachment = Some(RoomAttachment {
                            kind: "readonly_violation".to_string(),
                            edit_mode: RoomEditMode::Direct,
                            repo_path: room.repo_path.clone(),
                            changed_files: undone_readonly,
                            reverted: true,
                            warnings: pre_warnings,
                            ..Default::default()
                        });
                    }
                }
            }

            // Preserve any streamed partial text if cancelled mid-generation.
            let streamed_partial = streamed_buf.lock().expect("streamed_buf lock").clone();
            let content_md = if !t_res.raw_text.trim().is_empty() {
                t_res.raw_text.trim().to_string()
            } else {
                streamed_partial.trim().to_string()
            };
            for step_id in narration_repeated_in_reply(
                &promoted_drafts.lock().expect("promoted_drafts lock"),
                &content_md,
            ) {
                let _ = self.inner.storage.delete_room_step(step_id);
            }

            let status = if cancelled {
                ctrl.mark_committing_terminal(msg_id);
                RoomMessageStatus::Cancelled
            } else if t_res.ok && !t_res.timed_out {
                if ctrl.try_begin_commit_done(msg_id) {
                    RoomMessageStatus::Done
                } else {
                    RoomMessageStatus::Cancelled
                }
            } else {
                ctrl.mark_committing_terminal(msg_id);
                RoomMessageStatus::Error
            };

            let mut error_text = if !cancelled && t_res.timed_out {
                format_turn_timeout_error_for_engine(vendor, &t_res, &cfg)
            } else {
                t_res.error.clone()
            };
            if status == RoomMessageStatus::Error && t_res.timed_out {
                let step_label = if t_res.timed_out_idle {
                    "Idle timeout"
                } else {
                    "Turn timeout"
                };
                self.push_info_step(room_id, msg_id, vendor, &step_counter, step_label, &error_text);
            }
            if status == RoomMessageStatus::Error {
                let sid_for_msg = if member.native_session_id.is_empty() {
                    t_res.session_id.as_str()
                } else {
                    member.native_session_id.as_str()
                };
                if let Some(desc) =
                    describe_session_error(vendor, t_res.session_error_kind.as_ref(), sid_for_msg)
                {
                    error_text = if error_text.trim().is_empty() {
                        desc
                    } else {
                        format!("{desc}\n{}", error_text.trim())
                    };
                }
            }

            // Record the Claude 5-hour quota info step BEFORE `finish_room_message` so the
            // snapshotted `finished.steps` emitted in `room.message.finished` includes it live.
            if vendor == Vendor::Claude {
                if let Some(q) = t_res.quota {
                    self.push_info_step(
                        room_id,
                        msg_id,
                        vendor,
                        &step_counter,
                        "Claude 5-hour quota",
                        &format!(
                            "{:.0}% → {:.0}% of the five-hour window during this turn.",
                            q.five_hour_start * 100.0,
                            q.five_hour_end * 100.0
                        ),
                    );
                }
            }

            let ai_mentions = resolve_auto_chat_targets(&content_md, vendor, &enabled_members);

            let finished = self.inner.storage.finish_room_message(
                msg_id,
                &RoomMessageFinish {
                    status,
                    content_md,
                    mentions: ai_mentions,
                    attachment,
                    duration_sec: t_res.duration_sec,
                    input_tokens: t_res.input_tokens,
                    cache_read_tokens: t_res.cache_read_tokens,
                    output_tokens: t_res.output_tokens,
                    error: error_text,
                },
            )?;

            // --- Member session bookkeeping (never persist a dead native session id) ---
            let dead_session = matches!(
                t_res.session_error_kind,
                Some(SessionErrorKind::SessionMissing) | Some(SessionErrorKind::SessionArchived)
            );
            let keep_existing_session = matches!(
                t_res.session_error_kind,
                Some(SessionErrorKind::SessionInUse)
                    | Some(SessionErrorKind::RateLimited { .. })
                    | Some(SessionErrorKind::AuthRequired)
            ) && !member.native_session_id.is_empty();

            let mut new_session_id: Option<String> = if dead_session {
                Some(String::new())
            } else if keep_existing_session {
                None
            } else if !t_res.session_id.is_empty() {
                Some(t_res.session_id.clone())
            } else {
                None
            };

            // A room archived / reset for this vendor while this turn was in flight must not get
            // its native session back: clean up whatever session this turn created.
            let archived_now = self
                .inner
                .storage
                .get_room(room_id)
                .ok()
                .flatten()
                .map(|r| r.archived)
                .unwrap_or(false);
            let stale_epoch = ctrl.session_epoch(vendor) != start_epoch;
            if archived_now || stale_epoch {
                let created = if t_res.session_id.is_empty() {
                    new_session_id.clone().unwrap_or_default()
                } else {
                    t_res.session_id.clone()
                };
                if !created.is_empty() {
                    let runner_cleanup = self.inner.runners[&vendor].clone();
                    let cwd_c = target_cwd.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = runner_cleanup.cleanup_session(&created, Some(&cwd_c));
                    });
                }
                new_session_id = Some(String::new());
            }

            let session_after = match &new_session_id {
                Some(s) => s.clone(),
                None => member.native_session_id.clone(),
            };
            let session_cwd = match &new_session_id {
                Some(s) if !s.is_empty() => Some(target_cwd_str.clone()),
                Some(_) => Some(String::new()),
                None => None,
            };
            // A successful Claude turn without any quota event (API key / provider login) clears
            // an older subscription reading, so it cannot keep the relay braked.
            self.note_claude_quota_for_epoch(vendor, &t_res, claude_epoch);
            if vendor == Vendor::Claude && self.claude_config_epoch() == claude_epoch {
                let _ = self.sync_claude_quota_from_cache();
            }
            crate::usage_log::append_usage_event(
                &cfg,
                "room_turn",
                crate::usage_log::with_fields(
                    crate::usage_log::turn_usage_fields(&t_res),
                    json!({
                        "room_id": room_id,
                        "msg_id": msg_id,
                        "vendor": vendor.as_str(),
                        "model": model,
                        "effort": effort,
                        "mode": mode,
                        "auto_round": auto_round,
                        "status": format!("{status:?}"),
                        "resumed_session": !member.native_session_id.is_empty(),
                        "session_id": session_after,
                    }),
                ),
            );
            if vendor == Vendor::Agy {
                let checkpoints = agy_checkpoints
                    .lock()
                    .expect("agy_checkpoints lock")
                    .clone();
                for comp in checkpoints {
                    crate::usage_log::append_usage_event(
                        &cfg,
                        "compaction",
                        json!({
                            "room_id": room_id,
                            "msg_id": msg_id,
                            "vendor": "agy",
                            "trigger": "native_checkpoint",
                            "mode": "native",
                            "context_before": comp.pre_tokens,
                            "context_after": comp.post_tokens,
                            "freed_tokens": comp.pre_tokens.saturating_sub(comp.post_tokens),
                            "duration_sec": (comp.duration_sec * 10.0).round() / 10.0,
                            "session_id": session_after,
                        }),
                    );
                }
            }

            let done = status == RoomMessageStatus::Done;
            let session_reset = new_session_id.as_deref() == Some("");
            let reached_model = done
                || t_res.last_turn_context_tokens.is_some_and(|c| c > 0)
                || t_res.api_calls.is_some_and(|n| n > 0);
            let ctx_tokens = t_res.last_turn_context_tokens.unwrap_or_else(|| {
                (t_res.input_tokens.max(0) as u64)
                    .saturating_add(t_res.cache_read_tokens.max(0) as u64)
                    .saturating_add(t_res.cache_creation_tokens.unwrap_or(0))
            });

            let max_seen_msg_id = all_prior.iter().map(|m| m.msg_id).max().unwrap_or(0);
            let updated_member = self.inner.storage.update_room_member(
                room_id,
                vendor,
                &RoomMemberUpdateFields {
                    native_session_id: new_session_id,
                    session_cwd,
                    branch_name: if effective_isolated_git {
                        Some(branch_name)
                    } else {
                        None
                    },
                    // Monotonic `display_seq` watermark: in-flight siblings have `display_seq = NULL`
                    // and receive a strictly higher `display_seq` when they finish, so no clamping
                    // or duplicate replay is ever needed.
                    last_seen_display_seq: if done && !stale_epoch {
                        Some(member.last_seen_display_seq.max(watermark_ceiling_seq))
                    } else {
                        None
                    },
                    last_seen_msg_id: if done && !stale_epoch {
                        Some(member.last_seen_msg_id.max(max_seen_msg_id))
                    } else {
                        None
                    },
                    add_input_tokens: t_res.input_tokens,
                    add_cache_read_tokens: t_res.cache_read_tokens,
                    add_output_tokens: t_res.output_tokens,
                    last_turn_context_tokens: if session_reset {
                        Some(0)
                    } else if done {
                        Some(ctx_tokens)
                    } else if !session_after.is_empty() {
                        // A failed / cancelled turn that kept its session still grew it (a turn
                        // can run from 100k to 420k of tool calls before a rate limit); without
                        // this the cold-cache and rate-limit protections judged it by stale size.
                        t_res
                            .last_turn_context_tokens
                            .filter(|&c| c > member.last_turn_context_tokens)
                    } else {
                        None
                    },
                    turn_count: if session_reset { Some(0) } else { None },
                    increment_turn_count: done && !session_reset && !session_after.is_empty(),
                    // P1 #4: Persist `last_state_fingerprint` even on Cancelled/Error turns that
                    // actually reached the model and preserved a session, so a subsequent Read-Only
                    // turn always emits `Write permission back to READ-ONLY`.
                    last_state_fingerprint: if session_reset {
                        Some(String::new())
                    } else if reached_model && !session_after.is_empty() {
                        Some(next_fingerprint.to_compact_json())
                    } else {
                        None
                    },
                    // Only a turn that actually reached the model refreshes the session's prompt
                    // cache; an instant rejection / network / auth failure must not reset the idle
                    // clock that the idle compaction and the cold-cache rollover rely on.
                    last_active_at: reached_model.then(utc_now_iso),
                    frozen_system_prompt: if session_reset || session_after.is_empty() {
                        Some(String::new())
                    } else if member.native_session_id.is_empty()
                        || member.frozen_system_prompt.is_empty()
                        || session_after != member.native_session_id
                    {
                        Some(effective_system_prompt)
                    } else {
                        None
                    },
                    ..Default::default()
                },
            )?;

            if let Some(prev) = recovered_from {
                self.inner.events.emit(
                    "room.session.recovered",
                    json!({
                        "room_id": room_id,
                        "vendor": vendor.as_str(),
                        "previous_session_id": prev,
                        "new_session_id": updated_member.native_session_id,
                    }),
                    room_id,
                );
            }
            if let Some((prev, prev_ctx, reason)) = rollover_info {
                self.inner.events.emit(
                    "room.session.rolled_over",
                    json!({
                        "room_id": room_id,
                        "vendor": vendor.as_str(),
                        "reason": reason,
                        "previous_session_id": prev,
                        "previous_context_tokens": prev_ctx,
                        "new_session_id": updated_member.native_session_id,
                    }),
                    room_id,
                );
            }

            self.inner.events.emit(
                "room.member.updated",
                json!({ "room_id": room_id, "member": updated_member }),
                room_id,
            );
            self.inner.events.emit(
                "room.message.finished",
                json!({ "room_id": room_id, "message": finished }),
                room_id,
            );
            if finished.status == RoomMessageStatus::Done && ends_relay(&finished.content_md) {
                let origin = TaskOrigin {
                    room_id,
                    vendor,
                    mode,
                    cwd: &target_cwd,
                    isolated_repo: effective_isolated_git.then_some(repo_path.as_path()),
                    repo_cfg: &repo_cfg,
                    port,
                };
                self.start_reply_tasks(origin, &finished.content_md).await;
            }

            Ok(finished)
        }
        .await;

        // Guarantee worktree overlay and temporary direct-mode snapshot cleanup on every exit path
        // (including early `Err` returns from runners, git, or storage) while locks are still held.
        if isolated_readonly_had_overlay && !isolated_ro_cleaned {
            let wt_clean = target_cwd.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = run_git(&wt_clean, &["reset", "--hard", "--quiet"], false);
                let _ = run_git(&wt_clean, &["clean", "-fdq"], false);
                clear_ro_overlay_marker(&wt_clean);
            })
            .await;
        }
        if let Some(snap_dir) = &direct_snap_dir {
            if keep_direct_snap {
                prune_unused_backups(
                    &room_data_dir.join(format!("msg_{msg_id}_revert.json")),
                    &direct_pre_backups,
                );
            } else {
                let _ = std::fs::remove_dir_all(snap_dir);
            }
        }

        outcome
    }

    // --- Chat Card Actions (Diff, Preview Merge, Merge, Unblock, Direct Revert) ---

    pub fn get_room_message_raw_diff(&self, room_id: &str, msg_id: i64) -> Result<String> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(att) = msg.attachment else {
            return Ok(String::new());
        };
        if att.kind == "safety_blocked" && !att.blocked_patch_path.is_empty() {
            return Ok(std::fs::read_to_string(&att.blocked_patch_path).unwrap_or_default());
        }
        // The diff saved when the turn finished is that turn's own change. The live branch
        // diff would also show the member's later turns stacked on the same branch.
        if !att.diff_path.is_empty() && Path::new(&att.diff_path).is_file() {
            return Ok(std::fs::read_to_string(&att.diff_path).unwrap_or_default());
        }
        if att.edit_mode == RoomEditMode::Isolated && !att.repo_path.is_empty() {
            let rp = Path::new(&att.repo_path);
            if !att.turn_base_sha.is_empty() && !att.commit_sha.is_empty() {
                let (raw, _) = self.inner.worktrees.get_diff_text(
                    rp,
                    &att.turn_base_sha,
                    &att.commit_sha,
                    500_000,
                );
                if !raw.is_empty() {
                    return Ok(raw);
                }
            }
            if !att.branch_name.is_empty() && branch_exists(rp, &att.branch_name) {
                let base = if att.base_branch.is_empty() {
                    "HEAD"
                } else {
                    &att.base_branch
                };
                let (raw, _) =
                    self.inner
                        .worktrees
                        .get_diff_text(rp, base, &att.branch_name, 500_000);
                return Ok(raw);
            }
        }
        Ok(String::new())
    }

    pub fn get_room_message_diff(&self, room_id: &str, msg_id: i64) -> Result<StructuredDiff> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let raw = self.get_room_message_raw_diff(room_id, msg_id)?;
        let mut parsed = parse_unified_diff(&raw, 2000);
        if let Some(att) = msg.attachment {
            parsed.base_branch = att.base_branch;
            parsed.target_ref = if !att.branch_name.is_empty() {
                att.branch_name
            } else {
                "working-tree".to_string()
            };
        }
        Ok(parsed)
    }

    pub async fn preview_room_merge(&self, room_id: &str, msg_id: i64) -> Result<MergePreview> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no mergeable branch attachment".to_string(),
            ));
        };
        if att.kind != "code_change"
            || att.edit_mode != RoomEditMode::Isolated
            || att.branch_name.is_empty()
        {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be merged".to_string(),
            ));
        }
        if att.merged {
            return Err(ParleyError::InvalidInput(
                "This change is already merged".to_string(),
            ));
        }
        if att.unblocked_action == "discard" {
            return Err(ParleyError::InvalidInput(
                "This change was discarded".to_string(),
            ));
        }
        let eng = self.clone();
        let rp = PathBuf::from(&att.repo_path);
        let br = att.branch_name.clone();
        let base = att.base_branch.clone();
        tokio::task::spawn_blocking(move || {
            let merge_ref = isolated_card_merge_ref(&att)?;
            eng.inner
                .worktrees
                .preview_merge_ref_into(&rp, &merge_ref, &br, &base)
        })
        .await
        .map_err(|e| ParleyError::Git(format!("preview merge join error: {e}")))?
    }

    pub async fn merge_room_message(
        &self,
        room_id: &str,
        msg_id: i64,
        req: RoomMergeRequest,
    ) -> Result<MergeResult> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(att_pre) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no mergeable branch attachment".to_string(),
            ));
        };
        if att_pre.kind != "code_change"
            || att_pre.edit_mode != RoomEditMode::Isolated
            || att_pre.branch_name.is_empty()
        {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be merged".to_string(),
            ));
        }
        let Some(vendor) = msg.sender.as_vendor() else {
            return Err(ParleyError::InvalidInput(
                "Change card is not owned by a vendor".to_string(),
            ));
        };

        if att_pre.merged {
            return Err(ParleyError::InvalidInput(
                "This change is already merged".to_string(),
            ));
        }
        if att_pre.unblocked_action == "discard" {
            return Err(ParleyError::InvalidInput(
                "This change was discarded".to_string(),
            ));
        }

        // Strict lock hierarchy: member_lock -> slot_lock -> direct_repo_rwlock(write).
        let member_lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
        let _member_guard = member_lock.lock().await;
        let rp = PathBuf::from(&att_pre.repo_path);
        let slot_lock = self.slot_resource_lock(&rp, vendor);
        let _slot_guard = slot_lock.lock().await;
        let direct_rw = self.direct_repo_rwlock(&rp);
        let _direct_write_guard = direct_rw.acquire(FolderLockMode::ExclusiveWrite).await;

        // Re-read after acquiring locks so concurrent merge/discard cannot race.
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        let Some(mut att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no mergeable branch attachment".to_string(),
            ));
        };
        if att.kind != "code_change"
            || att.edit_mode != RoomEditMode::Isolated
            || att.branch_name.is_empty()
        {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be merged".to_string(),
            ));
        }
        if att.merged {
            return Err(ParleyError::InvalidInput(
                "This change is already merged".to_string(),
            ));
        }
        if att.unblocked_action == "discard" {
            return Err(ParleyError::InvalidInput(
                "This change was discarded".to_string(),
            ));
        }

        let eng = self.clone();
        let cfg = self.config_snapshot();
        let rp_c = rp.clone();
        let att_c = att.clone();
        let no_ff = req.no_ff;
        let delete_branch = req.delete_branch;
        let (merge_res, target_sha) = tokio::task::spawn_blocking(move || -> Result<(MergeResult, String)> {
            // Merge this card's own commit (with any earlier unmerged turns beneath it), never the
            // member's later turns stacked on the same branch.
            let merge_ref = isolated_card_merge_ref(&att_c)?;
            let target_sha = resolve_commit(&rp_c, &merge_ref).unwrap_or_default();
            let mut merge_res = eng.inner.worktrees.merge_ref_into_main(
                &rp_c,
                &merge_ref,
                &att_c.branch_name,
                &att_c.base_branch,
                no_ff,
            )?;

            if delete_branch {
                let tip = resolve_commit(&rp_c, &att_c.branch_name).unwrap_or_default();
                if !target_sha.is_empty() && tip != target_sha {
                    merge_res.warnings.push(format!(
                        "`{}` 上还有后面几轮没合并的改动，分支保留。",
                        att_c.branch_name
                    ));
                } else {
                    let wt = WorktreeManager::worktree_path_for(&cfg, &rp_c, vendor.as_str());
                    match eng
                        .inner
                        .worktrees
                        .delete_merged_branch(&rp_c, &att_c.branch_name, Some(&wt))
                    {
                        Ok(()) => merge_res.branch_deleted = true,
                        Err(warn) => merge_res.warnings.push(warn),
                    }
                }
            }
            Ok((merge_res, target_sha))
        })
        .await
        .map_err(|e| ParleyError::Git(format!("room merge join error: {e}")))??;

        // This card, and every earlier unmerged card of the same branch the merge covered.
        att.merged = true;
        att.merge_commit = merge_res.merge_commit.clone();
        let updated_msg = self
            .inner
            .storage
            .update_room_message_attachment(msg_id, &att)?;
        self.inner.events.emit(
            "room.message.updated",
            json!({ "room_id": room_id, "message": updated_msg }),
            room_id,
        );
        if !target_sha.is_empty() {
            let candidates: Vec<(i64, RoomAttachment)> = self
                .inner
                .storage
                .list_room_attachment_messages(room_id)?
                .into_iter()
                .filter_map(|rec| {
                    let other = rec.attachment?;
                    if rec.msg_id != msg_id
                        && other.kind == "code_change"
                        && other.edit_mode == RoomEditMode::Isolated
                        && other.repo_path == att.repo_path
                        && other.branch_name == att.branch_name
                        && !other.merged
                        && other.unblocked_action != "discard"
                        && !other.commit_sha.is_empty()
                    {
                        Some((rec.msg_id, other))
                    } else {
                        None
                    }
                })
                .collect();
            if !candidates.is_empty() {
                let rp_cov = rp.clone();
                let target_cov = target_sha.clone();
                let covered_list = tokio::task::spawn_blocking(move || {
                    candidates
                        .into_iter()
                        .filter(|(_, other)| is_ancestor(&rp_cov, &other.commit_sha, &target_cov))
                        .collect::<Vec<_>>()
                })
                .await
                .map_err(|e| ParleyError::Git(format!("covered-card check join error: {e}")))?;

                for (cid, mut other) in covered_list {
                    other.merged = true;
                    other.merge_commit = merge_res.merge_commit.clone();
                    let updated = self
                        .inner
                        .storage
                        .update_room_message_attachment(cid, &other)?;
                    self.inner.events.emit(
                        "room.message.updated",
                        json!({ "room_id": room_id, "message": updated }),
                        room_id,
                    );
                }
            }
        }

        Ok(merge_res)
    }

    pub async fn unblock_room_message(
        &self,
        room_id: &str,
        msg_id: i64,
        action: UnblockAction,
    ) -> Result<RoomMessageRecord> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(att_pre) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no safety-blocked attachment".to_string(),
            ));
        };
        if att_pre.kind != "safety_blocked" {
            return Err(ParleyError::InvalidInput(
                "Attachment is not in safety_blocked state".to_string(),
            ));
        }
        let Some(vendor) = msg.sender.as_vendor() else {
            return Err(ParleyError::InvalidInput(
                "Blocked attachment has no vendor".to_string(),
            ));
        };

        let rp = PathBuf::from(&att_pre.repo_path);
        // Lock hierarchy: member_lock -> slot_lock (Isolated) or direct_repo_rwlock (Direct).
        let member_lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
        let _member_guard = member_lock.lock().await;
        let _slot_guard = if matches!(action, UnblockAction::ApplyPatch)
            && att_pre.edit_mode == RoomEditMode::Isolated
        {
            Some(self.slot_resource_lock(&rp, vendor).lock_owned().await)
        } else {
            None
        };
        let _direct_write_guard = if matches!(action, UnblockAction::ApplyPatch)
            && att_pre.edit_mode == RoomEditMode::Direct
        {
            Some(
                self.direct_repo_rwlock(&rp)
                    .acquire(FolderLockMode::ExclusiveWrite)
                    .await,
            )
        } else {
            None
        };

        // Re-read after acquiring locks so duplicate concurrent ApplyPatch/Discard calls fail cleanly.
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        let Some(mut att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no safety-blocked attachment".to_string(),
            ));
        };
        if att.kind != "safety_blocked" {
            return Err(ParleyError::InvalidInput(
                "Attachment is not in safety_blocked state".to_string(),
            ));
        }

        match action {
            UnblockAction::Discard => {
                att.unblocked_action = "discard".to_string();
                att.warnings.push("已人工丢弃被拦截的变更补丁。".to_string());
            }
            UnblockAction::ApplyPatch => {
                if att.blocked_patch_path.is_empty()
                    || !Path::new(&att.blocked_patch_path).is_file()
                {
                    return Err(ParleyError::NotFound(
                        "blocked.patch file not found on disk".to_string(),
                    ));
                }
                let patch_raw =
                    std::fs::read_to_string(&att.blocked_patch_path).unwrap_or_default();
                let parsed = parse_unified_diff(&patch_raw, 2000);
                if att.edit_mode == RoomEditMode::Isolated {
                    let eng = self.clone();
                    let cfg = self.config_snapshot();
                    let (rcfg, _) = RepoConfig::load_for_run(&cfg, &rp);
                    let br = att.branch_name.clone();
                    let base = att.base_branch.clone();
                    let patch_p = att.blocked_patch_path.clone();
                    let rp_c = rp.clone();
                    let rid_owned = room_id.to_string();
                    let (turn_base_sha, commit_sha, diff_stat) =
                        tokio::task::spawn_blocking(move || -> Result<(String, String, String)> {
                            let base_ref = if base.is_empty() {
                                get_current_branch(&rp_c)?
                            } else {
                                base
                            };
                            let slot = eng.inner.worktrees.ensure_slot(
                                &cfg,
                                &rp_c,
                                vendor.as_str(),
                                &base_ref,
                                &rcfg,
                            )?;
                            let wt = PathBuf::from(&slot.worktree_path);
                            if branch_exists(&rp_c, &br) {
                                run_git(&wt, &["switch", "--quiet", &br], true)?;
                            } else {
                                run_git(&wt, &["switch", "-c", &br, &base_ref], true)?;
                            }
                            run_git(&wt, &["reset", "--hard", "HEAD"], true)?;
                            run_git(&wt, &["clean", "-fd"], true)?;
                            let before = run_git(&wt, &["rev-parse", "HEAD"], true)?
                                .stdout
                                .trim()
                                .to_string();
                            let apply_res = (|| -> Result<String> {
                                run_git(
                                    &wt,
                                    &["apply", "--check", "--binary", "--whitespace=nowarn", &patch_p],
                                    true,
                                )?;
                                run_git(
                                    &wt,
                                    &["apply", "--binary", "--whitespace=nowarn", &patch_p],
                                    true,
                                )?;
                                run_git(&wt, &["add", "-A"], true)?;
                                let cmsg = format!("parley({rid_owned}): manual unblock msg {msg_id}");
                                run_git_with_fallback_identity(&wt, &["commit", "-m", &cmsg], true)?;
                                Ok(run_git(&wt, &["rev-parse", "HEAD"], true)?
                                    .stdout
                                    .trim()
                                    .to_string())
                            })();
                            let sha = match apply_res {
                                Ok(s) => s,
                                Err(err) => {
                                    // Never leave partial/dirty files in the worktree slot.
                                    let _ = run_git(&wt, &["reset", "--hard", "HEAD"], false);
                                    let _ = run_git(&wt, &["clean", "-fd"], false);
                                    return Err(err);
                                }
                            };
                            let stat = eng.inner.worktrees.get_diff_stat(&rp_c, &before, &sha);
                            Ok((before, sha, stat))
                        })
                        .await
                        .map_err(|e| ParleyError::Git(format!("unblock join error: {e}")))??;

                    att.kind = "code_change".to_string();
                    att.commit_sha = commit_sha;
                    att.turn_base_sha = turn_base_sha;
                    // The applied patch is exactly this card's change.
                    att.diff_path = att.blocked_patch_path.clone();
                    att.total_files = parsed.total_files;
                    att.total_additions = parsed.total_additions;
                    att.total_deletions = parsed.total_deletions;
                    att.diff_stat = diff_stat;
                    att.unblocked_action = "apply_patch".to_string();
                    att.warnings
                        .push("已人工确认放行并提交被拦截的补丁。".to_string());
                } else {
                    let rp_c = rp.clone();
                    let patch_p = att.blocked_patch_path.clone();
                    tokio::task::spawn_blocking(move || -> Result<()> {
                        run_git(
                            &rp_c,
                            &["apply", "--check", "--binary", "--whitespace=nowarn", &patch_p],
                            true,
                        )?;
                        run_git(
                            &rp_c,
                            &["apply", "--binary", "--whitespace=nowarn", &patch_p],
                            true,
                        )?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("direct unblock join error: {e}")))??;
                    att.kind = "code_change".to_string();
                    att.diff_path = att.blocked_patch_path.clone();
                    att.total_files = parsed.total_files;
                    att.total_additions = parsed.total_additions;
                    att.total_deletions = parsed.total_deletions;
                    att.diff_stat = format!(
                        "{} file(s) changed, +{} -{}",
                        parsed.total_files, parsed.total_additions, parsed.total_deletions
                    );
                    att.unblocked_action = "apply_patch".to_string();
                    att.warnings
                        .push("已人工确认放行并在主目录应用补丁。".to_string());
                }
            }
        }

        let updated = self
            .inner
            .storage
            .update_room_message_attachment(msg_id, &att)?;
        self.inner.events.emit(
            "room.message.updated",
            json!({ "room_id": room_id, "message": updated }),
            room_id,
        );
        Ok(updated)
    }

    /// Throw away an isolated change card: move the member's branch back to before that turn
    /// (delete it when nothing is left), mark this card and the member's later turns stacked
    /// on it discarded, and leave a timeline note so every member knows the edits are gone.
    pub async fn discard_room_message(&self, room_id: &str, msg_id: i64) -> Result<RoomDiscardResult> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(att) = msg.attachment.clone() else {
            return Err(ParleyError::InvalidInput(
                "This message has no change card".to_string(),
            ));
        };
        if att.kind != "code_change" || att.edit_mode != RoomEditMode::Isolated || att.branch_name.is_empty() {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be discarded (direct edits use revert)".to_string(),
            ));
        }
        if att.merged {
            return Err(ParleyError::InvalidInput(
                "This change is already merged; revert it with git instead".to_string(),
            ));
        }
        let Some(vendor) = msg.sender.as_vendor() else {
            return Err(ParleyError::InvalidInput(
                "Change card is not owned by a vendor".to_string(),
            ));
        };
        if att.unblocked_action == "discard" {
            return Ok(RoomDiscardResult {
                room_id: room_id.to_string(),
                msg_id,
                branch_name: att.branch_name.clone(),
                branch_deleted: false,
                branch_tip: String::new(),
                discarded_msg_ids: Vec::new(),
                warnings: vec!["Already discarded".to_string()],
            });
        }

        // Same lock order as a turn: member, then its worktree slot. A running write turn of
        // this member finishes (and commits) before the branch moves.
        let member_lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
        let _member_guard = member_lock.lock().await;
        let rp = PathBuf::from(&att.repo_path);
        let slot_lock = self.slot_resource_lock(&rp, vendor);
        let _slot_guard = slot_lock.lock().await;

        // Re-read after acquiring locks so concurrent merge/discard cannot race.
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        let Some(att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no change card".to_string(),
            ));
        };
        if att.kind != "code_change"
            || att.edit_mode != RoomEditMode::Isolated
            || att.branch_name.is_empty()
        {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be discarded (direct edits use revert)"
                    .to_string(),
            ));
        }
        if att.merged {
            return Err(ParleyError::InvalidInput(
                "This change is already merged; revert it with git instead".to_string(),
            ));
        }
        if att.unblocked_action == "discard" {
            return Ok(RoomDiscardResult {
                room_id: room_id.to_string(),
                msg_id,
                branch_name: att.branch_name.clone(),
                branch_deleted: false,
                branch_tip: String::new(),
                discarded_msg_ids: Vec::new(),
                warnings: vec!["Already discarded".to_string()],
            });
        }

        let cfg = self.config_snapshot();
        let wt = WorktreeManager::worktree_path_for(&cfg, &rp, vendor.as_str());
        let att_c = att.clone();
        let rp_c = rp.clone();
        // -> (branch moved?, branch deleted?, new tip, warnings)
        let (moved, branch_deleted, branch_tip, mut warnings) =
            tokio::task::spawn_blocking(move || -> Result<(bool, bool, String, Vec<String>)> {
                let br = att_c.branch_name.as_str();
                let mut warns = Vec::new();
                if !branch_exists(&rp_c, br) {
                    warns.push(format!("`{br}` no longer exists; nothing to move."));
                    return Ok((false, true, String::new(), warns));
                }
                if !att_c.commit_sha.is_empty() && !is_ancestor(&rp_c, &att_c.commit_sha, br) {
                    warns.push(format!("This turn's commit is no longer on `{br}`; nothing to move."));
                    let tip = resolve_commit(&rp_c, br).unwrap_or_default();
                    return Ok((false, false, tip, warns));
                }
                let target = if !att_c.turn_base_sha.is_empty() {
                    att_c.turn_base_sha.clone()
                } else if !att_c.commit_sha.is_empty() {
                    resolve_commit(&rp_c, &format!("{}^", att_c.commit_sha)).ok_or_else(|| {
                        ParleyError::Git("Cannot find the commit before this turn".to_string())
                    })?
                } else {
                    return Err(ParleyError::Git(
                        "This card has no recorded commit; discard the branch with git".to_string(),
                    ));
                };
                // The member's slot usually has the branch checked out; git refuses to move or
                // delete a checked-out branch. The next turn switches back to it.
                detach_worktree_from_branch(&wt, br)?;
                let base = if att_c.base_branch.is_empty() {
                    get_current_branch(&rp_c)?
                } else {
                    att_c.base_branch.clone()
                };
                if branch_ahead_count_checked(&rp_c, &base, &target)? == 0 {
                    run_git(&rp_c, &["branch", "-D", br], true)?;
                    Ok((true, true, String::new(), warns))
                } else {
                    run_git(&rp_c, &["branch", "-f", br, &target], true)?;
                    Ok((true, false, target, warns))
                }
            })
            .await
            .map_err(|e| ParleyError::Git(format!("discard join error: {e}")))??;

        // This card, plus EVERY unmerged card of the same branch whose commit is no longer on
        // the branch (including older `safety_blocked` cards manually applied on top of this turn).
        let candidates: Vec<(i64, RoomAttachment)> = self
            .inner
            .storage
            .list_room_attachment_messages(room_id)?
            .into_iter()
            .filter_map(|rec| {
                let other = rec.attachment?;
                let same_branch = other.kind == "code_change"
                    && other.edit_mode == RoomEditMode::Isolated
                    && other.repo_path == att.repo_path
                    && other.branch_name == att.branch_name
                    && !other.merged
                    && other.unblocked_action != "discard";
                if same_branch {
                    Some((rec.msg_id, other))
                } else {
                    None
                }
            })
            .collect();
        let rp_check = rp.clone();
        let br_check = att.branch_name.clone();
        let gone_cards = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter(|(cid, other)| {
                    *cid == msg_id
                        || if !other.commit_sha.is_empty() {
                            branch_deleted || !is_ancestor(&rp_check, &other.commit_sha, &br_check)
                        } else {
                            *cid > msg_id
                        }
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| ParleyError::Git(format!("discard stacked-card check join error: {e}")))?;

        let mut discarded = Vec::new();
        for (cid, mut other) in gone_cards {
            other.unblocked_action = "discard".to_string();
            other.warnings.push(if cid == msg_id {
                "已丢弃这一轮的改动。".to_string()
            } else {
                format!("它叠在第 {msg_id} 条的改动之上，已一起丢弃。")
            });
            let updated = self
                .inner
                .storage
                .update_room_message_attachment(cid, &other)?;
            self.inner.events.emit(
                "room.message.updated",
                json!({ "room_id": room_id, "message": updated }),
                room_id,
            );
            discarded.push(cid);
        }

        // Tell every member (the author's session still remembers making those edits).
        if moved {
            let where_now = if branch_deleted {
                "the branch was deleted, so the next write turn starts fresh from the base branch".to_string()
            } else {
                format!("the branch is back at {}", &branch_tip[..branch_tip.len().min(10)])
            };
            let note = format!(
                "[Workspace] The user discarded {}'s code change from message #{msg_id} on `{}`{}; {where_now}. Those edits no longer exist.",
                vendor.display_name(),
                att.branch_name,
                if discarded.len() > 1 { " together with the later turns stacked on it" } else { "" },
            );
            let summary = format!(
                "已丢弃 {} 在 {} 上的改动（第 {msg_id} 条{}）",
                vendor.display_name(),
                att.branch_name,
                if discarded.len() > 1 { "及之后叠在上面的轮次" } else { "" }
            );
            match self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: room_id.to_string(),
                sender: RoomSender::System,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: note,
                mentions: Vec::new(),
                reply_to_msg_id: Some(msg_id),
                auto_round: 0,
                attachment: Some(RoomAttachment {
                    kind: "change_discarded".to_string(),
                    edit_mode: RoomEditMode::Isolated,
                    repo_path: att.repo_path.clone(),
                    branch_name: att.branch_name.clone(),
                    summary,
                    ..Default::default()
                }),
                images: Vec::new(),
            }) {
                Ok(note_msg) => {
                    self.inner.events.emit(
                        "room.message.created",
                        json!({ "room_id": room_id, "message": note_msg }),
                        room_id,
                    );
                }
                Err(e) => warnings.push(format!("Could not add the timeline note: {e}")),
            }
        }

        Ok(RoomDiscardResult {
            room_id: room_id.to_string(),
            msg_id,
            branch_name: att.branch_name.clone(),
            branch_deleted,
            branch_tip,
            discarded_msg_ids: discarded,
            warnings,
        })
    }

    pub async fn revert_room_message(
        &self,
        room_id: &str,
        msg_id: i64,
    ) -> Result<RoomRevertResult> {
        self.revert_room_message_with_options(room_id, msg_id, false)
            .await
    }

    pub async fn revert_room_message_with_options(
        &self,
        room_id: &str,
        msg_id: i64,
        force: bool,
    ) -> Result<RoomRevertResult> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no code change attachment".to_string(),
            ));
        };
        if att.edit_mode != RoomEditMode::Direct {
            return Err(ParleyError::InvalidInput(
                "Only direct-edit change cards support in-place revert".to_string(),
            ));
        }
        if att.reverted {
            return Ok(RoomRevertResult {
                room_id: room_id.to_string(),
                msg_id,
                reverted: true,
                restored_files: Vec::new(),
                deleted_files: Vec::new(),
                conflict_files: Vec::new(),
                warnings: vec!["Already reverted".to_string()],
            });
        }
        if att.direct_snapshot_path.is_empty() || !Path::new(&att.direct_snapshot_path).is_file() {
            return Err(ParleyError::NotFound(
                "Direct-edit revert manifest not found on disk".to_string(),
            ));
        }

        let raw = std::fs::read_to_string(&att.direct_snapshot_path)?;
        let manifest: DirectRevertManifest = serde_json::from_str(&raw)?;
        let rp = PathBuf::from(&manifest.repo_path);
        let rw = self.direct_repo_rwlock(&rp);
        let _guard = rw.acquire(FolderLockMode::ExclusiveWrite).await;

        // Re-read after acquiring write lock so duplicate concurrent reverts stay idempotent.
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        let Some(mut att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no code change attachment".to_string(),
            ));
        };
        if att.reverted {
            return Ok(RoomRevertResult {
                room_id: room_id.to_string(),
                msg_id,
                reverted: true,
                restored_files: Vec::new(),
                deleted_files: Vec::new(),
                conflict_files: Vec::new(),
                warnings: vec!["Already reverted".to_string()],
            });
        }

        if !force {
            let manifest_check = manifest.clone();
            let conflict_files =
                tokio::task::spawn_blocking(move || check_direct_revert_conflicts(&manifest_check))
                    .await
                    .map_err(|e| ParleyError::Git(format!("revert conflict check join error: {e}")))?;
            if !conflict_files.is_empty() {
                return Ok(RoomRevertResult {
                    room_id: room_id.to_string(),
                    msg_id,
                    reverted: false,
                    restored_files: Vec::new(),
                    deleted_files: Vec::new(),
                    warnings: vec![format!(
                        "Revert aborted: {} file(s) changed since this turn finished ({}). Pass force=true to overwrite newer edits.",
                        conflict_files.len(),
                        conflict_files.join(", ")
                    )],
                    conflict_files,
                });
            }
        }

        let (restored_files, deleted_files, warnings) = tokio::task::spawn_blocking(move || {
            let commit_warning = undo_direct_turn_commits(&manifest);
            let (restored, deleted, mut warnings) = apply_direct_revert_manifest(&manifest);
            if let Some(w) = commit_warning {
                warnings.insert(0, w);
            }
            (restored, deleted, warnings)
        })
        .await
        .map_err(|e| ParleyError::Git(format!("revert join error: {e}")))?;

        att.reverted = true;
        let updated = self
            .inner
            .storage
            .update_room_message_attachment(msg_id, &att)?;
        if warnings.is_empty() {
            let snap_dir = self
                .config_snapshot()
                .room_data_dir(room_id)
                .join("snapshots")
                .join(format!("msg_{msg_id}"));
            let _ = std::fs::remove_dir_all(&snap_dir);
        }
        self.inner.events.emit(
            "room.message.updated",
            json!({ "room_id": room_id, "message": updated }),
            room_id,
        );

        Ok(RoomRevertResult {
            room_id: room_id.to_string(),
            msg_id,
            reverted: true,
            restored_files,
            deleted_files,
            conflict_files: Vec::new(),
            warnings,
        })
    }

    // --- Workspace Health & Recovery (P0-4) ---

    /// Inspect a room's workspace health: detects paused Git operations (`MERGE_HEAD`, rebase,
    /// cherry-pick, revert) in the bound repository, and (in `Isolated` mode) checks each enabled
    /// vendor's worktree slot for quarantine, dirty/untracked files, or paused Git ops while
    /// skipping any vendor with an active in-flight turn.
    pub fn get_room_workspace_health(&self, room_id: &str) -> Result<RoomWorkspaceHealth> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if room.repo_path.trim().is_empty() {
            return Ok(RoomWorkspaceHealth {
                room_id: room.room_id,
                repo_path: String::new(),
                paused_git_op: None,
                broken_slots: Vec::new(),
            });
        }

        let norm_repo = normalize_path(Path::new(&room.repo_path));
        if !is_git_repo(&norm_repo) {
            return Ok(RoomWorkspaceHealth {
                room_id: room.room_id,
                repo_path: norm_repo.to_string_lossy().to_string(),
                paused_git_op: None,
                broken_slots: Vec::new(),
            });
        }
        let repo_key = norm_repo.to_string_lossy().to_string();
        let paused_git_op = if norm_repo.is_dir() {
            detect_paused_git_op(&norm_repo).map(|kind| PausedGitOp {
                detail: describe_paused_git_op(&kind),
                kind,
            })
        } else {
            None
        };

        let mut broken_slots = Vec::new();
        if room.edit_mode == RoomEditMode::Isolated {
            let cfg = self.config_snapshot();
            let ctrl = self.room_control(room_id);
            let members = self.inner.storage.list_room_members(room_id)?;
            for member in members.into_iter().filter(|m| m.enabled) {
                let vendor = member.vendor;
                if ctrl.has_active_vendor_run(vendor) {
                    continue;
                }
                let slot_lock = self.slot_resource_lock(&norm_repo, vendor);
                let Ok(_slot_guard) = slot_lock.try_lock() else {
                    continue;
                };
                let slot = self.inner.storage.get_slot(&repo_key, vendor.as_str())?;
                let candidate_wt = slot
                    .as_ref()
                    .filter(|s| !s.worktree_path.trim().is_empty())
                    .map(|s| PathBuf::from(&s.worktree_path))
                    .unwrap_or_else(|| {
                        WorktreeManager::worktree_path_for(&cfg, &norm_repo, vendor.as_str())
                    });
                let validated_wt = validate_managed_worktree_path(&cfg, &norm_repo, &candidate_wt);
                let wt_path = validated_wt
                    .as_ref()
                    .cloned()
                    .unwrap_or_else(|_| candidate_wt.clone());
                let quarantined = slot.as_ref().map(|s| s.quarantined).unwrap_or(false);
                let quarantine_reason = slot
                    .as_ref()
                    .map(|s| s.quarantine_reason.clone())
                    .unwrap_or_default();
                let (dirty_files, paused_op) = if validated_wt.is_ok()
                    && wt_path
                        .join(".git")
                        .symlink_metadata()
                        .map(|m| m.file_type().is_file())
                        .unwrap_or(false)
                {
                    (
                        list_dirty_worktree_files(&wt_path).unwrap_or_default(),
                        detect_paused_git_op(&wt_path),
                    )
                } else {
                    (Vec::new(), None)
                };

                if quarantined || !dirty_files.is_empty() || paused_op.is_some() {
                    let mut reasons: Vec<String> = Vec::new();
                    if quarantined {
                        if quarantine_reason.trim().is_empty() {
                            reasons.push("Slot is quarantined".to_string());
                        } else {
                            reasons.push(format!("Quarantined: {}", quarantine_reason.trim()));
                        }
                    }
                    if let Some(ref op) = paused_op {
                        reasons.push(format!("Paused git {op} in progress"));
                    }
                    if !dirty_files.is_empty() {
                        reasons.push(format!("{} dirty/untracked file(s)", dirty_files.len()));
                    }
                    broken_slots.push(BrokenSlotInfo {
                        vendor,
                        worktree_path: wt_path.to_string_lossy().to_string(),
                        quarantined,
                        dirty_files,
                        paused_op,
                        reason: reasons.join("; "),
                    });
                }
            }
        }

        Ok(RoomWorkspaceHealth {
            room_id: room.room_id,
            repo_path: room.repo_path,
            paused_git_op,
            broken_slots,
        })
    }

    /// Recover a broken or quarantined vendor worktree slot for a repo-bound room: optionally
    /// exports all dirty/untracked edits into `<parley_home>/data/recovery/*.patch`, resets &
    /// cleans the worktree (aborting any paused git op inside it), clears quarantine in SQLite,
    /// and emits `room.slot.recovered`.
    pub async fn recover_room_slot(
        &self,
        room_id: &str,
        vendor: Vendor,
        save_patch: bool,
    ) -> Result<SlotRecoveryResult> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if room.repo_path.trim().is_empty() {
            return Err(ParleyError::InvalidInput(
                "Pure discussion room has no repository worktree slot to recover".to_string(),
            ));
        }

        // Strict global lock hierarchy: member_lock (if vendor is in room) -> slot_lock.
        let _member_guard = if self
            .inner
            .storage
            .get_room_member(room_id, vendor)?
            .is_some()
        {
            Some(
                self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()))
                    .lock_owned()
                    .await,
            )
        } else {
            None
        };

        // Re-read room under lock in case it was deleted or detached while waiting.
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if room.repo_path.trim().is_empty() {
            return Err(ParleyError::InvalidInput(
                "Pure discussion room has no repository worktree slot to recover".to_string(),
            ));
        }

        let norm_repo = normalize_path(Path::new(&room.repo_path));
        if !is_git_repo(&norm_repo) {
            return Err(ParleyError::InvalidInput(
                "Room folder is not a Git repository; no worktree slot to recover".to_string(),
            ));
        }
        let repo_key = norm_repo.to_string_lossy().to_string();
        let slot_lock = self.slot_resource_lock(&norm_repo, vendor);
        let _slot_guard = slot_lock.lock().await;

        let cfg = self.config_snapshot();
        let slot = self.inner.storage.get_slot(&repo_key, vendor.as_str())?;
        let candidate_wt = slot
            .as_ref()
            .filter(|s| !s.worktree_path.trim().is_empty())
            .map(|s| PathBuf::from(&s.worktree_path))
            .unwrap_or_else(|| {
                WorktreeManager::worktree_path_for(&cfg, &norm_repo, vendor.as_str())
            });
        // Hard safety jail: NEVER run `git reset --hard` / `git clean -fd` on any path outside
        // `<PARLEY_HOME>/worktrees/` or on the user's main repository, even if SQLite was corrupted.
        let wt_path = validate_managed_worktree_path(&cfg, &norm_repo, &candidate_wt)?;

        let wt_for_task = wt_path.clone();
        let recovery_dir = cfg.data_dir().join("recovery");
        let slug = repo_slug(&norm_repo);
        let vendor_str = vendor.as_str().to_string();
        let (saved_patch_path, aborted_op, did_reset) =
            tokio::task::spawn_blocking(move || -> Result<(Option<String>, Option<String>, bool)> {
                let dot_git = wt_for_task.join(".git");
                let is_linked_wt = dot_git
                    .symlink_metadata()
                    .map(|m| m.file_type().is_file())
                    .unwrap_or(false);
                if !is_linked_wt {
                    if dot_git.exists() {
                        return Err(ParleyError::InvalidInput(format!(
                            "Refused to reset `{}`: `.git` is not a linked worktree file.",
                            wt_for_task.display()
                        )));
                    }
                    return Ok((None, None, false));
                }
                let saved = if save_patch {
                    let ts_ms = chrono::Utc::now().timestamp_millis();
                    let mut out_path =
                        recovery_dir.join(format!("{slug}_{vendor_str}_{ts_ms}.patch"));
                    if out_path.exists() {
                        let suffix = &Uuid::new_v4().simple().to_string()[..6];
                        out_path = recovery_dir
                            .join(format!("{slug}_{vendor_str}_{ts_ms}_{suffix}.patch"));
                    }
                    if export_dirty_worktree_patch(&wt_for_task, &out_path)? {
                        Some(out_path.to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let aborted = reset_and_clean_worktree(&wt_for_task)?;
                Ok((saved, aborted, true))
            })
            .await
            .map_err(|e| ParleyError::Git(format!("slot recovery join error: {e}")))??;

        let mut cleared_quarantine = false;
        if let Some(s) = slot {
            if s.quarantined {
                self.inner.storage.upsert_slot(
                    &repo_key,
                    vendor.as_str(),
                    &s.worktree_path,
                    s.port,
                    None,
                    Some(false),
                    Some(""),
                    Some(""),
                )?;
                cleared_quarantine = true;
                self.inner.events.emit(
                    "slot.updated",
                    json!({
                        "repo_path": repo_key,
                        "vendor": vendor.as_str(),
                        "quarantined": false,
                    }),
                    "",
                );
            }
        }

        let mut parts: Vec<String> = Vec::new();
        if let Some(ref op) = aborted_op {
            parts.push(format!("aborted paused git {op}"));
        }
        if let Some(ref p) = saved_patch_path {
            let fname = Path::new(p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(p.as_str());
            parts.push(format!("saved backup patch `{fname}`"));
        }
        if did_reset {
            parts.push("reset and cleaned worktree".to_string());
        }
        if cleared_quarantine {
            parts.push("cleared slot quarantine".to_string());
        }
        let message = if parts.is_empty() {
            format!("{} worktree slot is clean.", vendor.display_name())
        } else {
            format!("Recovered {} slot: {}.", vendor.display_name(), parts.join(", "))
        };

        let result = SlotRecoveryResult {
            room_id: room_id.to_string(),
            vendor,
            worktree_path: wt_path.to_string_lossy().to_string(),
            saved_patch_path,
            cleared_quarantine,
            aborted_op,
            message,
        };
        self.inner.events.emit(
            "room.slot.recovered",
            json!({
                "room_id": room_id,
                "vendor": vendor.as_str(),
                "result": &result,
            }),
            room_id,
        );
        Ok(result)
    }

    /// Abort a paused Git operation (`merge`, `rebase`, `cherry-pick`, or `revert`) in the room's
    /// bound main repository, emitting `room.git_op.aborted` and returning the aborted op kind.
    pub async fn abort_main_paused_git_op(&self, room_id: &str) -> Result<String> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if room.repo_path.trim().is_empty() {
            return Err(ParleyError::InvalidInput(
                "Pure discussion room has no bound repository".to_string(),
            ));
        }

        let repo_path = normalize_path(Path::new(&room.repo_path));
        let rw = self.direct_repo_rwlock(&repo_path);
        let _guard = rw.acquire(FolderLockMode::ExclusiveWrite).await;

        let rp_c = repo_path.clone();
        let op_kind = tokio::task::spawn_blocking(move || abort_paused_git_op(&rp_c))
            .await
            .map_err(|e| ParleyError::Git(format!("abort git op join error: {e}")))??;

        self.inner.events.emit(
            "room.git_op.aborted",
            json!({
                "room_id": room_id,
                "repo_path": repo_path.to_string_lossy(),
                "op": &op_kind,
            }),
            room_id,
        );
        Ok(op_kind)
    }
}

fn describe_paused_git_op(kind: &str) -> String {
    match kind {
        "merge" => "Paused git merge in progress (MERGE_HEAD present)".to_string(),
        "rebase" => "Paused git rebase in progress".to_string(),
        "cherry-pick" => "Paused git cherry-pick in progress (CHERRY_PICK_HEAD present)".to_string(),
        "revert" => "Paused git revert in progress (REVERT_HEAD present)".to_string(),
        other => format!("Paused git operation `{other}` in progress"),
    }
}

fn component_eq_platform(a: &std::path::Component<'_>, b: &std::path::Component<'_>) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn path_is_strict_descendant(parent: &Path, child: &Path) -> bool {
    let p_comps: Vec<_> = parent.components().collect();
    let c_comps: Vec<_> = child.components().collect();
    if p_comps.is_empty() || c_comps.len() <= p_comps.len() {
        return false;
    }
    p_comps
        .iter()
        .zip(c_comps.iter())
        .all(|(a, b)| component_eq_platform(a, b))
}

fn paths_equal_platform(a: &Path, b: &Path) -> bool {
    let a_comps: Vec<_> = a.components().collect();
    let b_comps: Vec<_> = b.components().collect();
    a_comps.len() == b_comps.len()
        && a_comps
            .iter()
            .zip(b_comps.iter())
            .all(|(x, y)| component_eq_platform(x, y))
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

/// Validates that `candidate` is strictly a Parley-managed linked worktree inside
/// `<PARLEY_HOME>/worktrees/`, never the user's main repository (or an ancestor of it),
/// and never a symlink/NTFS junction. Guards destructive operations like `git reset --hard`
/// + `git clean -fd` even if SQLite `worktree_slots.worktree_path` were tampered with.
fn validate_managed_worktree_path(
    cfg: &ParleyConfig,
    norm_repo: &Path,
    candidate: &Path,
) -> Result<PathBuf> {
    if candidate.as_os_str().is_empty() {
        return Err(ParleyError::InvalidInput(
            "Refused worktree operation: empty worktree path.".to_string(),
        ));
    }
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ParleyError::InvalidInput(format!(
            "Refused worktree operation: path `{}` contains `..` traversal.",
            candidate.display()
        )));
    }
    if is_symlink_or_reparse(candidate) {
        return Err(ParleyError::InvalidInput(format!(
            "Refused worktree operation: path `{}` is a symlink or reparse point.",
            candidate.display()
        )));
    }

    let wt_root = normalize_path(&cfg.worktrees_dir());
    let norm_cand = normalize_path(candidate);

    if !path_is_strict_descendant(&wt_root, &norm_cand) {
        return Err(ParleyError::InvalidInput(format!(
            "Refused worktree operation: `{}` is outside Parley's managed worktrees directory `{}`.",
            norm_cand.display(),
            wt_root.display()
        )));
    }
    if paths_equal_platform(&norm_cand, norm_repo) || path_is_strict_descendant(&norm_cand, norm_repo) {
        return Err(ParleyError::InvalidInput(format!(
            "Refused worktree operation: `{}` overlaps the main repository `{}`.",
            norm_cand.display(),
            norm_repo.display()
        )));
    }

    let dot_git = norm_cand.join(".git");
    if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
        if !meta.file_type().is_file() || is_symlink_or_reparse(&dot_git) {
            return Err(ParleyError::InvalidInput(format!(
                "Refused worktree operation: `{}` does not contain a linked worktree `.git` file.",
                norm_cand.display()
            )));
        }
    }

    Ok(norm_cand)
}

/// Collect every `msg_*_<vendor>.jsonl` transcript file directly inside a room's `room_data_dir`.
fn collect_room_jsonl_files(room_data_dir: &Path) -> Vec<(Vendor, PathBuf)> {
    let mut out = Vec::new();
    if !room_data_dir.is_dir() || is_symlink_or_reparse(room_data_dir) {
        return out;
    }
    let Ok(entries) = std::fs::read_dir(room_data_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || is_symlink_or_reparse(&p) {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("msg_") {
            continue;
        }
        let vendor = if name.ends_with("_claude.jsonl") {
            Some(Vendor::Claude)
        } else if name.ends_with("_agy.jsonl") {
            Some(Vendor::Agy)
        } else if name.ends_with("_codex.jsonl") {
            Some(Vendor::Codex)
        } else {
            None
        };
        if let Some(v) = vendor {
            out.push((v, p));
        }
    }
    out
}

/// Extract all distinct `(Vendor, session_id)` pairs (including Antigravity subagent child
/// `conversation_id`s) referenced inside room `msg_*_<vendor>.jsonl` transcript files.
///
/// Reads in bounded-memory streaming chunks and skips giant >512 KiB lines (e.g. embedded base64
/// image blobs) because session/conversation IDs always appear in compact `init`, `step_update`,
/// `thread.started`, or `result` lines.
fn discover_sessions_from_room_log_files(files: &[(Vendor, PathBuf)]) -> Vec<(Vendor, String)> {
    use std::io::BufRead;

    const MAX_LINE_BYTES: usize = 512 * 1024;
    let mut seen: HashSet<(Vendor, String)> = HashSet::new();
    let mut out: Vec<(Vendor, String)> = Vec::new();
    let mut push_sid = |vendor: Vendor, raw: &str| {
        let s = raw.trim();
        if s.is_empty() || s.len() > 128 {
            return;
        }
        if seen.insert((vendor, s.to_string())) {
            out.push((vendor, s.to_string()));
        }
    };

    for (vendor, path) in files {
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let mut reader = std::io::BufReader::new(file);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut buf) else {
                break;
            };
            if n == 0 {
                break;
            }
            if buf.len() > MAX_LINE_BYTES {
                continue;
            }
            let Ok(line) = std::str::from_utf8(&buf) else {
                continue;
            };
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            let maybe_has_id = match vendor {
                Vendor::Claude => {
                    trimmed.contains("\"session_id\"") || trimmed.contains("\"sessionId\"")
                }
                Vendor::Agy => {
                    trimmed.contains("\"conversation_id\"") || trimmed.contains("\"subagent_info\"")
                }
                Vendor::Codex => {
                    trimmed.contains("\"thread_id\"") || trimmed.contains("\"session_id\"")
                }
            };
            if !maybe_has_id {
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            match vendor {
                Vendor::Claude => {
                    if let Some(sid) = obj
                        .get("session_id")
                        .or_else(|| obj.get("sessionId"))
                        .and_then(serde_json::Value::as_str)
                    {
                        push_sid(Vendor::Claude, sid);
                    }
                }
                Vendor::Agy => {
                    if let Some(cid) = obj
                        .get("conversation_id")
                        .and_then(serde_json::Value::as_str)
                    {
                        push_sid(Vendor::Agy, cid);
                    }
                    if let Some(su) = obj
                        .get("step_update")
                        .and_then(serde_json::Value::as_object)
                    {
                        if let Some(cid) = su
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                        {
                            push_sid(Vendor::Agy, cid);
                        }
                        if let Some(subs) = su
                            .get("subagent_info")
                            .and_then(|si| si.get("subagents"))
                            .and_then(serde_json::Value::as_array)
                        {
                            for sub in subs {
                                if let Some(cid) = sub
                                    .get("conversation_id")
                                    .and_then(serde_json::Value::as_str)
                                {
                                    push_sid(Vendor::Agy, cid);
                                }
                            }
                        }
                    }
                    if let Some(res) = obj.get("result").and_then(serde_json::Value::as_object) {
                        if let Some(cid) = res
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                        {
                            push_sid(Vendor::Agy, cid);
                        }
                    }
                }
                Vendor::Codex => {
                    if let Some(sid) = obj
                        .get("thread_id")
                        .or_else(|| obj.get("session_id"))
                        .and_then(serde_json::Value::as_str)
                    {
                        push_sid(Vendor::Codex, sid);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod direct_commit_helper_tests {
    use super::*;

    /// In a folder over the fingerprint cap, deleting a file lets an older one slide into view.
    /// It counted as created by the turn, and reverting the turn deleted it.
    #[test]
    fn capped_fingerprint_does_not_mistake_old_files_for_new_ones() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c", "old"] {
            std::fs::write(tmp.path().join(name), name).unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::SystemTime::now();
        let hash = |n: &str| disk_file_hash_or_missing(&tmp.path().join(n)).unwrap();
        let baseline: BTreeMap<String, String> =
            ["a", "b", "c"].iter().map(|n| (n.to_string(), hash(n))).collect();
        std::thread::sleep(Duration::from_millis(50));
        std::fs::remove_file(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("new"), "new").unwrap();
        // `c` fell out of the capped walk, `old` and `new` came in.
        let mut after: BTreeMap<String, String> =
            ["b", "old", "new"].iter().map(|n| (n.to_string(), hash(n))).collect();
        reconcile_capped_fingerprint(tmp.path(), &baseline, &mut after, started, 3);
        let names: Vec<&str> = after.keys().map(String::as_str).collect();
        assert_eq!(names, vec!["b", "c", "new"], "only `a` is gone, only `new` is new");
    }

    #[test]
    fn unquote_git_c_string_handles_escapes_and_octal_utf8() {
        let (s, rest) = unquote_git_c_string(r#""b/dir/quote\"and\\slash\t\344\270\255.txt" tail"#)
            .expect("must parse C-quoted string");
        assert_eq!(s, "b/dir/quote\"and\\slash\t中.txt");
        assert_eq!(rest, " tail");
    }

    #[test]
    fn filter_unified_diff_handles_spaces_and_c_quoted_headers_without_dropping_next_hunk() {
        let raw = concat!(
            "diff --git a/dir with space/skip me.txt b/dir with space/skip me.txt\n",
            "--- a/dir with space/skip me.txt\t\n",
            "+++ b/dir with space/skip me.txt\t\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "diff --git \"a/keep\\\"quoted.txt\" \"b/keep\\\"quoted.txt\"\n",
            "--- \"a/keep\\\"quoted.txt\"\n",
            "+++ \"b/keep\\\"quoted.txt\"\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
            "diff --git \"a/drop\\\"quoted.txt\" \"b/drop\\\"quoted.txt\"\n",
            "--- \"a/drop\\\"quoted.txt\"\n",
            "+++ \"b/drop\\\"quoted.txt\"\n",
            "@@ -1 +1 @@\n",
            "-x\n",
            "+y\n",
            "diff --git a/plain.txt b/plain.txt\n",
            "--- a/plain.txt\n",
            "+++ b/plain.txt\n",
            "@@ -1 +1 @@\n",
            "-p\n",
            "+q\n",
        );
        let excluded: BTreeSet<String> = [
            "dir with space/skip me.txt".to_string(),
            "drop\"quoted.txt".to_string(),
        ]
        .into_iter()
        .collect();
        let filtered = filter_unified_diff_excluding_paths(raw, &excluded);
        assert!(!filtered.contains("skip me.txt"), "{filtered}");
        assert!(!filtered.contains("drop\\\"quoted.txt"), "{filtered}");
        assert!(
            filtered.contains("diff --git \"a/keep\\\"quoted.txt\" \"b/keep\\\"quoted.txt\""),
            "C-quoted section after skipped section must NOT be dropped: {filtered}"
        );
        assert!(filtered.contains("+b\n"), "{filtered}");
        assert!(filtered.contains("diff --git a/plain.txt b/plain.txt"), "{filtered}");
        assert!(filtered.contains("+q\n"), "{filtered}");
    }

    #[test]
    fn parse_raw_diff_z_preserves_spaces_quotes_deletes_and_skips_gitlinks() {
        let oid_a = "1111111111111111111111111111111111111111";
        let oid_b = "2222222222222222222222222222222222222222";
        let oid_sub = "3333333333333333333333333333333333333333";
        let zero = "0000000000000000000000000000000000000000";
        let raw = format!(
            ":000000 100644 {zero} {oid_a} A\0dir with space/secret file.txt\0\n\
             :100644 000000 {oid_a} {zero} D\0 leading_space.txt \0\
             :100644 100644 {oid_a} {oid_b} M\0odd\"file.txt\0\
             :000000 160000 {zero} {oid_sub} A\0vendor/submod\0"
        );
        let mut added = BTreeSet::new();
        let mut deleted = BTreeSet::new();
        let mut blobs = BTreeMap::new();
        parse_raw_diff_z_into(&raw, &mut added, &mut deleted, &mut blobs);
        assert!(added.contains("dir with space/secret file.txt"));
        assert!(added.contains("odd\"file.txt"));
        assert!(added.contains("vendor/submod"));
        assert!(deleted.contains(" leading_space.txt "));
        assert!(blobs
            .get(oid_a)
            .is_some_and(|s| s.contains("dir with space/secret file.txt")));
        assert!(blobs.get(oid_b).is_some_and(|s| s.contains("odd\"file.txt")));
        assert!(!blobs.contains_key(oid_sub), "gitlink 160000 must not be queued for cat-file");
        assert!(!blobs.contains_key(zero), "deleted zero OID must not be queued for cat-file");
    }

    #[tokio::test]
    async fn batch_snapshot_gate_shared_read_guard_avoids_writer_stall() {
        let rw = Arc::new(FolderAccessLock::new());
        let shared_read = Arc::new(rw.acquire(FolderLockMode::ReadShared).await);
        let gate = BatchSnapshotGate::new(2);
        let p1 = BatchSnapshotParticipant::new(gate.clone());
        let p2 = BatchSnapshotParticipant::new(gate.clone());

        let s1_arrived = Arc::new(Notify::new());
        let writer_queued = Arc::new(Notify::new());
        let cancel = Arc::new(AtomicBool::new(false));

        let started = Instant::now();
        let r1 = Arc::clone(&shared_read);
        let s1_a = s1_arrived.clone();
        let c1 = cancel.clone();
        let h1 = tokio::spawn(async move {
            let _guard = r1;
            s1_a.notify_one();
            p1.arrive_and_wait(&c1, Duration::from_secs(5)).await;
        });

        // Wait until Sibling 1 enters the gate, then queue an exclusive writer
        // BEFORE Sibling 2 arrives. Because Sibling 2 already holds a clone of `shared_read`,
        // the writer cannot wedge between Sibling 1 and Sibling 2.
        s1_arrived.notified().await;
        let rw_w = rw.clone();
        let wq = writer_queued.clone();
        let writer_done = Arc::new(AtomicBool::new(false));
        let wd = writer_done.clone();
        let hw = tokio::spawn(async move {
            wq.notify_one();
            let _w = rw_w.acquire(FolderLockMode::ExclusiveWrite).await;
            wd.store(true, Ordering::SeqCst);
        });
        writer_queued.notified().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !writer_done.load(Ordering::SeqCst),
            "writer must wait while shared read guard is active"
        );

        let r2 = Arc::clone(&shared_read);
        let c2 = cancel.clone();
        let h2 = tokio::spawn(async move {
            let _guard = r2;
            p2.arrive_and_wait(&c2, Duration::from_secs(5)).await;
        });
        drop(shared_read);

        tokio::time::timeout(Duration::from_secs(1), async {
            h1.await.unwrap();
            h2.await.unwrap();
        })
        .await
        .expect("BatchSnapshotGate with shared read guard must not stall 5s behind writer");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "expected instant wakeup, elapsed {:?}",
            started.elapsed()
        );
        tokio::time::timeout(Duration::from_secs(1), hw)
            .await
            .expect("writer must proceed once both siblings release shared read guard")
            .unwrap();
        assert!(writer_done.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn folder_access_lock_separates_readers_parallel_writers_and_exclusive_cancellably() {
        let lock = Arc::new(FolderAccessLock::new());

        // 1. Multiple ReadShared holders coexist concurrently.
        let r1 = lock.try_acquire(FolderLockMode::ReadShared).expect("r1");
        let r2 = lock.try_acquire(FolderLockMode::ReadShared).expect("r2");
        // ReadShared mutually excludes ParallelWriteShared AND ExclusiveWrite!
        assert!(
            lock.try_acquire(FolderLockMode::ParallelWriteShared).is_none(),
            "ParallelWriteShared must NOT share FolderAccessLock with ReadShared"
        );
        assert!(
            lock.try_acquire(FolderLockMode::ExclusiveWrite).is_none(),
            "ExclusiveWrite must NOT share FolderAccessLock with ReadShared"
        );
        drop(r1);
        drop(r2);

        // 2. Multiple ParallelWriteShared holders coexist concurrently.
        let pw1 = lock
            .try_acquire(FolderLockMode::ParallelWriteShared)
            .expect("pw1");
        let pw2 = lock
            .try_acquire(FolderLockMode::ParallelWriteShared)
            .expect("pw2");
        // ParallelWriteShared mutually excludes ReadShared AND ExclusiveWrite!
        assert!(
            lock.try_acquire(FolderLockMode::ReadShared).is_none(),
            "ReadShared must NOT share FolderAccessLock with ParallelWriteShared"
        );
        assert!(
            lock.try_acquire(FolderLockMode::ExclusiveWrite).is_none(),
            "ExclusiveWrite must NOT share FolderAccessLock with ParallelWriteShared"
        );

        // 3. Cancellable wait for ReadShared while ParallelWriteShared is held exits promptly
        //    on cancel without wedging subsequent acquisitions.
        let cancel_ro = Arc::new(AtomicBool::new(false));
        let cancel_ro_bg = cancel_ro.clone();
        let lock_ro = lock.clone();
        let h_ro = tokio::spawn(async move {
            lock_ro
                .acquire_cancellable(FolderLockMode::ReadShared, &cancel_ro_bg)
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_ro.store(true, Ordering::SeqCst);
        let ro_res = tokio::time::timeout(Duration::from_millis(500), h_ro)
            .await
            .expect("cancelled ReadShared wait must abort promptly")
            .unwrap();
        assert!(matches!(ro_res, Err(ParleyError::Cancelled(_))));

        // 4. Cancelling a waiting ExclusiveWrite cleans up `waiting_exclusive` so new
        //    ParallelWriteShared / ReadShared acquires are NOT starved or wedged.
        let cancel_ex = Arc::new(AtomicBool::new(false));
        let cancel_ex_bg = cancel_ex.clone();
        let lock_ex = lock.clone();
        let h_ex = tokio::spawn(async move {
            lock_ex
                .acquire_cancellable(FolderLockMode::ExclusiveWrite, &cancel_ex_bg)
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_ex.store(true, Ordering::SeqCst);
        let ex_res = tokio::time::timeout(Duration::from_millis(500), h_ex)
            .await
            .expect("cancelled ExclusiveWrite wait must abort promptly")
            .unwrap();
        assert!(matches!(ex_res, Err(ParleyError::Cancelled(_))));

        // Third ParallelWriteShared must succeed immediately once cancelled exclusive waiter drops.
        let pw3 = lock
            .try_acquire(FolderLockMode::ParallelWriteShared)
            .expect("cancelled ExclusiveWrite waiter must not starve ParallelWriteShared");
        drop(pw1);
        drop(pw2);
        drop(pw3);

        // 5. Once all parallel writers exit, ReadShared and ExclusiveWrite acquire cleanly.
        let r3 = lock.acquire(FolderLockMode::ReadShared).await;
        drop(r3);
        let ex = lock.acquire(FolderLockMode::ExclusiveWrite).await;
        assert!(lock.try_acquire(FolderLockMode::ReadShared).is_none());
        assert!(lock.try_acquire(FolderLockMode::ParallelWriteShared).is_none());
        drop(ex);
    }

    #[test]
    fn looks_like_explicit_blocker_ignores_code_blocks_quotes_and_negations() {
        // Quoted/fenced/inline-code occurrences must NOT trigger spurious stop-loss calls.
        assert!(!looks_like_explicit_blocker(
            "Found error string in source:\n```rust\npanic!(\"cannot proceed: missing key\");\n```"
        ));
        assert!(!looks_like_explicit_blocker(
            "> 旧日志提到：无法继续\n\n现在已经修复完毕。"
        ));
        assert!(!looks_like_explicit_blocker(
            "Updated the `cannot proceed` and `无法继续` log messages."
        ));
        // Negated prose must NOT trigger stop-loss.
        assert!(!looks_like_explicit_blocker(
            "已经检查完所有依赖，没有无法继续的问题，可直接合并。"
        ));
        assert!(!looks_like_explicit_blocker(
            "Everything is clear; we are not blocked pending user input and不再需要先确认。"
        ));
        // Genuine prose blockers MUST still trigger stop-loss.
        assert!(looks_like_explicit_blocker(
            "Blocked pending schema choice; cannot proceed until you pick option A or B."
        ));
        assert!(looks_like_explicit_blocker(
            "遇到生产库迁移风险，无法继续，请先确认是否允许破坏性变更。"
        ));
    }

    #[test]
    fn read_jailed_file_allows_external_abs_in_default_workspace_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let room_ws = tmp.path().join("room-ws");
        let ext_dir = tmp.path().join("ext-project");
        std::fs::create_dir_all(&room_ws).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();
        let ext_file = ext_dir.join("hello.py");
        std::fs::write(&ext_file, "print('hi')\nprint('ok')\n").unwrap();
        let ext_env = ext_dir.join(".env");
        std::fs::write(&ext_env, "SECRET=123\n").unwrap();

        let file_uri = format!(
            "file:///{}",
            ext_file.to_string_lossy().replace('\\', "/").trim_start_matches('/')
        );
        let env_uri = format!(
            "file:///{}",
            ext_env.to_string_lossy().replace('\\', "/").trim_start_matches('/')
        );

        // 1. Bound-repo room (`allow_external_abs = false`) MUST still reject external paths.
        let err = read_jailed_file_blocking("rm_1", &room_ws, &file_uri, None, None, false)
            .expect_err("bound repo must block external path");
        assert!(err.to_string().contains("outside room workspace"));

        // 2. Unbound default-workspace room (`allow_external_abs = true`) allows non-sensitive external file:///.
        let preview = read_jailed_file_blocking("rm_1", &room_ws, &file_uri, None, None, true)
            .expect("default workspace should preview external file:///");
        assert!(preview.content.contains("print('hi')"));
        assert!(!preview.rel_path.starts_with("file:///"));

        // 3. Sensitive external files (.env) MUST still be blocked even in default-workspace rooms.
        let env_err = read_jailed_file_blocking("rm_1", &room_ws, &env_uri, None, None, true)
            .expect_err("sensitive external file must be blocked");
        assert!(env_err.to_string().contains("sensitive path"));
    }

    #[test]
    fn ping_pong_guard_respects_code_progress_and_tool_work() {
        // 1. Pure talk-only alternating loop (A-B-A-B-A) trips immediately at 4 handoffs.
        let talk_only = vec![
            (Vendor::Agy, false),
            (Vendor::Claude, false),
            (Vendor::Agy, false),
            (Vendor::Claude, false),
        ];
        assert!(should_trigger_ping_pong_guard(&talk_only, Vendor::Agy, false));

        // 2. Read-only tool-running iterations do NOT trip prematurely at 4 handoffs,
        //    but still trip safely after 8 consecutive zero-commit handoffs (4 full exchanges).
        let with_tools_4 = vec![
            (Vendor::Claude, true),
            (Vendor::Agy, true),
            (Vendor::Claude, true),
            (Vendor::Agy, true),
        ];
        assert!(!should_trigger_ping_pong_guard(&with_tools_4, Vendor::Claude, true));

        let with_tools_8 = vec![
            (Vendor::Claude, true),
            (Vendor::Agy, true),
            (Vendor::Claude, true),
            (Vendor::Agy, true),
            (Vendor::Claude, true),
            (Vendor::Agy, true),
            (Vendor::Claude, true),
            (Vendor::Agy, true),
        ];
        assert!(should_trigger_ping_pong_guard(&with_tools_8, Vendor::Claude, true));

        // 3. Self-loop (A-A-A) trips when no code progress reset the history.
        let self_loop = vec![(Vendor::Claude, true), (Vendor::Claude, true)];
        assert!(should_trigger_ping_pong_guard(&self_loop, Vendor::Claude, true));

        // 4. `message_made_code_progress` recognizes real non-reverted `code_change` only.
        let mk_msg = |reverted: bool, files: usize| RoomMessageRecord {
            msg_id: 49,
            display_seq: Some(49),
            room_id: "rm_1".into(),
            sender: RoomSender::Vendor(Vendor::Agy),
            status: RoomMessageStatus::Done,
            mode: RoomTurnMode::Write,
            content_md: String::new(),
            mentions: vec![],
            reply_to_msg_id: None,
            auto_round: 4,
            attachment: Some(crate::rooms::models::RoomAttachment {
                kind: "code_change".into(),
                total_files: files,
                reverted,
                ..Default::default()
            }),
            images: vec![],
            duration_sec: 10.0,
            input_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            error: String::new(),
            created_at: String::new(),
            finished_at: String::new(),
            steps: vec![],
        };
        assert!(message_made_code_progress(&mk_msg(false, 13)));
        assert!(!message_made_code_progress(&mk_msg(true, 13)));
        assert!(!message_made_code_progress(&mk_msg(false, 0)));
    }
}
