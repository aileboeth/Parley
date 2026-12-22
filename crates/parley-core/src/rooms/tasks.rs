//! Background tasks and exclusive resources.
//!
//! A reply can hand a long command to Parley with a fenced `parley-task` block. The command keeps
//! running after the turn ends, has its own card (log, stop), and wakes the member when it is done.
//!
//! `exclusive_resources` in `.parley.toml` names software only one agent may use at a time.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::OwnedMutexGuard;

use crate::acceptance::{self, AcceptanceConfig, AcceptanceReport};
use crate::config::RepoConfig;
use crate::engine::ParleyEngine;
use crate::error::{ParleyError, Result};
use crate::git_ops::{build_seat_env_with_options, run_git};
use crate::models::{ClaudeWritePermission, Vendor};
use crate::rooms::models::{
    RoomAttachment, RoomMessageRecord, RoomMessageStatus, RoomSender, RoomTurnMode,
};
use crate::rooms::orchestrator::{claude_quota_brake_engaged, tail_chars};
use crate::rooms::prompt::fenced_blocks;
use crate::rooms::storage::NewRoomMessage;
use crate::storage::utc_now_iso;
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

/// Fence language of a task request.
pub const TASK_FENCE: &str = "parley-task";
/// Attachment kind of a task's card.
pub const TASK_CARD: &str = "task";
/// Attachment kind of a one-line system note.
pub const NOTICE_CARD: &str = "notice";
/// First line of the note that wakes a member; the prompt passes such a note on as it is.
pub const TASK_WAKE_PREFIX: &str = "[Background task finished]";

const MAX_TASKS_PER_REPLY: usize = 3;
const DEFAULT_TASK_MINUTES: u64 = 12 * 60;
const MAX_TASK_MINUTES: u64 = 72 * 60;

/// State of a background task, stored in its card's attachment.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomTaskInfo {
    pub vendor: String,
    pub title: String,
    pub command: String,
    pub cwd: String,
    pub log_path: String,
    /// `queued` | `running` | `done` | `failed` | `timeout` | `cancelled` | `interrupted`
    pub status: String,
    /// While queued: what it waits for.
    pub waiting_for: String,
    pub exit_code: Option<i32>,
    pub timeout_min: u64,
    pub uses: Vec<String>,
    pub started_at: String,
    pub finished_at: String,
    pub duration_sec: f64,
    pub acceptance: Option<AcceptanceReport>,
}

impl RoomTaskInfo {
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "running")
    }
}

pub(crate) struct RunningTask {
    room_id: String,
    title: String,
    cwd: PathBuf,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub(crate) struct RoomTasks {
    running: HashMap<i64, RunningTask>,
    /// The engine is shutting down: start nothing, wake nobody.
    closing: bool,
}

#[derive(Debug, Deserialize)]
struct TaskRequest {
    #[serde(default)]
    title: String,
    command: String,
    #[serde(default)]
    timeout_min: Option<u64>,
    #[serde(default)]
    uses: Option<Vec<String>>,
}

/// The reply hands work to a background task: the member is done talking until it is woken.
pub fn contains_task_block(md: &str) -> bool {
    !fenced_blocks(md, TASK_FENCE).is_empty()
}

fn parse_task(body: &str) -> std::result::Result<TaskRequest, String> {
    let mut req: TaskRequest =
        serde_json::from_str(body.trim()).map_err(|e| format!("格式不对：{e}"))?;
    req.command = req.command.trim().to_string();
    if req.command.is_empty() {
        return Err("没有写要运行的命令".to_string());
    }
    req.title = req.title.split_whitespace().collect::<Vec<_>>().join(" ");
    if req.title.is_empty() {
        req.title = req.command.lines().next().unwrap_or_default().to_string();
    }
    req.title = req.title.chars().take(60).collect();
    Ok(req)
}

/// Where a reply's tasks run.
pub(crate) struct TaskOrigin<'a> {
    pub room_id: &'a str,
    pub vendor: Vendor,
    pub mode: RoomTurnMode,
    pub cwd: &'a Path,
    /// Set for isolated worktrees: the repository. Tasks get their own checkout, because the
    /// member's worktree is cleaned and reused by the next turn.
    pub isolated_repo: Option<&'a Path>,
    pub repo_cfg: &'a RepoConfig,
    pub port: u16,
}

