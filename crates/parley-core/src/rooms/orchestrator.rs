//! Multi-AI group chat room engine, incremental cache-preserving sync, and auto-chat orchestrator.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::config::{normalize_path, repo_slug, to_posix_string, RepoConfig};
use crate::diff_parser::parse_unified_diff;
use crate::engine::ParleyEngine;
use crate::error::{ParleyError, Result};
use crate::events::{parse_room_stream_line, RoomStreamChunk};
use crate::git_ops::{
    branch_exists, build_seat_env, get_current_branch, get_dirty_files, run_git, validate_git_repo,
    worktree_fingerprint,
};
use crate::models::{
    JobKind, MergePreview, MergeResult, StructuredDiff, UnblockAction, Vendor,
};
use crate::rooms::models::{
    CreateRoomRequest, RoomAttachment, RoomDeleteResult, RoomDetail, RoomEditMode,
    RoomMemberRecord, RoomMergeRequest, RoomMessageRecord, RoomMessageStatus, RoomRecord,
    RoomResetResult, RoomRevertResult, RoomSender, RoomTurnMode, RoomWaitRequest, RoomWaitResult,
    SendRoomMessageRequest, SendRoomMessageResult, UpdateRoomMemberRequest, UpdateRoomRequest,
};
use crate::rooms::prompt::{
    build_room_turn_prompt, resolve_auto_chat_targets, resolve_user_targets,
};
use crate::rooms::storage::{
    NewRoomMessage, NewRoomRecord, RoomMemberUpdateFields, RoomMessageFinish, RoomUpdateFields,
};
use crate::runners::TurnRequest;
use crate::safety::{scan_direct_paths, stage_scan_and_commit};
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

/// Per-room runtime coordinator for cancellation, auto-chat generations, and active turn tracking.
pub(crate) struct RoomControl {
    pub generation: AtomicU64,
    pub active_orchestrations: AtomicUsize,
    pub auto_chat_round: AtomicU8,
    pub active_cancels: Mutex<HashMap<i64, Arc<AtomicBool>>>,
    pub tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl RoomControl {
    pub fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            active_orchestrations: AtomicUsize::new(0),
            auto_chat_round: AtomicU8::new(0),
            active_cancels: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
        }
    }

    pub fn active_run_count(&self) -> usize {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .len()
    }

    pub fn is_busy(&self) -> bool {
        self.active_orchestrations.load(Ordering::SeqCst) > 0 || self.active_run_count() > 0
    }

    pub fn cancel_all_runs(&self) -> usize {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.auto_chat_round.store(0, Ordering::SeqCst);
        let flags = self.active_cancels.lock().expect("active_cancels lock");
        let count = flags.len();
        for flag in flags.values() {
            flag.store(true, Ordering::SeqCst);
        }
        count
    }

    fn register_cancel(&self, msg_id: i64, flag: Arc<AtomicBool>) {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .insert(msg_id, flag);
    }

    fn unregister_cancel(&self, msg_id: i64) {
        self.active_cancels
            .lock()
            .expect("active_cancels lock")
            .remove(&msg_id);
    }

    fn push_task(&self, handle: JoinHandle<()>) {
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirectRevertManifest {
    repo_path: String,
    msg_id: i64,
    entries: Vec<DirectRevertEntry>,
}

fn short_room_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("rm_{}", &hex[..8])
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

fn clear_directory_contents(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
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
        &["diff", "--no-index", "--no-color", "--", &left_s, &right_s],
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
            let spec = format!("HEAD:{rel_posix}");
            let mut cmd = std::process::Command::new("git");
            cmd.args(["show", &spec])
                .current_dir(repo_path)
                .env("GIT_TERMINAL_PROMPT", "0");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            if let Ok(output) = cmd.output() {
                if output.status.success() {
                    let _ = std::fs::write(&temp_head, &output.stdout);
                    Some(temp_head.clone())
                } else {
                    None
                }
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
            } else if entry.was_tracked {
                match run_git(
                    repo,
                    &[
                        "-c",
                        "core.autocrlf=false",
                        "checkout",
                        "HEAD",
                        "--",
                        &entry.rel,
                    ],
                    true,
                ) {
                    Ok(_) => restored.push(entry.rel.clone()),
                    Err(e) => warnings.push(format!("Failed to git checkout {}: {e}", entry.rel)),
                }
            } else {
                warnings.push(format!(
                    "No pre-turn backup available for untracked file {}",
                    entry.rel
                ));
            }
        } else if target.exists() {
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
    }

    (restored, deleted, warnings)
}

