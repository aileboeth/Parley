//! Parley group-chat workbench UI: a rooms sidebar beside one calm chat stage where the user,
//! Claude Code, Codex and Antigravity talk in one timeline. Code changes, safety blocks and
//! tests arrive as cards under the agent's message; diffs, the terminal and settings open in
//! drawers and dialogs. Owned by Claude Code; the engine, IPC and desktop bridge live in
//! `parley-core`, `parley-ipc` and `crate::host`.

pub mod assets;
mod cards;
mod chat;
pub mod components;
mod diff_view;
pub mod format;
pub mod i18n;
pub mod markdown;
pub mod prefs;
mod rail;
mod room_modal;
mod settings;
mod terminal;
pub mod text_input;
pub mod theme;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    actions, div, prelude::*, px, App, Context, Entity, FocusHandle, Focusable, FollowMode,
    KeyBinding, ListAlignment, ListState, SharedString, Subscription, Task, Window,
};
use parley_core::{
    DoctorReport, JobFilter, JobRecord, JobStatus, MergePreview, ParleyEngine, ParleyEvent,
    RepoDetail, RoomMemberRecord, RoomMessageRecord, RoomMessageStatus, RoomRecord,
    RoomSearchHit, RoomSearchRequest, RoomSender, RoomStepRecord, RoomWorkspaceHealth,
    SendRoomMessageRequest, StructuredDiff, UpdateDownloadProgress, UsageSnapshot, Vendor,
};
use serde_json::Value;

use crate::host::ParleyHost;
use components::Tone;
use i18n::Lang;
use markdown::Block;
use prefs::UiPrefs;
use room_modal::RoomForm;
use terminal::{TerminalExited, TerminalPanel};
use text_input::{InputEvent, TextInput};
use theme::c;

actions!(
    parley_workbench,
    [NewRoom, FocusSearch, ToggleTerminal, ShowSettings, StopRoom, CloseOverlay]
);

/// Messages loaded per page when a room opens or "earlier messages" is clicked.
const PAGE: usize = 120;

pub fn init(cx: &mut App) {
    text_input::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-n", NewRoom, Some("Workbench")),
        KeyBinding::new("ctrl-k", FocusSearch, Some("Workbench")),
        KeyBinding::new("ctrl-`", ToggleTerminal, Some("Workbench")),
        KeyBinding::new("ctrl-,", ShowSettings, Some("Workbench")),
        KeyBinding::new("ctrl-.", StopRoom, Some("Workbench")),
        KeyBinding::new("escape", CloseOverlay, Some("Workbench")),
    ]);
}

pub enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(v) => Some(v),
            _ => None,
        }
    }
}

pub struct Notice {
    pub tone: Tone,
    pub text: SharedString,
}

/// One message in the open room plus its live (streaming) state.
pub struct ChatMsg {
    pub rec: RoomMessageRecord,
    /// Text streamed so far (`room.message.delta`), replaced by `content_md` when finished.
    pub live: String,
    version: u64,
    md: RefCell<Option<(u64, Rc<Vec<Block>>)>>,
}

impl ChatMsg {
    fn new(rec: RoomMessageRecord) -> Self {
        Self { rec, live: String::new(), version: 0, md: RefCell::new(None) }
    }

    pub fn text(&self) -> &str {
        if self.rec.content_md.is_empty() {
            &self.live
        } else {
            &self.rec.content_md
        }
    }

    /// Parsed Markdown, cached until the text changes.
    pub fn blocks(&self) -> Rc<Vec<Block>> {
        if let Some((v, blocks)) = self.md.borrow().as_ref() {
            if *v == self.version {
                return blocks.clone();
            }
        }
        let blocks = Rc::new(markdown::parse(self.text()));
        *self.md.borrow_mut() = Some((self.version, blocks.clone()));
        blocks
    }

    fn touch(&mut self) {
        self.version += 1;
    }

    pub fn vendor(&self) -> Option<Vendor> {
        self.rec.sender.as_vendor()
    }
}

pub struct RoomView {
    pub room: RoomRecord,
    pub members: Vec<RoomMemberRecord>,
    pub msgs: Vec<ChatMsg>,
    pub has_more: bool,
    pub loading_more: bool,
    /// Item 0 is the room intro / "earlier messages" row; item `i + 1` is `msgs[i]`.
    pub list: ListState,
}

impl RoomView {
    pub fn is_bound(&self) -> bool {
        !self.room.repo_path.is_empty()
    }

    pub fn index_of(&self, msg_id: i64) -> Option<usize> {
        self.msgs.binary_search_by_key(&msg_id, |m| m.rec.msg_id).ok()
    }

    pub fn member(&self, v: Vendor) -> Option<&RoomMemberRecord> {
        self.members.iter().find(|m| m.vendor == v)
    }

    pub fn enabled_members(&self) -> Vec<Vendor> {
        Vendor::ALL
            .into_iter()
            .filter(|v| self.member(*v).map(|m| m.enabled).unwrap_or(false))
            .collect()
    }

    fn remeasure(&self, ix: usize) {
        self.list.remeasure_items(ix + 1..ix + 2);
    }