struct TaskRun {
    msg_id: i64,
    room_id: String,
    vendor: Vendor,
    info: RoomTaskInfo,
    task_dir: PathBuf,
    workspace: PathBuf,
    separate_checkout: bool,
    port: u16,
    acceptance: AcceptanceConfig,
    cancel: Arc<AtomicBool>,
}

/// Held while a turn or task uses exclusive resources.
pub(crate) struct ExclusiveUse {
    engine: ParleyEngine,
    names: Vec<String>,
    _guards: Vec<OwnedMutexGuard<()>>,
}

impl Drop for ExclusiveUse {
    fn drop(&mut self) {
        let mut holders = self.engine.inner.exclusive_holders.lock().expect("exclusive lock");
        for name in &self.names {
            holders.remove(name);
        }
    }
}

fn normalize_resources(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = names
        .iter()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn human_duration(sec: f64) -> String {
    let s = sec.max(0.0).round() as u64;
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s} 秒"),
        (0, m, s) => format!("{m} 分 {s} 秒"),
        (h, m, _) => format!("{h} 小时 {m} 分"),
    }
}

impl ParleyEngine {
    /// Wait until every named resource is free and take them all. Names are taken in one global
    /// order, and callers hold no other lock that a holder could be waiting for, so this cannot
    /// deadlock. `on_wait` hears what is being waited for (once per resource).
    pub(crate) async fn acquire_exclusive(
        &self,
        names: &[String],
        holder: &str,
        cancel: &AtomicBool,
        mut on_wait: impl FnMut(&str),
    ) -> Result<ExclusiveUse> {
        let mut held = ExclusiveUse {
            engine: self.clone(),
            names: Vec::new(),
            _guards: Vec::new(),
        };
        for name in normalize_resources(names) {
            let lock = self.resource_lock(&format!("exclusive:{name}"));
            let guard = match lock.clone().try_lock_owned() {
                Ok(guard) => guard,
                Err(_) => {
                    let by = {
                        let holders =
                            self.inner.exclusive_holders.lock().expect("exclusive lock");
                        holders.get(&name).cloned().unwrap_or_default()
                    };
                    on_wait(&if by.is_empty() {
                        name.clone()
                    } else {
                        format!("{name}（{by}正在用）")
                    });
                    Self::acquire_mutex_cancellable(&lock, cancel).await?
                }
            };
            held._guards.push(guard);
            self.inner
                .exclusive_holders
                .lock()
                .expect("exclusive lock")
                .insert(name.clone(), holder.to_string());
            held.names.push(name);
        }
        Ok(held)
    }

    /// Start the background tasks a finished reply asked for.
    pub(crate) async fn start_reply_tasks(&self, origin: TaskOrigin<'_>, content_md: &str) {
        for (ix, body) in fenced_blocks(content_md, TASK_FENCE).iter().enumerate() {
            let started = match parse_task(body) {
                _ if ix >= MAX_TASKS_PER_REPLY => {
                    Err(format!("一条回复最多开 {MAX_TASKS_PER_REPLY} 个后台任务"))
                }
                Ok(req) => self.start_task(&origin, req).await,
                Err(e) => Err(e),
            };
            if let Err(reason) = started {
                self.post_room_notice(
                    origin.room_id,
                    &format!(
                        "{} 的后台任务没有启动：{reason}",
                        origin.vendor.display_name()
                    ),
                );
            }
        }
    }