fn branch_ahead_count(repo_path: &Path, base_branch: &str, branch_name: &str) -> usize {
    let range = format!("{base_branch}..{branch_name}");
    run_git(repo_path, &["rev-list", "--count", &range], false)
        .ok()
        .filter(|r| r.exit_code == 0)
        .and_then(|r| r.stdout.trim().parse::<usize>().ok())
        .unwrap_or(0)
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

    fn resource_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self
            .inner
            .resource_locks
            .lock()
            .expect("resource_locks lock");
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn direct_repo_rwlock(&self, repo_path: &Path) -> Arc<AsyncRwLock<()>> {
        let key = repo_slug(repo_path);
        let mut map = self
            .inner
            .direct_repo_rwlocks
            .lock()
            .expect("direct_repo_rwlocks lock");
        map.entry(key)
            .or_insert_with(|| Arc::new(AsyncRwLock::new(())))
            .clone()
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
            let resolved = validate_git_repo(Path::new(req.repo_path.trim()))?;
            let base = if req.base_branch.trim().is_empty() {
                get_current_branch(&resolved)?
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

        let max_rounds = req.auto_chat_max_rounds.unwrap_or(3).clamp(1, 6);
        let new_rec = NewRoomRecord {
            room_id: room_id.clone(),
            title,
            repo_path: repo_path_str.clone(),
            base_branch,
            edit_mode: req.edit_mode,
            auto_chat_enabled: req.auto_chat_enabled,
            auto_chat_max_rounds: max_rounds,
            write_lock_sticky: req.write_lock_sticky,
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

    pub fn update_room(&self, room_id: &str, req: UpdateRoomRequest) -> Result<RoomRecord> {
        let Some(existing) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };

        let mut patch = RoomUpdateFields {
            title: req
                .title
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            edit_mode: req.edit_mode,
            auto_chat_enabled: req.auto_chat_enabled,
            auto_chat_max_rounds: req.auto_chat_max_rounds.map(|n| n.clamp(1, 6)),
            write_lock_sticky: req.write_lock_sticky,
            archived: req.archived,
            ..Default::default()
        };

        let mut repo_changed = false;
        if let Some(rp) = req.repo_path {
            let trimmed = rp.trim();
            if trimmed.is_empty() {
                patch.repo_path = Some(String::new());
                patch.base_branch = Some(String::new());
                repo_changed = !existing.repo_path.is_empty();
            } else {
                let resolved = validate_git_repo(Path::new(trimmed))?;
                let resolved_s = resolved.to_string_lossy().to_string();
                let base = match req.base_branch.as_deref().map(str::trim) {
                    Some(b) if !b.is_empty() => b.to_string(),
                    _ => get_current_branch(&resolved)?,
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

        let decorated = self.decorate_room(updated);
        self.inner.events.emit(
            "room.updated",
            json!({ "room": decorated }),
            room_id,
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
        let ctrl = self.room_control(room_id);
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
        Ok(cancelled)
    }

    pub async fn reset_room_sessions(
        &self,
        room_id: &str,
        vendor_filter: Option<Vendor>,
    ) -> Result<RoomResetResult> {
        if self.inner.storage.get_room(room_id)?.is_none() {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        }
        let _ = self.stop_room(room_id).await;
        let members = self.inner.storage.list_room_members(room_id)?;
        let targets: Vec<RoomMemberRecord> = members
            .into_iter()
            .filter(|m| vendor_filter.map(|vf| m.vendor == vf).unwrap_or(true))
            .collect();

        let mut cleanups = Vec::new();
        let mut reset_vendors = Vec::new();
        for m in targets {
            reset_vendors.push(m.vendor);
            if !m.native_session_id.is_empty() {
                let runner = self.inner.runners[&m.vendor].clone();
                let sid = m.native_session_id.clone();
                let cwd = if m.session_cwd.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(&m.session_cwd))
                };
                if let Ok(res) =
                    tokio::task::spawn_blocking(move || runner.cleanup_session(&sid, cwd.as_deref()))
                        .await
                {
                    cleanups.push(res);
                }
            }
        }

        self.inner
            .storage
            .reset_room_member_sessions(room_id, &reset_vendors)?;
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
        let Some(_) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let reset = self.reset_room_sessions(room_id, None).await?;
        let ctrl = self.room_control(room_id);
        let tasks = ctrl.drain_tasks();
        let deadline = Instant::now() + Duration::from_secs(5);
        for mut h in tasks {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if tokio::time::timeout(remaining, &mut h).await.is_err() {
                h.abort();
            }
        }
        {
            self.inner
                .room_controls
                .lock()
                .expect("room_controls lock")
                .remove(room_id);
        }

        let deleted = self.inner.storage.delete_room(room_id)?;
        let cfg = self.config_snapshot();
        let _ = std::fs::remove_dir_all(cfg.rooms_dir().join(room_id));
        let _ = std::fs::remove_dir_all(cfg.room_data_dir(room_id));

        self.inner.events.emit(
            "room.deleted",
            json!({ "room_id": room_id, "deleted": deleted }),
            room_id,
        );
        self.notify_state_change();

        Ok(RoomDeleteResult {
            room_id: room_id.to_string(),
            deleted,
            cleanups: reset.cleanups,
        })
    }

    // --- Sending Messages & Orchestrating Multi-AI Turns ---

    pub async fn send_room_message(
        &self,
        req: SendRoomMessageRequest,
    ) -> Result<SendRoomMessageResult> {
        let room_id = req.room_id.trim().to_string();
        let text = req.text.trim().to_string();
        if text.is_empty() {
            return Err(ParleyError::InvalidInput(
                "Message text cannot be empty".to_string(),
            ));
        }

        let Some(room) = self.inner.storage.get_room(&room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if req.allow_write && room.repo_path.is_empty() {
            return Err(ParleyError::InvalidInput(
                "Pure discussion room has no bound repository; bind a repository before allowing code edits."
                    .to_string(),
            ));
        }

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

        let (targets, parsed_mentions) =
            resolve_user_targets(&text, &req.targets, &enabled_members);
        if targets.is_empty() {
            return Err(ParleyError::InvalidInput(
                "None of the mentioned or selected AI members are enabled in this room".to_string(),
            ));
        }

        let mode = if req.allow_write {
            RoomTurnMode::Write
        } else {
            RoomTurnMode::Readonly
        };

        // Interrupt any queued auto-chat rounds from prior turns without killing an in-flight reply
        // (users who want to kill an in-flight reply click Stop).
        let ctrl = self.room_control(&room_id);
        let my_generation = ctrl.generation.fetch_add(1, Ordering::SeqCst) + 1;
        ctrl.auto_chat_round.store(0, Ordering::SeqCst);

        // 1. Persist user message.
        let user_msg = self.inner.storage.insert_room_message(&NewRoomMessage {
            room_id: room_id.clone(),
            sender: RoomSender::User,
            status: RoomMessageStatus::Done,
            mode,
            content_md: text,
            mentions: parsed_mentions,
            reply_to_msg_id: req.reply_to_msg_id,
            auto_round: 0,
            attachment: None,
        })?;
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": user_msg }),
            &room_id,
        );

        // 2. Create queued placeholder messages for every target vendor so UI shows them immediately.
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
            })?;
            self.inner.events.emit(
                "room.message.created",
                json!({ "room_id": room_id, "message": placeholder }),
                &room_id,
            );
            triggered_messages.push(placeholder);
        }

        // 3. Spawn background room orchestrator (parallel initial turn + bounded read-only auto-chat).
        ctrl.active_orchestrations.fetch_add(1, Ordering::SeqCst);
        let eng = self.clone();
        let ctrl_bg = ctrl.clone();
        let room_id_bg = room_id.clone();
        let user_msg_id = user_msg.msg_id;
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
                user_msg_id,
                initial_pairs,
                mode,
                files_bg,
                timeout_bg,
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

    #[allow(clippy::too_many_arguments)]
    async fn run_room_orchestration(
        &self,
        room_id: String,
        ctrl: Arc<RoomControl>,
        my_generation: u64,
        trigger_msg_id: i64,
        initial_pairs: Vec<(Vendor, i64)>,
        mode: RoomTurnMode,
        focus_files: Vec<String>,
        timeout_sec: Option<u64>,
    ) {
        let mut completed_initial: Vec<RoomMessageRecord> = Vec::new();
        let serial_initial = mode == RoomTurnMode::Write
            && self
                .inner
                .storage
                .get_room(&room_id)
                .ok()
                .flatten()
                .map(|r| r.edit_mode == RoomEditMode::Direct)
                .unwrap_or(false);

        if serial_initial {
            for (vendor, msg_id) in initial_pairs {
                if ctrl.generation.load(Ordering::SeqCst) != my_generation {
                    let _ = self.inner.storage.finish_room_message(
                        msg_id,
                        &RoomMessageFinish {
                            status: RoomMessageStatus::Cancelled,
                            error: "Cancelled before starting".to_string(),
                            ..Default::default()
                        },
                    );
                    continue;
                }
                if let Some(done_msg) = self
                    .execute_single_room_turn(
                        &room_id,
                        &ctrl,
                        vendor,
                        msg_id,
                        trigger_msg_id,
                        mode,
                        0,
                        &focus_files,
                        timeout_sec,
                    )
                    .await
                {
                    completed_initial.push(done_msg);
                }
            }
        } else {
            let mut handles = Vec::new();
            for (vendor, msg_id) in initial_pairs {
                let eng = self.clone();
                let rid = room_id.clone();
                let ctrl_c = ctrl.clone();
                let files_c = focus_files.clone();
                handles.push(tokio::spawn(async move {
                    eng.execute_single_room_turn(
                        &rid,
                        &ctrl_c,
                        vendor,
                        msg_id,
                        trigger_msg_id,
                        mode,
                        0,
                        &files_c,
                        timeout_sec,
                    )
                    .await
                }));
            }
            for h in handles {
                if let Ok(Some(done_msg)) = h.await {
                    completed_initial.push(done_msg);
                }
            }
        }

        // Bounded read-only auto-chat handoff loop.
        completed_initial.sort_by_key(|m| m.msg_id);
        let mut queue: VecDeque<(Vendor, i64)> = VecDeque::new();
        if let Ok(members) = self.inner.storage.list_room_members(&room_id) {
            let enabled: Vec<Vendor> = members
                .iter()
                .filter(|m| m.enabled)
                .map(|m| m.vendor)
                .collect();
            for msg in &completed_initial {
                if msg.status == RoomMessageStatus::Done {
                    if let Some(speaker) = msg.sender.as_vendor() {
                        for next_v in resolve_auto_chat_targets(&msg.content_md, speaker, &enabled)
                        {
                            if !queue.iter().any(|(v, _)| *v == next_v) {
                                queue.push_back((next_v, msg.msg_id));
                            }
                        }
                    }
                }
            }
        }

        let mut round: u8 = 0;
        while let Some((next_vendor, reply_to_id)) = queue.pop_front() {
            if ctrl.generation.load(Ordering::SeqCst) != my_generation {
                break;
            }
            let Ok(Some(room)) = self.inner.storage.get_room(&room_id) else {
                break;
            };
            if !room.auto_chat_enabled || round >= room.auto_chat_max_rounds {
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
            if !enabled.contains(&next_vendor) {
                continue;
            }

            round += 1;
            ctrl.auto_chat_round.store(round, Ordering::SeqCst);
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

            let Ok(placeholder) = self.inner.storage.insert_room_message(&NewRoomMessage {
                room_id: room_id.clone(),
                sender: RoomSender::Vendor(next_vendor),
                status: RoomMessageStatus::Queued,
                // Auto-chat turns are STRICTLY read-only per user decision.
                mode: RoomTurnMode::Readonly,
                content_md: String::new(),
                mentions: Vec::new(),
                reply_to_msg_id: Some(reply_to_id),
                auto_round: round,
                attachment: None,
            }) else {
                break;
            };
            self.inner.events.emit(
                "room.message.created",
                json!({ "room_id": room_id, "message": placeholder }),
                &room_id,
            );

            let Some(done_msg) = self
                .execute_single_room_turn(
                    &room_id,
                    &ctrl,
                    next_vendor,
                    placeholder.msg_id,
                    reply_to_id,
                    RoomTurnMode::Readonly,
                    round,
                    &[],
                    timeout_sec,
                )
                .await
            else {
                break;
            };

            if done_msg.status != RoomMessageStatus::Done {
                break;
            }
            if ctrl.generation.load(Ordering::SeqCst) != my_generation {
                break;
            }
            for handoff in resolve_auto_chat_targets(&done_msg.content_md, next_vendor, &enabled) {
                if !queue.iter().any(|(v, _)| *v == handoff) {
                    queue.push_back((handoff, done_msg.msg_id));
                }
            }
        }

        if round > 0 {
            ctrl.auto_chat_round.store(0, Ordering::SeqCst);
            self.inner.events.emit(
                "room.auto_chat.state",
                json!({
                    "room_id": room_id,
                    "active": false,
                    "round": round,
                    "reason": "completed",
                }),
                &room_id,
            );
        }

        ctrl.active_orchestrations.fetch_sub(1, Ordering::SeqCst);
        self.notify_state_change();
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_room_turn(
        &self,
        room_id: &str,
        ctrl: &Arc<RoomControl>,
        vendor: Vendor,
        msg_id: i64,
        ceiling_msg_id: i64,
        mode: RoomTurnMode,
        auto_round: u8,
        focus_files: &[String],
        timeout_sec: Option<u64>,
    ) -> Option<RoomMessageRecord> {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        ctrl.register_cancel(msg_id, cancel_flag.clone());

        let result = self
            .execute_single_room_turn_inner(
                room_id,
                vendor,
                msg_id,
                ceiling_msg_id,
                mode,
                auto_round,
                focus_files,
                timeout_sec,
                cancel_flag.clone(),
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
        ceiling_msg_id: i64,
        mode: RoomTurnMode,
        auto_round: u8,
        focus_files: &[String],
        timeout_sec: Option<u64>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<RoomMessageRecord> {
        // Lock ordering: always acquire per-(room, vendor) lock BEFORE any worktree/repo lock.
        let member_lock = self.resource_lock(&format!("room:{room_id}:{}", vendor.as_str()));
        let _member_guard = member_lock.lock().await;

        if cancel_flag.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }

        let Some(room) = self.inner.storage.get_room(room_id)? else {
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
        let is_pure_chat = room.repo_path.is_empty();
        let repo_path = PathBuf::from(&room.repo_path);
        let repo_cfg = if is_pure_chat {
            RepoConfig::default()
        } else {
            RepoConfig::load(&repo_path)
        };
        let (model, effort) = self.room_model_and_effort(&member, &repo_cfg);
        let branch_name = if member.branch_name.is_empty() && !is_pure_chat {
            format!("parley/{}-{}", room_id, vendor.as_str())
        } else {
            member.branch_name.clone()
        };

        // Acquire the fine-grained workspace/repository lock according to room mode.
        let _slot_guard = if !is_pure_chat && room.edit_mode == RoomEditMode::Isolated {
            let slot_lock = self.resource_lock(&format!(
                "slot:{}:{}",
                repo_slug(&repo_path),
                vendor.as_str()
            ));
            Some(slot_lock.lock_owned().await)
        } else {
            None
        };
        let direct_rw = if !is_pure_chat && room.edit_mode == RoomEditMode::Direct {
            Some(self.direct_repo_rwlock(&repo_path))
        } else {
            None
        };
        let _direct_read_guard = match (&direct_rw, mode) {
            (Some(rw), RoomTurnMode::Readonly) => Some(rw.clone().read_owned().await),
            _ => None,
        };
        let _direct_write_guard = match (&direct_rw, mode) {
            (Some(rw), RoomTurnMode::Write) => Some(rw.clone().write_owned().await),
            _ => None,
        };

        if cancel_flag.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }

        // Mark streaming and prepare stable cwd + pre-turn snapshots.
        self.inner
            .storage
            .update_room_message_status(msg_id, RoomMessageStatus::Streaming)?;

        let room_data_dir = cfg.room_data_dir(room_id);
        std::fs::create_dir_all(&room_data_dir)?;
        let log_path = room_data_dir.join(format!("msg_{msg_id}_{}.jsonl", vendor.as_str()));

        let mut port = cfg.port_for_vendor(vendor.as_str());
        let mut isolated_readonly_baseline: Option<std::collections::BTreeMap<String, String>> = None;
        let mut isolated_readonly_had_overlay = false;
        let mut pure_chat_baseline: Option<HashMap<String, Vec<u8>>> = None;
        let mut direct_baseline: Option<std::collections::BTreeMap<String, String>> = None;
        let mut direct_pre_tracked: BTreeSet<String> = BTreeSet::new();
        let mut direct_pre_backups: HashMap<String, String> = HashMap::new();
        let mut pre_warnings: Vec<String> = Vec::new();

        let target_cwd: PathBuf = if is_pure_chat {
            let ws = cfg.rooms_dir().join(room_id).join("workspace");
            std::fs::create_dir_all(&ws)?;
            pure_chat_baseline = Some(dir_fingerprint(&ws));
            ws
        } else if room.edit_mode == RoomEditMode::Isolated {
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
                let prep = tokio::task::spawn_blocking(move || {
                    eng.inner.worktrees.prepare_branch_for_turn(
                        &cfg_c,
                        &rp,
                        vendor.as_str(),
                        &br,
                        &base,
                        false,
                        &rcfg,
                    )
                })
                .await
                .map_err(|e| ParleyError::Git(format!("worktree join error: {e}")))??;
                port = prep.port;
                prep.worktree_path
            } else {
                // Readonly in isolated mode: KEEP the exact same worktree slot cwd so native
                // sessions and prompt caches stay 100% warm between discuss and write turns!
                let (wt_path, wt_port, baseline, had_overlay, warns) =
                    tokio::task::spawn_blocking(move || -> Result<_> {
                        let slot = eng.inner.worktrees.ensure_slot(
                            &cfg_c,
                            &rp,
                            vendor.as_str(),
                            &base,
                            &rcfg,
                        )?;
                        let wt = PathBuf::from(&slot.worktree_path);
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
                            if branch_ahead_count(&rp, &base, &br) == 0 {
                                let _ = run_git(&wt, &["reset", "--hard", "--quiet", &base], false);
                            }
                        } else {
                            run_git(&wt, &["switch", "-c", &br, &base], true)?;
                        }

                        let mut warns = Vec::new();
                        let mut had_overlay = false;
                        if branch_ahead_count(&rp, &base, &br) == 0 {
                            eng.inner
                                .worktrees
                                .overlay_working_tree(&rp, &wt, &mut warns);
                            had_overlay = true;
                        }
                        let baseline = worktree_fingerprint(&wt);
                        Ok((wt, slot.port, baseline, had_overlay, warns))
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("readonly worktree join error: {e}")))??;

                port = wt_port;
                isolated_readonly_baseline = Some(baseline);
                isolated_readonly_had_overlay = had_overlay;
                pre_warnings.extend(warns);
                wt_path
            }
        } else {
            // Direct mode: cwd is always the bound repository path.
            let rp = repo_path.clone();
            let snap_dir = room_data_dir.join("snapshots").join(format!("msg_{msg_id}"));
            let is_write = mode == RoomTurnMode::Write;
            let (base_fp, tracked, backups, warns) =
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let fp = worktree_fingerprint(&rp);
                    let mut backups = HashMap::new();
                    let mut warns = Vec::new();
                    let tracked = if is_write {
                        list_git_tracked_set(&rp)
                    } else {
                        BTreeSet::new()
                    };
                    if is_write && !fp.is_empty() {
                        let pre_dir = snap_dir.join("pre");
                        std::fs::create_dir_all(&pre_dir)?;
                        for rel in fp.keys() {
                            let src = rp.join(rel);
                            if let Ok(meta) = std::fs::metadata(&src) {
                                if meta.is_file() {
                                    if meta.len() <= 10 * 1024 * 1024 {
                                        let dst = pre_dir.join(rel);
                                        if let Some(parent) = dst.parent() {
                                            let _ = std::fs::create_dir_all(parent);
                                        }
                                        if std::fs::copy(&src, &dst).is_ok() {
                                            backups.insert(
                                                rel.clone(),
                                                dst.to_string_lossy().to_string(),
                                            );
                                        }
                                    } else {
                                        warns.push(format!(
                                            "Pre-existing dirty file {rel} exceeded 10 MB; skipped pre-turn backup"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Ok((fp, tracked, backups, warns))
                })
                .await
                .map_err(|e| ParleyError::Git(format!("direct snapshot join error: {e}")))??;

            direct_baseline = Some(base_fp);
            direct_pre_tracked = tracked;
            direct_pre_backups = backups;
            pre_warnings.extend(warns);
            repo_path.clone()
        };

        // Determine resume vs fresh / cold-reset when `cwd` changed (e.g. switched Isolated <-> Direct).
        let target_cwd_str = normalize_path(&target_cwd).to_string_lossy().to_string();
        let prev_cwd_norm = if member.session_cwd.is_empty() {
            String::new()
        } else {
            normalize_path(Path::new(&member.session_cwd))
                .to_string_lossy()
                .to_string()
        };
        let cwd_changed =
            !member.native_session_id.is_empty() && !prev_cwd_norm.is_empty() && prev_cwd_norm != target_cwd_str;

        let (is_resume, session_id_for_turn, cold_reset_reason, cold_reset_diff, delta_messages) =
            if !member.native_session_id.is_empty() && !cwd_changed {
                let deltas = self.inner.storage.list_room_delta_messages(
                    room_id,
                    member.last_seen_msg_id,
                    ceiling_msg_id,
                )?;
                (
                    true,
                    member.native_session_id.clone(),
                    String::new(),
                    String::new(),
                    deltas,
                )
            } else {
                // Clean up obsolete session in background if cwd changed.
                if cwd_changed {
                    let runner_cleanup = self.inner.runners[&vendor].clone();
                    let old_sid = member.native_session_id.clone();
                    let old_cwd = PathBuf::from(&member.session_cwd);
                    tokio::task::spawn_blocking(move || {
                        let _ = runner_cleanup.cleanup_session(&old_sid, Some(&old_cwd));
                    });
                }
                let reason = if cwd_changed {
                    format!(
                        "房间工作目录已切换（{}），已为你开启新的原生会话并附带最近记录。",
                        room.edit_mode.as_str()
                    )
                } else {
                    String::new()
                };
                let diff_snippet = if cwd_changed && !is_pure_chat && branch_exists(&repo_path, &branch_name) {
                    let base = if room.base_branch.is_empty() {
                        "HEAD".to_string()
                    } else {
                        room.base_branch.clone()
                    };
                    let (txt, _) = self.inner.worktrees.get_diff_text(&repo_path, &base, &branch_name, 16_000);
                    txt
                } else {
                    String::new()
                };
                // Take full recent transcript up to ceiling_msg_id.
                let all_prior = self
                    .inner
                    .storage
                    .list_room_delta_messages(room_id, 0, ceiling_msg_id)?;
                let recent: Vec<RoomMessageRecord> = if all_prior.len() > 40 {
                    all_prior[all_prior.len() - 40..].to_vec()
                } else {
                    all_prior
                };
                (false, String::new(), reason, diff_snippet, recent)
            };

        let prompt = build_room_turn_prompt(
            &room,
            vendor,
            &enabled_members,
            &branch_name,
            mode,
            auto_round,
            is_resume,
            &cold_reset_reason,
            &cold_reset_diff,
            &delta_messages,
            focus_files,
        );

        // Live streaming state for deduplicating token deltas vs final assistant blocks + persisting steps.
        let saw_delta = Arc::new(AtomicBool::new(false));
        let streamed_buf = Arc::new(Mutex::new(String::new()));
        let step_counter = Arc::new(AtomicU64::new(0));

        let events_cb = self.inner.events.clone();
        let storage_cb = self.inner.storage.clone();
        let rid_cb = room_id.to_string();
        let saw_delta_cb = saw_delta.clone();
        let streamed_buf_cb = streamed_buf.clone();
        let step_counter_cb = step_counter.clone();

        let on_line: Arc<dyn Fn(usize, &str) + Send + Sync> = Arc::new(move |_line_no, raw_line| {
            let chunks = parse_room_stream_line(vendor, raw_line);
            for chunk in chunks {
                match chunk {
                    RoomStreamChunk::TextDelta(delta) => {
                        saw_delta_cb.store(true, Ordering::SeqCst);
                        {
                            let mut buf = streamed_buf_cb.lock().expect("streamed_buf lock");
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
                        if !saw_delta_cb.load(Ordering::SeqCst) {
                            let sep = {
                                let mut buf = streamed_buf_cb.lock().expect("streamed_buf lock");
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
                    RoomStreamChunk::Step {
                        kind,
                        label,
                        detail,
                    } => {
                        let step_no = (step_counter_cb.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                        if let Ok(step) =
                            storage_cb.append_room_step(msg_id, step_no, &kind, &label, &detail)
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
                    RoomStreamChunk::SessionId(_) => {}
                }
            }
        });

        let timeout = timeout_sec.unwrap_or_else(|| {
            if mode == RoomTurnMode::Write {
                repo_cfg.turn_timeout_sec
            } else {
                repo_cfg.readonly_timeout_sec
            }
        }) as f64;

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
            prompt,
            log_path,
            port,
            timeout_sec: timeout,
            session_id: session_id_for_turn,
            ephemeral: false,
            readonly: mode == RoomTurnMode::Readonly,
            // Natural Markdown group chat — never force rigid JSON schemas.
            schema: None,
            model,
            effort,
            extra_allowed_cmds: repo_cfg.review_extra_allowed_cmds.clone(),
            skip_git_repo_check: is_pure_chat,
            stream_partial_text: true,
            disable_all_tools: is_pure_chat,
            cancel: Some(cancel_flag.clone()),
            on_stdout_line: Some(on_line),
        };

        let runner = self.inner.runners[&vendor].clone();
        let t_res = tokio::task::spawn_blocking(move || runner.run_turn(&t_req))
            .await
            .map_err(|e| ParleyError::Runner(format!("room runner join error: {e}")))??;

        let cancelled = cancel_flag.load(Ordering::SeqCst);
        let interrupted = cancelled || t_res.timed_out;

        // Post-turn workspace hygiene, safety scanning, tests, and card attachment building.
        let mut attachment: Option<RoomAttachment> = None;

        if is_pure_chat {
            if let Some(before_files) = pure_chat_baseline {
                let ws_c = target_cwd.clone();
                let touched = tokio::task::spawn_blocking(move || {
                    let after = dir_fingerprint(&ws_c);
                    let mut diff = Vec::new();
                    for (k, v) in &after {
                        if before_files.get(k) != Some(v) {
                            diff.push(k.clone());
                        }
                    }
                    if !diff.is_empty() {
                        clear_directory_contents(&ws_c);
                    }
                    diff
                })
                .await
                .unwrap_or_default();
                if !touched.is_empty() {
                    attachment = Some(RoomAttachment {
                        kind: "readonly_violation".to_string(),
                        edit_mode: RoomEditMode::Isolated,
                        changed_files: touched.clone(),
                        warnings: vec![format!(
                            "纯讨论模式下 {} 尝试写入 {} 个文件，已自动清理。",
                            vendor.display_name(),
                            touched.len()
                        )],
                        ..Default::default()
                    });
                }
            }
        } else if room.edit_mode == RoomEditMode::Isolated && mode == RoomTurnMode::Readonly {
            if let Some(baseline) = isolated_readonly_baseline {
                let wt_c = target_cwd.clone();
                let touched = tokio::task::spawn_blocking(move || {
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
                    if isolated_readonly_had_overlay || !changed.is_empty() {
                        let _ = run_git(&wt_c, &["reset", "--hard", "--quiet"], false);
                        let _ = run_git(&wt_c, &["clean", "-fdq"], false);
                    }
                    changed.into_iter().collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();

                if !touched.is_empty() {
                    let mut warns = pre_warnings.clone();
                    warns.push(format!(
                        "只读讨论模式下 {} 修改了 {} 个文件，已自动回滚工作树。",
                        vendor.display_name(),
                        touched.len()
                    ));
                    attachment = Some(RoomAttachment {
                        kind: "readonly_violation".to_string(),
                        edit_mode: RoomEditMode::Isolated,
                        repo_path: room.repo_path.clone(),
                        base_branch: room.base_branch.clone(),
                        branch_name: branch_name.clone(),
                        changed_files: touched,
                        warnings: warns,
                        ..Default::default()
                    });
                }
            }
        } else if room.edit_mode == RoomEditMode::Isolated && mode == RoomTurnMode::Write {
            let wt_c = target_cwd.clone();
            let job_tag = format!("{room_id}_m{msg_id}");
            let rcfg = repo_cfg.clone();
            let data_dir_c = room_data_dir.clone();
            let verdict = tokio::task::spawn_blocking(move || {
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
                if !verdict.blocked_patch_path.is_empty() && Path::new(&verdict.blocked_patch_path).is_file() {
                    let _ = std::fs::copy(&verdict.blocked_patch_path, &blocked_dest);
                }
                attachment = Some(RoomAttachment {
                    kind: "safety_blocked".to_string(),
                    edit_mode: RoomEditMode::Isolated,
                    repo_path: room.repo_path.clone(),
                    base_branch: room.base_branch.clone(),
                    branch_name: branch_name.clone(),
                    changed_files: verdict.staged_files,
                    hard_blocks: verdict.hard_blocks,
                    warnings: verdict.warnings,
                    blocked_patch_path: blocked_dest.to_string_lossy().to_string(),
                    ..Default::default()
                });
            } else if verdict.has_changes {
                let mut test_exit_code = None;
                let mut test_output = String::new();
                if !repo_cfg.test_cmd.trim().is_empty() && !interrupted {
                    let env = build_seat_env(&cfg.hooks_dir(), vendor.as_str(), port, None)?;
                    let cmd_str = repo_cfg.test_cmd.clone();
                    let wt_test = target_cwd.clone();
                    let test_res = tokio::task::spawn_blocking(move || {
                        run_process_in_job(RunProcessOptions {
                            cmd: ProcessCommand::Shell(cmd_str),
                            cwd: &wt_test,
                            env: &env,
                            stdin_text: None,
                            timeout_sec: 300.0,
                            log_path: None,
                            cancel: None,
                            on_stdout_line: None,
                        })
                    })
                    .await
                    .map_err(|e| ParleyError::Runner(format!("room test join error: {e}")))??;
                    test_exit_code = Some(test_res.exit_code);
                    let mut combined = test_res.stdout_lines.join("\n");
                    if !test_res.stderr_text.trim().is_empty() {
                        if !combined.is_empty() {
                            combined.push('\n');
                        }
                        combined.push_str(test_res.stderr_text.trim());
                    }
                    test_output = combined.chars().take(12_000).collect();
                }

                let base = if room.base_branch.is_empty() {
                    get_current_branch(&repo_path)?
                } else {
                    room.base_branch.clone()
                };
                let (raw_diff, _) =
                    self.inner
                        .worktrees
                        .get_diff_text(&repo_path, &base, &branch_name, 500_000);
                let diff_stat = self
                    .inner
                    .worktrees
                    .get_diff_stat(&repo_path, &base, &branch_name);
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
                    diff_path: diff_path.to_string_lossy().to_string(),
                    total_files: parsed.total_files,
                    total_additions: parsed.total_additions,
                    total_deletions: parsed.total_deletions,
                    changed_files: verdict.staged_files,
                    diff_stat,
                    warnings: verdict.warnings,
                    test_exit_code,
                    test_output,
                    ..Default::default()
                });
            }
        } else if room.edit_mode == RoomEditMode::Direct {
            if let Some(baseline) = direct_baseline {
                let rp = repo_path.clone();
                let after = tokio::task::spawn_blocking(move || worktree_fingerprint(&rp))
                    .await
                    .unwrap_or_default();

                let mut added_or_modified = Vec::new();
                let mut deleted = Vec::new();
                for (rel, hash) in &after {
                    if baseline.get(rel) != Some(hash) {
                        if hash == "<missing>" {
                            deleted.push(rel.clone());
                        } else {
                            added_or_modified.push(rel.clone());
                        }
                    }
                }
                for rel in baseline.keys() {
                    if !after.contains_key(rel) {
                        deleted.push(rel.clone());
                    }
                }
                added_or_modified.sort();
                deleted.sort();

                let mut all_touched = added_or_modified.clone();
                all_touched.extend(deleted.clone());

                if mode == RoomTurnMode::Readonly {
                    if !all_touched.is_empty() {
                        attachment = Some(RoomAttachment {
                            kind: "readonly_violation".to_string(),
                            edit_mode: RoomEditMode::Direct,
                            repo_path: room.repo_path.clone(),
                            base_branch: room.base_branch.clone(),
                            changed_files: all_touched.clone(),
                            warnings: vec![format!(
                                "直改房间只读讨论中检测到 {} 改动了 {} 个文件，请检查工作区。",
                                vendor.display_name(),
                                all_touched.len()
                            )],
                            ..Default::default()
                        });
                    }
                } else if !all_touched.is_empty() {
                    let entries: Vec<DirectRevertEntry> = all_touched
                        .iter()
                        .map(|rel| {
                            let pre_backup = direct_pre_backups
                                .get(rel)
                                .cloned()
                                .unwrap_or_default();
                            let was_tracked = direct_pre_tracked.contains(rel);
                            let existed_before = was_tracked || baseline.contains_key(rel);
                            DirectRevertEntry {
                                rel: rel.clone(),
                                existed_before,
                                was_tracked,
                                pre_backup_path: pre_backup,
                            }
                        })
                        .collect();

                    let manifest = DirectRevertManifest {
                        repo_path: room.repo_path.clone(),
                        msg_id,
                        entries: entries.clone(),
                    };

                    let scratch = room_data_dir.join(format!("diff_tmp_{msg_id}"));
                    let rp_diff = repo_path.clone();
                    let entries_c = entries.clone();
                    let raw_diff = tokio::task::spawn_blocking(move || {
                        let d = build_direct_turn_diff(&rp_diff, &entries_c, &scratch);
                        let _ = std::fs::remove_dir_all(&scratch);
                        d
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("direct diff join error: {e}")))??;

                    let (hard_blocks, mut scan_warnings) =
                        scan_direct_paths(&repo_path, &added_or_modified, &deleted, &repo_cfg);
                    scan_warnings.extend(pre_warnings);

                    if !hard_blocks.is_empty() {
                        let blocked_path = room_data_dir.join(format!("msg_{msg_id}_blocked.patch"));
                        std::fs::write(&blocked_path, raw_diff.as_bytes())?;
                        let manifest_c = manifest.clone();
                        let (_, _, rev_warns) = tokio::task::spawn_blocking(move || {
                            apply_direct_revert_manifest(&manifest_c)
                        })
                        .await
                        .unwrap_or_default();
                        scan_warnings.extend(rev_warns);

                        attachment = Some(RoomAttachment {
                            kind: "safety_blocked".to_string(),
                            edit_mode: RoomEditMode::Direct,
                            repo_path: room.repo_path.clone(),
                            base_branch: room.base_branch.clone(),
                            changed_files: all_touched,
                            hard_blocks,
                            warnings: scan_warnings,
                            blocked_patch_path: blocked_path.to_string_lossy().to_string(),
                            ..Default::default()
                        });
                    } else {
                        let diff_path = room_data_dir.join(format!("msg_{msg_id}.diff"));
                        std::fs::write(&diff_path, raw_diff.as_bytes())?;
                        let manifest_path = room_data_dir.join(format!("msg_{msg_id}_revert.json"));
                        std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;

                        let parsed = parse_unified_diff(&raw_diff, 2000);
                        let mut test_exit_code = None;
                        let mut test_output = String::new();
                        if !repo_cfg.test_cmd.trim().is_empty() && !interrupted {
                            let env =
                                build_seat_env(&cfg.hooks_dir(), vendor.as_str(), port, None)?;
                            let cmd_str = repo_cfg.test_cmd.clone();
                            let rp_test = repo_path.clone();
                            let test_res = tokio::task::spawn_blocking(move || {
                                run_process_in_job(RunProcessOptions {
                                    cmd: ProcessCommand::Shell(cmd_str),
                                    cwd: &rp_test,
                                    env: &env,
                                    stdin_text: None,
                                    timeout_sec: 300.0,
                                    log_path: None,
                                    cancel: None,
                                    on_stdout_line: None,
                                })
                            })
                            .await
                            .map_err(|e| {
                                ParleyError::Runner(format!("direct test join error: {e}"))
                            })??;
                            test_exit_code = Some(test_res.exit_code);
                            let mut combined = test_res.stdout_lines.join("\n");
                            if !test_res.stderr_text.trim().is_empty() {
                                if !combined.is_empty() {
                                    combined.push('\n');
                                }
                                combined.push_str(test_res.stderr_text.trim());
                            }
                            test_output = combined.chars().take(12_000).collect();
                        }

                        attachment = Some(RoomAttachment {
                            kind: "code_change".to_string(),
                            edit_mode: RoomEditMode::Direct,
                            repo_path: room.repo_path.clone(),
                            base_branch: room.base_branch.clone(),
                            diff_path: diff_path.to_string_lossy().to_string(),
                            direct_snapshot_path: manifest_path.to_string_lossy().to_string(),
                            total_files: parsed.total_files,
                            total_additions: parsed.total_additions,
                            total_deletions: parsed.total_deletions,
                            changed_files: all_touched,
                            diff_stat: format!(
                                "{} file(s) changed, +{} -{}",
                                parsed.total_files, parsed.total_additions, parsed.total_deletions
                            ),
                            warnings: scan_warnings,
                            test_exit_code,
                            test_output,
                            ..Default::default()
                        });
                    }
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

        let status = if cancelled {
            RoomMessageStatus::Cancelled
        } else if t_res.ok {
            RoomMessageStatus::Done
        } else {
            RoomMessageStatus::Error
        };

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
                error: t_res.error.clone(),
            },
        )?;

        // Update member session & incremental cursor when the CLI produced a session and wasn't errored before receiving input.
        let new_session_id = if !t_res.session_id.is_empty() {
            Some(t_res.session_id.clone())
        } else {
            None
        };
        let advance_cursor = if status == RoomMessageStatus::Done {
            Some(msg_id.max(ceiling_msg_id))
        } else {
            None
        };
        let updated_member = self.inner.storage.update_room_member(
            room_id,
            vendor,
            &RoomMemberUpdateFields {
                native_session_id: new_session_id,
                session_cwd: if !t_res.session_id.is_empty() {
                    Some(target_cwd_str)
                } else {
                    None
                },
                branch_name: if !is_pure_chat {
                    Some(branch_name)
                } else {
                    None
                },
                last_seen_msg_id: advance_cursor,
                add_input_tokens: t_res.input_tokens,
                add_cache_read_tokens: t_res.cache_read_tokens,
                add_output_tokens: t_res.output_tokens,
                ..Default::default()
            },
        )?;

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

        Ok(finished)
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
        if att.edit_mode == RoomEditMode::Isolated
            && !att.repo_path.is_empty()
            && !att.branch_name.is_empty()
            && branch_exists(Path::new(&att.repo_path), &att.branch_name)
        {
            let base = if att.base_branch.is_empty() {
                "HEAD"
            } else {
                &att.base_branch
            };
            let (raw, _) = self.inner.worktrees.get_diff_text(
                Path::new(&att.repo_path),
                base,
                &att.branch_name,
                500_000,
            );
            return Ok(raw);
        }
        if !att.diff_path.is_empty() && Path::new(&att.diff_path).is_file() {
            return Ok(std::fs::read_to_string(&att.diff_path).unwrap_or_default());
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
        if att.edit_mode != RoomEditMode::Isolated || att.branch_name.is_empty() {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be merged".to_string(),
            ));
        }
        let eng = self.clone();
        let rp = PathBuf::from(&att.repo_path);
        let br = att.branch_name.clone();
        let base = att.base_branch.clone();
        tokio::task::spawn_blocking(move || eng.inner.worktrees.preview_merge_into(&rp, &br, &base))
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
        let Some(mut att) = msg.attachment else {
            return Err(ParleyError::InvalidInput(
                "This message has no mergeable branch attachment".to_string(),
            ));
        };
        if att.edit_mode != RoomEditMode::Isolated || att.branch_name.is_empty() {
            return Err(ParleyError::InvalidInput(
                "Only isolated-branch change cards can be merged".to_string(),
            ));
        }
        let Some(vendor) = msg.sender.as_vendor() else {
            return Err(ParleyError::InvalidInput(
                "Change card is not owned by a vendor".to_string(),
            ));
        };

        let rp = PathBuf::from(&att.repo_path);
        let slot_lock = self.resource_lock(&format!("slot:{}:{}", repo_slug(&rp), vendor.as_str()));
        let _slot_guard = slot_lock.lock().await;

        let eng = self.clone();
        let rp_c = rp.clone();
        let br = att.branch_name.clone();
        let base = att.base_branch.clone();
        let no_ff = req.no_ff;
        let mut merge_res = tokio::task::spawn_blocking(move || {
            eng.inner
                .worktrees
                .merge_branch_into_main(&rp_c, &br, &base, no_ff)
        })
        .await
        .map_err(|e| ParleyError::Git(format!("room merge join error: {e}")))??;

        if req.delete_branch {
            let cfg = self.config_snapshot();
            let wt = crate::git_ops::WorktreeManager::worktree_path_for(&cfg, &rp, vendor.as_str());
            let eng2 = self.clone();
            let rp2 = rp.clone();
            let br2 = att.branch_name.clone();
            let del_res = tokio::task::spawn_blocking(move || {
                eng2.inner
                    .worktrees
                    .delete_merged_branch(&rp2, &br2, Some(&wt))
            })
            .await
            .map_err(|e| ParleyError::Git(format!("branch delete join error: {e}")))?;
            match del_res {
                Ok(()) => merge_res.branch_deleted = true,
                Err(warn) => merge_res.warnings.push(warn),
            }
        }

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
        let Some(vendor) = msg.sender.as_vendor() else {
            return Err(ParleyError::InvalidInput(
                "Blocked attachment has no vendor".to_string(),
            ));
        };

        let rp = PathBuf::from(&att.repo_path);
        match action {
            UnblockAction::Discard => {
                att.unblocked_action = "discard".to_string();
                att.warnings.push("已人工丢弃被拦截的变更补丁。".to_string());
            }
            UnblockAction::ApplyPatch => {
                if att.blocked_patch_path.is_empty() || !Path::new(&att.blocked_patch_path).is_file() {
                    return Err(ParleyError::NotFound(
                        "blocked.patch file not found on disk".to_string(),
                    ));
                }
                if att.edit_mode == RoomEditMode::Isolated {
                    let slot_lock =
                        self.resource_lock(&format!("slot:{}:{}", repo_slug(&rp), vendor.as_str()));
                    let _guard = slot_lock.lock().await;

                    let cfg = self.config_snapshot();
                    let wt = crate::git_ops::WorktreeManager::worktree_path_for(
                        &cfg,
                        &rp,
                        vendor.as_str(),
                    );
                    let br = att.branch_name.clone();
                    let base = att.base_branch.clone();
                    let patch_p = att.blocked_patch_path.clone();
                    let rp_c = rp.clone();
                    let rid_owned = room_id.to_string();
                    let commit_sha = tokio::task::spawn_blocking(move || -> Result<String> {
                        if branch_exists(&rp_c, &br) {
                            run_git(&wt, &["switch", "--quiet", &br], true)?;
                        } else {
                            run_git(&wt, &["switch", "-c", &br, &base], true)?;
                        }
                        run_git(&wt, &["reset", "--hard", "HEAD"], true)?;
                        run_git(&wt, &["clean", "-fd"], true)?;
                        run_git(&wt, &["apply", "--binary", "--whitespace=nowarn", &patch_p], true)?;
                        run_git(&wt, &["add", "-A"], true)?;
                        let cmsg = format!("parley({rid_owned}): manual unblock msg {msg_id}");
                        run_git(&wt, &["commit", "-m", &cmsg], true)?;
                        let sha = run_git(&wt, &["rev-parse", "HEAD"], true)?
                            .stdout
                            .trim()
                            .to_string();
                        Ok(sha)
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("unblock join error: {e}")))??;

                    att.kind = "code_change".to_string();
                    att.commit_sha = commit_sha;
                    att.unblocked_action = "apply_patch".to_string();
                    att.warnings
                        .push("已人工确认放行并提交被拦截的补丁。".to_string());
                } else {
                    let rw = self.direct_repo_rwlock(&rp);
                    let _guard = rw.write().await;
                    let rp_c = rp.clone();
                    let patch_p = att.blocked_patch_path.clone();
                    tokio::task::spawn_blocking(move || {
                        run_git(
                            &rp_c,
                            &["apply", "--binary", "--whitespace=nowarn", &patch_p],
                            true,
                        )
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("direct unblock join error: {e}")))??;
                    att.kind = "code_change".to_string();
                    att.diff_path = att.blocked_patch_path.clone();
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

    pub async fn revert_room_message(
        &self,
        room_id: &str,
        msg_id: i64,
    ) -> Result<RoomRevertResult> {
        let Some(msg) = self.inner.storage.get_room_message(msg_id)? else {
            return Err(ParleyError::NotFound(format!("Message `{msg_id}` not found")));
        };
        if msg.room_id != room_id {
            return Err(ParleyError::NotFound(format!(
                "Message `{msg_id}` does not belong to room `{room_id}`"
            )));
        }
        let Some(mut att) = msg.attachment else {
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
        let _guard = rw.write().await;

        let (restored_files, deleted_files, warnings) =
            tokio::task::spawn_blocking(move || apply_direct_revert_manifest(&manifest))
                .await
                .map_err(|e| ParleyError::Git(format!("revert join error: {e}")))?;

        att.reverted = true;
        let updated = self
            .inner
            .storage
            .update_room_message_attachment(msg_id, &att)?;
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
            warnings,
        })
    }
}