    /// Insert or replace by id, keeping messages ordered.
    fn upsert(&mut self, rec: RoomMessageRecord) -> usize {
        match self.msgs.binary_search_by_key(&rec.msg_id, |m| m.rec.msg_id) {
            Ok(ix) => {
                let m = &mut self.msgs[ix];
                // A finished record without text keeps whatever streamed (cancelled turns).
                if rec.content_md.is_empty() && !rec.status.is_active() && !m.live.is_empty() {
                    m.rec = RoomMessageRecord { content_md: m.live.clone(), ..rec };
                } else {
                    m.rec = rec;
                }
                if !m.rec.status.is_active() {
                    m.live.clear();
                }
                m.touch();
                self.remeasure(ix);
                ix
            }
            Err(ix) => {
                self.msgs.insert(ix, ChatMsg::new(rec));
                self.list.splice(ix + 1..ix + 1, 1);
                ix
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AutoState {
    pub round: u8,
    pub max_rounds: u8,
    pub next_vendor: Option<Vendor>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Completion {
    Member(Vendor),
    File(String),
}

pub struct Mention {
    /// Byte offset of the `@`.
    pub start: usize,
    pub items: Vec<Completion>,
    pub sel: usize,
}

pub struct DiffDrawer {
    pub msg_id: i64,
    pub diff: Load<StructuredDiff>,
    pub file: usize,
}

pub enum Modal {
    NewRoom(RoomForm),
    EditRoom(RoomForm),
    Settings,
}

pub struct Workbench {
    pub(crate) lang: Lang,
    pub(crate) prefs: UiPrefs,
    pub(crate) parley_home: PathBuf,
    pub(crate) ipc_online: bool,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) search: Entity<TextInput>,

    pub(crate) repos: Load<Vec<RepoDetail>>,
    pub(crate) rooms: Vec<RoomRecord>,
    pub(crate) show_archived: bool,
    pub(crate) room: Option<RoomView>,
    pub(crate) auto: HashMap<String, AutoState>,
    /// In-flight replies in every room: msg_id → (room_id, vendor).
    pub(crate) active: HashMap<i64, (String, Vendor)>,
    /// Live streaming buffers across all rooms: msg_id → (room_id, streamed_text), so switching
    /// away from a room mid-stream and returning never loses the already-streamed prefix.
    pub(crate) live_buffers: HashMap<i64, (String, String)>,
    /// Rooms currently processing a Stop request.
    pub(crate) stopping_rooms: HashSet<String>,
    /// Legacy CLI jobs running right now (they share the vendors).
    pub(crate) active_jobs: Vec<JobRecord>,

    // composer
    pub(crate) composer: Entity<TextInput>,
    pub(crate) allow_write: bool,
    pub(crate) mention: Option<Mention>,
    pub(crate) attach_files: Vec<String>,
    pub(crate) drafts: HashMap<String, String>,
    pub(crate) repo_files: HashMap<String, Load<Rc<Vec<String>>>>,
    /// Uncommitted entries in a bound repository's working tree (repo path → count), checked
    /// when code edits are switched on: isolated write turns cannot see them.
    pub(crate) repo_dirty: HashMap<String, usize>,
    /// Whether a repository's `.parley.toml` commands may run (repo path → trust state).
    pub(crate) repo_trust: HashMap<String, Load<parley_core::config::RepoConfigTrust>>,
    /// Repositories currently executing a `.parley.toml` trust request.
    pub(crate) repo_trust_busy: HashSet<String>,
    /// Repositories currently clearing an off-repo local config override.
    pub(crate) repo_local_clear_busy: HashSet<String>,
    /// Inline trust errors shown inside the `.parley.toml` block in the room modal.
    pub(crate) repo_trust_error: HashMap<String, SharedString>,

    // workspace health & recovery (P0-4)
    pub(crate) workspace_health: Option<RoomWorkspaceHealth>,
    pub(crate) health_busy: HashSet<String>,
    pub(crate) abort_op_confirm: bool,
    pub(crate) health_req_seq: u64,

    // message & card state
    pub(crate) expanded_steps: HashSet<i64>,
    pub(crate) expanded_tests: HashSet<i64>,
    pub(crate) expanded_forks: HashSet<i64>,
    pub(crate) previews: HashMap<i64, Load<MergePreview>>,
    pub(crate) busy: HashSet<(i64, &'static str)>,
    pub(crate) confirm: Option<(i64, &'static str)>,
    pub(crate) conflict_revert_files: HashMap<i64, Vec<String>>,
    pub(crate) unread_rooms: HashSet<String>,
    pub(crate) search_hits: Vec<RoomSearchHit>,

    // overlays
    pub(crate) drawer: Option<DiffDrawer>,
    pub(crate) terminal_open: bool,
    pub(crate) terminals: Entity<TerminalPanel>,
    pub(crate) modal: Option<Modal>,
    pub(crate) settings: settings::SettingsState,
    pub(crate) doctor: Load<DoctorReport>,
    pub(crate) usage: Load<UsageSnapshot>,

    pub(crate) notice: Option<Notice>,
    /// Move keyboard focus back to the composer on the next render (after a dialog closes).
    pub(crate) pending_focus: bool,
    pub(crate) _subs: Vec<Subscription>,
    pub(crate) _tasks: Vec<Task<()>>,
}

impl Focusable for Workbench {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Workbench {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, ipc_online: bool) -> Self {
        let host = cx.global::<ParleyHost>();
        let parley_home = host.engine.config_snapshot().parley_home;
        let prefs = UiPrefs::load(&parley_home);
        theme::set(prefs.theme, prefs.serif_ai);
        let lang = prefs.lang;
        let mut events = host.subscribe_events();
        let settings = settings::SettingsState::new(window, cx, lang);
        let terminals = cx.new(|cx| TerminalPanel::new(cx, lang));

        let search = cx.new(|cx| TextInput::single(cx, lang.t("搜索群聊", "Search rooms")).bare());
        let search_sub = cx.subscribe(&search, |wb, input, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => {
                if let Some(id) = wb.visible_rooms(cx).first().map(|r| r.room_id.clone()) {
                    wb.open_room(id, cx);
                } else if let Some(hit) = wb.search_hits.first().cloned() {
                    wb.open_room(hit.room_id, cx);
                }
            }
            InputEvent::Cancel => {
                input.update(cx, |t, cx| t.set_text("", cx));
                wb.search_hits.clear();
                cx.notify();
            }
            _ => {
                wb.refresh_search_hits(cx);
                cx.notify();
            }
        });

        let composer = cx.new(|cx| TextInput::multi(cx, "", 2).auto_grow(10).text_px(14., 22.).bare());
        let composer_sub = cx.subscribe(&composer, |wb, _, ev: &InputEvent, cx| wb.on_composer_event(*ev, cx));
        let term_sub = cx.subscribe(&terminals, |wb, _, _: &TerminalExited, cx| {
            wb.load_doctor(cx);
        });

        let mut wb = Self {
            lang,
            prefs: prefs.clone(),
            parley_home,
            ipc_online,
            focus_handle: cx.focus_handle(),
            search,
            repos: Load::Loading,
            rooms: Vec::new(),
            show_archived: false,
            room: None,
            auto: HashMap::new(),
            active: HashMap::new(),
            live_buffers: HashMap::new(),
            stopping_rooms: HashSet::new(),
            active_jobs: Vec::new(),
            composer,
            allow_write: false,
            mention: None,
            attach_files: Vec::new(),
            drafts: HashMap::new(),
            repo_files: HashMap::new(),
            repo_dirty: HashMap::new(),
            repo_trust: HashMap::new(),
            repo_trust_busy: HashSet::new(),
            repo_local_clear_busy: HashSet::new(),
            repo_trust_error: HashMap::new(),
            workspace_health: None,
            health_busy: HashSet::new(),
            abort_op_confirm: false,
            health_req_seq: 0,
            expanded_steps: HashSet::new(),
            expanded_tests: HashSet::new(),
            expanded_forks: HashSet::new(),
            previews: HashMap::new(),
            busy: HashSet::new(),
            confirm: None,
            conflict_revert_files: HashMap::new(),
            unread_rooms: HashSet::new(),
            search_hits: Vec::new(),
            drawer: None,
            terminal_open: false,
            terminals,
            modal: None,
            settings,
            doctor: Load::Loading,
            usage: Load::Loading,
            notice: None,
            pending_focus: false,
            _subs: vec![search_sub, composer_sub, term_sub],
            _tasks: Vec::new(),
        };

        // Live engine events: durable milestones plus streaming deltas and steps.
        let event_task = cx.spawn(async move |this, cx| loop {
            match events.recv().await {
                Ok(ev) => {
                    if this.update(cx, |wb, cx| wb.on_event(ev, cx)).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if this.update(cx, |wb, cx| wb.resync(cx)).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        });

        // One-second tick while anything replies (elapsed clocks); quota every 5 minutes.
        let tick_task = cx.spawn(async move |this, cx| {
            let mut n: u64 = 0;
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                n += 1;
                let alive = this.update(cx, |wb, cx| {
                    if !wb.active.is_empty() || !wb.active_jobs.is_empty() {
                        cx.notify();
                    }
                    if n % 300 == 0 {
                        wb.load_usage(false, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        wb._tasks.push(event_task);
        wb._tasks.push(tick_task);

        if Self::engine(cx).settings().auto_check_updates {
            let auto_upd_task = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = this.update(cx, |wb, cx| {
                    if Self::engine(cx).settings().auto_check_updates {
                        wb.check_for_updates(false, true, cx);
                    }
                });
            });
            wb._tasks.push(auto_upd_task);
        }

        wb.load_repos(cx);
        wb.reload_rooms(cx);
        wb.seed_active(cx);
        wb.reload_jobs(cx);
        wb.load_doctor(cx);
        wb.load_usage(false, cx);

        let first = prefs
            .last_room
            .clone()
            .filter(|id| wb.rooms.iter().any(|r| &r.room_id == id && !r.archived))
            .or_else(|| wb.rooms.iter().find(|r| !r.archived).map(|r| r.room_id.clone()));
        match first {
            Some(id) => {
                wb.open_room(id, cx);
                let fh = wb.composer.focus_handle(cx);
                window.focus(&fh, cx);
            }
            None => {
                wb.update_placeholder(cx);
                window.focus(&wb.focus_handle, cx);
            }
        }
        wb
    }

    pub(crate) fn engine(cx: &App) -> ParleyEngine {
        cx.global::<ParleyHost>().engine.clone()
    }

    /// Run an async engine call on the Tokio runtime and deliver the result on the UI thread.
    pub(crate) fn run_async<T, F>(
        &mut self,
        cx: &mut Context<Self>,
        fut: F,
        done: impl FnOnce(&mut Self, Result<T, String>, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = parley_core::Result<T>> + Send + 'static,
    {
        let handle = cx.global::<ParleyHost>().runtime.spawn(fut);
        cx.spawn(async move |this, cx| {
            let res = match handle.await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |wb, cx| {
                done(wb, res, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Run a blocking engine call (git, process spawns) on Tokio's blocking pool.
    pub(crate) fn run_blocking<T>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(ParleyEngine) -> parley_core::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, Result<T, String>, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
    {
        let host = cx.global::<ParleyHost>();
        let engine = host.engine.clone();
        let handle = host.runtime.spawn_blocking(move || work(engine));
        cx.spawn(async move |this, cx| {
            let res = match handle.await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |wb, cx| {
                done(wb, res, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn notify_user(&mut self, tone: Tone, text: impl Into<SharedString>) {
        self.notice = Some(Notice { tone, text: text.into() });
    }

    pub(crate) fn notice_in_timeline(&self) -> bool {
        notice_renders_in_timeline(self.room.is_some(), self.modal.is_some(), self.drawer.is_some())
    }

    pub(crate) fn set_confirm(&mut self, next: Option<(i64, &'static str)>) {
        let prev = self.confirm.map(|(id, _)| id);
        self.confirm = next;
        if let Some(old_id) = prev {
            if Some(old_id) != next.map(|(id, _)| id) {
                self.remeasure_msg(old_id);
            }
        }
        if let Some((new_id, _)) = next {
            self.remeasure_msg(new_id);
        }
    }

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Settings);
        self.load_doctor(cx);
        // Move focus off the composer so keystrokes/Ctrl+Enter never leak behind Settings
        // and Escape hits Workbench::on_close_overlay immediately.
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    // --- loading ---

    pub(crate) fn load_repos(&mut self, cx: &mut Context<Self>) {
        self.run_blocking(cx, |eng| eng.list_repos(), |wb, res, _| {
            wb.repos = match res {
                Ok(r) => Load::Ready(r),
                Err(e) => Load::Failed(e),
            };
        });
    }

    pub(crate) fn load_doctor(&mut self, cx: &mut Context<Self>) {
        self.run_blocking(cx, |eng| eng.doctor(), |wb, res, _| {
            wb.doctor = match res {
                Ok(r) => Load::Ready(r),
                Err(e) => Load::Failed(e),
            };
        });
    }

    pub(crate) fn load_usage(&mut self, force: bool, cx: &mut Context<Self>) {
        self.run_blocking(cx, move |eng| eng.usage(force, None), |wb, res, _| {
            wb.usage = match res {
                Ok(u) => Load::Ready(u),
                Err(e) => Load::Failed(e),
            };
        });
    }

    /// Room lists come from SQLite only (milliseconds), so they load on the UI thread.
    pub(crate) fn reload_rooms(&mut self, cx: &mut Context<Self>) {
        match Self::engine(cx).list_rooms(true, None) {
            Ok(rooms) => self.rooms = rooms,
            Err(e) => self.notify_user(Tone::Danger, e.to_string()),
        }
        cx.notify();
    }

    fn reload_jobs(&mut self, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        self.active_jobs = engine
            .list_jobs(&JobFilter { status: Some(JobStatus::Running), limit: Some(20), ..Default::default() })
            .unwrap_or_default();
    }

    /// Replies already running when the window opens (started from the CLI over the pipe).
    fn seed_active(&mut self, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        for r in &self.rooms {
            if r.auto_chat_round > 0 {
                self.auto.entry(r.room_id.clone()).or_insert(AutoState {
                    round: r.auto_chat_round,
                    max_rounds: r.auto_chat_max_rounds,
                    next_vendor: None,
                });
            }
            if r.active_run_count > 0 {
                if let Ok(d) = engine.get_room_detail(&r.room_id, 30, None) {
                    for m in d.messages.iter().filter(|m| m.status.is_active()) {
                        if let Some(v) = m.sender.as_vendor() {
                            self.active.insert(m.msg_id, (r.room_id.clone(), v));
                        }
                    }
                }
            }
        }
    }

    /// After a lagged event stream: reload what is on screen.
    fn resync(&mut self, cx: &mut Context<Self>) {
        self.reload_rooms(cx);
        self.active.clear();
        self.auto.clear();
        self.live_buffers.clear();
        self.stopping_rooms.clear();
        self.workspace_health = None;
        self.health_busy.clear();
        self.abort_op_confirm = false;
        self.seed_active(cx);
        if let Some(id) = self.room.as_ref().map(|r| r.room.room_id.clone()) {
            self.load_room(id, false, cx);
        }
    }

    pub(crate) fn refresh_search_hits(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).text().trim().to_string();
        if q.is_empty() {
            self.search_hits.clear();
            return;
        }
        let req = RoomSearchRequest {
            query: q,
            room_id: None,
            include_archived: self.show_archived,
            limit: Some(12),
        };
        if let Ok(res) = Self::engine(cx).search_room_messages(req) {
            self.search_hits = res.hits;
        }
    }

    pub(crate) fn visible_rooms(&self, cx: &App) -> Vec<RoomRecord> {
        let q = self.search.read(cx).text().trim().to_lowercase();
        self.rooms
            .iter()
            .filter(|r| q.is_empty() || r.title.to_lowercase().contains(&q) || r.last_message_preview.to_lowercase().contains(&q))
            .cloned()
            .collect()
    }

    pub(crate) fn current_room_id(&self) -> Option<&str> {
        self.room.as_ref().map(|r| r.room.room_id.as_str())
    }

    pub(crate) fn open_room(&mut self, id: String, cx: &mut Context<Self>) {
        self.unread_rooms.remove(&id);
        if self.unread_rooms.is_empty() {
            crate::desktop::update_tray_tooltip(cx, "Parley Workbench");
        }
        if self.current_room_id() == Some(id.as_str()) {
            cx.notify();
            return;
        }
        // Keep the half-written message of the room being left.
        if let Some(prev) = self.current_room_id().map(str::to_string) {
            let text = self.composer.read(cx).text().to_string();
            if text.trim().is_empty() {
                self.drafts.remove(&prev);
            } else {
                self.drafts.insert(prev, text);
            }
        }
        self.load_room(id, true, cx);
    }

    /// (Re)load a room's detail. `fresh` resets per-room UI state (switching rooms).
    fn load_room(&mut self, id: String, fresh: bool, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        match engine.get_room_detail(&id, PAGE, None) {
            Ok(d) => {
                let n = d.messages.len();
                let list = ListState::new(n + 1, ListAlignment::Bottom, px(1600.));
                list.set_follow_mode(FollowMode::Tail);
                let sticky = d.room.write_lock_sticky && !d.room.repo_path.is_empty();
                let msgs: Vec<ChatMsg> = d
                    .messages
                    .into_iter()
                    .map(|rec| {
                        let id = rec.msg_id;
                        let active = rec.status.is_active();
                        let mut m = ChatMsg::new(rec);
                        if active {
                            if let Some((_, buf)) = self.live_buffers.get(&id) {
                                if !buf.is_empty() {
                                    m.live = buf.clone();
                                    m.rec.status = RoomMessageStatus::Streaming;
                                    m.touch();
                                }
                            }
                        }
                        m
                    })
                    .collect();
                self.room = Some(RoomView {
                    room: d.room,
                    members: d.members,
                    msgs,
                    has_more: n >= PAGE,
                    loading_more: false,
                    list,
                });
                if fresh {
                    self.notice = None;
                    let draft = self.drafts.remove(&id).unwrap_or_default();
                    self.composer.update(cx, |t, cx| t.set_text(draft, cx));
                    self.allow_write = sticky;
                    self.close_mention(cx);
                    self.attach_files.clear();
                    self.drawer = None;
                    self.previews.clear();
                    self.confirm = None;
                    self.conflict_revert_files.clear();
                    self.expanded_steps.clear();
                    self.expanded_tests.clear();
                    self.expanded_forks.clear();
                    self.workspace_health = None;
                    self.health_busy.clear();
                    self.abort_op_confirm = false;
                    self.prefs.last_room = Some(id);
                    self.prefs.save(&self.parley_home);
                    self.refresh_repo_dirty(cx);
                } else {
                    self.abort_op_confirm = false;
                    if self.workspace_health.as_ref().map(|h| h.room_id.as_str()) != Some(id.as_str()) {
                        self.workspace_health = None;
                        self.health_busy.clear();
                    }
                }
                self.refresh_workspace_health(cx);
                self.update_placeholder(cx);
            }
            Err(e) => self.notify_user(Tone::Danger, e.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn load_earlier(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_mut() else { return };
        let Some(first) = rv.msgs.first().map(|m| m.rec.msg_id) else { return };
        if rv.loading_more {
            return;
        }
        rv.loading_more = true;
        let id = rv.room.room_id.clone();
        match Self::engine(cx).get_room_detail(&id, PAGE, Some(first)) {
            Ok(d) => {
                let Some(rv) = self.room.as_mut().filter(|r| r.room.room_id == id) else { return };
                let older: Vec<ChatMsg> = d.messages.into_iter().filter(|m| m.msg_id < first).map(ChatMsg::new).collect();
                let k = older.len();
                rv.has_more = k >= PAGE;
                rv.loading_more = false;
                rv.msgs.splice(0..0, older);
                rv.list.splice(1..1, k);
                rv.list.remeasure_items(0..1);
            }
            Err(e) => {
                if let Some(rv) = self.room.as_mut() {
                    rv.loading_more = false;
                }
                self.notify_user(Tone::Danger, e.to_string());
            }
        }
        cx.notify();
    }

    pub(crate) fn update_placeholder(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let text = match &self.room {
            None => l.t("先在左边新建一个群", "Create a room on the left first"),
            Some(rv) if rv.room.archived => l.t("这个群已归档，恢复后才能发消息", "This room is archived; restore it to send messages"),
            Some(rv) if rv.is_bound() => l.t(
                "发给全部成员。用 @ 指定某一位，@文件 引用仓库里的文件",
                "To everyone. Use @ to pick one member, @file to reference a file",
            ),
            Some(_) => l.t("发给全部成员。用 @ 指定某一位", "To everyone. Use @ to pick one member"),
        };
        self.composer.update(cx, |t, cx| t.set_placeholder(text, cx));
    }

    /// Switch between 清爽工具 and 米白 (and the serif AI body); applies at once.
    pub(crate) fn set_theme(&mut self, kind: theme::ThemeKind, serif_ai: bool, cx: &mut Context<Self>) {
        theme::set(kind, serif_ai);
        self.prefs.theme = kind;
        self.prefs.serif_ai = serif_ai;
        self.prefs.save(&self.parley_home);
        // Faces and sizes change, so every message needs measuring again.
        if let Some(rv) = &self.room {
            rv.list.remeasure();
        }
        cx.refresh_windows();
    }

    pub(crate) fn set_lang(&mut self, lang: Lang, cx: &mut Context<Self>) {
        self.lang = lang;
        self.prefs.lang = lang;
        self.prefs.save(&self.parley_home);
        self.terminals.update(cx, |t, cx| t.set_lang(lang, cx));
        self.settings.hotkey.update(cx, |t, cx| {
            t.set_placeholder(lang.t("例如 Ctrl+Alt+P；留空表示不绑定", "e.g. Ctrl+Alt+P; leave empty to unbind"), cx)
        });
        self.search.update(cx, |t, cx| t.set_placeholder(lang.t("搜索群聊", "Search rooms"), cx));
        self.update_placeholder(cx);
        if let Some(rv) = &self.room {
            rv.list.remeasure();
        }
        cx.notify();
    }

    // --- live events ---

    fn on_event(&mut self, ev: ParleyEvent, cx: &mut Context<Self>) {
        let kind = ev.event_type.as_str();
        if kind.starts_with("room.") {
            self.on_room_event(kind, &ev.payload, cx);
            return;
        }
        match kind {
            "job.log_line" => {}
            "app.update.progress" => {
                if let Ok(progress) =
                    serde_json::from_value::<UpdateDownloadProgress>(ev.payload.clone())
                {
                    self.on_update_progress(progress, cx);
                }
            }
            "repo.updated" => self.load_repos(cx),
            "repo.config.updated" => {
                let open_repo = match self.modal.as_ref() {
                    Some(Modal::NewRoom(f)) | Some(Modal::EditRoom(f)) => f.repo.clone(),
                    _ => None,
                };
                if open_repo.is_some() {
                    self.load_repo_trust(open_repo, false, cx);
                }
            }
            "job.created" | "job.turn_started" | "job.status_changed" | "job.merged" | "job.cleaned" => {
                self.reload_jobs(cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn on_room_event(&mut self, kind: &str, p: &Value, cx: &mut Context<Self>) {
        let room_id = p
            .get("room_id")
            .and_then(Value::as_str)
            .or_else(|| p.get("room").and_then(|r| r.get("room_id")).and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let here = self.current_room_id() == Some(room_id.as_str()) && !room_id.is_empty();
        let msg_id = p.get("msg_id").and_then(Value::as_i64);
        match kind {
            "room.message.delta" => {
                let Some(id) = msg_id else { return };
                let delta = p.get("text_delta").and_then(Value::as_str).unwrap_or("");
                if delta.is_empty() {
                    return;
                }
                if !room_id.is_empty() {
                    let entry = self
                        .live_buffers
                        .entry(id)
                        .or_insert_with(|| (room_id.clone(), String::new()));
                    if entry.1.len() < 2 * 1024 * 1024 {
                        entry.1.push_str(delta);
                    }
                }
                if here {
                    if let Some(rv) = self.room.as_mut() {
                        if let Some(ix) = rv.index_of(id) {
                            let m = &mut rv.msgs[ix];
                            if m.rec.status.is_active() {
                                m.live.push_str(delta);
                                m.rec.status = RoomMessageStatus::Streaming;
                                m.touch();
                                rv.remeasure(ix);
                            }
                        }
                    }
                }
            }
            "room.message.step" => {
                let (Some(id), true) = (msg_id, here) else { return };
                let Some(step) = p.get("step").cloned().and_then(|s| serde_json::from_value::<RoomStepRecord>(s).ok()) else { return };
                if let Some(rv) = self.room.as_mut() {
                    if let Some(ix) = rv.index_of(id) {
                        let m = &mut rv.msgs[ix];
                        if !m.rec.steps.iter().any(|s| s.id == step.id) {
                            m.rec.steps.push(step);
                        }
                        if m.rec.status == RoomMessageStatus::Queued {
                            m.rec.status = RoomMessageStatus::Streaming;
                        }
                        rv.remeasure(ix);
                    }
                }
            }
            "room.message.created" | "room.message.finished" | "room.message.updated" => {
                let Some(rec) = p.get("message").cloned().and_then(|m| serde_json::from_value::<RoomMessageRecord>(m).ok()) else { return };
                let id = rec.msg_id;
                match (rec.status.is_active(), rec.sender.as_vendor()) {
                    (true, Some(v)) => {
                        self.active.insert(id, (room_id.clone(), v));
                    }
                    _ => {
                        self.active.remove(&id);
                        self.live_buffers.remove(&id);
                    }
                }
                if kind != "room.message.created" {
                    self.previews.remove(&id);
                    self.busy.retain(|(m, _)| *m != id);
                    if let Some(att) = &rec.attachment {
                        if !att.repo_path.is_empty() {
                            self.repo_files.remove(&att.repo_path);
                        }
                    }
                    if self.drawer.as_ref().map(|d| d.msg_id) == Some(id) {
                        self.open_diff(id, cx);
                    }
                }
                let finished_vendor = rec.sender.as_vendor();
                let finished_status = rec.status;
                if here {
                    if let Some(rv) = self.room.as_mut() {
                        rv.upsert(rec);
                    }
                }
                if kind != "room.message.updated" {
                    self.reload_rooms(cx);
                }
                if kind == "room.message.finished" {
                    self.reload_jobs(cx);
                    if here {
                        self.refresh_repo_dirty(cx);
                        self.refresh_workspace_health(cx);
                    }
                    if let Some(v) = finished_vendor {
                        let unfocused = cx.active_window().is_none();
                        if !here {
                            self.unread_rooms.insert(room_id.clone());
                        }
                        if (!here || unfocused) && Self::engine(cx).settings().notify_on_complete {
                            let room_title = self
                                .rooms
                                .iter()
                                .find(|r| r.room_id == room_id)
                                .map(|r| r.title.as_str())
                                .unwrap_or("Parley");
                            // Privacy rule: tray tooltip NEVER contains prompt, message body, or code.
                            let status_word = match (self.lang, finished_status) {
                                (Lang::Zh, RoomMessageStatus::Error) => "出错",
                                (Lang::Zh, RoomMessageStatus::Cancelled) => "已停止",
                                (Lang::Zh, _) => "已回复",
                                (Lang::En, RoomMessageStatus::Error) => "errored",
                                (Lang::En, RoomMessageStatus::Cancelled) => "stopped",
                                (Lang::En, _) => "replied",
                            };
                            let tip_text = format!(
                                "Parley · {} · {} {}",
                                room_title,
                                format::member_name(v),
                                status_word
                            );
                            crate::desktop::update_tray_tooltip(cx, &tip_text);
                        }
                    }
                }
            }
            "room.session.recovered" => {
                let vendor = p.get("vendor").and_then(Value::as_str).and_then(|s| s.parse::<Vendor>().ok());
                if here {
                    self.refresh_room_members(&room_id, cx);
                    if let Some(v) = vendor {
                        let msg = match self.lang {
                            Lang::Zh => format!("检测到外部清理了 {} 底层会话，已携带上下文自动重建。", format::member_name(v)),
                            Lang::En => format!("{}'s native session was cleared externally; rebuilt automatically with room context.", format::member_name(v)),
                        };
                        self.notify_user(Tone::Neutral, msg);
                    }
                }
            }
            "room.session.rolled_over" => {
                let vendor = p.get("vendor").and_then(Value::as_str).and_then(|s| s.parse::<Vendor>().ok());
                if here {
                    self.refresh_room_members(&room_id, cx);
                    if let Some(v) = vendor {
                        let msg = match self.lang {
                            Lang::Zh => format!("{} 上下文接近上限，已平滑续接到新会话。", format::member_name(v)),
                            Lang::En => format!("{} reached its context threshold; rolled over seamlessly to a fresh session.", format::member_name(v)),
                        };
                        self.notify_user(Tone::Neutral, msg);
                    }
                }
            }
            "room.auto_chat.state" => {
                let active = p.get("active").and_then(Value::as_bool).unwrap_or(false);
                if active {
                    let st = AutoState {
                        round: p.get("round").and_then(Value::as_u64).unwrap_or(0) as u8,
                        max_rounds: p.get("max_rounds").and_then(Value::as_u64).unwrap_or(0) as u8,
                        next_vendor: p.get("next_vendor").and_then(Value::as_str).and_then(|s| s.parse().ok()),
                    };
                    self.auto.insert(room_id, st);
                } else {
                    self.auto.remove(&room_id);
                }
            }
            "room.member.updated" => {
                let Some(member) = p.get("member").cloned().and_then(|m| serde_json::from_value::<RoomMemberRecord>(m).ok()) else { return };
                let compacted = p.get("compacted").and_then(Value::as_str);
                let v = member.vendor;
                if here {
                    if let Some(rv) = self.room.as_mut() {
                        match rv.members.iter_mut().find(|m| m.vendor == member.vendor) {
                            Some(slot) => *slot = member,
                            None => rv.members.push(member),
                        }
                    }
                    self.refresh_workspace_health(cx);
                    if let Some(mode) = compacted {
                        let msg = match (self.lang, mode) {
                            (Lang::Zh, "native") => format!("已原地压缩 {} 会话。", format::member_name(v)),
                            (Lang::Zh, _) => format!("已为 {} 开启新会话，下轮自动带摘要接力。", format::member_name(v)),
                            (Lang::En, "native") => format!("Compacted {} session in place.", format::member_name(v)),
                            (Lang::En, _) => format!("Rolled over {} to a fresh session with summary handoff.", format::member_name(v)),
                        };
                        self.notify_user(Tone::Neutral, msg);
                    }
                }
            }
            "room.slot.recovered" => {
                if here {
                    self.refresh_workspace_health(cx);
                }
            }
            "room.git_op.aborted" => {
                if here {
                    self.abort_op_confirm = false;
                    if let Some(repo) = self.room.as_ref().filter(|rv| rv.is_bound()).map(|rv| rv.room.repo_path.clone()) {
                        self.repo_dirty.remove(&repo);
                    }
                    self.refresh_repo_dirty(cx);
                    self.refresh_workspace_health(cx);
                }
            }
            "room.updated" => {
                if let Some(room) = p.get("room").cloned().and_then(|r| serde_json::from_value::<RoomRecord>(r).ok()) {
                    if here {
                        let mode_changed = self.room.as_ref().map(|rv| rv.room.edit_mode != room.edit_mode || rv.room.repo_path != room.repo_path).unwrap_or(false);
                        if let Some(rv) = self.room.as_mut() {
                            rv.room = room;
                        }
                        if mode_changed {
                            self.allow_write = false;
                            self.abort_op_confirm = false;
                            self.workspace_health = None;
                            self.health_busy.clear();
                            self.refresh_repo_dirty(cx);
                            self.refresh_workspace_health(cx);
                        }
                        self.update_placeholder(cx);
                    }
                }
                self.reload_rooms(cx);
            }
            "room.created" => self.reload_rooms(cx),
            "room.deleted" => {
                self.active.retain(|_, (r, _)| *r != room_id);
                self.live_buffers.retain(|_, (r, _)| *r != room_id);
                self.stopping_rooms.remove(&room_id);
                self.auto.remove(&room_id);
                self.drafts.remove(&room_id);
                self.reload_rooms(cx);
                if here {
                    self.room = None;
                    self.drawer = None;
                    self.workspace_health = None;
                    self.health_busy.clear();
                    self.abort_op_confirm = false;
                    if let Some(next) = self.rooms.iter().find(|r| !r.archived).map(|r| r.room_id.clone()) {
                        self.open_room(next, cx);
                    } else {
                        self.update_placeholder(cx);
                    }
                }
            }
            _ => {}
        }
        cx.notify();
    }

    // --- activity ---

    /// Vendors replying in a room right now.
    pub(crate) fn replying_in(&self, room_id: &str) -> Vec<Vendor> {
        let mut v: Vec<Vendor> = self.active.values().filter(|(r, _)| r == room_id).map(|(_, v)| *v).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Replies (rooms) plus legacy jobs per vendor, across everything.
    pub(crate) fn vendor_busy(&self, v: Vendor) -> usize {
        self.active.values().filter(|(_, x)| *x == v).count() + self.active_jobs.iter().filter(|j| j.vendor == v).count()
    }

    // --- composer ---

    fn on_composer_event(&mut self, ev: InputEvent, cx: &mut Context<Self>) {
        match ev {
            InputEvent::Changed => {
                self.update_mention(cx);
                cx.notify();
            }
            InputEvent::Submit => self.send(cx),
            InputEvent::Cancel => {
                if self.modal.is_some() {
                    self.try_close_modal(cx);
                    return;
                } else if self.mention.is_some() {
                    self.close_mention(cx);
                } else if self.drawer.is_some() {
                    self.drawer = None;
                } else if self.confirm.is_some() {
                    self.set_confirm(None);
                } else if self.abort_op_confirm {
                    self.abort_op_confirm = false;
                }
                cx.notify();
            }
            InputEvent::NavUp | InputEvent::NavDown => {
                if let Some(m) = self.mention.as_mut() {
                    let n = m.items.len().max(1);
                    m.sel = if ev == InputEvent::NavUp { (m.sel + n - 1) % n } else { (m.sel + 1) % n };
                }
                cx.notify();
            }
            InputEvent::Accept => {
                let sel = self.mention.as_ref().map(|m| m.sel);
                if let Some(ix) = sel {
                    self.accept_mention(ix, cx);
                }
            }
        }
    }

    pub(crate) fn close_mention(&mut self, cx: &mut Context<Self>) {
        self.mention = None;
        self.composer.update(cx, |t, _| t.set_capture_nav(false));
    }

    /// Find a half-typed `@token` right before the caret and list members / files for it.
    fn update_mention(&mut self, cx: &mut Context<Self>) {
        let (text, caret) = {
            let t = self.composer.read(cx);
            (t.text().to_string(), t.cursor())
        };
        let token = mention_token(&text, caret);
        let Some((start, query)) = token else {
            self.close_mention(cx);
            return;
        };
        let Some(rv) = self.room.as_ref() else { return };
        let q = query.to_lowercase();
        let mut items: Vec<Completion> = rv
            .enabled_members()
            .into_iter()
            .filter(|v| member_aliases(*v).iter().any(|a| a.starts_with(&q)))
            .map(Completion::Member)
            .collect();
        if rv.is_bound() && !q.is_empty() {
            let repo = rv.room.repo_path.clone();
            match self.repo_files.get(&repo) {
                Some(Load::Ready(files)) => {
                    let mut hits: Vec<&String> = files.iter().filter(|f| f.to_lowercase().contains(&q)).collect();
                    // File-name matches first, then shorter paths.
                    hits.sort_by_key(|f| {
                        let name = f.rsplit('/').next().unwrap_or(f).to_lowercase();
                        (!name.starts_with(&q), !name.contains(&q), f.len())
                    });
                    items.extend(hits.into_iter().take(8).map(|f| Completion::File(f.clone())));
                }
                Some(_) => {}
                None => self.load_repo_files(repo, cx),
            }
        }
        if items.is_empty() {
            self.close_mention(cx);
            return;
        }
        let sel = self
            .mention
            .as_ref()
            .filter(|m| m.start == start)
            .map(|m| m.sel.min(items.len() - 1))
            .unwrap_or(0);
        self.mention = Some(Mention { start, items, sel });
        self.composer.update(cx, |t, _| t.set_capture_nav(true));
    }

    /// Inspect the active room's workspace health off the UI thread (main repo paused git ops +
    /// quarantined/dirty isolated worktree slots).
    pub(crate) fn refresh_workspace_health(&mut self, cx: &mut Context<Self>) {
        self.health_req_seq = self.health_req_seq.wrapping_add(1);
        let seq = self.health_req_seq;
        let Some(rv) = self.room.as_ref() else {
            self.workspace_health = None;
            self.abort_op_confirm = false;
            return;
        };
        if !rv.is_bound() {
            self.workspace_health = None;
            self.abort_op_confirm = false;
            return;
        }
        let rid = rv.room.room_id.clone();
        let rid_check = rid.clone();
        self.run_blocking(
            cx,
            move |eng| eng.get_room_workspace_health(&rid),
            move |wb, res, _| {
                if wb.health_req_seq != seq || wb.current_room_id() != Some(rid_check.as_str()) {
                    return;
                }
                if let Ok(health) = res {
                    if health.paused_git_op.is_none() {
                        wb.abort_op_confirm = false;
                    }
                    wb.workspace_health = Some(health);
                }
            },
        );
    }

    pub(crate) fn recover_slot(&mut self, vendor: Vendor, cx: &mut Context<Self>) {
        let Some(rid) = self.current_room_id().map(str::to_string) else { return };
        let key = chat::slot_busy_key(&rid, vendor);
        if self.health_busy.contains(&key) {
            return;
        }
        let l = self.lang;
        self.health_busy.insert(key.clone());
        let rid_check = rid.clone();
        let engine = Self::engine(cx);
        self.run_async(
            cx,
            async move { engine.recover_room_slot(&rid, vendor, true).await },
            move |wb, res, cx| {
                wb.health_busy.remove(&key);
                match res {
                    Ok(result) => {
                        if wb.current_room_id() == Some(rid_check.as_str()) {
                            wb.refresh_workspace_health(cx);
                        }
                        wb.notify_user(Tone::Success, chat::format_slot_recovery_toast(&result, l));
                    }
                    Err(e) => {
                        if wb.current_room_id() == Some(rid_check.as_str()) {
                            wb.refresh_workspace_health(cx);
                        }
                        wb.notify_user(Tone::Danger, e);
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn abort_paused_git_op(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_ref() else { return };
        let rid = rv.room.room_id.clone();
        let repo_path = rv.room.repo_path.clone();
        let key = chat::abort_op_busy_key(&rid);
        if self.health_busy.contains(&key) {
            return;
        }
        let l = self.lang;
        self.abort_op_confirm = false;
        self.health_busy.insert(key.clone());
        let rid_check = rid.clone();
        let engine = Self::engine(cx);
        self.run_async(
            cx,
            async move { engine.abort_main_paused_git_op(&rid).await },
            move |wb, res, cx| {
                wb.health_busy.remove(&key);
                match res {
                    Ok(op_kind) => {
                        if !repo_path.is_empty() {
                            wb.repo_dirty.remove(&repo_path);
                        }
                        if wb.current_room_id() == Some(rid_check.as_str()) {
                            wb.refresh_repo_dirty(cx);
                            wb.refresh_workspace_health(cx);
                        }
                        wb.notify_user(Tone::Success, chat::format_abort_git_op_toast(&op_kind, l));
                    }
                    Err(e) => {
                        if wb.current_room_id() == Some(rid_check.as_str()) {
                            wb.refresh_workspace_health(cx);
                        }
                        wb.notify_user(Tone::Danger, e);
                    }
                }
            },
        );
        cx.notify();
    }

    /// Count the open room's uncommitted changes when code edits are on in an isolated room
    /// (its write turns branch off committed history and cannot see them).
    pub(crate) fn refresh_repo_dirty(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_ref() else { return };
        if !self.allow_write || !rv.is_bound() || rv.room.edit_mode != parley_core::RoomEditMode::Isolated {
            return;
        }
        let repo = rv.room.repo_path.clone();
        let path = repo.clone();
        self.run_blocking(
            cx,
            move |_| parley_core::git_ops::get_dirty_files(std::path::Path::new(&path)),
            move |wb, res: Result<Vec<String>, String>, _| match res {
                Ok(files) => {
                    wb.repo_dirty.insert(repo, files.len());
                }
                Err(_) => {
                    wb.repo_dirty.remove(&repo);
                }
            },
        );
    }

    fn load_repo_files(&mut self, repo: String, cx: &mut Context<Self>) {
        self.repo_files.insert(repo.clone(), Load::Loading);
        let path = repo.clone();
        self.run_blocking(
            cx,
            move |_| Ok(parley_core::git_ops::list_tracked_files(std::path::Path::new(&path), "", 50_000)),
            move |wb, res: Result<Vec<String>, String>, cx| {
                let loaded_repo = repo.clone();
                wb.repo_files.insert(repo, match res {
                    Ok(f) => Load::Ready(Rc::new(f)),
                    Err(e) => Load::Failed(e),
                });
                let still_in_repo = wb
                    .room
                    .as_ref()
                    .map(|rv| rv.room.repo_path == loaded_repo)
                    .unwrap_or(false);
                if still_in_repo {
                    let (text, caret) = {
                        let t = wb.composer.read(cx);
                        (t.text().to_string(), t.cursor())
                    };
                    if mention_token(&text, caret).is_some() {
                        wb.update_mention(cx);
                    }
                }
            },
        );
    }

    pub(crate) fn accept_mention(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(m) = self.mention.take() else { return };
        let Some(item) = m.items.get(ix).cloned() else { return };
        let caret = self.composer.read(cx).cursor();
        let insert = match &item {
            Completion::Member(v) => format!("@{} ", format::member_name(*v)),
            Completion::File(path) => {
                if !self.attach_files.contains(path) {
                    self.attach_files.push(path.clone());
                }
                format!("@{path} ")
            }
        };
        self.composer.update(cx, |t, cx| {
            t.set_capture_nav(false);
            t.replace_range(m.start..caret, &insert, cx);
        });
        self.mention = None;
        cx.notify();
    }

    /// Who will answer the text being typed (mentions, else every enabled member).
    pub(crate) fn composer_targets(&self, cx: &App) -> (Vec<Vendor>, bool) {
        let Some(rv) = self.room.as_ref() else { return (Vec::new(), false) };
        let enabled = rv.enabled_members();
        let text = self.composer.read(cx).text();
        let (targets, mentioned) = parley_core::resolve_user_targets(text, &[], &enabled);
        let explicit = !mentioned.is_empty();
        (targets, explicit)
    }

    pub(crate) fn send(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let text = self.composer.read(cx).text().trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.room.as_ref().map(|r| r.room.archived).unwrap_or(true) {
            self.notify_user(Tone::Warn, l.t("这个群已归档，先在群设置里恢复。", "This room is archived; restore it in room settings first."));
            cx.notify();
            return;
        }
        if self.mention.is_some() {
            self.close_mention(cx);
        }
        let Some(rv) = self.room.as_ref() else { return };
        // Handle `/clear` (or `/clear @vendor`) locally to insert a clean context divider.
        if text.eq_ignore_ascii_case("/clear") || text.to_ascii_lowercase().starts_with("/clear ") {
            let arg = text[6..].trim().trim_start_matches('@');
            let vendor = if arg.is_empty() {
                None
            } else {
                match arg.to_ascii_lowercase().as_str() {
                    "claude" => Some(Vendor::Claude),
                    "codex" => Some(Vendor::Codex),
                    "agy" | "antigravity" => Some(Vendor::Agy),
                    _ => {
                        self.notify_user(
                            Tone::Warn,
                            l.t("用法：/clear 或 /clear @Claude / @Codex / @Antigravity", "Usage: /clear or /clear @Claude / @Codex / @Antigravity"),
                        );
                        cx.notify();
                        return;
                    }
                }
            };
            let room_id = rv.room.room_id.clone();
            self.composer.update(cx, |t, cx| t.set_text("", cx));
            self.attach_files.clear();
            self.clear_context_for_room(room_id, vendor, cx);
            return;
        }
        let (targets, _) = self.composer_targets(cx);
        if targets.is_empty() {
            self.notify_user(
                Tone::Warn,
                l.t(
                    "没有能回复的成员（被 @ 的成员在这个群里已停用）。",
                    "No enabled member can reply to the @mentions in this message.",
                ),
            );
            cx.notify();
            return;
        }
        if self.allow_write && rv.is_bound() && rv.room.edit_mode == parley_core::RoomEditMode::Direct && targets.len() > 1 {
            self.notify_user(
                Tone::Warn,
                l.t(
                    "直接改模式下，一条消息只能让一位成员改代码：用 @ 指定一位（比如 @Claude）。",
                    "In a direct-edit room one member edits per message: @mention exactly one (e.g. @Claude).",
                ),
            );
            cx.notify();
            return;
        }
        let files: Vec<String> = self.attach_files.iter().filter(|f| text.contains(f.as_str())).cloned().collect();
        let restore_allow_write = self.allow_write;
        let restore_files = self.attach_files.clone();
        let req = SendRoomMessageRequest {
            room_id: rv.room.room_id.clone(),
            text: text.clone(),
            targets: Vec::new(),
            allow_write: self.allow_write && rv.is_bound(),
            reply_to_msg_id: None,
            files,
            timeout_sec: None,
        };
        let sticky = rv.room.write_lock_sticky;
        rv.list.set_follow_mode(FollowMode::Tail);
        self.composer.update(cx, |t, cx| t.set_text("", cx));
        self.attach_files.clear();
        if !sticky {
            self.allow_write = false;
        }
        self.dispatch(req, Some((text, restore_allow_write, restore_files)), cx);
    }

    /// Send a request; on failure put the text, write toggle and attached files back into an empty composer.
    pub(crate) fn dispatch(&mut self, req: SendRoomMessageRequest, restore: Option<(String, bool, Vec<String>)>, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        let room_id = req.room_id.clone();
        self.run_async(cx, async move { engine.send_room_message(req).await }, move |wb, res, cx| match res {
            Ok(result) => {
                if wb.current_room_id() == Some(room_id.as_str()) {
                    if let Some(rv) = wb.room.as_mut() {
                        rv.upsert(result.user_message);
                        for m in result.triggered_messages {
                            if rv.index_of(m.msg_id).is_none() {
                                rv.upsert(m);
                            }
                        }
                        rv.list.scroll_to_end();
                    }
                }
            }
            Err(e) => {
                wb.notify_user(Tone::Danger, e);
                if let Some((text, allow_write, attach_files)) = restore {
                    if wb.composer.read(cx).text().is_empty() && wb.current_room_id() == Some(room_id.as_str()) {
                        wb.composer.update(cx, |t, cx| t.set_text(text, cx));
                        wb.allow_write = allow_write;
                        wb.attach_files = attach_files;
                    }
                }
            }
        });
    }

    /// Quick action under a message: ask one member about it (read-only) or to build it.
    pub(crate) fn ask_member(&mut self, msg_id: i64, target: Vendor, implement: bool, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(rv) = self.room.as_ref() else { return };
        let Some(ix) = rv.index_of(msg_id) else { return };
        let msg = &rv.msgs[ix];
        let author = match msg.rec.sender {
            RoomSender::Vendor(v) => format::member_name(v),
            _ => l.t("我", "my"),
        };
        let has_change = msg.rec.attachment.as_ref().map(|a| a.kind == "code_change").unwrap_or(false);
        let name = format::member_name(target);
        let text = if implement {
            match l {
                Lang::Zh => format!("@{name} 按 {author} 上面这条的方案实现。"),
                Lang::En => format!("@{name} please implement {author}'s proposal above."),
            }
        } else if has_change {
            match l {
                Lang::Zh => format!("@{name} 请评一下 {author} 这次的改动。"),
                Lang::En => format!("@{name} please review {author}'s change above."),
            }
        } else {
            match l {
                Lang::Zh => format!("@{name} 你怎么看 {author} 上面这条？"),
                Lang::En => format!("@{name} what do you think of {author}'s message above?"),
            }
        };
        let req = SendRoomMessageRequest {
            room_id: rv.room.room_id.clone(),
            text,
            targets: vec![target],
            allow_write: implement && rv.is_bound(),
            reply_to_msg_id: Some(msg_id),
            files: Vec::new(),
            timeout_sec: None,
        };
        rv.list.set_follow_mode(FollowMode::Tail);
        self.dispatch(req, None, cx);
    }

    pub(crate) fn stop_room(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.current_room_id().map(str::to_string) else { return };
        let id_done = id.clone();
        let engine = Self::engine(cx);
        self.stopping_rooms.insert(id.clone());
        self.run_async(cx, async move { engine.stop_room(&id).await }, move |wb, res, _| {
            wb.stopping_rooms.remove(&id_done);
            if let Err(e) = res {
                wb.notify_user(Tone::Danger, e);
            }
        });
    }

    pub(crate) fn refresh_room_members(&mut self, room_id: &str, cx: &mut Context<Self>) {
        if let Ok(detail) = Self::engine(cx).get_room_detail(room_id, 1, None) {
            if let Some(rv) = self.room.as_mut().filter(|rv| rv.room.room_id == room_id) {
                rv.members = detail.members;
            }
        }
    }

    pub(crate) fn retry_message(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        if self.busy.contains(&(msg_id, "retry")) {
            return;
        }
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        let room_check = room_id.clone();
        let engine = Self::engine(cx);
        self.busy.insert((msg_id, "retry"));
        self.run_async(cx, async move { engine.retry_room_message(&room_id, msg_id).await }, move |wb, res, _| {
            wb.busy.remove(&(msg_id, "retry"));
            match res {
                Ok(result) => {
                    if wb.current_room_id() == Some(room_check.as_str()) {
                        if let Some(rv) = wb.room.as_mut() {
                            for m in result.triggered_messages {
                                if rv.index_of(m.msg_id).is_none() {
                                    rv.upsert(m);
                                }
                            }
                            rv.list.scroll_to_end();
                        }
                    }
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
        cx.notify();
    }

    pub(crate) fn clear_context_for_room(&mut self, room_id: String, vendor: Option<Vendor>, cx: &mut Context<Self>) {
        let l = self.lang;
        let room_check = room_id.clone();
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.clear_room_context(&room_id, vendor).await }, move |wb, res, cx| match res {
            Ok(cleared) => {
                if wb.current_room_id() == Some(room_check.as_str()) {
                    wb.refresh_room_members(&room_check, cx);
                    if let Some(rv) = wb.room.as_mut() {
                        if rv.index_of(cleared.divider_message.msg_id).is_none() {
                            rv.upsert(cleared.divider_message);
                        }
                        rv.list.scroll_to_end();
                    }
                }
                wb.notify_user(Tone::Neutral, l.t("上下文已清空，新会话已就绪。", "Context cleared; ready for a fresh session."));
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    // --- overlays ---

    pub(crate) fn open_diff(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        // Reloading the same message keeps what is on screen until the new diff arrives, and
        // keeps it if the reload comes back empty (e.g. the branch was merged and deleted).
        let same = self.drawer.take().filter(|d| d.msg_id == msg_id);
        let (keep_file, keep_diff) = match same {
            Some(d) => (d.file, d.diff),
            None => (0, Load::Loading),
        };
        let had_files = keep_diff.ready().map(|d| !d.files.is_empty()).unwrap_or(false);
        self.drawer = Some(DiffDrawer { msg_id, diff: keep_diff, file: keep_file });
        self.run_blocking(
            cx,
            move |eng| eng.get_room_message_diff(&room_id, msg_id),
            move |wb, res, _| {
                if let Some(d) = wb.drawer.as_mut().filter(|d| d.msg_id == msg_id) {
                    match res {
                        Ok(diff) if diff.files.is_empty() && had_files => {}
                        Ok(diff) => d.diff = Load::Ready(diff),
                        Err(e) => d.diff = Load::Failed(e),
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_open = !self.terminal_open;
        if self.terminal_open {
            self.focus_terminal(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn focus_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminals.update(cx, |t, cx| t.focus_active(window, cx));
    }

    pub(crate) fn open_claude_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = None;
        self.terminal_open = true;
        self.terminals.update(cx, |t, cx| t.open_claude_login(window, cx));
        cx.notify();
    }

    fn on_close_overlay(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            if !self.try_close_modal(cx) {
                return;
            }
        } else if self.drawer.is_some() {
            self.drawer = None;
        } else if self.mention.is_some() {
            self.close_mention(cx);
        } else if self.confirm.is_some() {
            self.set_confirm(None);
        } else if self.abort_op_confirm {
            self.abort_op_confirm = false;
        } else {
            cx.propagate();
            return;
        }
        let fh = self.composer.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }
}

/// `(start of '@', text after it)` when the caret sits right after `@word` or `＠word` (no spaces).
pub(crate) fn mention_token(text: &str, caret: usize) -> Option<(usize, String)> {
    let caret = caret.min(text.len());
    if !text.is_char_boundary(caret) {
        return None;
    }
    let before = &text[..caret];
    let (at, at_ch) = before
        .char_indices()
        .rev()
        .find(|&(_, ch)| ch == '@' || ch == '＠')?;
    let query = &before[at + at_ch.len_utf8()..];
    if query.chars().any(|ch| ch.is_whitespace() || ch == '@' || ch == '＠') || query.chars().count() > 80 {
        return None;
    }
    let prev_ok = before[..at].chars().next_back().map(|ch| ch.is_whitespace() || !ch.is_ascii_alphanumeric()).unwrap_or(true);
    prev_ok.then(|| (at, query.to_string()))
}

fn member_aliases(v: Vendor) -> &'static [&'static str] {
    match v {
        Vendor::Claude => &["claude"],
        Vendor::Codex => &["codex"],
        Vendor::Agy => &["antigravity", "agy"],
    }
}

fn notice_renders_in_timeline(has_room: bool, has_modal: bool, has_drawer: bool) -> bool {
    has_room && !has_modal && !has_drawer
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus && self.modal.is_none() {
            self.pending_focus = false;
            let fh = self.composer.focus_handle(cx);
            window.focus(&fh, cx);
        }
        let top_notice = (!self.notice_in_timeline())
            .then(|| self.render_notice(px(60.), cx))
            .flatten();
        div()
            .key_context("Workbench")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|wb, _: &NewRoom, window, cx| wb.open_new_room(window, cx)))
            .on_action(cx.listener(|wb, _: &FocusSearch, window, cx| {
                let fh = wb.search.focus_handle(cx);
                window.focus(&fh, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|wb, _: &ToggleTerminal, window, cx| wb.toggle_terminal(window, cx)))
            .on_action(cx.listener(|wb, _: &ShowSettings, window, cx| wb.open_settings(window, cx)))
            .on_action(cx.listener(|wb, _: &StopRoom, _, cx| wb.stop_room(cx)))
            .on_action(cx.listener(Self::on_close_overlay))
            .relative()
            .flex()
            .size_full()
            .bg(c(theme::p().BG))
            .text_color(c(theme::p().TEXT))
            .font_family(theme::p().FONT_UI)
            .text_size(px(theme::p().TEXT_MD))
            .child(self.render_rail(window, cx))
            .child(self.render_stage(window, cx))
            .when_some(self.render_modal(window, cx), |d, m| d.child(m))
            .when_some(top_notice, |d, n| d.child(n))
    }
}

#[cfg(test)]
mod tests {
    use super::{mention_token, notice_renders_in_timeline};

    #[test]
    fn mention_token_needs_word_start() {
        assert_eq!(mention_token("你好 @co", "你好 @co".len()), Some((7, "co".into())));
        assert_eq!(mention_token("你好 @co", 9), Some((7, "c".into())));
        assert_eq!(mention_token("你好 ＠cl", "你好 ＠cl".len()), Some((7, "cl".into())));
        assert_eq!(mention_token("@", 1), Some((0, String::new())));
        assert_eq!(mention_token("mail a@b", 8), None);
        assert_eq!(mention_token("@codex 看看", "@codex 看看".len()), None);
        assert_eq!(mention_token("看看@src/ui", "看看@src/ui".len()), Some(("看看".len(), "src/ui".into())));
    }

    #[test]
    fn notice_placement_avoids_banner_and_stays_above_overlays() {
        assert!(notice_renders_in_timeline(true, false, false));
        assert!(!notice_renders_in_timeline(true, true, false));
        assert!(!notice_renders_in_timeline(true, false, true));
        assert!(!notice_renders_in_timeline(false, false, false));
    }
}