    async fn start_task(
        &self,
        origin: &TaskOrigin<'_>,
        req: TaskRequest,
    ) -> std::result::Result<(), String> {
        let cfg = self.config_snapshot();
        if origin.mode != RoomTurnMode::Write {
            return Err("这一轮是只读讨论".to_string());
        }
        // A task runs outside the agent's own permission checks.
        if origin.vendor == Vendor::Claude
            && cfg.claude_write_permission != ClaudeWritePermission::FullAccess
        {
            return Err("Claude 现在不是「全权限」，不能让它在后台跑命令".to_string());
        }
        let uses = match req.uses {
            Some(uses) if !uses.is_empty() => normalize_resources(&uses),
            _ => normalize_resources(&origin.repo_cfg.exclusive_resources),
        };
        let mut info = RoomTaskInfo {
            vendor: origin.vendor.as_str().to_string(),
            title: req.title.clone(),
            command: req.command,
            status: "queued".to_string(),
            timeout_min: req
                .timeout_min
                .unwrap_or(DEFAULT_TASK_MINUTES)
                .clamp(1, MAX_TASK_MINUTES),
            uses,
            ..Default::default()
        };
        let card = self
            .inner
            .storage
            .insert_room_message(&NewRoomMessage {
                room_id: origin.room_id.to_string(),
                sender: RoomSender::System,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: format!(
                    "{} 开了后台任务「{}」",
                    origin.vendor.display_name(),
                    info.title
                ),
                mentions: Vec::new(),
                reply_to_msg_id: None,
                auto_round: 0,
                attachment: Some(task_attachment(&info)),
                images: Vec::new(),
            })
            .map_err(|e| e.to_string())?;
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": origin.room_id, "message": card }),
            origin.room_id,
        );
        let task_dir = cfg
            .room_data_dir(origin.room_id)
            .join("tasks")
            .join(format!("msg_{}", card.msg_id));
        info.log_path = task_dir.join("output.log").to_string_lossy().to_string();

        let prepared = {
            let task_dir = task_dir.clone();
            let cwd = origin.cwd.to_path_buf();
            let repo = origin.isolated_repo.map(Path::to_path_buf);
            let command = info.command.clone();
            tokio::task::spawn_blocking(move || {
                prepare_task_dir(&task_dir, &cwd, repo.as_deref(), &command)
            })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
        };
        let cwd = match prepared {
            Ok(cwd) => cwd,
            Err(e) => {
                info.status = "failed".to_string();
                info.finished_at = utc_now_iso();
                self.save_task(origin.room_id, card.msg_id, &info);
                return Err(e);
            }
        };
        info.cwd = cwd.to_string_lossy().to_string();

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
            if tasks.closing {
                return Err("Parley 正在关闭".to_string());
            }
            tasks.running.insert(
                card.msg_id,
                RunningTask {
                    room_id: origin.room_id.to_string(),
                    title: info.title.clone(),
                    cwd: cwd.clone(),
                    cancel: cancel.clone(),
                },
            );
        }
        self.save_task(origin.room_id, card.msg_id, &info);
        let run = TaskRun {
            msg_id: card.msg_id,
            room_id: origin.room_id.to_string(),
            vendor: origin.vendor,
            info,
            task_dir,
            workspace: origin
                .isolated_repo
                .map(Path::to_path_buf)
                .unwrap_or_else(|| origin.cwd.to_path_buf()),
            separate_checkout: origin.isolated_repo.is_some(),
            port: origin.port,
            acceptance: origin.repo_cfg.acceptance.clone(),
            cancel,
        };
        let key = format!("roomtask:{}", card.msg_id);
        let handle = tokio::spawn(self.clone().run_task_boxed(run));
        self.inner
            .bg_tasks
            .lock()
            .expect("bg_tasks lock")
            .insert(key, handle);
        Ok(())
    }

    /// Boxed: a task wakes a turn, and a turn can start tasks.
    fn run_task_boxed(self, run: TaskRun) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move { self.run_task(run).await })
    }

    async fn run_task(&self, mut run: TaskRun) {
        let holder = format!(
            "{} 的后台任务「{}」",
            run.vendor.display_name(),
            run.info.title
        );
        let (room_id, msg_id) = (run.room_id.clone(), run.msg_id);
        let exclusive = {
            let info = &mut run.info;
            self.acquire_exclusive(&info.uses.clone(), &holder, &run.cancel, |what| {
                info.waiting_for = what.to_string();
                self.save_task(&room_id, msg_id, info);
            })
            .await
        };
        run.info.waiting_for.clear();
        let mut output = String::new();
        match &exclusive {
            Err(_) => run.info.status = "cancelled".to_string(),
            Ok(_) => {
                run.info.status = "running".to_string();
                run.info.started_at = utc_now_iso();
                self.save_task(&room_id, msg_id, &run.info);
                output = self.execute_task(&mut run).await;
            }
        }
        run.info.finished_at = utc_now_iso();
        // Free the software before anybody is woken to look at the result.
        drop(exclusive);
        let closing = {
            let mut tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
            tasks.running.remove(&msg_id);
            tasks.closing
        };
        if closing && run.info.status == "cancelled" {
            run.info.status = "interrupted".to_string();
        }
        let saved = self.save_task(&room_id, msg_id, &run.info);
        if !closing && saved.is_some() && run.info.status != "cancelled" {
            self.report_task(&run, &output).await;
        }
        self.inner
            .bg_tasks
            .lock()
            .expect("bg_tasks lock")
            .remove(&format!("roomtask:{msg_id}"));
        self.notify_state_change();
    }

    /// Run the command to its end; fills in the outcome and returns the end of its output.
    async fn execute_task(&self, run: &mut TaskRun) -> String {
        let started = SystemTime::now();
        let clock = Instant::now();
        let cfg = self.config_snapshot();
        let script = run.task_dir.join("task.cmd");
        let result = {
            let hooks = cfg.hooks_dir();
            let (vendor, port) = (run.vendor, run.port);
            let (cwd, task_dir) = (PathBuf::from(&run.info.cwd), run.task_dir.clone());
            let workspace = run.workspace.clone();
            let log = PathBuf::from(&run.info.log_path);
            let cancel = run.cancel.clone();
            let timeout_sec = run.info.timeout_min as f64 * 60.0;
            tokio::task::spawn_blocking(move || {
                let mut env =
                    build_seat_env_with_options(&hooks, vendor.as_str(), port, None, false)?;
                for (key, value) in [
                    ("PARLEY_TASK_DIR", task_dir.to_string_lossy().to_string()),
                    ("PARLEY_REPO_DIR", workspace.to_string_lossy().to_string()),
                    // The log is read while the task runs.
                    ("PYTHONUNBUFFERED", "1".to_string()),
                    ("PYTHONIOENCODING", "utf-8".to_string()),
                ] {
                    env.insert(key.to_string(), value);
                }
                run_process_in_job(RunProcessOptions {
                    cmd: ProcessCommand::Shell(format!("\"{}\" 2>&1", script.display())),
                    cwd: &cwd,
                    env: &env,
                    stdin_text: None,
                    timeout_sec,
                    log_path: Some(&log),
                    cancel: Some(cancel),
                    on_stdout_line: None,
                })
            })
            .await
            .map_err(|e| ParleyError::Runner(format!("task join error: {e}")))
            .and_then(|r| r)
        };
        run.info.duration_sec = clock.elapsed().as_secs_f64();
        match result {
            Ok(res) => {
                run.info.status = if res.cancelled {
                    "cancelled"
                } else if res.timed_out {
                    "timeout"
                } else if res.exit_code == 0 {
                    "done"
                } else {
                    "failed"
                }
                .to_string();
                run.info.exit_code = (!res.cancelled && !res.timed_out).then_some(res.exit_code);
                if !res.cancelled {
                    run.info.acceptance = self.check_acceptance(
                        &run.room_id,
                        &run.acceptance,
                        Path::new(&run.info.cwd),
                        started,
                    );
                }
                tail_chars(&res.stdout_lines.join("\n"), 3_000)
            }
            Err(e) => {
                run.info.status = "failed".to_string();
                e.to_string()
            }
        }
    }

    /// Check the result file and remember the numbers for the next comparison in this room.
    pub(crate) fn check_acceptance(
        &self,
        room_id: &str,
        cfg: &AcceptanceConfig,
        dir: &Path,
        since: SystemTime,
    ) -> Option<AcceptanceReport> {
        let memory = self
            .config_snapshot()
            .room_data_dir(room_id)
            .join("acceptance_last.json");
        let previous = std::fs::read(&memory)
            .ok()
            .and_then(|b| serde_json::from_slice::<AcceptanceReport>(&b).ok());
        let report = acceptance::evaluate(cfg, dir, since, previous.as_ref())?;
        if report.error.is_empty() && !report.stale {
            if let Ok(bytes) = serde_json::to_vec(&report) {
                let _ = std::fs::write(&memory, bytes);
            }
        }
        Some(report)
    }

    /// Tell the room how the task ended and wake the member that started it.
    async fn report_task(&self, run: &TaskRun, output: &str) {
        let info = &run.info;
        let took = human_duration(info.duration_sec);
        let ended = match (info.status.as_str(), info.exit_code) {
            ("done", _) => format!("跑完了，用时 {took}"),
            ("timeout", _) => format!("超过 {} 分钟，已停止", info.timeout_min),
            (_, Some(code)) => format!("出错了（退出码 {code}），用时 {took}"),
            _ => "没能运行".to_string(),
        };
        let mut text = format!("后台任务「{}」{ended}", info.title);
        if let Some(report) = &info.acceptance {
            text.push_str(&format!(
                "，指标达标 {}/{}",
                report.passed_count(),
                report.items.len()
            ));
        }
        let blocked = self.wake_blocked(&run.room_id, run.vendor);
        if let Some(reason) = &blocked {
            text.push_str(&format!("。{reason}"));
        }
        let Some(notice) = self.post_room_notice(&run.room_id, &text) else {
            return;
        };
        if blocked.is_some() {
            return;
        }
        let exit = match (info.status.as_str(), info.exit_code) {
            ("timeout", _) => format!("stopped after {} minutes", info.timeout_min),
            (_, Some(code)) => format!("exit code {code}"),
            _ => "could not run".to_string(),
        };
        let checkout = if run.separate_checkout {
            "It ran in a separate checkout of your last commit: copy the files you need from its working folder into your workspace. "
        } else {
            ""
        };
        let acceptance = info
            .acceptance
            .as_ref()
            .map(|r| format!("\n{}", r.context_line()))
            .unwrap_or_default();
        let note = format!(
            "{TASK_WAKE_PREFIX} \"{}\", which you started, has ended: {exit}, ran {:.0} s.\nWorking folder: {}\nFull log: {}{acceptance}\nEnd of its output:\n~~~\n{}\n~~~\n{checkout}Check the result, continue the work it was for, and tell the user where things stand.",
            info.title,
            info.duration_sec,
            info.cwd,
            info.log_path,
            output.trim().replace("~~~", "~ ~ ~"),
        );
        self.wake_member(&run.room_id, run.vendor, &notice, note).await;
    }

    /// Why the member cannot be woken, in words for the user.
    fn wake_blocked(&self, room_id: &str, vendor: Vendor) -> Option<String> {
        let room = self.inner.storage.get_room(room_id).ok().flatten()?;
        if room.archived {
            return Some("群已归档，没有叫醒成员".to_string());
        }
        let enabled = self
            .inner
            .storage
            .get_room_member(room_id, vendor)
            .ok()
            .flatten()
            .is_some_and(|m| m.enabled);
        if !enabled {
            return Some(format!("{} 不在群里，没有叫醒", vendor.display_name()));
        }
        if vendor == Vendor::Claude {
            let _ = self.sync_claude_quota_from_cache();
            let quota = *self.inner.claude_quota.lock().expect("claude_quota lock");
            let now = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if claude_quota_brake_engaged(quota, now) {
                return Some(
                    "Claude 的 5 小时额度快用完了，没有自动叫醒，需要时 @Claude 继续".to_string(),
                );
            }
        }
        None
    }

    async fn wake_member(
        &self,
        room_id: &str,
        vendor: Vendor,
        notice: &RoomMessageRecord,
        note: String,
    ) {
        let ctrl = self.room_control(room_id);
        // Starting a turn ends a running relay, so let the current conversation finish first.
        while ctrl.active_orchestrations.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let closing = self.inner.room_tasks.lock().expect("room_tasks lock").closing;
            if closing || ctrl.is_deleting() {
                return;
            }
        }
        if ctrl.is_deleting() || self.wake_blocked(room_id, vendor).is_some() {
            return;
        }
        let generation = ctrl.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let Ok(placeholder) = self.inner.storage.insert_room_message(&NewRoomMessage {
            room_id: room_id.to_string(),
            sender: RoomSender::Vendor(vendor),
            status: RoomMessageStatus::Queued,
            mode: RoomTurnMode::Write,
            content_md: String::new(),
            mentions: Vec::new(),
            reply_to_msg_id: Some(notice.msg_id),
            auto_round: 0,
            attachment: None,
            images: Vec::new(),
        }) else {
            return;
        };
        ctrl.get_or_register_cancel(placeholder.msg_id, vendor);
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": placeholder }),
            room_id,
        );
        ctrl.active_orchestrations.fetch_add(1, Ordering::SeqCst);
        let engine = self.clone();
        let (ctrl_bg, room) = (ctrl.clone(), room_id.to_string());
        let (seq, text) = (
            notice.display_seq.unwrap_or(notice.msg_id),
            notice.content_md.clone(),
        );
        let handle = tokio::spawn(async move {
            engine
                .run_room_orchestration(
                    room,
                    ctrl_bg,
                    generation,
                    seq,
                    text,
                    None,
                    None,
                    vec![(vendor, placeholder.msg_id)],
                    RoomTurnMode::Write,
                    false,
                    false,
                    None,
                    HashMap::from([(vendor, note)]),
                    Vec::new(),
                    None,
                    false,
                    false,
                )
                .await;
        });
        ctrl.push_task(handle);
    }

    fn post_room_notice(&self, room_id: &str, text: &str) -> Option<RoomMessageRecord> {
        let msg = self
            .inner
            .storage
            .insert_room_message(&NewRoomMessage {
                room_id: room_id.to_string(),
                sender: RoomSender::System,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: text.to_string(),
                mentions: Vec::new(),
                reply_to_msg_id: None,
                auto_round: 0,
                attachment: Some(RoomAttachment {
                    kind: NOTICE_CARD.to_string(),
                    summary: text.to_string(),
                    ..Default::default()
                }),
                images: Vec::new(),
            })
            .ok()?;
        self.inner.events.emit(
            "room.message.created",
            json!({ "room_id": room_id, "message": msg }),
            room_id,
        );
        Some(msg)
    }

    fn save_task(&self, room_id: &str, msg_id: i64, info: &RoomTaskInfo) -> Option<RoomMessageRecord> {
        let updated = self
            .inner
            .storage
            .update_room_message_attachment(msg_id, &task_attachment(info))
            .ok()?;
        self.inner.events.emit(
            "room.message.updated",
            json!({ "room_id": room_id, "message": updated }),
            room_id,
        );
        Some(updated)
    }

    /// Stop a background task. `false` when it is not running.
    pub fn stop_room_task(&self, msg_id: i64) -> bool {
        let tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
        let Some(task) = tasks.running.get(&msg_id) else {
            return false;
        };
        task.cancel.store(true, Ordering::SeqCst);
        true
    }

    /// Titles of the background tasks still running, all rooms.
    pub fn running_room_tasks(&self) -> Vec<String> {
        let tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
        tasks.running.values().map(|t| t.title.clone()).collect()
    }

    /// Background tasks working in `folder`, whose files a turn there may see changing.
    pub(crate) fn tasks_in_folder(&self, folder: &Path) -> Vec<String> {
        let folder = crate::config::repo_slug(folder);
        let tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
        tasks
            .running
            .values()
            .filter(|t| crate::config::repo_slug(&t.cwd) == folder)
            .map(|t| t.title.clone())
            .collect()
    }

    /// Stop the room's tasks (`only`: just these cards) and wait briefly until their processes
    /// are gone, so their folders can be deleted.
    pub(crate) async fn stop_tasks_for_cleanup(&self, room_id: &str, only: Option<&[i64]>) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let left = {
                let tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
                let hit = tasks.running.iter().filter(|(id, t)| {
                    t.room_id == room_id && only.map_or(true, |ids| ids.contains(id))
                });
                hit.map(|(_, t)| t.cancel.store(true, Ordering::SeqCst)).count()
            };
            if left == 0 || Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Engine shutdown: stop everything, wake nobody.
    pub(crate) fn close_room_tasks(&self) {
        let mut tasks = self.inner.room_tasks.lock().expect("room_tasks lock");
        tasks.closing = true;
        for task in tasks.running.values() {
            task.cancel.store(true, Ordering::SeqCst);
        }
    }
}

fn task_attachment(info: &RoomTaskInfo) -> RoomAttachment {
    RoomAttachment {
        kind: TASK_CARD.to_string(),
        summary: info.title.clone(),
        task: Some(info.clone()),
        ..Default::default()
    }
}

/// Create the task's folder (and its own checkout for isolated work). Returns where it runs.
fn prepare_task_dir(
    task_dir: &Path,
    cwd: &Path,
    isolated_repo: Option<&Path>,
    command: &str,
) -> std::result::Result<PathBuf, String> {
    std::fs::create_dir_all(task_dir).map_err(|e| e.to_string())?;
    let lines = command.lines().collect::<Vec<_>>().join("\r\n");
    let script = format!("@echo off\r\nchcp 65001 >nul\r\n{lines}\r\n");
    std::fs::write(task_dir.join("task.cmd"), script).map_err(|e| e.to_string())?;
    let Some(repo) = isolated_repo else {
        return Ok(cwd.to_path_buf());
    };
    let head = run_git(cwd, &["rev-parse", "HEAD"], true).map_err(|e| e.to_string())?;
    let work = task_dir.join("work");
    run_git(
        repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &work.to_string_lossy(),
            head.stdout.trim(),
        ],
        true,
    )
    .map_err(|e| format!("没能给它准备单独的工作目录：{e}"))?;
    Ok(work)
}

/// Remove a task's folder, including its Git checkout.
pub(crate) fn remove_task_dir(task_dir: &Path, repo: Option<&Path>) {
    let work = task_dir.join("work");
    if let Some(repo) = repo.filter(|_| work.is_dir()) {
        let work = work.to_string_lossy();
        let _ = run_git(repo, &["worktree", "remove", "--force", &work], false);
    }
    let _ = std::fs::remove_dir_all(task_dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_blocks_are_found_and_checked() {
        let md = "交给后台：\n\n```parley-task\n{\"title\":\"公差  分析\",\"command\":\"python tol.py\",\"uses\":[\"Zemax\"]}\n```\n跑完再说。";
        assert!(contains_task_block(md));
        let blocks = fenced_blocks(md, TASK_FENCE);
        let req = parse_task(&blocks[0]).unwrap();
        assert_eq!((req.title.as_str(), req.command.as_str()), ("公差 分析", "python tol.py"));
        assert!(!contains_task_block("```json\n{\"command\":\"x\"}\n```"));
        assert!(!contains_task_block("用 `parley-task` 就行"));
        assert!(parse_task("{\"title\":\"x\"}").is_err());
        assert!(parse_task("{\"command\":\"  \"}").is_err());
        assert_eq!(normalize_resources(&["B ".into(), "a".into(), "A".into()]), vec!["a", "b"]);
    }
}
