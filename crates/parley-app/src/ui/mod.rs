//! Parley group-chat workbench UI: a sidebar of chats grouped by project beside one calm stage
//! where the user, Claude Code, Codex and Antigravity talk in one timeline (replies stream in
//! place at its end). Code changes, safety blocks and tests arrive as cards under the agent's
//! message; diffs and files open in a panel docked beside the chat, everything else is one
//! Ctrl+K away.

mod agents;
pub mod assets;
mod cards;
mod chat;
mod choices;
mod command;
pub mod components;
mod composer;
mod diff_view;
pub mod fonts;
pub mod format;
mod header;
mod home;
pub mod i18n;
pub mod markdown;
mod motion;
pub mod prefs;
mod proxy;
mod quota;
mod rail;
mod room_drawer;
mod room_modal;
mod scrollbar;
mod tasks;
pub mod selectable_text;
mod settings;
mod terminal;
pub mod text_input;
pub mod theme;
mod titlebar;
mod welcome;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    Bounds,
    AnimationExt,
    actions, div, point, prelude::*, px, App, ClipboardItem, Context, Entity, FocusHandle,
    Focusable, FollowMode, FontWeight, KeyBinding, KeyDownEvent, ListAlignment, ListOffset,
    ListState, Pixels, Point, Resource, RetainAllImageCache, ScrollHandle, SharedString,
    Subscription, Task, Window,
};
use parley_core::{
    config::ClaudeExecutionMode, AutoRelayCapPauseState, DeleteMessageScope,
    DeleteRoomMessageRequest, DoctorReport, JobFilter, JobRecord, JobStatus, ListSkillsRequest,
    MergePreview, ModelCatalogSnapshot, ParleyEngine, ParleyEvent, RepoDetail,
    RoomCollabMode, RoomDetail, RoomFilePreview, RoomImageAttachment, RoomMemberRecord, RoomMessageRecord,
    RoomMessageStatus, RoomRecord, RoomSearchHit, RoomSearchRequest, RoomSender, RoomStepRecord,
    RoomWorkspaceHealth, SendRoomMessageRequest, SkillCatalogSnapshot, SkillOrigin, SkillScope,
    StagedImage, StructuredDiff, UpdateDownloadProgress, UpdateRoomMemberRequest,
    UpdateRoomRequest, UsageSnapshot, Vendor, VendorModelCatalog, MAX_IMAGES_PER_MESSAGE,
};
use serde_json::Value;

use crate::host::ParleyHost;
use components::Tone;
use composer::ComposerMenu;
use home::HOME_KEY;
use i18n::Lang;
use markdown::{Block, MarkdownCallbacks};
use prefs::UiPrefs;
use room_modal::RoomForm;
use selectable_text::ChatSelectionHandle;
use settings::SettingsTab;
use terminal::{TerminalCloseRequested, TerminalExited, TerminalPanel};
use text_input::{InputEvent, TextInput};
use theme::c;

actions!(
    parley_workbench,
    [
        NewRoom,
        NewRoomForm,
        FocusSearch,
        ToggleSidebar,
        ToggleLatestChange,
        ShowShortcuts,
        ToggleTerminal,
        ShowSettings,
        StopRoom,
        CloseOverlay,
        CopyChatSelection,
        ScrollTimelineUp,
        ScrollTimelineDown,
        ScrollTimelineTop,
        JumpToLatest
    ]
);

/// Messages loaded per page when a room opens or "earlier messages" is clicked.
const PAGE: usize = 120;

pub fn init(cx: &mut App) {
    text_input::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-n", NewRoom, Some("Workbench")),
        KeyBinding::new("ctrl-shift-n", NewRoomForm, Some("Workbench")),
        KeyBinding::new("ctrl-/", ShowShortcuts, Some("Workbench")),
        // The shell needs these two itself.
        KeyBinding::new("ctrl-b", ToggleSidebar, Some("Workbench && !Terminal && !TerminalPanel")),
        KeyBinding::new("ctrl-d", ToggleLatestChange, Some("Workbench && !Terminal && !TerminalPanel")),
        KeyBinding::new("ctrl-k", FocusSearch, Some("Workbench")),
        KeyBinding::new("ctrl-f", FocusSearch, Some("Workbench")),
        KeyBinding::new("ctrl-`", ToggleTerminal, Some("Workbench")),
        KeyBinding::new("ctrl-,", ShowSettings, Some("Workbench")),
        KeyBinding::new("ctrl-.", StopRoom, Some("Workbench")),
        KeyBinding::new("escape", CloseOverlay, Some("Workbench && !ImeComposing")),
        KeyBinding::new("ctrl-c", CopyChatSelection, Some("Workbench && !Terminal && !TerminalPanel")),
        KeyBinding::new("pageup", ScrollTimelineUp, Some("Workbench && !ImeComposing && !Terminal && !TerminalPanel")),
        KeyBinding::new("pagedown", ScrollTimelineDown, Some("Workbench && !ImeComposing && !Terminal && !TerminalPanel")),
        KeyBinding::new("home", ScrollTimelineTop, Some("Workbench && !ImeComposing && !Terminal && !TerminalPanel")),
        KeyBinding::new("end", JumpToLatest, Some("Workbench && !ImeComposing && !Terminal && !TerminalPanel")),
        KeyBinding::new("ctrl-end", JumpToLatest, Some("Workbench && !ImeComposing && !Terminal && !TerminalPanel")),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnreadKind {
    Normal,
    Error,
}

pub struct Notice {
    pub tone: Tone,
    pub text: SharedString,
    pub seq: u64,
}

/// Whether a message is still in flight, so it renders in the live tail of the timeline instead of
/// at a committed position.
pub(crate) fn is_active_dock_record(rec: &RoomMessageRecord) -> bool {
    rec.display_seq.is_none() && rec.status.is_active()
}

/// Committed transcript ordering key: `(display_seq.unwrap_or(msg_id), msg_id)`.
pub(crate) fn committed_order_key(rec: &RoomMessageRecord) -> (i64, i64) {
    (rec.display_seq.unwrap_or(rec.msg_id), rec.msg_id)
}

/// Effective start timestamp for an in-flight run (prefers the first non-waiting execution step's
/// timestamp over batch queue `created_at` so reloads don't count queue wait time).
pub(crate) fn active_run_effective_start_ts(rec: &RoomMessageRecord) -> &str {
    rec.steps
        .iter()
        .find(|s| !chat::is_waiting_queue_step(s) && !s.ts.is_empty())
        .map(|s| s.ts.as_str())
        .unwrap_or(rec.created_at.as_str())
}

/// Sort in-flight runs by `Streaming` first (`started_at`/`effective_start_ts` ASC), then `Queued`
/// (`created_at` ASC) — never by `Vendor::ALL`.
///
/// Strict total order across mixed hydrated (`started_at: None`) and live (`started_at: Some`)
/// runs: pre-existing hydrated streaming runs (`None`) always precede live-started runs (`Some`),
/// eliminating transitivity cycles in `slice::sort_by`.
pub(crate) fn compare_active_runs(a: &ChatMsg, b: &ChatMsg) -> std::cmp::Ordering {
    let rank = |s: RoomMessageStatus| match s {
        RoomMessageStatus::Streaming => 0u8,
        RoomMessageStatus::Queued => 1u8,
        _ => 2u8,
    };
    rank(a.rec.status)
        .cmp(&rank(b.rec.status))
        .then_with(|| {
            if a.rec.status == RoomMessageStatus::Streaming
                && b.rec.status == RoomMessageStatus::Streaming
            {
                match (a.started_at, b.started_at) {
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (None, None) => active_run_effective_start_ts(&a.rec)
                        .cmp(active_run_effective_start_ts(&b.rec)),
                    (Some(ia), Some(ib)) => ia.cmp(&ib),
                }
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| a.rec.created_at.cmp(&b.rec.created_at))
        .then_with(|| a.rec.msg_id.cmp(&b.rec.msg_id))
}

/// One message in the open room plus its live (streaming) state.
pub struct ChatMsg {
    pub rec: RoomMessageRecord,
    /// Text streamed so far (`room.message.delta`), replaced by `content_md` when finished.
    pub live: String,
    /// Local monotonic instant when this turn entered `Streaming` (used for live elapsed & live order).
    pub started_at: Option<Instant>,
    /// When it arrived while the room was open; it plays its entrance for a moment after that.
    born: Option<Instant>,
    /// How much of `live` is on screen (bytes) and when that last moved: replies flow at an even
    /// pace although their text comes in bursts.
    shown: Cell<usize>,
    paced_at: Cell<Option<Instant>>,
    /// Finished, but its text is still being written out. Claude and Codex hand over their answer
    /// in one piece when they are done, so most replies are drawn this way.
    writing: Cell<bool>,
    /// When `shown` passed which byte, for the last second: new text is drawn wet.
    trail: RefCell<std::collections::VecDeque<(usize, Instant)>>,
    version: u64,
    md: RefCell<Option<(u64, Rc<Vec<Block>>, Option<Rc<choices::ChoiceExtract>>)>>,
}

impl ChatMsg {
    fn new(rec: RoomMessageRecord) -> Self {
        Self {
            rec,
            live: String::new(),
            started_at: None,
            born: None,
            shown: Cell::new(0),
            paced_at: Cell::new(None),
            writing: Cell::new(false),
            trail: RefCell::default(),
            version: 0,
            md: RefCell::new(None),
        }
    }

    pub fn text(&self) -> &str {
        if self.rec.content_md.is_empty() {
            &self.live
        } else {
            &self.rec.content_md
        }
    }

    /// Text to draw: a running reply shows what has flowed out so far.
    fn visible(&self) -> &str {
        let text = self.text();
        if !self.is_flowing() || self.shown.get() >= text.len() {
            return text;
        }
        // The final text can differ from what was streamed, so find a safe place to cut.
        let mut end = self.shown.get();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        settled_prefix(&text[..end])
    }

    /// Running, or finished with text still to be written out.
    pub(crate) fn is_flowing(&self) -> bool {
        self.rec.status.is_active() || self.writing.get()
    }

    /// Carry on writing where the running reply `prev` left off.
    fn write_on_from(&self, prev: &ChatMsg) {
        self.shown.set(prev.shown.get());
        self.trail.replace(prev.trail.take());
        self.writing.set(self.vendor().is_some() && self.rec.status == RoomMessageStatus::Done && !self.rec.content_md.is_empty());
    }

    /// Let more of the text out; true while there is something left to animate. A backlog clears
    /// fast at first and eases out, within about two seconds however long it is.
    pub(crate) fn pace(&self, at_once: bool) -> bool {
        let (shown, len) = (self.shown.get(), self.text().len());
        let now = Instant::now();
        let last = self.paced_at.replace(Some(now));
        let mut trail = self.trail.borrow_mut();
        while trail.front().is_some_and(|(_, at)| now.duration_since(*at).as_secs_f32() > motion::DRYING) {
            trail.pop_front();
        }
        if at_once || shown >= len {
            self.shown.set(len);
            // Nothing new, but the last words are still drying.
            let drying = !at_once && !trail.is_empty();
            if !drying {
                self.writing.set(false);
            }
            return drying;
        }
        let dt = last.map(|t| now.duration_since(t).as_secs_f32()).unwrap_or(0.016).clamp(0.004, 0.1);
        let step = (((len - shown) as f32 / 0.45).max(260.) * dt).ceil() as usize;
        let mut to = (shown + step.max(1)).min(len);
        while !self.text().is_char_boundary(to) {
            to += 1;
        }
        self.shown.set(to);
        trail.push_back((to, now));
        true
    }

    /// Seconds since each of the last visible characters appeared, newest first.
    pub(crate) fn wet_ages(&self) -> Vec<f32> {
        let trail = self.trail.borrow();
        let (Some(oldest), now) = (trail.front().copied(), Instant::now()) else { return Vec::new() };
        let mut step = trail.len();
        let mut out = Vec::new();
        for (at, _) in self.visible().char_indices().rev() {
            // The step that uncovered this character is the first one that ends after it.
            while step > 0 && trail[step - 1].0 > at {
                step -= 1;
            }
            let Some((_, when)) = trail.get(step) else { break };
            if step == 0 && at + 64 < oldest.0 {
                break;
            }
            out.push(now.duration_since(*when).as_secs_f32());
        }
        out
    }

    /// Arrived within the last moments and still sliding into place.
    pub(crate) fn is_arriving(&self) -> bool {
        self.born.is_some_and(|b| b.elapsed() < Duration::from_millis(750))
    }

    /// Cache key of the parsed text: content version plus how much of it is out.
    fn parse_key(&self) -> u64 {
        (self.version << 32) | self.visible().len() as u64
    }

    pub fn is_arbiter_decision(&self) -> bool {
        self.rec.sender == parley_core::RoomSender::System
            && self
                .rec
                .attachment
                .as_ref()
                .is_some_and(|a| a.kind == "arbiter_decision")
    }

    fn ensure_parsed(&self) {
        let already_fresh = self
            .md
            .borrow()
            .as_ref()
            .map(|(v, _, _)| *v == self.parse_key())
            .unwrap_or(false);
        if already_fresh {
            return;
        }
        let raw = self.visible();
        let (clean_md, ext) = if self.rec.sender.as_vendor().is_some() || self.is_arbiter_decision() {
            let raw = tasks::strip_task_requests(raw, self.is_flowing());
            choices::extract_choices_from_markdown(&raw, self.is_flowing())
        } else {
            (raw.to_string(), None)
        };
        let blocks = Rc::new(markdown::parse(&clean_md));
        *self.md.borrow_mut() = Some((self.parse_key(), blocks, ext.map(Rc::new)));
    }

    /// Parsed Markdown (with any `parley-choices` block stripped cleanly), cached until text changes.
    pub fn blocks(&self) -> Rc<Vec<Block>> {
        self.ensure_parsed();
        self.md
            .borrow()
            .as_ref()
            .expect("parsed cache")
            .1
            .clone()
    }

    /// Extracted interactive choice card (if any) from a vendor message, cached until text changes.
    pub fn choices(&self) -> Option<Rc<choices::ChoiceExtract>> {
        self.ensure_parsed();
        self.md
            .borrow()
            .as_ref()
            .expect("parsed cache")
            .2
            .clone()
    }

    fn touch(&mut self) {
        self.version += 1;
    }

    /// Clear transient streamed text when mid-turn prose is promoted to a persisted narration step.
    pub(crate) fn reset_live(&mut self) {
        self.live.clear();
        self.shown.set(0);
        self.trail.borrow_mut().clear();
        self.touch();
    }

    pub fn vendor(&self) -> Option<Vendor> {
        self.rec.sender.as_vendor()
    }
}

/// `text` without a bold or inline-code run that has opened on the last line but not closed yet, so
/// the raw marks never flash by while a reply is being written. A run that stays open for long is
/// shown as it is.
fn settled_prefix(text: &str) -> &str {
    const PATIENCE: usize = 90;
    let in_fence = text.lines().filter(|l| l.trim_start().starts_with("```")).count() % 2 == 1;
    let start = text.rfind('\n').map_or(0, |i| i + 1);
    let line = &text[start..];
    if in_fence || line.trim_start().starts_with("```") {
        return text;
    }
    let open = ["**", "`"]
        .into_iter()
        .filter(|mark| line.matches(mark).count() % 2 == 1)
        .filter_map(|mark| line.rfind(mark))
        .min();
    match open {
        Some(at) if line.len() - at < PATIENCE => &text[..start + at],
        _ => text,
    }
}

/// Which big parts are open, to notice changes and animate between them.
#[derive(Clone, PartialEq)]
struct Layout {
    room: Option<String>,
    panel: Option<i64>,
    info: bool,
    rail_hidden: bool,
    terminal: bool,
}

/// State of the layout animations (see `Workbench::track_moves`).
pub(crate) struct Moves {
    layout: Option<Layout>,
    /// Columns glide until then; otherwise they follow window and drag sizes exactly.
    until: Instant,
    /// Counts panels opened, so each one plays its own transition.
    pub(crate) panel_seq: usize,
    pub(crate) info_seq: usize,
    pub(crate) room_seq: usize,
    /// Where the docked panel is right now.
    pub(crate) panel_at: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Closing panel: number, its bounds, the message whose card it returns to, and where it
    /// leaves if that card is out of sight.
    pub(crate) ghost: Option<(usize, Bounds<Pixels>, i64, Bounds<Pixels>)>,
    /// Resting height of the terminal sheet, and the drag in progress.
    pub(crate) sheet_h: f32,
    pub(crate) sheet_drag: Option<SheetDrag>,
}

pub(crate) struct SheetDrag {
    from_y: f32,
    from_h: f32,
    pub(crate) h: f32,
    last: (f32, Instant),
    velocity: f32,
}

impl Default for Moves {
    fn default() -> Self {
        Self {
            layout: None,
            until: Instant::now(),
            panel_seq: 0,
            info_seq: 0,
            room_seq: 0,
            panel_at: Rc::default(),
            ghost: None,
            sheet_h: 320.,
            sheet_drag: None,
        }
    }
}

impl Moves {
    pub(crate) fn gliding(&self) -> bool {
        Instant::now() < self.until
    }
}

impl Workbench {
    /// Compare the open parts with the last frame; start the matching transition on a change.
    fn track_moves(&mut self, window: &Window) {
        let now = Layout {
            room: self.current_room_id().map(str::to_string),
            panel: match (&self.drawer, &self.file_drawer, &self.agent_panel) {
                (Some(d), ..) => Some(d.msg_id),
                (_, Some(_), _) | (_, _, Some(_)) => Some(-1),
                _ => None,
            },
            info: self.room_drawer_open,
            rail_hidden: self.prefs.sidebar_collapsed,
            terminal: self.terminal_open,
        };
        let Some(was) = self.moves.layout.replace(now.clone()) else { return };
        if was == now {
            return;
        }
        let same_room = was.room == now.room;
        if !same_room {
            self.moves.room_seq += 1;
        }
        if now.panel.is_some() && was.panel.is_none() {
            self.moves.panel_seq += 1;
            self.moves.ghost = None;
        }
        if now.info && !was.info {
            self.moves.info_seq += 1;
        }
        if let (Some(id), None, true, Some(at)) = (was.panel, now.panel, same_room, self.moves.panel_at.get()) {
            let out = Bounds { origin: gpui::point(window.viewport_size().width, at.origin.y), size: at.size };
            self.moves.ghost = Some((self.moves.panel_seq, at, id, out));
        }
        if same_room || was.rail_hidden != now.rail_hidden {
            self.moves.until = Instant::now() + motion::GLIDE;
        }
    }

    /// Tallest the terminal sheet may rest.
    pub(crate) fn sheet_max(&self, window: &Window) -> f32 {
        (window.viewport_size().height / px(1.) - titlebar::BAR_H - 230.).max(320.)
    }

    pub(crate) fn grab_sheet(&mut self, y: Pixels) {
        let y = y / px(1.);
        let h = self.moves.sheet_h;
        self.moves.sheet_drag = Some(SheetDrag { from_y: y, from_h: h, h, last: (y, Instant::now()), velocity: 0. });
    }

    fn drag_sheet(&mut self, ev: &gpui::MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.moves.sheet_drag.is_none() {
            return;
        }
        if ev.pressed_button != Some(gpui::MouseButton::Left) {
            // Let go outside the window.
            self.release_sheet(window, cx);
            return;
        }
        let max = self.sheet_max(window);
        if let Some(d) = self.moves.sheet_drag.as_mut() {
            let y = ev.position.y / px(1.);
            let dt = d.last.1.elapsed().as_secs_f32();
            if dt > 0.004 {
                // Smoothed, so one jittery sample does not throw the sheet.
                d.velocity = d.velocity * 0.4 + (d.last.0 - y) / dt * 0.6;
                d.last = (y, Instant::now());
            }
            d.h = motion::rubber(d.from_h + d.from_y - y, max);
            cx.notify();
        }
    }

    fn release_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.moves.sheet_drag.take() else { return };
        // Held still before letting go: no throw.
        let velocity = if d.last.1.elapsed() > Duration::from_millis(90) { 0. } else { d.velocity };
        if (d.h - d.from_h).abs() > 3. {
            let rest = motion::sheet_anchor(d.h, velocity, &[0., 320., self.sheet_max(window)]);
            self.moves.until = Instant::now() + motion::GLIDE;
            if rest == 0. {
                self.toggle_terminal(window, cx);
            } else {
                self.moves.sheet_h = rest;
            }
        }
        cx.notify();
    }
}

/// Exact scrolled-away-from-tail detector for a GPUI 0.3 `ListState`.
///
/// Unlike `ListState::is_scrolled_to_end()`, this stays accurate even when offscreen top items
/// are unmeasured (`has_unknown_height == true`), because `bounds_for_item(last_ix)` is computed
/// relative to `scroll_top_y` (cancelling out unmeasured items above the viewport).
pub(crate) fn is_scrolled_away_from_tail(list: &ListState, has_newer: bool) -> bool {
    if has_newer {
        return true;
    }
    let count = list.item_count();
    if count <= 1 || list.is_following_tail() {
        return false;
    }
    let vp = list.viewport_bounds();
    if vp.size.height <= px(0.) {
        return false;
    }
    let top = list.logical_scroll_top();
    if top.item_ix >= count {
        return false;
    }
    match list.bounds_for_item(count - 1) {
        Some(b) => b.bottom() > vp.bottom() + px(40.),
        None => true,
    }
}

pub struct RoomView {
    pub room: RoomRecord,
    pub members: Vec<RoomMemberRecord>,
    /// Committed transcript messages (`display_seq.is_some()` or `!status.is_active()`),
    /// ordered strictly by `(display_seq.unwrap_or(msg_id), msg_id)` ASC inside `list`.
    pub msgs: Vec<ChatMsg>,
    /// In-flight `Queued` / `Streaming` agent turns (`display_seq.is_none() && status.is_active()`),
    /// rendered together as the last item of `list`.
    pub active_runs: Vec<ChatMsg>,
    pub has_more: bool,
    /// True when viewing a historical jumped-to search window that does not include the live tail.
    pub has_newer: bool,
    pub loading_more: bool,
    /// Count of new committed non-user messages that arrived while scrolled away from the tail.
    pub unread_below: usize,
    /// Item 0 is the room intro / "earlier messages" row; item `i + 1` is `msgs[i]`; one last item
    /// (always present, see `list_len`) holds every active run.
    pub list: ListState,
}

impl RoomView {
    pub fn is_bound(&self) -> bool {
        !self.room.repo_path.is_empty()
    }

    pub fn is_scrolled_away_from_tail(&self) -> bool {
        is_scrolled_away_from_tail(&self.list, self.has_newer)
    }

    /// Items in `list` for `committed` messages: the intro, the messages, the live tail.
    fn list_len(committed: usize) -> usize {
        committed + 2
    }

    /// Re-engage tail following, snap the timeline to the bottom, and clear the unread counter.
    pub fn follow_tail(&mut self) {
        self.unread_below = 0;
        self.list.set_follow_mode(FollowMode::Tail);
        self.list.scroll_to_end();
    }

    /// Split hydrated messages into `(committed, active_runs)` ordered cleanly for Option A.
    pub(crate) fn split_hydrated(hydrated: Vec<ChatMsg>) -> (Vec<ChatMsg>, Vec<ChatMsg>) {
        let mut committed = Vec::new();
        let mut active_runs = Vec::new();
        for m in hydrated {
            if is_active_dock_record(&m.rec) {
                active_runs.push(m);
            } else {
                committed.push(m);
            }
        }
        committed.sort_by_key(|m| committed_order_key(&m.rec));
        active_runs.sort_by(compare_active_runs);
        (committed, active_runs)
    }

    pub fn index_of(&self, msg_id: i64) -> Option<usize> {
        self.msgs.iter().rposition(|m| m.rec.msg_id == msg_id)
    }

    pub fn active_index_of(&self, msg_id: i64) -> Option<usize> {
        self.active_runs.iter().position(|m| m.rec.msg_id == msg_id)
    }

    pub fn contains_msg(&self, msg_id: i64) -> bool {
        self.index_of(msg_id).is_some() || self.active_index_of(msg_id).is_some()
    }

    pub fn find_msg(&self, msg_id: i64) -> Option<&ChatMsg> {
        self.index_of(msg_id)
            .map(|i| &self.msgs[i])
            .or_else(|| self.active_index_of(msg_id).map(|i| &self.active_runs[i]))
    }

    pub fn has_active_runs(&self) -> bool {
        !self.active_runs.is_empty() || self.msgs.iter().any(|m| m.rec.status.is_active())
    }

    pub fn sort_active_runs(&mut self) {
        self.active_runs.sort_by(compare_active_runs);
    }

    fn committed_insert_pos(&self, key: (i64, i64)) -> usize {
        match self
            .msgs
            .binary_search_by_key(&key, |m| committed_order_key(&m.rec))
        {
            Ok(ix) | Err(ix) => ix,
        }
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

    /// True if any currently loaded active/streaming reply chains back to `user_msg_id`.
    pub fn has_active_descendant(&self, user_msg_id: i64) -> bool {
        let mut by_id: HashMap<i64, Option<i64>> =
            HashMap::with_capacity(self.msgs.len() + self.active_runs.len());
        for m in self.msgs.iter().chain(self.active_runs.iter()) {
            by_id.insert(m.rec.msg_id, m.rec.reply_to_msg_id);
        }
        for m in self.active_runs.iter().chain(self.msgs.iter()) {
            if !m.rec.status.is_active() {
                continue;
            }
            let mut cur = m.rec.reply_to_msg_id;
            for _ in 0..8 {
                let Some(parent) = cur else { break };
                if parent == user_msg_id {
                    return true;
                }
                cur = by_id.get(&parent).copied().flatten();
            }
        }
        false
    }

    fn remeasure(&self, ix: usize) {
        self.list.remeasure_items(ix + 1..ix + 2);
    }

    /// Route an incoming/updated record cleanly between the live tail (`active_runs`)
    /// and the committed virtualized transcript (`msgs`, sorted by `(display_seq, msg_id)`).
    pub(crate) fn upsert(&mut self, rec: RoomMessageRecord) {
        let id = rec.msg_id;
        if is_active_dock_record(&rec) {
            // Defensive: if a legacy committed slot existed for this ID, remove it first.
            if let Some(old_ix) = self.index_of(id) {
                self.msgs.remove(old_ix);
                self.list.splice(old_ix + 1..old_ix + 2, 0);
            }
            if let Some(aix) = self.active_index_of(id) {
                let m = &mut self.active_runs[aix];
                if rec.status == RoomMessageStatus::Streaming {
                    m.started_at.get_or_insert_with(Instant::now);
                } else if rec.status == RoomMessageStatus::Queued && m.live.is_empty() {
                    m.started_at = None;
                }
                m.rec = rec;
                m.touch();
            } else {
                let mut m = ChatMsg::new(rec);
                m.born = Some(Instant::now());
                if m.rec.status == RoomMessageStatus::Streaming {
                    m.started_at = Some(Instant::now());
                }
                self.active_runs.push(m);
            }
            self.sort_active_runs();
            return;
        }

        // Committed record (`display_seq.is_some()` or terminal status): promote out of `active_runs` if present.
        let promoted_live = self.active_index_of(id).map(|aix| {
            self.active_runs.remove(aix)
        });

        let mut rec = rec;
        if let Some(prev) = &promoted_live {
            if rec.content_md.is_empty() && !rec.status.is_active() && !prev.live.is_empty() {
                rec.content_md = prev.live.clone();
            }
        }

        let new_key = committed_order_key(&rec);
        if let Some(old_ix) = self.index_of(id) {
            let old_key = committed_order_key(&self.msgs[old_ix].rec);
            if old_key == new_key {
                let m = &mut self.msgs[old_ix];
                // A finished record without text keeps whatever streamed (cancelled turns).
                if rec.content_md.is_empty() && !rec.status.is_active() && !m.live.is_empty() {
                    m.rec = RoomMessageRecord { content_md: m.live.clone(), ..rec };
                } else {
                    m.rec = rec;
                }
                if !m.rec.status.is_active() {
                    m.live.clear();
                    m.started_at = None;
                }
                m.touch();
                self.remeasure(old_ix);
            } else {
                let mut existing = self.msgs.remove(old_ix);
                self.list.splice(old_ix + 1..old_ix + 2, 0);
                if rec.content_md.is_empty() && !rec.status.is_active() && !existing.live.is_empty() {
                    existing.rec = RoomMessageRecord { content_md: existing.live.clone(), ..rec };
                } else {
                    existing.rec = rec;
                }
                if !existing.rec.status.is_active() {
                    existing.live.clear();
                    existing.started_at = None;
                }
                existing.touch();
                let new_ix = self.committed_insert_pos(committed_order_key(&existing.rec));
                self.msgs.insert(new_ix, existing);
                self.list.splice(new_ix + 1..new_ix + 1, 1);
            }
        } else {
            let ix = self.committed_insert_pos(new_key);
            let mut m = ChatMsg::new(rec);
            match &promoted_live {
                Some(prev) => m.write_on_from(prev),
                None => m.born = Some(Instant::now()),
            }
            self.msgs.insert(ix, m);
            self.list.splice(ix + 1..ix + 1, 1);
        }
    }

    /// Remove deleted message IDs cleanly from both committed `msgs` and `active_runs`.
    fn remove_msg_ids(&mut self, ids: &[i64]) {
        let set: HashSet<i64> = ids.iter().copied().collect();
        self.active_runs.retain(|m| !set.contains(&m.rec.msg_id));
        let before_len = self.msgs.len();
        self.msgs.retain(|m| !set.contains(&m.rec.msg_id));
        if self.msgs.len() != before_len {
            self.list.splice(1..before_len + 1, self.msgs.len());
            self.list.remeasure_items(0..1);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoState {
    pub round: u8,
    pub max_rounds: u8,
    pub next_vendor: Option<Vendor>,
    pub next_vendors: Vec<Vendor>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArbiterCheckState {
    /// Async `decide_stop_loss` evaluation for an optional `trigger_msg_id`.
    StopLossChecking(Option<i64>),
    /// Async `decide_handoff` evaluation for an optional `round`.
    HandoffChecking(Option<u8>),
}

impl ArbiterCheckState {
    pub fn phase(&self) -> &'static str {
        match self {
            Self::StopLossChecking(_) => "stop_loss_checking",
            Self::HandoffChecking(_) => "handoff_checking",
        }
    }
}

/// Active async arbiter state per room.
///
/// Tracks entry `routing` independently of post-batch `check` (`stop_loss_checking` /
/// `handoff_checking`) so an overlapping Turn 1 check can never clobber or prematurely
/// clear a newer Turn 2 `decide_entry` routing phase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArbiterActiveState {
    /// Async `decide_entry` routing for an optional `user_msg_id` (`Some(...)` when active).
    pub routing: Option<Option<i64>>,
    /// Post-batch async check (`stop_loss_checking` or `handoff_checking`).
    pub check: Option<ArbiterCheckState>,
}

impl ArbiterActiveState {
    pub fn phase(&self) -> Option<&'static str> {
        if self.routing.is_some() {
            Some("routing")
        } else {
            self.check.as_ref().map(ArbiterCheckState::phase)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.routing.is_none() && self.check.is_none()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ArbiterLiveNote {
    pub phase: String,
    pub decision: String,
    pub summary: String,
    pub reason: String,
    pub backend_label: String,
    pub latency_ms: u64,
    pub used_fallback: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Completion {
    /// `@所有人` / `@all`.
    Everyone,
    Member(Vendor),
    File(String),
    Slash {
        cmd: String,
        desc: String,
        arg_hint: Option<String>,
        origin_badge: Option<String>,
        scope_badge: Option<String>,
        has_hooks: bool,
        is_builtin: bool,
        is_project: bool,
        append_space: bool,
    },
}

#[derive(Clone, Debug)]
pub struct ImagePreviewItem {
    pub path: PathBuf,
    pub filename: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub size_bytes: u64,
    pub msg_id: Option<i64>,
}

pub struct ImagePreviewState {
    pub items: Vec<ImagePreviewItem>,
    pub index: usize,
}

pub(crate) struct SendRestore {
    pub text: String,
    pub allow_write: bool,
    pub attach_files: Vec<String>,
    pub staged_images: Vec<StagedImage>,
    /// Choice card message IDs optimistically marked submitted; rolled back if `dispatch` fails.
    pub choice_msg_ids: Vec<i64>,
}

pub struct Mention {
    /// Byte offset of `@` or `/`.
    pub start: usize,
    pub items: Vec<Completion>,
    pub sel: usize,
    pub scroll: ScrollHandle,
}

pub struct DiffDrawer {
    pub msg_id: i64,
    pub diff: Load<StructuredDiff>,
    pub file: usize,
    pub scroll: ScrollHandle,
    pub pending_file_path: Option<String>,
}

pub struct FilePreviewDrawer {
    pub room_id: String,
    pub spec: String,
    pub preview: Load<RoomFilePreview>,
    /// Markdown file, formatted.
    pub blocks: Vec<Block>,
    /// Show a Markdown file as it is written.
    pub source: bool,
    pub scroll: ScrollHandle,
}

pub struct RoomMenuState {
    pub room_id: String,
    pub anchor: Point<Pixels>,
    pub confirm_delete: bool,
    pub deleting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameTarget {
    Sidebar(String),
    Header(String),
}

impl RenameTarget {
    pub fn room_id(&self) -> &str {
        match self {
            RenameTarget::Sidebar(id) | RenameTarget::Header(id) => id.as_str(),
        }
    }
}

pub struct InlineRename {
    pub target: RenameTarget,
    pub input: Entity<TextInput>,
    pub _subs: Vec<Subscription>,
}

pub struct MemberPopover {
    pub vendor: Vendor,
    pub model_picker_open: bool,
    pub show_overflow: bool,
    pub custom_model_mode: bool,
    pub custom_model_input: Entity<TextInput>,
    pub _sub: Subscription,
}

#[derive(Clone, Debug)]
pub struct PendingEdit {
    pub room_id: String,
    pub msg_id: i64,
    pub saved_draft: String,
    pub saved_images: Vec<StagedImage>,
}

pub enum Modal {
    NewRoom(RoomForm),
    EditRoom(RoomForm),
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingClaudePtyOpen {
    /// Opened from the terminal drawer toolbar button: prefer active room key, else fall back to first.
    Any(String),
    /// Opened from a specific room's member popover: open only this exact key (show a toast if evicted).
    Exact(String),
}

pub struct Workbench {
    pub(crate) lang: Lang,
    pub(crate) prefs: UiPrefs,
    pub(crate) parley_home: PathBuf,
    pub(crate) staging_dir: PathBuf,
    pub(crate) ipc_online: bool,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) search: Entity<TextInput>,

    pub(crate) repos: Load<Vec<RepoDetail>>,
    pub(crate) rooms: Vec<RoomRecord>,
    /// Cached plain-text one-line previews per room (`room_id -> (raw_md, plain_preview)`) to avoid
    /// re-parsing Markdown on every frame.
    pub(crate) room_previews: HashMap<String, (String, SharedString)>,
    pub(crate) rooms_req_seq: u64,
    pub(crate) room_load_seq: u64,
    pub(crate) loading_room_id: Option<String>,
    pub(crate) show_archived: bool,
    pub(crate) room: Option<RoomView>,
    pub(crate) auto: HashMap<String, AutoState>,
    /// Latest live `room.arbiter.decision` metadata per room (supplementing persisted timeline capsules).
    pub(crate) last_arbiter_note: HashMap<String, ArbiterLiveNote>,
    /// Rooms currently running an async arbiter decision (`routing`, `stop_loss_checking`, or `handoff_checking`).
    pub(crate) arbiter_routing: HashMap<String, ArbiterActiveState>,
    /// In-flight `send_room_message` calls expected to enter async arbiter routing (count per room).
    pub(crate) pending_arbiter_sends: HashMap<String, usize>,
    /// Rooms whose auto-relay paused because Claude's five-hour quota passed the brake.
    pub(crate) quota_paused: HashMap<String, parley_core::engine::QuotaPause>,
    /// Rooms whose auto-relay paused because Claude hit its unattended auto-relay round cap.
    pub(crate) auto_relay_cap_paused: HashMap<String, AutoRelayCapPauseState>,
    /// In-flight replies in every room: msg_id → (room_id, vendor).
    pub(crate) active: HashMap<i64, (String, Vendor)>,
    /// Live streaming buffers across all rooms: msg_id → (room_id, streamed_text).
    pub(crate) live_buffers: HashMap<i64, (String, String)>,
    /// Coalesced deltas waiting for the next ~40ms UI flush: msg_id → (room_id, appended_delta).
    pub(crate) pending_deltas: HashMap<i64, (String, String)>,
    pub(crate) delta_flush_scheduled: bool,
    /// Rooms currently processing a Stop-all request.
    pub(crate) stopping_rooms: HashSet<String>,
    /// Individual messages currently processing a Stop request.
    pub(crate) stopping_msgs: HashSet<i64>,
    /// Wall-clock start instant when each message actually began streaming (excludes queue wait).
    pub(crate) streaming_started_at: HashMap<i64, Instant>,
    /// Legacy CLI jobs running right now (they share the vendors).
    pub(crate) active_jobs: Vec<JobRecord>,

    // model catalog
    pub(crate) model_catalog: ModelCatalogSnapshot,
    pub(crate) model_refresh_in_flight: usize,
    pub(crate) model_refresh_seq: HashMap<Vendor, u64>,

    // composer
    pub(crate) composer: Entity<TextInput>,
    pub(crate) allow_write: bool,
    pub(crate) mention: Option<Mention>,
    pub(crate) mention_dismissed_pos: Option<usize>,
    pub(crate) suppress_mention_once: bool,
    pub(crate) attach_files: Vec<String>,
    pub(crate) draft_attach_files: HashMap<String, Vec<String>>,
    pub(crate) draft_images: HashMap<String, Vec<StagedImage>>,
    pub(crate) drafts: HashMap<String, String>,
    pub(crate) pending_edit: Option<PendingEdit>,
    pub(crate) history_idx: Option<usize>,
    pub(crate) applying_history: bool,
    pub(crate) repo_files: HashMap<String, Load<Rc<Vec<String>>>>,
    pub(crate) repo_dirty: HashMap<String, usize>,
    pub(crate) repo_trust: HashMap<String, Load<parley_core::config::RepoConfigTrust>>,
    pub(crate) repo_trust_busy: HashSet<String>,
    pub(crate) repo_local_clear_busy: HashSet<String>,
    pub(crate) repo_trust_error: HashMap<String, SharedString>,
    pub(crate) room_skills: HashMap<String, (Instant, SkillCatalogSnapshot)>,
    pub(crate) skills_req_seq: HashMap<String, u64>,
    pub(crate) skills_in_flight: HashSet<String>,

    // chat selection & image cache / lightbox
    pub(crate) chat_selection: ChatSelectionHandle,
    pub(crate) image_cache: Entity<RetainAllImageCache>,
    pub(crate) pending_clear_image_cache: bool,
    pub(crate) pending_evict_images: Vec<PathBuf>,
    pub(crate) image_preview: Option<ImagePreviewState>,

    // workspace health & recovery
    pub(crate) workspace_health: Option<RoomWorkspaceHealth>,
    pub(crate) health_busy: HashSet<String>,
    pub(crate) abort_op_confirm: bool,
    pub(crate) health_req_seq: u64,

    // message & card state
    pub(crate) expanded_steps: HashSet<i64>,
    /// Replies whose whole subagent list is shown.
    pub(crate) whole_agent_lists: HashSet<i64>,
    /// Subagent in the side panel. A file opened from it lies on top; closing that returns here.
    pub(crate) agent_panel: Option<agents::AgentPanel>,
    /// Background-task cards showing their log.
    pub(crate) open_task_logs: HashSet<i64>,
    /// Steps (by record id) opened to their full text.
    pub(crate) open_step_texts: HashSet<i64>,
    /// Collapsed/expanded tool groups `(msg_id, group_ix)` inside a message's process stream.
    pub(crate) open_tool_groups: HashSet<(i64, usize)>,
    /// Running tool groups and steps the user folded away (by `motion::fold_key`). They are open
    /// while they run and closed after, so folding one early must not count as opening it later.
    pub(crate) folded_live: HashSet<u64>,
    pub(crate) expanded_tests: HashSet<i64>,
    pub(crate) expanded_forks: HashSet<i64>,
    pub(crate) expanded_user_msgs: HashSet<i64>,
    pub(crate) choice_selections: HashMap<(i64, usize), Vec<usize>>,
    pub(crate) choice_submitted: HashSet<i64>,
    pub(crate) choice_dismissed: HashSet<i64>,
    pub(crate) previews: HashMap<i64, Load<MergePreview>>,
    pub(crate) busy: HashSet<(i64, &'static str)>,
    pub(crate) confirm: Option<(i64, &'static str)>,
    pub(crate) conflict_revert_files: HashMap<i64, Vec<String>>,
    pub(crate) unread_rooms: HashMap<String, UnreadKind>,
    pub(crate) search_hits: Vec<RoomSearchHit>,
    pub(crate) search_sel: usize,
    pub(crate) search_seq: u64,
    pub(crate) search_task: Option<Task<()>>,
    pub(crate) highlighted_msg: Option<(i64, u64)>,
    pub(crate) highlight_seq: u64,
    pub(crate) highlight_timer_task: Option<Task<()>>,

    // copy feedback
    pub(crate) copied_key: Option<(String, u64)>,
    pub(crate) copy_seq: u64,
    pub(crate) copy_timer_task: Option<Task<()>>,
    pub(crate) copy_toast: Option<(SharedString, u64)>,
    pub(crate) copy_toast_seq: u64,
    pub(crate) copy_toast_task: Option<Task<()>>,

    // double-Esc stop arm
    pub(crate) esc_stop_armed: Option<(String, Instant)>,

    // overlays & popovers
    /// Popup open from the composer or the home project row.
    pub(crate) menu: Option<ComposerMenu>,
    pub(crate) menu_dismissed: Option<(ComposerMenu, Instant)>,
    pub(crate) palette_open: bool,
    pub(crate) palette_scroll: ScrollHandle,
    pub(crate) shortcuts_open: bool,
    /// Dragged width of the diff / file panel (session only).
    pub(crate) panel_w: Option<f32>,
    /// Width of the chat page, set on every render; decides columns and side margins.
    pub(crate) chat_w: f32,
    pub(crate) moves: Moves,
    /// The diff / file panel covers the chat (narrow window); set on every render.
    pub(crate) panel_full: bool,

    // home screen (no room open)
    pub(crate) home_repo: Option<String>,
    pub(crate) home_members: Option<Vec<Vendor>>,
    pub(crate) home_mode: Option<RoomCollabMode>,
    pub(crate) home_creating: bool,

    pub(crate) room_drawer_open: bool,
    pub(crate) room_drawer_confirm_action: Option<&'static str>,
    pub(crate) room_drawer_init_git_busy: bool,
    pub(crate) drawer: Option<DiffDrawer>,
    pub(crate) file_drawer: Option<FilePreviewDrawer>,
    pub(crate) file_req_seq: u64,
    pub(crate) room_menu: Option<RoomMenuState>,
    pub(crate) room_menu_dismissed: Option<(String, Instant)>,
    pub(crate) renaming_room: Option<InlineRename>,
    pub(crate) member_popover: Option<MemberPopover>,
    pub(crate) member_popover_dismissed: Option<(Vendor, Instant)>,
    pub(crate) collab_popover_open: bool,
    pub(crate) collab_popover_dismissed: Option<Instant>,
    pub(crate) terminal_open: bool,
    pub(crate) terminals: Entity<TerminalPanel>,
    pub(crate) claude_pty_sync_in_flight: bool,
    pub(crate) pending_open_claude_pty: Option<PendingClaudePtyOpen>,
    pub(crate) modal: Option<Modal>,
    pub(crate) edit_room_load_seq: u64,
    pub(crate) settings: settings::SettingsState,
    pub(crate) doctor: Load<DoctorReport>,
    pub(crate) usage: Load<UsageSnapshot>,
    /// The refresh button of the quota card is waiting for an answer.
    pub(crate) quota_refreshing: bool,
    pub(crate) usage_req_seq: u64,
    pub(crate) claude_usage_followup_seq: u64,
    pub(crate) claude_usage_followup_task: Option<Task<()>>,

    pub(crate) notice: Option<Notice>,
    pub(crate) notice_seq: u64,
    pub(crate) notice_timer_seq: u64,
    pub(crate) notice_timer_task: Option<Task<()>>,
    pub(crate) was_window_active: bool,
    /// Move keyboard focus back to the composer on the next render (after a dialog closes).
    pub(crate) pending_focus: bool,
    /// The welcome tour, covering everything while open.
    pub(crate) welcome: Option<welcome::Welcome>,
    welcome_focus: FocusHandle,
    pub(crate) _subs: Vec<Subscription>,
    pub(crate) _tasks: Vec<Task<()>>,
}

impl Focusable for Workbench {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for Workbench {
    fn drop(&mut self) {
        self.cleanup_all_staged_temp_images();
    }
}

impl Workbench {
    /// Remove any remaining temporary staged image files held in composer drafts or pending edits
    /// (invoked on app quit and `Drop`).
    pub(crate) fn cleanup_all_staged_temp_images(&mut self) {
        let staging_dir = self.staging_dir.clone();
        for list in self.draft_images.values_mut() {
            for img in list.drain(..) {
                parley_core::remove_staged_image_if_temp(&staging_dir, &img);
            }
        }
        self.draft_images.clear();
        if let Some(pe) = self.pending_edit.as_mut() {
            for img in pe.saved_images.drain(..) {
                parley_core::remove_staged_image_if_temp(&staging_dir, &img);
            }
        }
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>, ipc_online: bool) -> Self {
        let host = cx.global::<ParleyHost>();
        let cfg_snap = host.engine.config_snapshot();
        let parley_home = cfg_snap.parley_home.clone();
        let staging_dir = cfg_snap.staging_dir();
        let prefs = UiPrefs::load(&parley_home);
        theme::set(prefs.theme);
        fonts::set(prefs.font, cx);
        let first_run = prefs.terms_seen != welcome::TERMS_VERSION;
        let lang = prefs.lang;
        let model_catalog = host.engine.model_catalog();
        let initial_rooms = host.engine.list_rooms(true, None).unwrap_or_default();
        let mut events = host.subscribe_events();
        crate::desktop::set_tray_lang(cx, lang == Lang::Zh);
        cx.set_reduce_motion(!(prefs.motion && motion::system_allows_motion()));
        let settings = settings::SettingsState::new(window, cx, lang);
        let terminals = cx.new(|cx| TerminalPanel::new(cx, lang));

        let search = cx.new(|cx| TextInput::single(cx, search_placeholder(lang)).bare());
        let search_sub = cx.subscribe_in(&search, window, |wb, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Submit | InputEvent::Accept => wb.palette_run_selected(window, cx),
            InputEvent::NavUp => wb.palette_move(-1, cx),
            InputEvent::NavDown => wb.palette_move(1, cx),
            InputEvent::Cancel => wb.close_palette(cx),
            InputEvent::Changed => {
                wb.search_sel = 0;
                wb.palette_scroll = ScrollHandle::new();
                wb.schedule_search_hits(cx);
                cx.notify();
            }
            _ => {}
        });

        let composer = cx.new(|cx| {
            TextInput::multi(cx, "", 1)
                .auto_grow(10)
                .enter_to_submit(true)
                .accept_images(true)
                .text_px(14.5, 23.)
                .bare()
        });
        let composer_sub = cx.subscribe(&composer, |wb, _, ev: &InputEvent, cx| {
            wb.on_composer_event(ev.clone(), cx)
        });
        let composer_blur_sub = cx.on_blur(&composer.focus_handle(cx), window, |wb, _, cx| {
            if wb.mention.is_some() {
                wb.close_mention(cx);
                cx.notify();
            }
        });
        let focus_handle = cx.focus_handle();
        let chat_selection = ChatSelectionHandle::new(focus_handle.clone());
        let image_cache = RetainAllImageCache::new(cx);
        let term_exit_sub = cx.subscribe(&terminals, |wb, _, _: &TerminalExited, cx| {
            wb.load_doctor(cx);
            wb.refresh_models(None, true, cx);
        });
        let term_close_sub = cx.subscribe(&terminals, |wb, _, _: &TerminalCloseRequested, cx| {
            if wb.terminal_open {
                wb.terminal_open = false;
                wb.pending_focus = true;
                cx.notify();
            }
        });

        let mut wb = Self {
            lang,
            prefs: prefs.clone(),
            parley_home,
            staging_dir,
            ipc_online,
            focus_handle,
            search,
            repos: Load::Loading,
            rooms: Vec::new(),
            room_previews: HashMap::new(),
            rooms_req_seq: 0,
            room_load_seq: 0,
            loading_room_id: None,
            show_archived: false,
            room: None,
            auto: HashMap::new(),
            last_arbiter_note: HashMap::new(),
            arbiter_routing: HashMap::new(),
            pending_arbiter_sends: HashMap::new(),
            // Restored from the engine, so a window rebuilt from the tray still shows them.
            quota_paused: Self::engine(cx).quota_pauses(),
            auto_relay_cap_paused: Self::engine(cx).auto_relay_cap_pauses(),
            active: HashMap::new(),
            live_buffers: HashMap::new(),
            pending_deltas: HashMap::new(),
            delta_flush_scheduled: false,
            stopping_rooms: HashSet::new(),
            stopping_msgs: HashSet::new(),
            streaming_started_at: HashMap::new(),
            active_jobs: Vec::new(),
            model_catalog,
            model_refresh_in_flight: 0,
            model_refresh_seq: HashMap::new(),
            composer,
            allow_write: true,
            mention: None,
            mention_dismissed_pos: None,
            suppress_mention_once: false,
            attach_files: Vec::new(),
            draft_attach_files: HashMap::new(),
            draft_images: HashMap::new(),
            drafts: HashMap::new(),
            pending_edit: None,
            history_idx: None,
            applying_history: false,
            repo_files: HashMap::new(),
            repo_dirty: HashMap::new(),
            repo_trust: HashMap::new(),
            repo_trust_busy: HashSet::new(),
            repo_local_clear_busy: HashSet::new(),
            repo_trust_error: HashMap::new(),
            room_skills: HashMap::new(),
            skills_req_seq: HashMap::new(),
            skills_in_flight: HashSet::new(),
            chat_selection,
            image_cache,
            pending_clear_image_cache: false,
            pending_evict_images: Vec::new(),
            image_preview: None,
            workspace_health: None,
            health_busy: HashSet::new(),
            abort_op_confirm: false,
            health_req_seq: 0,
            expanded_steps: HashSet::new(),
            open_step_texts: HashSet::new(),
            open_tool_groups: HashSet::new(),
            folded_live: HashSet::new(),
            open_task_logs: HashSet::new(),
            whole_agent_lists: HashSet::new(),
            agent_panel: None,
            expanded_tests: HashSet::new(),
            expanded_forks: HashSet::new(),
            expanded_user_msgs: HashSet::new(),
            choice_selections: HashMap::new(),
            choice_submitted: HashSet::new(),
            choice_dismissed: HashSet::new(),
            previews: HashMap::new(),
            busy: HashSet::new(),
            confirm: None,
            conflict_revert_files: HashMap::new(),
            unread_rooms: HashMap::new(),
            search_hits: Vec::new(),
            search_sel: 0,
            search_seq: 0,
            search_task: None,
            highlighted_msg: None,
            highlight_seq: 0,
            highlight_timer_task: None,
            copied_key: None,
            copy_seq: 0,
            copy_timer_task: None,
            copy_toast: None,
            copy_toast_seq: 0,
            copy_toast_task: None,
            esc_stop_armed: None,
            menu: None,
            menu_dismissed: None,
            palette_open: false,
            palette_scroll: ScrollHandle::new(),
            shortcuts_open: false,
            panel_w: None,
            chat_w: 1000.,
            moves: Moves::default(),
            panel_full: false,
            home_repo: None,
            home_members: None,
            home_mode: None,
            home_creating: false,
            room_drawer_open: false,
            room_drawer_confirm_action: None,
            room_drawer_init_git_busy: false,
            drawer: None,
            file_drawer: None,
            file_req_seq: 0,
            room_menu: None,
            room_menu_dismissed: None,
            renaming_room: None,
            member_popover: None,
            member_popover_dismissed: None,
            collab_popover_open: false,
            collab_popover_dismissed: None,
            terminal_open: false,
            terminals,
            claude_pty_sync_in_flight: false,
            pending_open_claude_pty: None,
            modal: None,
            edit_room_load_seq: 0,
            settings,
            doctor: Load::Loading,
            usage: Load::Loading,
            quota_refreshing: false,
            usage_req_seq: 0,
            claude_usage_followup_seq: 0,
            claude_usage_followup_task: None,
            notice: None,
            notice_seq: 0,
            notice_timer_seq: 0,
            notice_timer_task: None,
            was_window_active: true,
            pending_focus: false,
            welcome: first_run.then_some(welcome::Welcome { page: welcome::Page::Hello, reread: false }),
            welcome_focus: cx.focus_handle(),
            _subs: vec![search_sub, composer_sub, composer_blur_sub, term_exit_sub, term_close_sub],
            _tasks: Vec::new(),
        };
        wb.apply_rooms(initial_rooms);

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
                    if !wb.active.is_empty()
                        || !wb.active_jobs.is_empty()
                        || !Self::engine(cx).running_room_tasks().is_empty()
                        || wb.room.as_ref().is_some_and(|rv| !rv.active_runs.is_empty())
                    {
                        cx.notify();
                    }
                    let mode = Self::engine(cx).config_snapshot().claude_execution_mode;
                    let ro_count = wb.terminals.read(cx).readonly_preview_count();
                    if should_poll_claude_pty_on_tick(wb.terminal_open, mode, ro_count) {
                        wb.sync_claude_pty_previews(cx);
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
        wb.seed_active(cx);
        wb.reload_jobs(cx);
        wb.load_doctor(cx);
        wb.load_usage(false, cx);
        wb.refresh_models(None, false, cx);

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
                let fh = wb.composer.focus_handle(cx);
                window.focus(&fh, cx);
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

    /// Run a blocking engine call (SQLite, git, process spawns) on Tokio's blocking pool.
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

    fn save_prefs_async(&self, cx: &App) {
        let prefs = self.prefs.clone();
        let home = self.parley_home.clone();
        cx.global::<ParleyHost>()
            .runtime
            .spawn_blocking(move || prefs.save(&home));
    }

    /// Show a banner notice; `Success` and `Neutral` auto-dismiss after 4s while `Warn`/`Danger` stay sticky.
    pub(crate) fn notify_user(&mut self, tone: Tone, text: impl Into<SharedString>) {
        self.notice_seq = self.notice_seq.wrapping_add(1);
        self.notice = Some(Notice { tone, text: text.into(), seq: self.notice_seq });
    }

    pub(crate) fn notify_user_auto(&mut self, tone: Tone, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.notify_user(tone, text);
        self.schedule_notice_auto_dismiss(cx);
    }

    fn schedule_notice_auto_dismiss(&mut self, cx: &mut Context<Self>) {
        let Some(n) = self.notice.as_ref() else { return };
        if !matches!(n.tone, Tone::Success | Tone::Neutral) || self.notice_timer_seq == n.seq {
            return;
        }
        let seq = n.seq;
        self.notice_timer_seq = seq;
        self.notice_timer_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |wb, cx| {
                if wb.notice.as_ref().map(|n| n.seq) == Some(seq) {
                    wb.notice = None;
                    wb.notice_timer_task = None;
                    cx.notify();
                }
            });
        }));
    }

    pub(crate) fn is_copied(&self, key: &str) -> bool {
        self.copied_key.as_ref().map(|(k, _)| k.as_str() == key).unwrap_or(false)
    }

    pub(crate) fn mark_copied(&mut self, key: String, cx: &mut Context<Self>) {
        self.copy_seq = self.copy_seq.wrapping_add(1);
        let seq = self.copy_seq;
        self.copied_key = Some((key, seq));
        cx.notify();
        self.copy_timer_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |wb, cx| {
                if wb.copied_key.as_ref().map(|(_, s)| *s) == Some(seq) {
                    wb.copied_key = None;
                    wb.copy_timer_task = None;
                    cx.notify();
                }
            });
        }));
    }

    pub(crate) fn show_copy_toast(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.copy_toast_seq = self.copy_toast_seq.wrapping_add(1);
        let seq = self.copy_toast_seq;
        self.copy_toast = Some((msg.into(), seq));
        cx.notify();
        self.copy_toast_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |wb, cx| {
                if wb.copy_toast.as_ref().map(|(_, s)| *s) == Some(seq) {
                    wb.copy_toast = None;
                    wb.copy_toast_task = None;
                    cx.notify();
                }
            });
        }));
    }

    fn render_copy_toast(&self) -> Option<gpui::Div> {
        let (text, _) = self.copy_toast.as_ref()?;
        Some(
            div()
                .absolute()
                .bottom(px(96.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(motion::enter(
                    div()
                        .id("copy-toast")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(16.))
                        .bg(c(theme::p().CARD_BG))
                        .border_1()
                        .border_color(c(theme::p().GREEN_LINE))
                        .shadow_md()
                        .text_size(px(theme::p().TEXT_SM))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(theme::p().GREEN_INK))
                        .child(components::icon("check", 13., theme::p().GREEN_INK))
                        .child(text.clone()),
                    "toast-in",
                    0,
                    18.,
                )),
        )
    }

    fn highlight_msg(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        self.highlight_seq = self.highlight_seq.wrapping_add(1);
        let seq = self.highlight_seq;
        self.highlighted_msg = Some((msg_id, seq));
        cx.notify();
        self.highlight_timer_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(2200)).await;
            let _ = this.update(cx, |wb, cx| {
                if wb.highlighted_msg == Some((msg_id, seq)) {
                    wb.highlighted_msg = None;
                    wb.highlight_timer_task = None;
                    cx.notify();
                }
            });
        }));
    }

    /// A diff, file or subagent is docked beside the chat.
    pub(crate) fn side_panel_open(&self) -> bool {
        self.drawer.is_some() || self.file_drawer.is_some() || self.agent_panel.is_some()
    }

    pub(crate) fn notice_in_timeline(&self) -> bool {
        notice_renders_in_timeline(
            self.room.is_some(),
            self.modal.is_some() || self.image_preview.is_some(),
            self.panel_full && self.side_panel_open(),
        )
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

    /// Close every popup that hangs off the composer.
    pub(crate) fn clear_transient_popovers(&mut self) {
        self.menu = None;
        self.member_popover = None;
        self.collab_popover_open = false;
    }

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_tab(SettingsTab::General, window, cx);
    }

    pub(crate) fn open_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_room_load_seq = self.edit_room_load_seq.wrapping_add(1);
        self.room_menu = None;
        self.clear_transient_popovers();
        self.chat_selection.clear();
        self.settings.tab = tab;
        self.sync_arbiter_inputs_from_engine(cx);
        self.modal = Some(Modal::Settings);
        self.load_doctor(cx);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Invoked by `main.rs` when the user clicks a Windows toast notification for a room.
    pub(crate) fn focus_room_from_notification(
        &mut self,
        room_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::desktop::update_tray_tooltip(cx, "Parley Workbench");
        if self.rooms.iter().any(|r| r.room_id == room_id) {
            self.open_room(room_id, cx);
        }
        let fh = self.composer.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    // --- sidebar room menu, inline rename, quick member popover ---

    pub(crate) fn open_room_menu(
        &mut self,
        room_id: String,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.clear_transient_popovers();
        self.room_menu = Some(RoomMenuState {
            room_id,
            anchor,
            confirm_delete: false,
            deleting: false,
        });
        cx.notify();
    }

    pub(crate) fn start_rename_room(
        &mut self,
        target: RenameTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rid = target.room_id().to_string();
        let current_title = self
            .rooms
            .iter()
            .find(|r| r.room_id == rid)
            .map(|r| r.title.clone())
            .or_else(|| {
                self.room
                    .as_ref()
                    .filter(|rv| rv.room.room_id == rid)
                    .map(|rv| rv.room.title.clone())
            })
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut t = TextInput::single(cx, self.lang.t("输入新群名", "New room name"));
            t.set_text(current_title, cx);
            t
        });
        let sub = cx.subscribe(&input, |wb, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => wb.commit_rename_room(true, cx),
            InputEvent::Cancel => {
                wb.renaming_room = None;
                wb.pending_focus = true;
                cx.notify();
            }
            _ => {}
        });
        let fh = input.focus_handle(cx);
        let blur_sub = cx.on_blur(&fh, window, |wb, _, cx| {
            if wb.renaming_room.is_some() {
                wb.commit_rename_room(false, cx);
            }
        });
        window.focus(&fh, cx);
        self.renaming_room = Some(InlineRename {
            target,
            input,
            _subs: vec![sub, blur_sub],
        });
        cx.notify();
    }

    pub(crate) fn commit_rename_room(&mut self, refocus_composer: bool, cx: &mut Context<Self>) {
        let Some(rn) = self.renaming_room.take() else { return };
        let rid = rn.target.room_id().to_string();
        let new_title = rn.input.read(cx).text().trim().to_string();
        if refocus_composer {
            self.pending_focus = true;
        }
        let unchanged = self
            .rooms
            .iter()
            .find(|r| r.room_id == rid)
            .is_some_and(|r| r.title == new_title);
        if new_title.is_empty() || unchanged {
            cx.notify();
            return;
        }
        let rid_check = rid.clone();
        self.run_blocking(
            cx,
            move |eng| {
                eng.update_room(
                    &rid,
                    UpdateRoomRequest {
                        title: Some(new_title),
                        ..Default::default()
                    },
                )
            },
            move |wb, res, cx| match res {
                Ok(room) => {
                    if wb.current_room_id() == Some(rid_check.as_str()) {
                        if let Some(rv) = wb.room.as_mut() {
                            rv.room = room;
                        }
                    }
                    wb.reload_rooms(cx);
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            },
        );
        cx.notify();
    }

    pub(crate) fn toggle_collab_popover(&mut self, cx: &mut Context<Self>) {
        if let Some(at) = self.collab_popover_dismissed.take() {
            if at.elapsed() < Duration::from_millis(300) {
                return;
            }
        }
        if self.collab_popover_open {
            self.collab_popover_open = false;
            cx.notify();
            return;
        }
        self.room_menu = None;
        self.clear_transient_popovers();
        self.collab_popover_open = true;
        cx.notify();
    }

    /// Open one member's card: model, reasoning effort, context and session actions.
    pub(crate) fn open_member_card(&mut self, vendor: Vendor, _window: &mut Window, cx: &mut Context<Self>) {
        self.room_menu = None;
        self.clear_transient_popovers();
        let l = self.lang;
        let saved = self
            .room
            .as_ref()
            .map(|rv| rv.member(vendor).map(|m| (m.model.clone(), m.effort.clone())).unwrap_or_default())
            .unwrap_or_else(|| self.home_model(vendor));
        let cat = self.model_catalog_for(vendor);
        let (ui_model, _) = match cat {
            Some(c) => parley_core::split_saved_model_effort(c, &saved.0, &saved.1),
            None => (saved.0.trim().to_string(), saved.1.trim().to_string()),
        };
        let is_custom = !ui_model.is_empty() && room_modal::find_model_option(cat, &ui_model).is_none();
        let custom_input = cx.new(|cx| {
            let mut t = TextInput::single(cx, l.t("输入模型 ID", "Enter model ID")).mono();
            if is_custom {
                t.set_text(ui_model, cx);
            }
            t
        });
        let sub = cx.subscribe(&custom_input, move |wb, inp, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => {
                let txt = inp.read(cx).text().trim().to_string();
                let eff = wb
                    .room
                    .as_ref()
                    .map(|rv| rv.member(vendor).map(|m| m.effort.clone()).unwrap_or_default())
                    .unwrap_or_else(|| wb.home_model(vendor).1);
                wb.apply_member_model_effort(vendor, txt, eff, cx);
            }
            InputEvent::Cancel => {
                wb.member_popover = None;
                wb.pending_focus = true;
                cx.notify();
            }
            _ => {}
        });
        self.member_popover = Some(MemberPopover {
            vendor,
            // On the home screen the row was clicked to pick a model, so show them right away.
            model_picker_open: self.room.is_none() && !is_custom,
            show_overflow: false,
            custom_model_mode: is_custom,
            custom_model_input: custom_input,
            _sub: sub,
        });
        if vendor == Vendor::Claude
            && Self::engine(cx).config_snapshot().claude_execution_mode
                == ClaudeExecutionMode::InteractivePty
        {
            self.sync_claude_pty_previews(cx);
        }
        cx.notify();
    }

    pub(crate) fn apply_member_model_effort(
        &mut self,
        vendor: Vendor,
        model: String,
        effort: String,
        cx: &mut Context<Self>,
    ) {
        let Some(rv) = self.room.as_mut() else {
            self.set_home_model(vendor, model, effort, cx);
            return;
        };
        let prev = rv
            .member(vendor)
            .map(|m| (m.model.clone(), m.effort.clone()))
            .unwrap_or_default();
        if let Some(m) = rv.members.iter_mut().find(|m| m.vendor == vendor) {
            m.model = model.clone();
            m.effort = effort.clone();
        }
        let room_id = rv.room.room_id.clone();
        let room_check = room_id.clone();
        self.run_blocking(
            cx,
            move |eng| {
                eng.update_room_member(
                    &room_id,
                    vendor,
                    UpdateRoomMemberRequest {
                        enabled: None,
                        model: Some(model),
                        effort: Some(effort),
                    },
                )
            },
            move |wb, res, _| {
                if let Err(e) = res {
                    if let Some(m) = wb
                        .room
                        .as_mut()
                        .filter(|rv| rv.room.room_id == room_check)
                        .and_then(|rv| rv.members.iter_mut().find(|m| m.vendor == vendor))
                    {
                        m.model = prev.0;
                        m.effort = prev.1;
                    }
                    wb.notify_user(Tone::Danger, e);
                }
            },
        );
        cx.notify();
    }

    // --- loading (all off the UI thread with anti-race sequence numbers) ---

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
        self.usage_req_seq = self.usage_req_seq.wrapping_add(1);
        let seq = self.usage_req_seq;
        self.run_blocking(cx, move |eng| eng.usage(force, None), move |wb, res, _| {
            wb.quota_refreshing = false;
            apply_usage_result(&mut wb.usage, wb.usage_req_seq, seq, res);
        });
    }

    /// Fast local-only usage refresh: reads Claude's local quota cache + Codex's offline session
    /// logs immediately (optionally bypassing Codex's 5s local TTL) and reuses cached Antigravity
    /// quota without spawning a 30s `agy usage` subprocess.
    pub(crate) fn load_usage_local(&mut self, bypass_codex_ttl: bool, cx: &mut Context<Self>) {
        self.usage_req_seq = self.usage_req_seq.wrapping_add(1);
        let seq = self.usage_req_seq;
        self.run_blocking(
            cx,
            move |eng| eng.usage_local_refresh(None, bypass_codex_ttl),
            move |wb, res, _| {
                apply_usage_result(&mut wb.usage, wb.usage_req_seq, seq, res);
            },
        );
    }

    /// Coalesced 1s Claude follow-up refresh to catch late `statusLine` writes after `Stop`.
    /// Dropping any previous pending `Task` ensures bursty turns never spawn duplicate timers.
    pub(crate) fn schedule_claude_usage_followup(&mut self, cx: &mut Context<Self>) {
        self.claude_usage_followup_seq = self.claude_usage_followup_seq.wrapping_add(1);
        let seq = self.claude_usage_followup_seq;
        self.claude_usage_followup_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let _ = this.update(cx, |wb, cx| {
                if wb.claude_usage_followup_seq != seq {
                    return;
                }
                wb.claude_usage_followup_task = None;
                wb.load_usage_local(false, cx);
            });
        }));
    }

    pub(crate) fn is_refreshing_models(&self) -> bool {
        self.model_refresh_in_flight > 0
    }

    pub(crate) fn refresh_models(
        &mut self,
        vendor: Option<Vendor>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        self.model_refresh_in_flight = self.model_refresh_in_flight.saturating_add(1);
        let mut req_seqs: Vec<(Vendor, u64)> = Vec::new();
        let targets: &[Vendor] = match &vendor {
            Some(v) => std::slice::from_ref(v),
            None => &Vendor::ALL,
        };
        for &v in targets {
            let entry = self.model_refresh_seq.entry(v).or_insert(0);
            *entry = entry.wrapping_add(1);
            req_seqs.push((v, *entry));
        }
        let host = cx.global::<ParleyHost>();
        let engine = host.engine.clone();
        let handle = host
            .runtime
            .spawn(async move { engine.refresh_model_catalog(vendor, force).await });
        cx.spawn(async move |this, cx| {
            let snap = handle.await.ok();
            let _ = this.update(cx, |wb, cx| {
                wb.model_refresh_in_flight = wb.model_refresh_in_flight.saturating_sub(1);
                if let Some(s) = snap {
                    merge_model_catalog_snapshot(
                        &mut wb.model_catalog,
                        s,
                        &req_seqs,
                        &wb.model_refresh_seq,
                    );
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn apply_rooms(&mut self, rooms: Vec<RoomRecord>) {
        let mut next_previews: HashMap<String, (String, SharedString)> =
            HashMap::with_capacity(rooms.len());
        for r in &rooms {
            if let Some((raw, cached)) = self.room_previews.get(&r.room_id) {
                if raw == &r.last_message_preview {
                    next_previews.insert(r.room_id.clone(), (raw.clone(), cached.clone()));
                    continue;
                }
            }
            let plain = if r.last_message_preview.trim().is_empty() {
                SharedString::from("")
            } else {
                SharedString::from(format::one_line(&markdown::plain_text(&r.last_message_preview), 60))
            };
            next_previews.insert(r.room_id.clone(), (r.last_message_preview.clone(), plain));
        }
        self.room_previews = next_previews;
        self.rooms = rooms;
    }

    pub(crate) fn cached_room_preview(&self, r: &RoomRecord) -> SharedString {
        if r.last_message_preview.trim().is_empty() {
            return SharedString::from(self.lang.t("还没有消息", "No messages yet"));
        }
        if let Some((raw, cached)) = self.room_previews.get(&r.room_id) {
            if raw == &r.last_message_preview && !cached.is_empty() {
                return cached.clone();
            }
        }
        SharedString::from(format::one_line(&r.last_message_preview, 60))
    }

    /// Async room list reload off the UI thread with monotonic sequence guard.
    pub(crate) fn reload_rooms(&mut self, cx: &mut Context<Self>) {
        self.rooms_req_seq = self.rooms_req_seq.wrapping_add(1);
        let seq = self.rooms_req_seq;
        self.run_blocking(cx, |eng| eng.list_rooms(true, None), move |wb, res, _| {
            if wb.rooms_req_seq != seq {
                return;
            }
            match res {
                Ok(rooms) => wb.apply_rooms(rooms),
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
    }

    fn reload_jobs(&mut self, cx: &mut Context<Self>) {
        self.run_blocking(
            cx,
            |eng| {
                eng.list_jobs(&JobFilter {
                    status: Some(JobStatus::Running),
                    limit: Some(20),
                    ..Default::default()
                })
            },
            |wb, res, _| {
                if let Ok(jobs) = res {
                    wb.active_jobs = jobs;
                }
            },
        );
    }

    /// Replies already running when the window opens (started from the CLI over the pipe).
    fn seed_active(&mut self, cx: &mut Context<Self>) {
        let active_room_ids: Vec<String> = self
            .rooms
            .iter()
            .filter_map(|r| {
                if r.auto_chat_round > 0 {
                    self.auto.entry(r.room_id.clone()).or_insert(AutoState {
                        round: r.auto_chat_round,
                        max_rounds: r.auto_chat_max_rounds,
                        next_vendor: None,
                        next_vendors: Vec::new(),
                    });
                }
                (r.active_run_count > 0).then(|| r.room_id.clone())
            })
            .collect();
        if active_room_ids.is_empty() {
            return;
        }
        self.run_blocking(
            cx,
            move |eng| {
                let mut found: Vec<(i64, String, Vendor)> = Vec::new();
                for rid in active_room_ids {
                    if let Ok(d) = eng.get_room_detail(&rid, 30, None) {
                        for m in d.messages.iter().filter(|m| m.status.is_active()) {
                            if let Some(v) = m.sender.as_vendor() {
                                found.push((m.msg_id, rid.clone(), v));
                            }
                        }
                    }
                }
                Ok(found)
            },
            |wb, res, _| {
                if let Ok(found) = res {
                    for (mid, rid, v) in found {
                        wb.active.insert(mid, (rid, v));
                    }
                }
            },
        );
    }

    /// After a lagged event stream: reload what is on screen.
    fn resync(&mut self, cx: &mut Context<Self>) {
        self.reload_rooms(cx);
        self.active.clear();
        self.auto.clear();
        self.arbiter_routing.clear();
        self.last_arbiter_note.clear();
        self.live_buffers.clear();
        self.pending_deltas.clear();
        self.stopping_rooms.clear();
        self.stopping_msgs.clear();
        self.workspace_health = None;
        self.health_busy.clear();
        self.abort_op_confirm = false;
        self.room_skills.clear();
        for seq in self.skills_req_seq.values_mut() {
            *seq = seq.wrapping_add(1);
        }
        self.skills_in_flight.clear();
        // Events may have been missed: resync both quota pauses and auto-relay cap pauses from engine.
        self.quota_paused = Self::engine(cx).quota_pauses();
        self.auto_relay_cap_paused = Self::engine(cx).auto_relay_cap_pauses();
        self.seed_active(cx);
        if let Some(id) = self.room.as_ref().map(|r| r.room.room_id.clone()) {
            self.load_room_skills(id.clone(), true, cx);
            self.load_room(id, false, cx);
        }
    }

    /// 120ms debounced async FTS5 search so typing in Ctrl+K never stalls the UI thread.
    pub(crate) fn schedule_search_hits(&mut self, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let q = self.search.read(cx).text().trim().to_string();
        if q.is_empty() {
            self.search_task = None;
            self.search_hits.clear();
            return;
        }
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            let _ = this.update(cx, |wb, cx| {
                if wb.search_seq != seq {
                    return;
                }
                let req = RoomSearchRequest {
                    query: q,
                    room_id: None,
                    include_archived: true,
                    limit: Some(12),
                };
                wb.run_blocking(
                    cx,
                    move |eng| eng.search_room_messages(req),
                    move |wb, res, _| {
                        if wb.search_seq != seq {
                            return;
                        }
                        if let Ok(r) = res {
                            wb.search_hits = r.hits;
                        }
                    },
                );
            });
        }));
    }

    pub(crate) fn is_room_pinned(&self, room_id: &str) -> bool {
        self.prefs.pinned_rooms.iter().any(|id| id == room_id)
    }

    pub(crate) fn toggle_pin_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        toggle_pinned_id(&mut self.prefs.pinned_rooms, &room_id);
        self.save_prefs_async(cx);
        cx.notify();
    }

    fn attach_list_scroll_handler(&self, list: &ListState, cx: &Context<Self>) {
        let weak = cx.weak_entity();
        list.set_scroll_handler(move |ev, _window, cx| {
            let at_bottom = ev.is_following_tail || !ev.is_scrolled;
            let _ = weak.update(cx, |wb, cx| {
                if at_bottom {
                    if let Some(rv) = wb.room.as_mut() {
                        rv.unread_below = 0;
                    }
                }
                cx.notify();
            });
        });
    }

    pub(crate) fn current_room_id(&self) -> Option<&str> {
        self.room.as_ref().map(|r| r.room.room_id.as_str())
    }

    fn save_current_room_draft(&mut self, prev: &str, cx: &mut Context<Self>) {
        let text = self
            .abandon_pending_edit_for_room(prev, cx)
            .unwrap_or_else(|| self.composer.read(cx).text().to_string());
        let attached: Vec<String> = std::mem::take(&mut self.attach_files)
            .into_iter()
            .filter(|f| text.contains(f.as_str()))
            .collect();
        if text.trim().is_empty() {
            self.drafts.remove(prev);
        } else {
            self.drafts.insert(prev.to_string(), text);
        }
        if attached.is_empty() {
            self.draft_attach_files.remove(prev);
        } else {
            self.draft_attach_files.insert(prev.to_string(), attached);
        }
    }

    pub(crate) fn open_room(&mut self, id: String, cx: &mut Context<Self>) {
        self.unread_rooms.remove(&id);
        if self.unread_rooms.is_empty() {
            crate::desktop::update_tray_tooltip(cx, "Parley Workbench");
        }
        if self.current_room_id() == Some(id.as_str()) {
            // Cancel any superseded in-flight switch to another room so it cannot hijack this room.
            if self.loading_room_id.is_some() {
                self.room_load_seq = self.room_load_seq.wrapping_add(1);
                self.loading_room_id = None;
            }
            self.pending_focus = true;
            if self.room.as_ref().map(|rv| rv.has_newer).unwrap_or(false) {
                self.load_room(id, false, cx);
            } else {
                cx.notify();
            }
            return;
        }
        let prev = self.composer_key();
        self.save_current_room_draft(&prev, cx);
        if let Some(pe) = self.pending_edit.take() {
            self.discard_staged_images(pe.saved_images, cx);
        }
        self.renaming_room = None;
        self.chat_selection.clear();
        self.image_preview = None;
        self.pending_clear_image_cache = true;
        self.pending_focus = true;
        self.load_room(id, true, cx);
    }

    /// (Re)load a room's live tail off the UI thread. `fresh` resets per-room UI state.
    pub(crate) fn load_room(&mut self, id: String, fresh: bool, cx: &mut Context<Self>) {
        self.room_load_seq = self.room_load_seq.wrapping_add(1);
        let seq = self.room_load_seq;
        self.loading_room_id = Some(id.clone());
        let id_fetch = id.clone();
        self.run_blocking(
            cx,
            move |eng| eng.get_room_detail(&id_fetch, PAGE, None),
            move |wb, res, cx| {
                if wb.room_load_seq != seq {
                    return;
                }
                wb.loading_room_id = None;
                match res {
                    Ok(d) => wb.show_room(d, fresh, cx),
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
    }

    /// Put a loaded (or just created) room on the stage at its live tail.
    pub(crate) fn show_room(&mut self, d: RoomDetail, fresh: bool, cx: &mut Context<Self>) {
        let id = d.room.room_id.clone();
        let sticky = d.room.write_lock_sticky && !d.room.repo_path.is_empty();
        let hydrated = self.hydrate_messages(d.messages);
        let (msgs, active_runs) = RoomView::split_hydrated(hydrated);
        for m in &active_runs {
            if let Some(v) = m.vendor() {
                self.active.entry(m.rec.msg_id).or_insert_with(|| (id.clone(), v));
            }
        }
        let committed_n = msgs.len();
        let list = ListState::new(RoomView::list_len(committed_n), ListAlignment::Bottom, px(1600.));
        list.set_follow_mode(FollowMode::Tail);
        self.attach_list_scroll_handler(&list, cx);
        self.room = Some(RoomView {
            room: d.room,
            members: d.members,
            msgs,
            active_runs,
            has_more: committed_n >= PAGE,
            has_newer: false,
            loading_more: false,
            unread_below: 0,
            list,
        });
        self.finish_room_load(id, fresh, sticky, cx);
    }

    /// Take the open room off the stage and drop everything that belonged to it.
    pub(crate) fn leave_room(&mut self, cx: &mut Context<Self>) {
        self.room = None;
        self.drawer = None;
        self.file_drawer = None;
        self.agent_panel = None;
        self.clear_transient_popovers();
        self.previews.clear();
        self.confirm = None;
        self.conflict_revert_files.clear();
        self.attach_files.clear();
        self.room_drawer_confirm_action = None;
        self.esc_stop_armed = None;
        self.expanded_steps.clear();
        self.open_step_texts.clear();
        self.open_tool_groups.clear();
        self.folded_live.clear();
        motion::clear_folds();
        self.expanded_tests.clear();
        self.expanded_forks.clear();
        self.expanded_user_msgs.clear();
        self.workspace_health = None;
        self.health_busy.clear();
        self.abort_op_confirm = false;
        self.chat_selection.clear();
        self.image_preview = None;
        self.pending_clear_image_cache = true;
        self.history_idx = None;
        self.composer.update(cx, |t, _| t.set_history_active(false));
    }

    /// Fill the composer with the draft kept under `key` (a room id or the home key).
    pub(crate) fn restore_draft(&mut self, key: &str, cx: &mut Context<Self>) {
        let draft = self.drafts.remove(key).unwrap_or_default();
        self.applying_history = true;
        self.composer.update(cx, |t, cx| {
            t.set_text(draft, cx);
            t.set_history_active(false);
        });
        self.applying_history = false;
        self.history_idx = None;
        self.close_mention(cx);
        self.mention_dismissed_pos = None;
        self.attach_files = self.draft_attach_files.remove(key).unwrap_or_default();
    }

    fn hydrate_messages(&self, records: Vec<RoomMessageRecord>) -> Vec<ChatMsg> {
        records
            .into_iter()
            .map(|rec| {
                let id = rec.msg_id;
                let active = rec.status.is_active();
                let mut m = ChatMsg::new(rec);
                if active {
                    m.started_at = self.streaming_started_at.get(&id).copied();
                    if let Some((_, buf)) = self.live_buffers.get(&id) {
                        if !buf.is_empty() {
                            m.live = buf.clone();
                            m.shown.set(m.live.len());
                            m.rec.status = RoomMessageStatus::Streaming;
                            m.touch();
                        }
                    }
                }
                m
            })
            .collect()
    }

    fn finish_room_load(&mut self, id: String, fresh: bool, _sticky: bool, cx: &mut Context<Self>) {
        if fresh {
            self.notice = None;
            self.pending_edit = None;
            self.renaming_room = None;
            self.restore_draft(&id, cx);
            self.allow_write = true;
            self.room_drawer_confirm_action = None;
            self.esc_stop_armed = None;
            self.copied_key = None;
            self.copy_timer_task = None;
            self.drawer = None;
            self.file_drawer = None;
            self.agent_panel = None;
            self.clear_transient_popovers();
            self.previews.clear();
            self.confirm = None;
            self.conflict_revert_files.clear();
            self.expanded_steps.clear();
            self.open_step_texts.clear();
            self.expanded_tests.clear();
            self.expanded_forks.clear();
            self.expanded_user_msgs.clear();
            self.choice_selections.clear();
            self.choice_submitted.clear();
            self.choice_dismissed.clear();
            self.workspace_health = None;
            self.health_busy.clear();
            self.abort_op_confirm = false;
            self.chat_selection.clear();
            self.image_preview = None;
            self.prefs.last_room = Some(id.clone());
            self.save_prefs_async(cx);
            self.refresh_repo_dirty(cx);
            self.load_room_skills(id, false, cx);
        } else {
            self.abort_op_confirm = false;
            if self.workspace_health.as_ref().map(|h| h.room_id.as_str()) != Some(id.as_str()) {
                self.workspace_health = None;
                self.health_busy.clear();
            }
        }
        self.refresh_workspace_health(cx);
        self.update_placeholder(cx);
        if self.terminal_open {
            self.sync_claude_pty_previews(cx);
        }
    }

    /// Jump directly to a specific message ID (used by `Ctrl+K` search hits).
    pub(crate) fn jump_to_message_deferred(&mut self, room_id: String, msg_id: i64, cx: &mut Context<Self>) {
        self.unread_rooms.remove(&room_id);
        if self.unread_rooms.is_empty() {
            crate::desktop::update_tray_tooltip(cx, "Parley Workbench");
        }
        // Fast path: message is already loaded in the open room.
        if self.current_room_id() == Some(room_id.as_str()) {
            if let Some(ix) = self.room.as_ref().and_then(|rv| rv.index_of(msg_id)) {
                if let Some(rv) = self.room.as_ref() {
                    if rv.has_newer {
                        rv.list.set_follow_mode(FollowMode::Normal);
                    } else {
                        rv.list.pause_following_tail();
                    }
                    rv.list.scroll_to_reveal_item(ix + 1);
                }
                self.highlight_msg(msg_id, cx);
                return;
            }
        }

        let switching = self.current_room_id() != Some(room_id.as_str());
        if switching {
            let prev = self.composer_key();
            self.save_current_room_draft(&prev, cx);
            if let Some(pe) = self.pending_edit.take() {
                self.discard_staged_images(pe.saved_images, cx);
            }
            self.chat_selection.clear();
            self.image_preview = None;
            self.pending_clear_image_cache = true;
        }
        self.room_load_seq = self.room_load_seq.wrapping_add(1);
        let seq = self.room_load_seq;
        self.loading_room_id = Some(room_id.clone());
        let rid_fetch = room_id.clone();
        self.run_blocking(
            cx,
            move |eng| {
                let detail = eng.get_room_detail(&rid_fetch, 1, None)?;
                let win = eng.get_room_messages_around(&rid_fetch, msg_id, 40, 400)?;
                Ok((detail.room, detail.members, win))
            },
            move |wb, res, cx| {
                if wb.room_load_seq != seq {
                    return;
                }
                wb.loading_room_id = None;
                match res {
                    Ok((room, members, win)) => {
                        let sticky = room.write_lock_sticky && !room.repo_path.is_empty();
                        let hydrated = wb.hydrate_messages(win.messages);
                        let (msgs, active_runs) = RoomView::split_hydrated(hydrated);
                        for m in &active_runs {
                            if let Some(v) = m.vendor() {
                                wb.active.entry(m.rec.msg_id).or_insert_with(|| (room_id.clone(), v));
                            }
                        }
                        let n = msgs.len();
                        let list = if win.has_newer {
                            let l = ListState::new(RoomView::list_len(n), ListAlignment::Top, px(1600.));
                            l.set_follow_mode(FollowMode::Normal);
                            l
                        } else {
                            let l = ListState::new(RoomView::list_len(n), ListAlignment::Bottom, px(1600.));
                            l.set_follow_mode(FollowMode::Tail);
                            l
                        };
                        let target_ix = msgs.iter().rposition(|m| m.rec.msg_id == msg_id);
                        if let Some(ix) = target_ix {
                            if !win.has_newer {
                                list.pause_following_tail();
                            }
                            list.scroll_to(ListOffset {
                                item_ix: ix + 1,
                                offset_in_item: px(0.),
                            });
                        }
                        wb.attach_list_scroll_handler(&list, cx);
                        wb.room = Some(RoomView {
                            room,
                            members,
                            msgs,
                            active_runs,
                            has_more: win.has_older,
                            has_newer: win.has_newer,
                            loading_more: false,
                            unread_below: 0,
                            list,
                        });
                        wb.finish_room_load(room_id, switching, sticky, cx);
                        wb.highlight_msg(msg_id, cx);
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
    }

    pub(crate) fn jump_to_msg_in_room(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        if let Some(rv) = self.room.as_ref() {
            if let Some(ix) = rv.index_of(msg_id) {
                if rv.has_newer {
                    rv.list.set_follow_mode(FollowMode::Normal);
                } else {
                    rv.list.pause_following_tail();
                }
                rv.list.scroll_to_reveal_item(ix + 1);
                self.highlight_msg(msg_id, cx);
                return;
            }
        }
        if let Some(rid) = self.current_room_id().map(str::to_string) {
            self.jump_to_message_deferred(rid, msg_id, cx);
        }
    }

    pub(crate) fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_mut() else { return };
        if rv.has_newer {
            let rid = rv.room.room_id.clone();
            self.load_room(rid, false, cx);
        } else {
            rv.follow_tail();
            cx.notify();
        }
    }

    pub(crate) fn load_earlier(&mut self, cx: &mut Context<Self>) {
        let seq = self.room_load_seq;
        let Some(rv) = self.room.as_mut() else { return };
        let Some((first_id, first_key)) = rv
            .msgs
            .first()
            .map(|m| (m.rec.msg_id, committed_order_key(&m.rec)))
        else {
            return;
        };
        if rv.loading_more {
            return;
        }
        rv.loading_more = true;
        let id = rv.room.room_id.clone();
        let id_check = id.clone();
        self.run_blocking(
            cx,
            move |eng| eng.get_room_detail(&id, PAGE, Some(first_id)),
            move |wb, res, _| {
                if wb.room_load_seq != seq {
                    return;
                }
                match res {
                    Ok(d) => {
                        let Some(rv) = wb.room.as_mut().filter(|r| {
                            r.room.room_id == id_check
                                && r.msgs.first().map(|m| m.rec.msg_id) == Some(first_id)
                        }) else {
                            return;
                        };
                        let mut older: Vec<ChatMsg> = d
                            .messages
                            .into_iter()
                            .filter(|m| !is_active_dock_record(m) && committed_order_key(m) < first_key)
                            .map(ChatMsg::new)
                            .collect();
                        older.sort_by_key(|m| committed_order_key(&m.rec));
                        let k = older.len();
                        rv.has_more = k >= PAGE;
                        rv.loading_more = false;
                        rv.msgs.splice(0..0, older);
                        rv.list.splice(1..1, k);
                        rv.list.remeasure_items(0..1);
                    }
                    Err(e) => {
                        if let Some(rv) = wb.room.as_mut().filter(|r| r.room.room_id == id_check) {
                            rv.loading_more = false;
                        }
                        wb.notify_user(Tone::Danger, e);
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn update_placeholder(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let text = match &self.room {
            None => l.t(
                "要做什么，或者想问什么",
                "What to do, or what you want to know",
            ),
            Some(rv) if rv.room.archived => l.t("这个群已归档，恢复后才能发消息", "This room is archived; restore it to send messages"),
            Some(rv) if rv.is_bound() => l.t("接着问，或者 @ 某一位、某个文件", "Ask on, or @ a member or file"),
            Some(_) => l.t("接着问，或者 @ 某一位", "Ask on, or @ one member"),
        };
        self.composer.update(cx, |t, cx| t.set_placeholder(text, cx));
    }

    /// Switch between 素白 and 米白; applies at once.
    pub(crate) fn set_theme(&mut self, kind: theme::ThemeKind, cx: &mut Context<Self>) {
        theme::set(kind);
        self.prefs.theme = kind;
        self.save_prefs_async(cx);
        if let Some(rv) = &self.room {
            rv.list.remeasure();
        }
        cx.refresh_windows();
    }

    pub(crate) fn set_font(&mut self, kind: fonts::FontKind, cx: &mut Context<Self>) {
        fonts::set(kind, cx);
        self.prefs.font = kind;
        self.save_prefs_async(cx);
        if let Some(rv) = &self.room {
            rv.list.remeasure();
        }
        cx.refresh_windows();
    }

    pub(crate) fn set_motion(&mut self, on: bool, cx: &mut Context<Self>) {
        self.prefs.motion = on;
        self.save_prefs_async(cx);
        cx.set_reduce_motion(!(on && motion::system_allows_motion()));
        cx.refresh_windows();
    }

    pub(crate) fn set_lang(&mut self, lang: Lang, cx: &mut Context<Self>) {
        self.lang = lang;
        self.prefs.lang = lang;
        self.save_prefs_async(cx);
        crate::desktop::set_tray_lang(cx, lang == Lang::Zh);
        self.terminals.update(cx, |t, cx| t.set_lang(lang, cx));
        self.settings.hotkey.update(cx, |t, cx| {
            t.set_placeholder(lang.t("例如 Ctrl+Alt+P；留空表示不绑定", "e.g. Ctrl+Alt+P; leave empty to unbind"), cx)
        });
        self.search.update(cx, |t, cx| t.set_placeholder(search_placeholder(lang), cx));
        self.update_placeholder(cx);
        if let Some(rv) = &self.room {
            rv.list.remeasure();
        }
        if self.terminal_open {
            self.sync_claude_pty_previews(cx);
        }
        cx.notify();
    }

    // --- live events ---

    fn on_event(&mut self, ev: ParleyEvent, cx: &mut Context<Self>) {
        let kind = ev.event_type.as_str();
        // `claude.quota` (account-wide, also from jobs / compactions) is handled with the room
        // quota events.
        if kind.starts_with("room.") || kind == "claude.quota" {
            self.on_room_event(kind, &ev.payload, cx);
            return;
        }
        match kind {
            "job.log_line" => {}
            "models.updated" => {
                if let (Some(vendor_key), Some(cat)) = (
                    ev.payload.get("vendor").and_then(Value::as_str),
                    ev.payload
                        .get("catalog")
                        .cloned()
                        .and_then(|c| serde_json::from_value::<VendorModelCatalog>(c).ok()),
                ) {
                    if merge_vendor_catalog_if_fresher(&mut self.model_catalog, vendor_key, cat) {
                        cx.notify();
                    }
                }
            }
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
            "settings.updated" => {
                if self.terminal_open {
                    self.sync_claude_pty_previews(cx);
                }
                self.load_usage_local(false, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn flush_pending_deltas(&mut self, cx: &mut Context<Self>) {
        self.delta_flush_scheduled = false;
        if self.pending_deltas.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.pending_deltas);
        let cur_rid = self.current_room_id().map(str::to_string);
        let mut changed = false;
        if let (Some(rid), Some(rv)) = (cur_rid, self.room.as_mut()) {
            let mut active_reordered = false;
            for (id, (ev_rid, chunk)) in batch {
                if ev_rid != rid || chunk.is_empty() {
                    continue;
                }
                if let Some(aix) = rv.active_index_of(id) {
                    let m = &mut rv.active_runs[aix];
                    if m.rec.status.is_active() {
                        let was_queued = m.rec.status == RoomMessageStatus::Queued;
                        m.live.push_str(&chunk);
                        m.rec.status = RoomMessageStatus::Streaming;
                        let started = *self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                        m.started_at.get_or_insert(started);
                        m.touch();
                        if was_queued {
                            active_reordered = true;
                        }
                        changed = true;
                    }
                } else if let Some(ix) = rv.index_of(id) {
                    let m = &mut rv.msgs[ix];
                    if m.rec.status.is_active() {
                        m.live.push_str(&chunk);
                        m.rec.status = RoomMessageStatus::Streaming;
                        let started = *self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                        m.started_at.get_or_insert(started);
                        m.touch();
                        rv.remeasure(ix);
                        changed = true;
                    }
                }
            }
            if active_reordered {
                rv.sort_active_runs();
            }
        }
        if changed {
            cx.notify();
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
                let reset = p.get("reset").and_then(Value::as_bool).unwrap_or(false);
                let delta = p.get("text_delta").and_then(Value::as_str).unwrap_or("");
                if reset {
                    self.live_buffers.remove(&id);
                    self.pending_deltas.remove(&id);
                    if here {
                        if let Some(rv) = self.room.as_mut() {
                            if let Some(aix) = rv.active_index_of(id) {
                                rv.active_runs[aix].reset_live();
                            } else if let Some(ix) = rv.index_of(id) {
                                rv.msgs[ix].reset_live();
                                rv.remeasure(ix);
                            }
                        }
                    }
                    if delta.is_empty() {
                        if here {
                            cx.notify();
                        }
                        return;
                    }
                }
                if delta.is_empty() {
                    return;
                }
                if !room_id.is_empty() {
                    self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                    let entry = self
                        .live_buffers
                        .entry(id)
                        .or_insert_with(|| (room_id.clone(), String::new()));
                    if entry.1.len() < 2 * 1024 * 1024 {
                        entry.1.push_str(delta);
                    }
                }
                if here {
                    let entry = self
                        .pending_deltas
                        .entry(id)
                        .or_insert_with(|| (room_id.clone(), String::new()));
                    entry.1.push_str(delta);
                    if !self.delta_flush_scheduled {
                        self.delta_flush_scheduled = true;
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(Duration::from_millis(40)).await;
                            let _ = this.update(cx, |wb, cx| wb.flush_pending_deltas(cx));
                        })
                        .detach();
                    }
                }
                return;
            }
            "room.message.status" => {
                let (Some(id), true) = (msg_id, here) else { return };
                let status = p.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "streaming" {
                    if let Some(rv) = self.room.as_mut() {
                        if let Some(aix) = rv.active_index_of(id) {
                            let m = &mut rv.active_runs[aix];
                            if m.rec.status == RoomMessageStatus::Queued {
                                m.rec.status = RoomMessageStatus::Streaming;
                                m.rec.steps.retain(|s| !chat::is_waiting_queue_step(s));
                                let started = *self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                                m.started_at.get_or_insert(started);
                                rv.sort_active_runs();
                            }
                        } else if let Some(ix) = rv.index_of(id) {
                            let m = &mut rv.msgs[ix];
                            if m.rec.status == RoomMessageStatus::Queued {
                                m.rec.status = RoomMessageStatus::Streaming;
                                m.rec.steps.retain(|s| !chat::is_waiting_queue_step(s));
                                let started = *self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                                m.started_at.get_or_insert(started);
                                rv.remeasure(ix);
                            }
                        }
                    }
                    if self.terminal_open {
                        self.sync_claude_pty_previews(cx);
                    }
                }
            }
            "room.message.step" => {
                let (Some(id), true) = (msg_id, here) else { return };
                let Some(step) = p.get("step").cloned().and_then(|s| serde_json::from_value::<RoomStepRecord>(s).ok()) else { return };
                if self.agent_panel.as_ref().is_some_and(|a| a.step_id == step.id) {
                    self.reload_agent_panel(cx);
                }
                if let Some(rv) = self.room.as_mut() {
                    if let Some(aix) = rv.active_index_of(id) {
                        let m = &mut rv.active_runs[aix];
                        let is_waiting = chat::is_waiting_queue_step(&step);
                        if let Some(existing) = m.rec.steps.iter_mut().find(|s| s.id == step.id) {
                            *existing = step;
                        } else {
                            m.rec.steps.push(step);
                        }
                        let mut reordered = false;
                        if is_waiting && m.live.is_empty() && m.rec.status.is_active() {
                            if m.rec.status != RoomMessageStatus::Queued {
                                m.rec.status = RoomMessageStatus::Queued;
                                m.started_at = None;
                                self.streaming_started_at.remove(&id);
                                reordered = true;
                            }
                        } else if m.rec.status == RoomMessageStatus::Queued && !is_waiting {
                            m.rec.status = RoomMessageStatus::Streaming;
                            let started = *self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                            m.started_at.get_or_insert(started);
                            reordered = true;
                        }
                        if reordered {
                            rv.sort_active_runs();
                        }
                    } else if let Some(ix) = rv.index_of(id) {
                        let m = &mut rv.msgs[ix];
                        let is_waiting = chat::is_waiting_queue_step(&step);
                        if let Some(existing) = m.rec.steps.iter_mut().find(|s| s.id == step.id) {
                            *existing = step;
                        } else {
                            m.rec.steps.push(step);
                        }
                        if is_waiting && m.live.is_empty() && m.rec.status.is_active() {
                            m.rec.status = RoomMessageStatus::Queued;
                            m.started_at = None;
                            self.streaming_started_at.remove(&id);
                        } else if m.rec.status == RoomMessageStatus::Queued && !is_waiting {
                            m.rec.status = RoomMessageStatus::Streaming;
                            let started = *self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                            m.started_at.get_or_insert(started);
                        }
                        rv.remeasure(ix);
                    }
                }
                if self.terminal_open {
                    self.sync_claude_pty_previews(cx);
                }
            }
            "room.message.created" | "room.message.finished" | "room.message.updated" => {
                let Some(rec) = p.get("message").cloned().and_then(|m| serde_json::from_value::<RoomMessageRecord>(m).ok()) else { return };
                if kind == "room.message.created" && rec.sender == RoomSender::User {
                    self.auto.remove(&room_id);
                    self.last_arbiter_note.remove(&room_id);
                    clear_arbiter_check(&mut self.arbiter_routing, &room_id);
                }
                if kind == "room.message.created"
                    && (rec.sender == RoomSender::User
                        || rec
                            .attachment
                            .as_ref()
                            .is_some_and(|a| a.kind == "context_clear" || a.kind == "context_compact"))
                {
                    self.auto_relay_cap_paused.remove(&room_id);
                }
                let id = rec.msg_id;
                match (rec.status.is_active(), rec.sender.as_vendor()) {
                    (true, Some(v)) => {
                        self.active.insert(id, (room_id.clone(), v));
                        if rec.status == RoomMessageStatus::Streaming {
                            self.streaming_started_at.entry(id).or_insert_with(Instant::now);
                        }
                    }
                    _ => {
                        self.active.remove(&id);
                        self.live_buffers.remove(&id);
                        self.pending_deltas.remove(&id);
                        self.stopping_msgs.remove(&id);
                        self.streaming_started_at.remove(&id);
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
                        // Don't stitch brand-new messages onto a disconnected historical search window.
                        if !rv.has_newer || rv.contains_msg(id) {
                            let was_committed = rv.index_of(id).is_some();
                            let will_commit = !is_active_dock_record(&rec);
                            let is_non_user = rec.sender != RoomSender::User;
                            let scrolled_away = rv.is_scrolled_away_from_tail();
                            rv.upsert(rec);
                            if will_commit && !was_committed && is_non_user && scrolled_away {
                                rv.unread_below = rv.unread_below.saturating_add(1);
                            }
                            if let Some(started) = self.streaming_started_at.get(&id).copied() {
                                if let Some(aix) = rv.active_index_of(id) {
                                    rv.active_runs[aix].started_at.get_or_insert(started);
                                    rv.sort_active_runs();
                                }
                            }
                        }
                    }
                    // Remeasure any pending interactive choice cards so their active-peer notice
                    // updates cleanly when a sibling starts or finishes a turn.
                    let pending_ids: Vec<i64> = self
                        .pending_choice_cards()
                        .into_iter()
                        .map(|(mid, _, _)| mid)
                        .collect();
                    for mid in pending_ids {
                        if mid != id {
                            self.remeasure_msg(mid);
                        }
                    }
                }
                if kind != "room.message.updated" {
                    self.reload_rooms(cx);
                    if self.terminal_open {
                        self.sync_claude_pty_previews(cx);
                    }
                }
                if kind == "room.message.finished" {
                    if !self.active.values().any(|(r, _)| r == &room_id)
                        && !self.is_room_arbiter_routing(&room_id)
                    {
                        self.last_arbiter_note.remove(&room_id);
                    }
                    self.reload_jobs(cx);
                    match finished_vendor {
                        Some(Vendor::Claude) => {
                            // Zero-network local cache read: surfaces official statusLine /
                            // turn telemetry immediately without blocking behind 30s `agy usage`.
                            self.load_usage_local(false, cx);
                            // One coalesced follow-up catches late statusLine writes after Stop.
                            self.schedule_claude_usage_followup(cx);
                        }
                        Some(Vendor::Codex) => {
                            // Bypass Codex's 5s local TTL so first-turn session-log quota surfaces immediately.
                            self.load_usage_local(true, cx);
                        }
                        _ => {}
                    }
                    if here {
                        self.refresh_repo_dirty(cx);
                        self.refresh_workspace_health(cx);
                    }
                    if let Some(v) = finished_vendor {
                        let unfocused = cx.active_window().is_none();
                        if !here {
                            let kind = if finished_status == RoomMessageStatus::Error {
                                UnreadKind::Error
                            } else {
                                UnreadKind::Normal
                            };
                            let entry = self.unread_rooms.entry(room_id.clone()).or_insert(kind);
                            if kind == UnreadKind::Error {
                                *entry = UnreadKind::Error;
                            }
                        }
                        if (!here || unfocused) && Self::engine(cx).settings().notify_on_complete {
                            // Privacy rule: notification & tooltip NEVER contain prompt, message body,
                            // code, or room title (auto-titled rooms derive their title from the first
                            // user message, which could otherwise appear in Win11 Action Center / lock screen).
                            let summary = format_completion_notification(v, finished_status, self.lang);
                            crate::desktop::update_tray_tooltip(cx, &format!("Parley · {summary}"));
                            if unfocused {
                                crate::desktop::show_notification(
                                    cx,
                                    "Parley",
                                    &summary,
                                    Some(room_id.clone()),
                                );
                            }
                        }
                    }
                }
            }
            "room.messages.deleted" => {
                self.auto.remove(&room_id);
                self.auto_relay_cap_paused.remove(&room_id);
                self.last_arbiter_note.remove(&room_id);
                clear_arbiter_check(&mut self.arbiter_routing, &room_id);
                let ids: Vec<i64> = p
                    .get("deleted_msg_ids")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                for id in &ids {
                    self.active.remove(id);
                    self.live_buffers.remove(id);
                    self.pending_deltas.remove(id);
                    self.stopping_msgs.remove(id);
                    self.streaming_started_at.remove(id);
                    self.previews.remove(id);
                    self.expanded_steps.remove(id);
                    self.open_tool_groups.retain(|(m, _)| m != id);
                    self.expanded_tests.remove(id);
                    self.expanded_forks.remove(id);
                    self.expanded_user_msgs.remove(id);
                    self.choice_selections.retain(|(m, _), _| m != id);
                    self.choice_submitted.remove(id);
                    self.choice_dismissed.remove(id);
                    self.conflict_revert_files.remove(id);
                    self.busy.retain(|(m, _)| m != id);
                    if self.confirm.map(|(m, _)| m) == Some(*id) {
                        self.confirm = None;
                    }
                    if self.drawer.as_ref().map(|d| d.msg_id) == Some(*id) {
                        self.drawer = None;
                    }
                    if self
                        .pending_edit
                        .as_ref()
                        .is_some_and(|pe| pe.room_id == room_id && pe.msg_id == *id)
                    {
                        let _ = self.abandon_pending_edit_for_room(&room_id, cx);
                    }
                }
                self.chat_selection.clear_if_msg_in(&ids);
                if self
                    .image_preview
                    .as_ref()
                    .is_some_and(|pv| pv.items.iter().any(|it| it.msg_id.is_some_and(|mid| ids.contains(&mid))))
                {
                    self.image_preview = None;
                }
                if here {
                    let room_data_dir = Self::engine(cx).config_snapshot().room_data_dir(&room_id);
                    if let Some(rv) = self.room.as_mut() {
                        for m in &rv.msgs {
                            if ids.contains(&m.rec.msg_id) {
                                for att in &m.rec.images {
                                    if let Some(p) = parley_core::expected_room_image_path(&room_data_dir, att) {
                                        self.pending_evict_images.push(p);
                                    }
                                }
                            }
                        }
                        rv.remove_msg_ids(&ids);
                        if let Some(room) = p
                            .get("room")
                            .cloned()
                            .and_then(|r| serde_json::from_value::<RoomRecord>(r).ok())
                        {
                            rv.room = room;
                        }
                    }
                }
                self.reload_rooms(cx);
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
                        self.notify_user_auto(Tone::Neutral, msg, cx);
                    }
                }
            }
            "room.session.rolled_over" => {
                let vendor = p.get("vendor").and_then(Value::as_str).and_then(|s| s.parse::<Vendor>().ok());
                let cache_expired = p.get("reason").and_then(Value::as_str) == Some("cache_expired");
                if here {
                    self.refresh_room_members(&room_id, cx);
                    if let Some(v) = vendor {
                        let msg = match (self.lang, cache_expired) {
                            (Lang::Zh, true) => format!("{} 闲置超过 1 小时，缓存已过期；这轮换新会话并带上群聊摘要，避免重写整个上下文。", format::member_name(v)),
                            (Lang::En, true) => format!("{} sat idle over an hour and its cache expired; this turn starts a fresh session with a room summary instead of rewriting the whole context.", format::member_name(v)),
                            (Lang::Zh, false) => format!("{} 上下文接近上限，已平滑续接到新会话。", format::member_name(v)),
                            (Lang::En, false) => format!("{} reached its context threshold; rolled over seamlessly to a fresh session.", format::member_name(v)),
                        };
                        self.notify_user_auto(Tone::Neutral, msg, cx);
                    }
                }
            }
            "room.arbiter.decision" => {
                if !room_id.is_empty() {
                    let user_msg_id = p.get("user_msg_id").and_then(Value::as_i64);
                    let trigger_msg_id = p.get("trigger_msg_id").and_then(Value::as_i64);
                    let round = p.get("round").and_then(Value::as_u64).map(|r| r as u8);
                    let note = parse_arbiter_decision_note(p);
                    let active_transition = matches!(
                        note.phase.as_str(),
                        "routing"
                            | "routing_cancelled"
                            | "entry"
                            | "stop_loss_checking"
                            | "stop_loss_cancelled"
                            | "stop_loss"
                            | "handoff_checking"
                            | "handoff_cancelled"
                            | "handoff"
                    );
                    let room_has_active_msgs = self.active.values().any(|(r, _)| r == &room_id);
                    apply_arbiter_decision_event(
                        &mut self.arbiter_routing,
                        &mut self.last_arbiter_note,
                        &mut self.auto,
                        &room_id,
                        user_msg_id,
                        trigger_msg_id,
                        round,
                        room_has_active_msgs,
                        note,
                    );
                    if here || active_transition {
                        cx.notify();
                    }
                }
            }
            "room.auto_chat.state" => {
                let active = p.get("active").and_then(Value::as_bool).unwrap_or(false);
                if active {
                    let st = parse_auto_state_payload(p);
                    // `quota_paused` stays: other members may relay on after Claude was skipped,
                    // and the skipped Claude turn still needs the user's "继续".
                    self.auto.insert(room_id, st);
                } else {
                    let paused_reason = p.get("paused_reason").and_then(Value::as_str);
                    if paused_reason == Some("claude_quota") {
                        self.auto_relay_cap_paused.remove(&room_id);
                        let engine_pause = Self::engine(cx).quota_pauses().remove(&room_id);
                        sync_quota_pause_from_engine(
                            &mut self.quota_paused,
                            &room_id,
                            engine_pause,
                        );
                    } else if paused_reason == Some("claude_auto_relay_cap") {
                        let engine_pause =
                            Self::engine(cx).auto_relay_cap_pauses().remove(&room_id);
                        sync_auto_relay_cap_from_engine(
                            &mut self.auto_relay_cap_paused,
                            &room_id,
                            engine_pause,
                        );
                    } else if !Self::engine(cx)
                        .auto_relay_cap_pauses()
                        .contains_key(&room_id)
                    {
                        self.auto_relay_cap_paused.remove(&room_id);
                    }
                    self.auto.remove(&room_id);
                    clear_arbiter_check(&mut self.arbiter_routing, &room_id);
                    if !self.active.values().any(|(r, _)| r == &room_id)
                        && !self.is_room_arbiter_routing(&room_id)
                    {
                        self.last_arbiter_note.remove(&room_id);
                    }
                }
            }
            "room.claude_quota" | "claude.quota" => {
                // The quota is account-wide: a reading under the brake (or none: API key) ends
                // every pause. A reading at / over it only refreshes pauses of the same window,
                // so pauses from an earlier window never come back to life.
                let cleared = p.get("cleared").and_then(Value::as_bool).unwrap_or(false);
                let end = p.get("five_hour_end").and_then(Value::as_f64).unwrap_or(0.0);
                let resets = p.get("resets_at").and_then(Value::as_u64).unwrap_or(0);
                let now = chrono::Utc::now().timestamp().max(0) as u64;
                apply_claude_quota_event_to_pauses(
                    &mut self.quota_paused,
                    &mut self.auto_relay_cap_paused,
                    cleared,
                    end,
                    resets,
                    now,
                );
                self.load_usage_local(false, cx);
            }
            "room.quota_pause.cleared" => {
                self.quota_paused.remove(&room_id);
                self.auto_relay_cap_paused.remove(&room_id);
            }
            "room.auto_relay_cap.cleared" => {
                self.auto_relay_cap_paused.remove(&room_id);
            }
            "room.member.updated" => {
                let Some(member) = p.get("member").cloned().and_then(|m| serde_json::from_value::<RoomMemberRecord>(m).ok()) else { return };
                if member.vendor == Vendor::Claude && !member.enabled {
                    self.auto_relay_cap_paused.remove(&room_id);
                }
                let compacted = p.get("compacted").and_then(Value::as_str);
                let idle_compact = p.get("idle").and_then(Value::as_bool).unwrap_or(false);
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
                            (Lang::Zh, "native") if idle_compact => format!("{} 闲置快 1 小时，已在缓存过期前自动压缩会话（和原生 Claude Code 一样）。", format::member_name(v)),
                            (Lang::En, "native") if idle_compact => format!("{} sat idle for almost an hour; compacted its session before the cache expired (as native Claude Code does).", format::member_name(v)),
                            (Lang::Zh, "native") => format!("已原地压缩 {} 会话。", format::member_name(v)),
                            (Lang::Zh, _) => format!("已为 {} 开启新会话，下轮自动带摘要接力。", format::member_name(v)),
                            (Lang::En, "native") => format!("Compacted {} session in place.", format::member_name(v)),
                            (Lang::En, _) => format!("Rolled over {} to a fresh session with summary handoff.", format::member_name(v)),
                        };
                        self.notify_user_auto(Tone::Neutral, msg, cx);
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
                if p.get("sessions_reset").and_then(Value::as_bool) == Some(true) {
                    self.auto_relay_cap_paused.remove(&room_id);
                }
                if let Some(room) = p.get("room").cloned().and_then(|r| serde_json::from_value::<RoomRecord>(r).ok()) {
                    if room.archived {
                        self.auto_relay_cap_paused.remove(&room_id);
                    }
                    let repo_changed = self
                        .room_skills
                        .get(&room_id)
                        .is_some_and(|(_, snap)| snap.repo_path != room.repo_path)
                        || (here && self.room.as_ref().is_some_and(|rv| rv.room.repo_path != room.repo_path));
                    if repo_changed {
                        self.invalidate_room_skills(&room_id);
                    }
                    if here {
                        let mode_changed = self.room.as_ref().map(|rv| rv.room.edit_mode != room.edit_mode || rv.room.repo_path != room.repo_path).unwrap_or(false);
                        if let Some(rv) = self.room.as_mut() {
                            rv.room = room;
                        }
                        if mode_changed {
                            self.allow_write = true;
                            self.abort_op_confirm = false;
                            self.workspace_health = None;
                            self.health_busy.clear();
                            self.refresh_repo_dirty(cx);
                            self.refresh_workspace_health(cx);
                        }
                        if repo_changed {
                            self.load_room_skills(room_id.clone(), true, cx);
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
                self.pending_deltas.retain(|_, (r, _)| *r != room_id);
                self.stopping_rooms.remove(&room_id);
                self.auto.remove(&room_id);
                self.arbiter_routing.remove(&room_id);
                self.pending_arbiter_sends.remove(&room_id);
                self.last_arbiter_note.remove(&room_id);
                self.quota_paused.remove(&room_id);
                self.auto_relay_cap_paused.remove(&room_id);
                self.drafts.remove(&room_id);
                self.draft_attach_files.remove(&room_id);
                let prev_pin_len = self.prefs.pinned_rooms.len();
                self.prefs.pinned_rooms.retain(|id| id != &room_id);
                if self.prefs.pinned_rooms.len() != prev_pin_len {
                    self.save_prefs_async(cx);
                }
                self.invalidate_room_skills(&room_id);
                self.skills_req_seq.remove(&room_id);
                if let Some(staged) = self.draft_images.remove(&room_id) {
                    self.discard_staged_images(staged, cx);
                }
                if self
                    .pending_edit
                    .as_ref()
                    .is_some_and(|pe| pe.room_id == room_id)
                {
                    if let Some(pe) = self.pending_edit.take() {
                        self.discard_staged_images(pe.saved_images, cx);
                    }
                }
                self.unread_rooms.remove(&room_id);
                self.room_previews.remove(&room_id);
                if self.room_menu.as_ref().map(|m| m.room_id.as_str()) == Some(room_id.as_str()) {
                    self.room_menu = None;
                }
                if self.renaming_room.as_ref().map(|rn| rn.target.room_id()) == Some(room_id.as_str()) {
                    self.renaming_room = None;
                }
                if self.unread_rooms.is_empty() {
                    crate::desktop::update_tray_tooltip(cx, "Parley Workbench");
                }
                self.rooms.retain(|r| r.room_id != room_id);
                let loading_deleted = self.loading_room_id.as_deref() == Some(room_id.as_str());
                if here || loading_deleted {
                    self.room_load_seq = self.room_load_seq.wrapping_add(1);
                    if loading_deleted {
                        self.loading_room_id = None;
                    }
                }
                if here {
                    self.leave_room(cx);
                    self.restore_draft(HOME_KEY, cx);
                    if let Some(next) = self.rooms.iter().find(|r| !r.archived).map(|r| r.room_id.clone()) {
                        self.open_room(next, cx);
                    } else {
                        self.prefs.last_room = None;
                        self.save_prefs_async(cx);
                        self.update_placeholder(cx);
                    }
                }
                self.reload_rooms(cx);
            }
            _ => {}
        }
        cx.notify();
    }

    // --- activity ---

    pub(crate) fn replying_in(&self, room_id: &str) -> Vec<Vendor> {
        let mut out: Vec<Vendor> = Vec::new();
        // When `room_id` is open, lead with `active_runs` order (`Streaming` first, `started_at` ASC)
        // instead of hardcoded `Vendor::ALL`.
        if let Some(rv) = self.room.as_ref().filter(|rv| rv.room.room_id == room_id) {
            for m in rv.active_runs.iter().chain(rv.msgs.iter().filter(|m| m.rec.status.is_active())) {
                if let Some(v) = m.vendor() {
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
        let mut extra: Vec<(Option<Instant>, i64, Vendor)> = self
            .active
            .iter()
            .filter(|(_, (r, _))| r == room_id)
            .map(|(mid, (_, v))| (self.streaming_started_at.get(mid).copied(), *mid, *v))
            .collect();
        extra.sort_by(|a, b| match (a.0, b.0) {
            (Some(ia), Some(ib)) => ia.cmp(&ib),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.1.cmp(&b.1),
        });
        for (_, _, v) in extra {
            if !out.contains(&v) {
                out.push(v);
            }
        }
        out
    }

    pub(crate) fn vendor_busy(&self, v: Vendor) -> usize {
        self.active.values().filter(|(_, x)| *x == v).count() + self.active_jobs.iter().filter(|j| j.vendor == v).count()
    }

    // --- composer ---

    fn on_composer_event(&mut self, ev: InputEvent, cx: &mut Context<Self>) {
        match ev {
            InputEvent::Changed => {
                self.mention_dismissed_pos = None;
                self.esc_stop_armed = None;
                if !self.applying_history {
                    self.history_idx = None;
                    self.composer.update(cx, |t, _| t.set_history_active(false));
                }
                if self.suppress_mention_once {
                    self.suppress_mention_once = false;
                    self.close_mention(cx);
                } else {
                    self.update_mention(cx);
                }
                cx.notify();
            }
            InputEvent::Submit => self.send(cx),
            InputEvent::Cancel => {
                self.dismiss_top_overlay(cx);
                cx.notify();
            }
            InputEvent::NavUp | InputEvent::NavDown => {
                if let Some(m) = self.mention.as_mut() {
                    let n = m.items.len().max(1);
                    m.sel = if ev == InputEvent::NavUp { (m.sel + n - 1) % n } else { (m.sel + 1) % n };
                    let child_ix = chat::mention_list_child_index(&m.items, m.sel);
                    m.scroll.scroll_to_item(child_ix);
                }
                cx.notify();
            }
            InputEvent::Accept => {
                let sel = self.mention.as_ref().map(|m| m.sel);
                if let Some(ix) = sel {
                    self.accept_mention(ix, cx);
                }
            }
            InputEvent::HistoryUp => self.recall_history(-1, cx),
            InputEvent::HistoryDown => self.recall_history(1, cx),
            InputEvent::PasteImage(img) => self.stage_clipboard_image(img, cx),
            InputEvent::PasteImagePaths(paths) => self.stage_local_image_paths(paths, cx),
        }
    }

    fn recall_history(&mut self, dir: isize, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_ref() else { return };
        let prompts: Vec<String> = rv
            .msgs
            .iter()
            .filter(|m| m.rec.sender == RoomSender::User && !m.text().trim().is_empty())
            .map(|m| m.text().to_string())
            .collect();
        if prompts.is_empty() {
            return;
        }
        let next_idx = match (self.history_idx, dir) {
            (None, d) if d < 0 => Some(prompts.len() - 1),
            (None, _) => return,
            (Some(i), d) if d < 0 => Some(i.saturating_sub(1)),
            (Some(i), _) if i + 1 < prompts.len() => Some(i + 1),
            (Some(_), _) => None,
        };
        self.history_idx = next_idx;
        let text = next_idx.map(|i| prompts[i].clone()).unwrap_or_default();
        self.applying_history = true;
        self.suppress_mention_once = true;
        self.composer.update(cx, |t, cx| {
            t.set_text(text, cx);
            t.set_history_active(next_idx.is_some());
        });
        self.applying_history = false;
        cx.notify();
    }

    pub(crate) fn remove_attached_file(&mut self, path: &str, cx: &mut Context<Self>) {
        self.attach_files.retain(|f| f != path);
        let needles = [
            format!("@{path} "),
            format!("@{path}"),
            format!("＠{path} "),
            format!("＠{path}"),
        ];
        self.composer.update(cx, |t, cx| {
            for needle in &needles {
                while let Some(pos) = t.text().find(needle.as_str()) {
                    t.replace_range(pos..pos + needle.len(), "", cx);
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn close_mention(&mut self, cx: &mut Context<Self>) {
        self.mention = None;
        self.composer.update(cx, |t, _| t.set_capture_nav(false));
    }

    /// Invalidate cached skills for `room_id` and bump its request sequence so any in-flight
    /// scan for an older repo binding is dropped upon completion.
    pub(crate) fn invalidate_room_skills(&mut self, room_id: &str) {
        self.room_skills.remove(room_id);
        self.skills_in_flight.remove(room_id);
        self.skills_req_seq
            .entry(room_id.to_string())
            .and_modify(|s| *s = s.wrapping_add(1))
            .or_insert(1);
    }

    /// Load or stale-refresh the room's discovered skills catalog off the UI thread.
    pub(crate) fn load_room_skills(&mut self, room_id: String, force: bool, cx: &mut Context<Self>) {
        if !force {
            if let Some((loaded_at, _)) = self.room_skills.get(&room_id) {
                if loaded_at.elapsed() < Duration::from_secs(10) {
                    return;
                }
            }
            if self.skills_in_flight.contains(&room_id) {
                return;
            }
        }
        let seq = {
            let entry = self.skills_req_seq.entry(room_id.clone()).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        self.skills_in_flight.insert(room_id.clone());
        let engine = Self::engine(cx);
        let home = room_id == HOME_KEY;
        let req_room = (!home).then(|| room_id.clone());
        let req_repo = if home { self.home_repo.clone() } else { None };
        let done_room = room_id;
        self.run_async(
            cx,
            async move {
                engine
                    .list_skills(ListSkillsRequest {
                        room_id: req_room,
                        repo_path: req_repo,
                        refresh: force,
                        include_builtin: false,
                    })
                    .await
            },
            move |wb, res, cx| {
                // Drop stale results superseded by a newer `force` scan or repo invalidation.
                if wb.skills_req_seq.get(&done_room).copied() != Some(seq) {
                    return;
                }
                wb.skills_in_flight.remove(&done_room);
                if let Ok(snap) = res {
                    wb.room_skills.insert(done_room.clone(), (Instant::now(), snap));
                    // Refresh when cursor is still on a slash token (unless explicitly dismissed by Esc),
                    // even if `wb.mention` was closed while waiting for the first async skill scan.
                    if wb.composer_key() == done_room {
                        let (text, caret, has_sel) = {
                            let t = wb.composer.read(cx);
                            (t.text().to_string(), t.cursor(), t.has_selection())
                        };
                        if !has_sel {
                            if let Some((pos, _)) = slash_token(&text, caret) {
                                if wb.mention_dismissed_pos != Some(pos) {
                                    wb.update_mention(cx);
                                }
                            }
                        }
                    }
                }
            },
        );
    }

    /// Find a half-typed `/command` (at start or after leading `@Vendor`) or `@token` right
    /// before the caret and list completions.
    fn update_mention(&mut self, cx: &mut Context<Self>) {
        let (text, caret, has_selection) = {
            let t = self.composer.read(cx);
            (t.text().to_string(), t.cursor(), t.has_selection())
        };
        if has_selection {
            self.close_mention(cx);
            return;
        }
        let room_id = self.composer_key();

        // 1. Slash command / skill completion at start of composer or after leading `@Vendor`.
        if let Some((slash_start, sq)) = slash_token(&text, caret) {
            let stale = self
                .room_skills
                .get(&room_id)
                .map(|(t, _)| t.elapsed() >= Duration::from_secs(10))
                .unwrap_or(true);
            if stale {
                self.load_room_skills(room_id.clone(), false, cx);
            }
            let catalog = self.room_skills.get(&room_id).map(|(_, snap)| snap);
            // `/clear` and `/compact` act on a room's sessions, so not on the home screen.
            let allow_builtins = room_id != HOME_KEY && text[..slash_start].trim().is_empty();
            let items = build_slash_completions(&sq, allow_builtins, catalog, self.lang);
            if !items.is_empty() {
                let (sel, scroll) = match self.mention.as_ref().filter(|m| m.start == slash_start) {
                    Some(m) => (m.sel.min(items.len() - 1), m.scroll.clone()),
                    None => (0, ScrollHandle::new()),
                };
                scroll.scroll_to_item(chat::mention_list_child_index(&items, sel));
                self.mention = Some(Mention {
                    start: slash_start,
                    items,
                    sel,
                    scroll,
                });
                self.composer.update(cx, |t, _| t.set_capture_nav(true));
                return;
            }
            self.close_mention(cx);
            return;
        }

        // 2. `@member` or `@file` completion.
        let token = mention_token(&text, caret);
        let Some((start, query)) = token else {
            self.close_mention(cx);
            return;
        };
        let q = query.to_lowercase();
        let mut items = member_completions(&self.composer_members(), &q);
        if let Some(repo) = self.composer_repo().filter(|_| !q.is_empty()) {
            match self.repo_files.get(&repo) {
                Some(Load::Ready(files)) => {
                    let mut hits: Vec<&String> = files.iter().filter(|f| f.to_lowercase().contains(&q)).collect();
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
        let (sel, scroll) = match self.mention.as_ref().filter(|m| m.start == start) {
            Some(m) => (m.sel.min(items.len() - 1), m.scroll.clone()),
            None => (0, ScrollHandle::new()),
        };
        scroll.scroll_to_item(chat::mention_list_child_index(&items, sel));
        self.mention = Some(Mention {
            start,
            items,
            sel,
            scroll,
        });
        self.composer.update(cx, |t, _| t.set_capture_nav(true));
    }

    /// Inspect the active room's workspace health off the UI thread.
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
                        wb.notify_user_auto(Tone::Success, chat::format_slot_recovery_toast(&result, l), cx);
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
                        wb.notify_user_auto(Tone::Success, chat::format_abort_git_op_toast(&op_kind, l), cx);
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

    pub(crate) fn refresh_repo_dirty(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_ref() else { return };
        if !rv.room.supports_isolated_git()
            || rv.room.edit_mode != parley_core::RoomEditMode::Isolated
        {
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
                let still_in_repo = wb.composer_repo().is_some_and(|r| r == loaded_repo);
                if still_in_repo {
                    let (text, caret, has_sel) = {
                        let t = wb.composer.read(cx);
                        (t.text().to_string(), t.cursor(), t.has_selection())
                    };
                    if !has_sel {
                        if let Some((pos, _)) = mention_token(&text, caret) {
                            if wb.mention_dismissed_pos != Some(pos) {
                                wb.update_mention(cx);
                            }
                        }
                    }
                }
            },
        );
    }

    pub(crate) fn accept_mention(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(m) = self.mention.take() else { return };
        let Some(item) = m.items.get(ix).cloned() else {
            self.close_mention(cx);
            cx.notify();
            return;
        };
        let caret = self.composer.read(cx).cursor();
        if caret < m.start {
            self.close_mention(cx);
            cx.notify();
            return;
        }
        let insert = match &item {
            Completion::Everyone => format!("@{} ", self.lang.t("所有人", "all")),
            Completion::Member(v) => format!("@{} ", format::member_name(*v)),
            Completion::File(path) => {
                if !self.attach_files.contains(path) {
                    self.attach_files.push(path.clone());
                }
                format!("@{path} ")
            }
            Completion::Slash { cmd, append_space, .. } => {
                if *append_space {
                    format!("{cmd} ")
                } else {
                    cmd.clone()
                }
            }
        };
        // Suppress the deferred `InputEvent::Changed` re-scan so accepting `/compact` or `/clear`
        // closes the popup cleanly and lets a subsequent Enter submit without looping.
        self.suppress_mention_once = true;
        self.mention_dismissed_pos = None;
        self.composer.update(cx, |t, cx| {
            t.set_capture_nav(false);
            t.replace_range(m.start..caret, &insert, cx);
        });
        self.mention = None;
        cx.notify();
    }

    // --- draft images & lightbox preview ---

    /// Members the composer can address: the open room's, or the home screen's pick.
    fn composer_members(&self) -> Vec<Vendor> {
        match self.room.as_ref() {
            Some(rv) => rv.enabled_members(),
            None => self.home_member_list(),
        }
    }

    /// Project folder whose files `@` completes.
    fn composer_repo(&self) -> Option<String> {
        match self.room.as_ref() {
            Some(rv) => rv.is_bound().then(|| rv.room.repo_path.clone()),
            None => self.home_repo.clone(),
        }
    }

    fn is_room_writable(&self, room_id: &str) -> bool {
        if room_id == HOME_KEY {
            return true;
        }
        self.rooms
            .iter()
            .find(|r| r.room_id == room_id)
            .map(|r| !r.archived)
            .unwrap_or_else(|| {
                self.room
                    .as_ref()
                    .is_some_and(|rv| rv.room.room_id == room_id && !rv.room.archived)
            })
    }

    fn discard_staged_images(&mut self, staged: Vec<StagedImage>, cx: &mut Context<Self>) {
        if staged.is_empty() {
            return;
        }
        let staging_dir = Self::engine(cx).config_snapshot().staging_dir();
        for img in &staged {
            self.pending_evict_images.push(img.path.clone());
        }
        cx.background_spawn(async move {
            for img in &staged {
                parley_core::remove_staged_image_if_temp(&staging_dir, img);
            }
        })
        .detach();
    }

    /// Abandon an active `pending_edit` for `room_id`: discard the edit's staged images,
    /// restore the user's pre-edit `saved_images` into `draft_images[room_id]`, and return
    /// the pre-edit `saved_draft` text.
    fn abandon_pending_edit_for_room(
        &mut self,
        room_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if !self
            .pending_edit
            .as_ref()
            .is_some_and(|pe| pe.room_id == room_id)
        {
            return None;
        }
        let pe = self.pending_edit.take()?;
        if let Some(edit_imgs) = self.draft_images.remove(room_id) {
            self.discard_staged_images(edit_imgs, cx);
        }
        if !pe.saved_images.is_empty() {
            if self.is_room_writable(room_id) {
                self.draft_images.insert(room_id.to_string(), pe.saved_images);
            } else {
                self.discard_staged_images(pe.saved_images, cx);
            }
        }
        Some(pe.saved_draft)
    }

    pub(crate) fn current_draft_images(&self) -> &[StagedImage] {
        let rid = self.current_room_id().unwrap_or(HOME_KEY);
        self.draft_images.get(rid).map(Vec::as_slice).unwrap_or(&[])
    }

    pub(crate) fn stage_clipboard_image(&mut self, img: Arc<gpui::Image>, cx: &mut Context<Self>) {
        let l = self.lang;
        if self.room.as_ref().is_some_and(|rv| rv.room.archived) {
            self.notify_user(Tone::Warn, l.t("这个群已归档，恢复后才能添加图片。", "This room is archived; restore it before attaching images."));
            cx.notify();
            return;
        }
        let room_id = self.composer_key();
        let existing = self.draft_images.get(&room_id).map(Vec::len).unwrap_or(0);
        if existing >= MAX_IMAGES_PER_MESSAGE {
            self.notify_user_auto(
                Tone::Warn,
                match l {
                    Lang::Zh => format!("每条消息最多附带 {MAX_IMAGES_PER_MESSAGE} 张图片。"),
                    Lang::En => format!("At most {MAX_IMAGES_PER_MESSAGE} images per message."),
                },
                cx,
            );
            return;
        }
        let staging_dir = Self::engine(cx).config_snapshot().staging_dir();
        let raw_bytes = img.bytes().to_vec();
        self.run_blocking(
            cx,
            move |_| parley_core::stage_clipboard_image_bytes(&staging_dir, &raw_bytes, None),
            move |wb, res, cx| match res {
                Ok(staged) => {
                    if !wb.is_room_writable(&room_id) {
                        wb.discard_staged_images(vec![staged], cx);
                        return;
                    }
                    let over_cap = wb
                        .draft_images
                        .get(&room_id)
                        .map(Vec::len)
                        .unwrap_or(0)
                        >= MAX_IMAGES_PER_MESSAGE;
                    if over_cap {
                        wb.discard_staged_images(vec![staged], cx);
                        wb.notify_user_auto(
                            Tone::Warn,
                            match wb.lang {
                                Lang::Zh => format!("每条消息最多附带 {MAX_IMAGES_PER_MESSAGE} 张图片。"),
                                Lang::En => format!("At most {MAX_IMAGES_PER_MESSAGE} images per message."),
                            },
                            cx,
                        );
                    } else {
                        wb.draft_images.entry(room_id).or_default().push(staged);
                    }
                    cx.notify();
                }
                Err(e) => wb.notify_user(
                    Tone::Warn,
                    match wb.lang {
                        Lang::Zh => format!("无法粘贴图片：{e}"),
                        Lang::En => format!("Could not paste image: {e}"),
                    },
                ),
            },
        );
    }

    pub(crate) fn stage_local_image_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let l = self.lang;
        if self.room.as_ref().is_some_and(|rv| rv.room.archived) {
            self.notify_user(Tone::Warn, l.t("这个群已归档，恢复后才能添加图片。", "This room is archived; restore it before attaching images."));
            cx.notify();
            return;
        }
        let room_id = self.composer_key();
        self.stage_local_image_paths_for_room(room_id, paths, cx);
    }

    pub(crate) fn stage_local_image_paths_for_room(
        &mut self,
        room_id: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let l = self.lang;
        if !self.is_room_writable(&room_id) {
            return;
        }
        let supported: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| parley_core::is_supported_image_extension(p))
            .collect();
        if supported.is_empty() {
            self.notify_user_auto(
                Tone::Warn,
                l.t(
                    "仅支持 PNG、JPEG、GIF、WebP、BMP 图片文件。",
                    "Only PNG, JPEG, GIF, WebP, and BMP image files are supported.",
                ),
                cx,
            );
            return;
        }
        let existing = self.draft_images.get(&room_id).map(Vec::len).unwrap_or(0);
        let remaining = MAX_IMAGES_PER_MESSAGE.saturating_sub(existing);
        if remaining == 0 {
            self.notify_user_auto(
                Tone::Warn,
                match l {
                    Lang::Zh => format!("每条消息最多附带 {MAX_IMAGES_PER_MESSAGE} 张图片。"),
                    Lang::En => format!("At most {MAX_IMAGES_PER_MESSAGE} images per message."),
                },
                cx,
            );
            return;
        }
        let overflow_count = supported.len().saturating_sub(remaining);
        let to_stage: Vec<PathBuf> = supported.into_iter().take(remaining).collect();
        let staging_dir = Self::engine(cx).config_snapshot().staging_dir();
        self.run_blocking(
            cx,
            move |_| {
                let mut ok = Vec::new();
                let mut errs = Vec::new();
                for p in to_stage {
                    match parley_core::stage_local_image_file(&staging_dir, &p) {
                        Ok(staged) => ok.push(staged),
                        Err(e) => errs.push(e.to_string()),
                    }
                }
                Ok((ok, errs))
            },
            move |wb, res, cx| {
                let Ok((staged_list, errs)) = res else { return };
                if !wb.is_room_writable(&room_id) {
                    wb.discard_staged_images(staged_list, cx);
                    return;
                }
                let mut dropped_overflow: Vec<StagedImage> = Vec::new();
                let list = wb.draft_images.entry(room_id).or_default();
                for img in staged_list {
                    if list.len() < MAX_IMAGES_PER_MESSAGE {
                        list.push(img);
                    } else {
                        dropped_overflow.push(img);
                    }
                }
                let hit_cap = overflow_count > 0 || !dropped_overflow.is_empty();
                if !dropped_overflow.is_empty() {
                    wb.discard_staged_images(dropped_overflow, cx);
                }
                if let Some(first_err) = errs.first() {
                    wb.notify_user(
                        Tone::Warn,
                        match wb.lang {
                            Lang::Zh => format!("部分图片无法添加：{first_err}"),
                            Lang::En => format!("Some image(s) could not be attached: {first_err}"),
                        },
                    );
                } else if hit_cap {
                    wb.notify_user_auto(
                        Tone::Warn,
                        match wb.lang {
                            Lang::Zh => format!("每条消息最多附带 {MAX_IMAGES_PER_MESSAGE} 张图片，超出部分已忽略。"),
                            Lang::En => format!("At most {MAX_IMAGES_PER_MESSAGE} images per message; extra image(s) skipped."),
                        },
                        cx,
                    );
                }
                cx.notify();
            },
        );
    }

    pub(crate) fn pick_draft_images(&mut self, cx: &mut Context<Self>) {
        if self.room.as_ref().is_some_and(|rv| rv.room.archived) {
            return;
        }
        let target_room_id = self.composer_key();
        let title = self.lang.t("选择要发送的图片", "Choose images to attach").to_string();
        self.run_blocking(
            cx,
            move |_| Ok(crate::desktop::pick_images_blocking(&title)),
            move |wb, res, cx| {
                if let Ok(paths) = res {
                    if !paths.is_empty() {
                        wb.stage_local_image_paths_for_room(target_room_id, paths, cx);
                    }
                }
            },
        );
    }

    pub(crate) fn remove_draft_image(&mut self, room_id: &str, staged_id: &str, cx: &mut Context<Self>) {
        let removed = self.draft_images.get_mut(room_id).and_then(|list| {
            let pos = list.iter().position(|img| img.id == staged_id)?;
            Some(list.remove(pos))
        });
        if let Some(img) = removed {
            if self
                .image_preview
                .as_ref()
                .is_some_and(|pv| pv.items.iter().any(|it| it.path == img.path))
            {
                self.image_preview = None;
            }
            self.pending_evict_images.push(img.path.clone());
            let staging_dir = Self::engine(cx).config_snapshot().staging_dir();
            cx.background_spawn(async move {
                parley_core::remove_staged_image_if_temp(&staging_dir, &img);
            })
            .detach();
            cx.notify();
        }
    }

    pub(crate) fn open_image_preview(
        &mut self,
        items: Vec<ImagePreviewItem>,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            return;
        }
        let idx = index.min(items.len() - 1);
        self.image_preview = Some(ImagePreviewState { items, index: idx });
        cx.notify();
    }

    pub(crate) fn open_image_externally(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let cfg = Self::engine(cx).config_snapshot();
        let mut allowed_roots: Vec<PathBuf> = vec![cfg.staging_dir()];
        if let Some(rid) = self.current_room_id() {
            allowed_roots.push(cfg.room_attachments_dir(rid));
        }
        for s in self.current_draft_images() {
            allowed_roots.push(s.path.clone());
        }
        let l = self.lang;
        let safe_path = match parley_core::validate_image_file_for_external_open(&path, &allowed_roots) {
            Ok(p) => p,
            Err(_) => {
                self.notify_user(
                    Tone::Warn,
                    l.t("出于安全限制，无法从外部打开该路径。", "Blocked opening path outside room attachments."),
                );
                cx.notify();
                return;
            }
        };
        if let Err(e) = crate::desktop::open_file_default(&safe_path) {
            self.notify_user(
                Tone::Danger,
                match l {
                    Lang::Zh => format!("无法用系统程序打开图片：{e}"),
                    Lang::En => format!("Could not open image externally: {e}"),
                },
            );
            cx.notify();
        }
    }

    pub(crate) fn resolve_message_image_path(
        &self,
        room_id: &str,
        att: &RoomImageAttachment,
        cx: &App,
    ) -> Option<PathBuf> {
        let room_data_dir = Self::engine(cx).config_snapshot().room_data_dir(room_id);
        parley_core::resolve_room_image_path(&room_data_dir, att)
    }

    pub(crate) fn composer_targets(&self, cx: &App) -> (Vec<Vendor>, bool) {
        let enabled = self.composer_members();
        let text = self.composer.read(cx).text();
        let (targets, mentioned) = parley_core::resolve_user_targets(text, &[], &enabled);
        let explicit = !mentioned.is_empty();
        (targets, explicit)
    }

    pub(crate) fn send(&mut self, cx: &mut Context<Self>) {
        if self.room.is_none() {
            self.send_home(cx);
            return;
        }
        let l = self.lang;
        let text = self.composer.read(cx).text().trim().to_string();
        let has_images = !self.current_draft_images().is_empty();
        if text.is_empty() && !has_images {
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
        self.history_idx = None;
        self.composer.update(cx, |t, _| t.set_history_active(false));
        let Some(rv) = self.room.as_ref() else { return };
        if text.eq_ignore_ascii_case("/compact") || text.to_ascii_lowercase().starts_with("/compact ") {
            let vendor = match parse_slash_target_arg(&text[8..]) {
                Ok(v) => v,
                Err(()) => {
                    self.notify_user(
                        Tone::Warn,
                        l.t(
                            "用法：/compact 或 /compact @Claude / @Codex / @Antigravity / @all",
                            "Usage: /compact or /compact @Claude / @Codex / @Antigravity / @all",
                        ),
                    );
                    cx.notify();
                    return;
                }
            };
            let room_id = rv.room.room_id.clone();
            if let Some(pe) = self.pending_edit.take() {
                self.discard_staged_images(pe.saved_images, cx);
            }
            self.composer.update(cx, |t, cx| t.set_text("", cx));
            self.attach_files.clear();
            self.draft_attach_files.remove(&room_id);
            self.compact_context_for_room(room_id, vendor, cx);
            return;
        }
        if text.eq_ignore_ascii_case("/clear") || text.to_ascii_lowercase().starts_with("/clear ") {
            let vendor = match parse_slash_target_arg(&text[6..]) {
                Ok(v) => v,
                Err(()) => {
                    self.notify_user(
                        Tone::Warn,
                        l.t(
                            "用法：/clear 或 /clear @Claude / @Codex / @Antigravity / @all",
                            "Usage: /clear or /clear @Claude / @Codex / @Antigravity / @all",
                        ),
                    );
                    cx.notify();
                    return;
                }
            };
            let room_id = rv.room.room_id.clone();
            if let Some(pe) = self.pending_edit.take() {
                self.discard_staged_images(pe.saved_images, cx);
            }
            self.composer.update(cx, |t, cx| t.set_text("", cx));
            self.attach_files.clear();
            self.draft_attach_files.remove(&room_id);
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
        let rid = rv.room.room_id.clone();
        let collab_mode = rv.room.collab_mode;
        let jumped_old = rv.has_newer;
        let files: Vec<String> = self.attach_files.iter().filter(|f| text.contains(f.as_str())).cloned().collect();
        let staged_images = self.draft_images.remove(&rid).unwrap_or_default();
        let images: Vec<String> = staged_images
            .iter()
            .map(|s| s.path.to_string_lossy().into_owned())
            .collect();
        self.clear_transient_popovers();
        let restore_allow_write = collab_mode.allows_write();
        let restore_files = self.attach_files.clone();
        let req = SendRoomMessageRequest {
            room_id: rid.clone(),
            text: text.clone(),
            targets: Vec::new(),
            allow_write: collab_mode.allows_write(),
            reply_to_msg_id: None,
            files,
            images,
            timeout_sec: None,
            collab_mode: Some(collab_mode),
        };
        self.quota_paused.remove(&req.room_id);
        let pending_edit = self
            .pending_edit
            .take()
            .filter(|pe| pe.room_id == rid);
        if !jumped_old {
            if let Some(rv) = self.room.as_mut() {
                rv.follow_tail();
            }
        }
        self.auto_relay_cap_paused.remove(&req.room_id);
        self.composer.update(cx, |t, cx| t.set_text("", cx));
        self.attach_files.clear();
        self.draft_attach_files.remove(&rid);
        let restore = SendRestore {
            text,
            allow_write: restore_allow_write,
            attach_files: restore_files,
            staged_images,
            choice_msg_ids: Vec::new(),
        };
        if let Some(edit) = pending_edit {
            self.dispatch_edit_resend(edit, req, restore, cx);
        } else {
            self.dispatch(req, Some(restore), cx);
        }
    }

    fn cleanup_staged_images_after_send(&mut self, staged: Vec<StagedImage>, cx: &mut Context<Self>) {
        if staged.is_empty() {
            return;
        }
        let staging_dir = Self::engine(cx).config_snapshot().staging_dir();
        for img in &staged {
            // Evict ALL sent staged paths from RetainAllImageCache (including local non-temp files)
            // so overwriting a local image on disk and re-attaching never displays a stale thumbnail.
            self.pending_evict_images.push(img.path.clone());
        }
        cx.background_spawn(async move {
            for img in &staged {
                parley_core::remove_staged_image_if_temp(&staging_dir, img);
            }
        })
        .detach();
    }

    fn restore_staged_images(
        &mut self,
        room_id: &str,
        staged: Vec<StagedImage>,
        cx: &mut Context<Self>,
    ) {
        if staged.is_empty() {
            return;
        }
        let mut overflow: Vec<StagedImage> = Vec::new();
        {
            let entry = self.draft_images.entry(room_id.to_string()).or_default();
            let mut combined = staged;
            combined.append(entry);
            if combined.len() > MAX_IMAGES_PER_MESSAGE {
                overflow = combined.split_off(MAX_IMAGES_PER_MESSAGE);
            }
            *entry = combined;
        }
        if !overflow.is_empty() {
            self.discard_staged_images(overflow, cx);
        }
    }

    fn dispatch_edit_resend(
        &mut self,
        edit: PendingEdit,
        req: SendRoomMessageRequest,
        restore: SendRestore,
        cx: &mut Context<Self>,
    ) {
        let engine = Self::engine(cx);
        let room_id = req.room_id.clone();
        self.auto_relay_cap_paused.remove(&room_id);
        let track_routing = self.request_uses_arbiter_routing(&req, cx);
        if track_routing {
            *self.pending_arbiter_sends.entry(room_id.clone()).or_insert(0) += 1;
            cx.notify();
        }
        let del_req = DeleteRoomMessageRequest {
            room_id: edit.room_id.clone(),
            msg_id: edit.msg_id,
            scope: DeleteMessageScope::Turn,
            allow_unsettled: false,
        };
        self.run_async(
            cx,
            async move {
                // Only remove the old turn (and reset stale vendor sessions) at send time.
                // If deletion fails (e.g. unsettled code card or active run), abort before sending.
                if let Err(e) = engine.delete_room_message(del_req).await {
                    return Ok((Err(e.to_string()), false));
                }
                match engine.send_room_message(req).await {
                    Ok(sent) => Ok((Ok(sent), true)),
                    Err(e) => Ok((Err(e.to_string()), true)),
                }
            },
            move |wb, outer, cx| {
                if track_routing {
                    wb.dec_pending_arbiter_send(&room_id);
                }
                match outer {
                    Ok((Ok(result), _)) => {
                        wb.cleanup_staged_images_after_send(restore.staged_images, cx);
                        if wb.current_room_id() == Some(room_id.as_str()) {
                            if wb.room.as_ref().is_some_and(|rv| rv.has_newer) {
                                wb.load_room(room_id.clone(), false, cx);
                            } else if let Some(rv) = wb.room.as_mut() {
                                rv.upsert(result.user_message);
                                for m in result.triggered_messages {
                                    if m.status.is_active() {
                                        if let Some(v) = m.sender.as_vendor() {
                                            wb.active.entry(m.msg_id).or_insert_with(|| (room_id.clone(), v));
                                        }
                                    }
                                    if !rv.contains_msg(m.msg_id) {
                                        rv.upsert(m);
                                    }
                                }
                                rv.follow_tail();
                            }
                            if !edit.saved_draft.trim().is_empty()
                                && wb.composer.read(cx).text().is_empty()
                            {
                                wb.applying_history = true;
                                wb.composer.update(cx, |t, cx| {
                                    t.set_text(edit.saved_draft, cx);
                                    t.set_history_active(false);
                                });
                                wb.applying_history = false;
                            }
                            if !edit.saved_images.is_empty() {
                                if wb.is_room_writable(&room_id) {
                                    wb.restore_staged_images(&room_id, edit.saved_images, cx);
                                } else {
                                    wb.discard_staged_images(edit.saved_images, cx);
                                }
                            }
                        } else {
                            if !edit.saved_draft.trim().is_empty() {
                                wb.drafts.entry(room_id.clone()).or_insert(edit.saved_draft);
                            }
                            if !edit.saved_images.is_empty() {
                                if wb.is_room_writable(&room_id) {
                                    wb.restore_staged_images(&room_id, edit.saved_images, cx);
                                } else {
                                    wb.discard_staged_images(edit.saved_images, cx);
                                }
                            }
                        }
                    }
                    Ok((Err(e), deleted_old)) => {
                        wb.notify_user(Tone::Danger, e);
                        wb.restore_staged_images(&room_id, restore.staged_images, cx);
                        if wb.composer.read(cx).text().is_empty()
                            && wb.current_room_id() == Some(room_id.as_str())
                        {
                            wb.composer.update(cx, |t, cx| t.set_text(restore.text, cx));
                            wb.allow_write = restore.allow_write;
                            wb.attach_files = restore.attach_files;
                            if !deleted_old {
                                wb.pending_edit = Some(edit);
                            } else {
                                wb.discard_staged_images(edit.saved_images, cx);
                            }
                        } else {
                            wb.discard_staged_images(edit.saved_images, cx);
                        }
                    }
                    Err(e) => {
                        wb.notify_user(Tone::Danger, e);
                        wb.restore_staged_images(&room_id, restore.staged_images, cx);
                        if wb.composer.read(cx).text().is_empty()
                            && wb.current_room_id() == Some(room_id.as_str())
                        {
                            wb.composer.update(cx, |t, cx| t.set_text(restore.text, cx));
                            wb.allow_write = restore.allow_write;
                            wb.attach_files = restore.attach_files;
                            wb.pending_edit = Some(edit);
                        } else {
                            wb.discard_staged_images(edit.saved_images, cx);
                        }
                    }
                }
            },
        );
    }

    pub(crate) fn room_arbiter_active_phase(&self, room_id: &str) -> Option<&'static str> {
        if self
            .arbiter_routing
            .get(room_id)
            .is_some_and(|st| st.routing.is_some())
            || self.pending_arbiter_sends.get(room_id).copied().unwrap_or(0) > 0
        {
            return Some("routing");
        }
        self.arbiter_routing
            .get(room_id)
            .and_then(ArbiterActiveState::phase)
    }

    pub(crate) fn is_room_arbiter_routing(&self, room_id: &str) -> bool {
        self.room_arbiter_active_phase(room_id).is_some()
    }

    pub(crate) fn is_room_busy(&self, room_id: &str) -> bool {
        self.active.values().any(|(r, _)| r == room_id)
            || self.room.as_ref().is_some_and(|rv| rv.room.room_id == room_id && rv.has_active_runs())
            || self.auto.contains_key(room_id)
            || self.is_room_arbiter_routing(room_id)
    }

    fn request_uses_arbiter_routing(&self, req: &SendRoomMessageRequest, cx: &App) -> bool {
        let will_route = match req.collab_mode {
            Some(RoomCollabMode::Auto) => true,
            Some(_) => false,
            None => {
                !req.allow_write
                    && self.room.as_ref().is_some_and(|rv| {
                        rv.room.room_id == req.room_id && rv.room.collab_mode == RoomCollabMode::Auto
                    })
            }
        };
        will_route && Self::engine(cx).config_snapshot().arbiter.is_enabled()
    }

    fn dec_pending_arbiter_send(&mut self, room_id: &str) {
        if let Some(count) = self.pending_arbiter_sends.get_mut(room_id) {
            if *count <= 1 {
                self.pending_arbiter_sends.remove(room_id);
            } else {
                *count -= 1;
            }
        }
    }

    pub(crate) fn dispatch(&mut self, req: SendRoomMessageRequest, restore: Option<SendRestore>, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        let room_id = req.room_id.clone();
        // Any message the user sends in the room answers a quota or auto-relay cap pause.
        self.quota_paused.remove(&room_id);
        self.auto_relay_cap_paused.remove(&room_id);
        let track_routing = self.request_uses_arbiter_routing(&req, cx);
        if track_routing {
            *self.pending_arbiter_sends.entry(room_id.clone()).or_insert(0) += 1;
            cx.notify();
        }
        self.run_async(cx, async move { engine.send_room_message(req).await }, move |wb, res, cx| {
            if track_routing {
                wb.dec_pending_arbiter_send(&room_id);
            }
            match res {
                Ok(result) => {
                    if let Some(r) = restore {
                        wb.cleanup_staged_images_after_send(r.staged_images, cx);
                    }
                    if wb.current_room_id() == Some(room_id.as_str()) {
                        if wb.room.as_ref().is_some_and(|rv| rv.has_newer) {
                            wb.load_room(room_id, false, cx);
                        } else if let Some(rv) = wb.room.as_mut() {
                            rv.upsert(result.user_message);
                            for m in result.triggered_messages {
                                if m.status.is_active() {
                                    if let Some(v) = m.sender.as_vendor() {
                                        wb.active.entry(m.msg_id).or_insert_with(|| (room_id.clone(), v));
                                    }
                                }
                                if !rv.contains_msg(m.msg_id) {
                                    rv.upsert(m);
                                }
                            }
                            rv.follow_tail();
                        }
                    }
                }
                Err(e) => {
                    wb.notify_user(Tone::Danger, e);
                    if let Some(r) = restore {
                        if !r.choice_msg_ids.is_empty() {
                            for mid in r.choice_msg_ids {
                                wb.choice_submitted.remove(&mid);
                                wb.remeasure_msg(mid);
                            }
                        }
                        wb.restore_staged_images(&room_id, r.staged_images, cx);
                        if !r.text.is_empty()
                            && wb.composer.read(cx).text().is_empty()
                            && wb.current_room_id() == Some(room_id.as_str())
                        {
                            wb.composer.update(cx, |t, cx| t.set_text(r.text, cx));
                            wb.allow_write = r.allow_write;
                            if !r.attach_files.is_empty() {
                                wb.attach_files = r.attach_files;
                            }
                        }
                    }
                }
            }
        });
    }

    pub(crate) fn implement_proposal(&mut self, msg_id: i64, author: Vendor, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(rv) = self.room.as_ref() else { return };
        let Some(ix) = rv.index_of(msg_id) else { return };
        let msg = &rv.msgs[ix];
        let source_author = match msg.rec.sender {
            RoomSender::Vendor(v) => format::member_name(v),
            _ => l.t("我", "my"),
        };
        let name = format::member_name(author);
        let text = match l {
            Lang::Zh => format!("@{name} 按 {source_author} 上面这条的方案实现。"),
            Lang::En => format!("@{name} please implement {source_author}'s proposal above."),
        };
        let req = SendRoomMessageRequest {
            room_id: rv.room.room_id.clone(),
            text,
            targets: vec![author],
            allow_write: true,
            reply_to_msg_id: Some(msg_id),
            files: Vec::new(),
            images: Vec::new(),
            timeout_sec: None,
            collab_mode: Some(RoomCollabMode::SequentialDev),
        };
        if !rv.has_newer {
            if let Some(rv_mut) = self.room.as_mut() {
                rv_mut.follow_tail();
            }
        }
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

    pub(crate) fn stop_message(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        if self.stopping_msgs.contains(&msg_id) {
            return;
        }
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        let engine = Self::engine(cx);
        self.stopping_msgs.insert(msg_id);
        self.run_async(
            cx,
            async move { engine.stop_room_message(&room_id, msg_id).await },
            move |wb, res, _| {
                wb.stopping_msgs.remove(&msg_id);
                if let Err(e) = res {
                    wb.notify_user(Tone::Danger, e);
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn rewind_message(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        if self.busy.contains(&(msg_id, "rewind")) || self.busy.contains(&(msg_id, "delete")) {
            return;
        }
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        let l = self.lang;
        if self.is_room_busy(&room_id) {
            self.notify_user(
                Tone::Warn,
                l.t(
                    "还有成员正在回复，请先停止后再撤回。",
                    "A member is still replying; stop first before rewinding.",
                ),
            );
            cx.notify();
            return;
        }
        self.busy.insert((msg_id, "rewind"));
        self.auto_relay_cap_paused.remove(&room_id);
        let engine = Self::engine(cx);
        let rid_check = room_id.clone();
        self.run_async(
            cx,
            async move { engine.rewind_room_message(&room_id, msg_id).await },
            move |wb, res, cx| {
                wb.busy.remove(&(msg_id, "rewind"));
                match res {
                    Ok(r) => {
                        wb.chat_selection.clear_if_msg_in(&r.deleted_msg_ids);
                        let n = r.deleted_msg_ids.len().max(1);
                        let rev = r.reverted_msg_ids.len();
                        let has_text = !r.restored_text.trim().is_empty();
                        let has_images = !r.restored_images.is_empty();
                        if has_images {
                            if wb.is_room_writable(&rid_check) {
                                wb.restore_staged_images(&rid_check, r.restored_images, cx);
                            } else {
                                wb.discard_staged_images(r.restored_images, cx);
                            }
                        }
                        if wb.current_room_id() == Some(rid_check.as_str()) {
                            if has_text {
                                wb.applying_history = true;
                                wb.suppress_mention_once = true;
                                wb.composer.update(cx, |t, cx| {
                                    let len = t.text().len();
                                    t.replace_range(0..len, &r.restored_text, cx);
                                    t.set_history_active(false);
                                });
                                wb.applying_history = false;
                            }
                            wb.pending_focus = true;
                        }
                        wb.refresh_repo_dirty(cx);
                        wb.refresh_workspace_health(cx);
                        let msg = rewind_toast_message(l, n, rev, has_text, has_images);
                        wb.notify_user_auto(Tone::Success, msg, cx);
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn delete_message(
        &mut self,
        msg_id: i64,
        scope: DeleteMessageScope,
        allow_unsettled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.busy.contains(&(msg_id, "delete")) {
            return;
        }
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        let l = self.lang;
        if self.is_room_busy(&room_id) {
            self.notify_user(
                Tone::Warn,
                l.t(
                    "当前群里有成员正在回复或裁判正在决策，请先停止后再删除消息。",
                    "A member is replying or the arbiter is deciding; stop first before deleting messages.",
                ),
            );
            cx.notify();
            return;
        }
        self.busy.insert((msg_id, "delete"));
        self.auto_relay_cap_paused.remove(&room_id);
        let engine = Self::engine(cx);
        let req = DeleteRoomMessageRequest {
            room_id,
            msg_id,
            scope,
            allow_unsettled,
        };
        self.run_async(
            cx,
            async move { engine.delete_room_message(req).await },
            move |wb, res, cx| {
                wb.busy.remove(&(msg_id, "delete"));
                match res {
                    Ok(r) => {
                        wb.chat_selection.clear_if_msg_in(&r.deleted_msg_ids);
                        let n = r.deleted_msg_ids.len().max(1);
                        let reset_any = !r.stale_session_vendors.is_empty();
                        wb.notify_user_auto(
                            Tone::Neutral,
                            match (l, reset_any) {
                                (Lang::Zh, true) => {
                                    format!("已删除 {n} 条消息，并重置受影响成员的会话上下文。")
                                }
                                (Lang::Zh, false) => format!("已删除 {n} 条消息。"),
                                (Lang::En, true) if n == 1 => {
                                    "Deleted 1 message and reset affected session context.".to_string()
                                }
                                (Lang::En, true) => {
                                    format!("Deleted {n} messages and reset affected session context.")
                                }
                                (Lang::En, false) if n == 1 => "Deleted 1 message.".to_string(),
                                (Lang::En, false) => format!("Deleted {n} messages."),
                            },
                            cx,
                        );
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn edit_and_resend(
        &mut self,
        msg_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let l = self.lang;
        let Some(rv) = self.room.as_ref() else { return };
        let Some(ix) = rv.index_of(msg_id) else { return };
        let room_id = rv.room.room_id.clone();

        if self.is_room_busy(&room_id) {
            self.notify_user(
                Tone::Warn,
                l.t(
                    "当前群里有 AI 正在回复，请先停止后再编辑重发。",
                    "A member is currently replying in this room; stop it before editing and resending.",
                ),
            );
            cx.notify();
            return;
        }
        if turn_has_unsettled_card(rv, msg_id) {
            self.notify_user(
                Tone::Warn,
                l.t(
                    "该轮次包含未处理的代码改动卡，请先合并、丢弃或撤回后再编辑重发。",
                    "This turn has an unsettled code change; merge, discard, or revert it before editing and resending.",
                ),
            );
            cx.notify();
            return;
        }

        let text = rv.msgs[ix].text().to_string();
        let msg_images = rv.msgs[ix].rec.images.clone();
        // Preserve the user's original pre-edit draft text & images so canceling restores them cleanly.
        let (saved_draft, saved_images) = match self.pending_edit.take() {
            Some(pe) if pe.room_id == room_id => {
                if let Some(prev_edit_imgs) = self.draft_images.remove(&room_id) {
                    self.discard_staged_images(prev_edit_imgs, cx);
                }
                (pe.saved_draft, pe.saved_images)
            }
            other => {
                if let Some(pe) = other {
                    self.discard_staged_images(pe.saved_images, cx);
                }
                let draft_text = self.composer.read(cx).text().to_string();
                let draft_imgs = self.draft_images.remove(&room_id).unwrap_or_default();
                (draft_text, draft_imgs)
            }
        };
        self.pending_edit = Some(PendingEdit {
            room_id: room_id.clone(),
            msg_id,
            saved_draft,
            saved_images,
        });

        if !msg_images.is_empty() {
            let cfg = Self::engine(cx).config_snapshot();
            let room_data_dir = cfg.room_data_dir(&room_id);
            let staging_dir = cfg.staging_dir();
            let target_room = room_id;
            self.run_blocking(
                cx,
                move |_| {
                    Ok(parley_core::stage_existing_room_attachments(
                        &room_data_dir,
                        &staging_dir,
                        &msg_images,
                    ))
                },
                move |wb, res, cx| {
                    let Ok(staged) = res else { return };
                    if staged.is_empty() {
                        return;
                    }
                    let still_editing_same = wb
                        .pending_edit
                        .as_ref()
                        .is_some_and(|pe| pe.room_id == target_room && pe.msg_id == msg_id);
                    if still_editing_same && wb.is_room_writable(&target_room) {
                        wb.restore_staged_images(&target_room, staged, cx);
                        cx.notify();
                    } else {
                        wb.discard_staged_images(staged, cx);
                    }
                },
            );
        }

        self.history_idx = None;
        self.applying_history = true;
        self.composer.update(cx, |t, cx| {
            t.set_text(text, cx);
            t.set_history_active(false);
        });
        self.applying_history = false;
        let fh = self.composer.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    pub(crate) fn cancel_pending_edit(&mut self, cx: &mut Context<Self>) {
        let Some(pe) = self.pending_edit.take() else { return };
        if let Some(edit_imgs) = self.draft_images.remove(&pe.room_id) {
            self.discard_staged_images(edit_imgs, cx);
        }
        if !pe.saved_images.is_empty() {
            if self.is_room_writable(&pe.room_id) {
                self.draft_images.insert(pe.room_id.clone(), pe.saved_images);
            } else {
                self.discard_staged_images(pe.saved_images, cx);
            }
        }
        if self.current_room_id() == Some(pe.room_id.as_str()) {
            self.history_idx = None;
            self.applying_history = true;
            self.composer.update(cx, |t, cx| {
                t.set_text(pe.saved_draft, cx);
                t.set_history_active(false);
            });
            self.applying_history = false;
        } else if !pe.saved_draft.trim().is_empty() {
            self.drafts.insert(pe.room_id, pe.saved_draft);
        }
        cx.notify();
    }

    pub(crate) fn fork_from_message(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        self.fork_room_by_id(room_id, Some(msg_id), cx);
    }

    pub(crate) fn refresh_room_members(&mut self, room_id: &str, cx: &mut Context<Self>) {
        let rid = room_id.to_string();
        let rid_check = rid.clone();
        self.run_blocking(
            cx,
            move |eng| eng.get_room_detail(&rid, 1, None),
            move |wb, res, _| {
                if let Ok(detail) = res {
                    if let Some(f) = wb
                        .form_mut()
                        .filter(|f| f.editing.as_deref() == Some(rid_check.as_str()))
                    {
                        f.cached_room = Some(detail.room.clone());
                        f.cached_members = detail.members.clone();
                    }
                    if let Some(rv) = wb.room.as_mut().filter(|rv| rv.room.room_id == rid_check) {
                        rv.members = detail.members;
                    }
                }
            },
        );
    }

    pub(crate) fn retry_message(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        self.retry_message_with_options(msg_id, false, cx);
    }

    pub(crate) fn retry_message_with_compact(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        self.retry_message_with_options(msg_id, true, cx);
    }

    fn retry_message_with_options(&mut self, msg_id: i64, compact_first: bool, cx: &mut Context<Self>) {
        if self.busy.contains(&(msg_id, "retry")) {
            return;
        }
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        let room_check = room_id.clone();
        let engine = Self::engine(cx);
        self.auto.remove(&room_id);
        self.quota_paused.remove(&room_id);
        self.auto_relay_cap_paused.remove(&room_id);
        self.last_arbiter_note.remove(&room_id);
        clear_arbiter_check(&mut self.arbiter_routing, &room_id);
        self.busy.insert((msg_id, "retry"));
        self.run_async(
            cx,
            async move {
                engine
                    .retry_room_message_with_options(&room_id, msg_id, compact_first)
                    .await
            },
            move |wb, res, cx| {
                wb.busy.remove(&(msg_id, "retry"));
                match res {
                    Ok(result) => {
                        if wb.current_room_id() == Some(room_check.as_str()) {
                            if compact_first {
                                wb.refresh_room_members(&room_check, cx);
                            }
                            if wb.room.as_ref().is_some_and(|rv| rv.has_newer) {
                                wb.load_room(room_check.clone(), false, cx);
                            } else if let Some(rv) = wb.room.as_mut() {
                                for m in result.triggered_messages {
                                    if m.status.is_active() {
                                        if let Some(v) = m.sender.as_vendor() {
                                            wb.active.entry(m.msg_id).or_insert_with(|| (room_check.clone(), v));
                                        }
                                    }
                                    if !rv.contains_msg(m.msg_id) {
                                        rv.upsert(m);
                                    }
                                }
                                rv.follow_tail();
                            }
                        }
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn clear_context_for_room(&mut self, room_id: String, vendor: Option<Vendor>, cx: &mut Context<Self>) {
        let l = self.lang;
        let room_check = room_id.clone();
        self.auto_relay_cap_paused.remove(&room_id);
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.clear_room_context(&room_id, vendor).await }, move |wb, res, cx| match res {
            Ok(cleared) => {
                if wb.current_room_id() == Some(room_check.as_str()) {
                    wb.refresh_room_members(&room_check, cx);
                    if wb.room.as_ref().is_some_and(|rv| rv.has_newer) {
                        wb.load_room(room_check.clone(), false, cx);
                    } else if let Some(rv) = wb.room.as_mut() {
                        if !rv.contains_msg(cleared.divider_message.msg_id) {
                            rv.upsert(cleared.divider_message);
                            rv.follow_tail();
                        }
                    }
                }
                wb.notify_user_auto(Tone::Neutral, l.t("上下文已清空，新会话已就绪。", "Context cleared; ready for a fresh session."), cx);
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    pub(crate) fn compact_context_for_room(&mut self, room_id: String, vendor: Option<Vendor>, cx: &mut Context<Self>) {
        let l = self.lang;
        let room_check = room_id.clone();
        self.auto_relay_cap_paused.remove(&room_id);
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.compact_room_context(&room_id, vendor).await }, move |wb, res, cx| match res {
            Ok(compacted) => {
                if wb.current_room_id() == Some(room_check.as_str()) {
                    wb.refresh_room_members(&room_check, cx);
                    if wb.room.as_ref().is_some_and(|rv| rv.has_newer) {
                        wb.load_room(room_check.clone(), false, cx);
                    } else if let (Some(rv), Some(divider)) = (wb.room.as_mut(), compacted.divider_message.clone()) {
                        if !rv.contains_msg(divider.msg_id) {
                            rv.upsert(divider);
                            rv.follow_tail();
                        }
                    }
                }
                // Say what actually happened: native compaction keeps the session, a rollover
                // continues next turn with a summary handoff, noop means nothing to compact.
                let rolled = compacted.results.iter().any(|r| r.mode == "rollover");
                let native = compacted.results.iter().any(|r| r.mode == "native_compact");
                let stopped = compacted.results.iter().any(|r| r.mode == "cancelled");
                let msg = match (stopped, rolled, native) {
                    (true, false, false) => l.t("压缩已停止，会话保持原样。", "Compaction stopped; the session is unchanged."),
                    (true, _, _) => l.t("压缩已停止；已经压缩的成员保持压缩后的状态。", "Compaction stopped; members already compacted stay compacted."),
                    (false, true, true) => l.t("已压缩：能原地压缩的原会话接着用，其余换了新会话，下轮带摘要交接。", "Compacted: some sessions in place, others moved to a fresh session with a handoff next turn."),
                    (false, true, false) => l.t("上下文已压缩，下轮将带摘要交接继续。", "Context compacted; next turn continues with a budgeted handoff."),
                    (false, false, true) => l.t("已原地压缩会话，原会话接着用。", "Compacted in place; the session continues."),
                    (false, false, false) => l.t("没有需要压缩的会话。", "No session needed compacting."),
                };
                wb.notify_user_auto(Tone::Neutral, msg, cx);
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    // --- markdown callbacks & drawers ---

    pub(crate) fn markdown_callbacks(&self, cx: &Context<Self>) -> MarkdownCallbacks {
        let wb_url = cx.weak_entity();
        let wb_file = cx.weak_entity();
        MarkdownCallbacks {
            ground: Default::default(),
            wet: None,
            on_open_url: Some(Rc::new(move |url, _window, cx| {
                let _ = wb_url.update(cx, |wb, cx| wb.open_external(&url, cx));
            })),
            on_open_file: Some(Rc::new(move |spec, _window, cx| {
                let _ = wb_file.update(cx, |wb, cx| wb.open_file_preview(spec, cx));
            })),
            selection: None,
            msg_id: None,
            block_ix_offset: 0,
        }
    }

    pub(crate) fn open_file_preview(&mut self, spec: String, cx: &mut Context<Self>) {
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        self.drawer = None;
        self.clear_transient_popovers();
        self.file_req_seq = self.file_req_seq.wrapping_add(1);
        let seq = self.file_req_seq;
        let scroll = ScrollHandle::new();
        self.file_drawer = Some(FilePreviewDrawer {
            room_id: room_id.clone(),
            spec: spec.clone(),
            preview: Load::Loading,
            blocks: Vec::new(),
            source: false,
            scroll,
        });
        self.run_blocking(
            cx,
            move |eng| eng.open_room_file(&room_id, &spec),
            move |wb, res, _| {
                if wb.file_req_seq != seq {
                    return;
                }
                let cur_rid = wb.current_room_id().map(str::to_string);
                if let Some(fd) = wb
                    .file_drawer
                    .as_mut()
                    .filter(|fd| cur_rid.as_deref() == Some(fd.room_id.as_str()))
                {
                    match res {
                        Ok(preview) => {
                            if let Some(focus) = preview.focus_line {
                                let rel_line = focus.saturating_sub(preview.start_line);
                                let target_y = (rel_line.saturating_sub(6) as f32) * 20.0;
                                fd.scroll.set_offset(point(px(0.), px(-target_y)));
                            }
                            if preview.kind == parley_core::rooms::files::KIND_MARKDOWN {
                                fd.blocks = markdown::parse(&preview.content);
                            }
                            fd.preview = Load::Ready(preview);
                        }
                        Err(e) => fd.preview = Load::Failed(e),
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn open_file_externally(&mut self, path: &str, cx: &mut Context<Self>) {
        let path = std::path::Path::new(path);
        if crate::desktop::runs_when_opened(path) {
            self.notify_user(
                Tone::Warn,
                self.lang.t(
                    "打开这种文件会直接运行它。确认没问题的话，请到文件夹里自己打开。",
                    "Opening this kind of file runs it. If you are sure, open it from its folder.",
                ),
            );
        } else if let Err(e) = crate::desktop::open_file_default(path) {
            self.notify_user(Tone::Danger, e);
        }
        cx.notify();
    }

    pub(crate) fn reveal_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if let Err(e) = crate::desktop::reveal_in_explorer(std::path::Path::new(path)) {
            self.notify_user(Tone::Danger, e);
            cx.notify();
        }
    }

    pub(crate) fn open_diff(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        self.open_diff_inner(msg_id, None, cx);
    }

    pub(crate) fn open_diff_at_file(&mut self, msg_id: i64, path: String, cx: &mut Context<Self>) {
        self.open_diff_inner(msg_id, Some(path), cx);
    }

    fn open_diff_inner(&mut self, msg_id: i64, target_file: Option<String>, cx: &mut Context<Self>) {
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        self.file_drawer = None;
        self.agent_panel = None;
        self.clear_transient_popovers();
        let same = self.drawer.take().filter(|d| d.msg_id == msg_id);
        let (keep_file, keep_diff, keep_scroll) = match same {
            Some(d) => (d.file, d.diff, d.scroll),
            None => (0, Load::Loading, ScrollHandle::new()),
        };
        let had_files = keep_diff.ready().map(|d| !d.files.is_empty()).unwrap_or(false);
        self.drawer = Some(DiffDrawer {
            msg_id,
            diff: keep_diff,
            file: keep_file,
            scroll: keep_scroll,
            pending_file_path: target_file.clone(),
        });
        if let Some(path) = target_file.as_deref() {
            self.select_file_by_path(path);
        }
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
                if let Some(pending) = wb
                    .drawer
                    .as_ref()
                    .filter(|d| d.msg_id == msg_id)
                    .and_then(|d| d.pending_file_path.clone())
                {
                    wb.select_file_by_path(&pending);
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_open = !self.terminal_open;
        if self.terminal_open {
            self.clear_transient_popovers();
            self.sync_claude_pty_previews(cx);
            self.focus_terminal(window, cx);
        } else {
            let fh = self.composer.focus_handle(cx);
            window.focus(&fh, cx);
        }
        cx.notify();
    }

    /// Fetch live interactive Claude ConPTY screen snapshots off the UI thread and feed them to
    /// `TerminalPanel`'s read-only preview tabs. Avoids notifying `Workbench` when the preview
    /// list is unchanged so idle 1Hz polls do not trigger full-window re-renders.
    pub(crate) fn sync_claude_pty_previews(&mut self, cx: &mut Context<Self>) {
        if self.claude_pty_sync_in_flight {
            return;
        }
        self.claude_pty_sync_in_flight = true;
        let host = cx.global::<ParleyHost>();
        let engine = host.engine.clone();
        let handle = host
            .runtime
            .spawn_blocking(move || engine.active_claude_pty_snapshots());
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, |wb, cx| {
                wb.claude_pty_sync_in_flight = false;
                let Ok(snapshots) = res else {
                    wb.pending_open_claude_pty = None;
                    return;
                };
                let active_sid = wb
                    .room
                    .as_ref()
                    .and_then(|rv| rv.member(Vendor::Claude))
                    .map(|m| m.native_session_id.clone())
                    .filter(|s| !s.trim().is_empty());
                let previews = terminal::read_only_previews_from_claude_snapshots(
                    snapshots,
                    active_sid.as_deref(),
                    wb.lang,
                );
                let pending = wb.pending_open_claude_pty.take();
                let (changed, missed_exact) = wb.terminals.update(cx, |t, cx| {
                    let changed = t.sync_readonly_previews(previews, cx);
                    let mut missed_exact = false;
                    if let Some(req) = pending {
                        match req {
                            PendingClaudePtyOpen::Exact(key) => {
                                if !t.open_readonly_preview(&key, cx) {
                                    missed_exact = true;
                                }
                            }
                            PendingClaudePtyOpen::Any(preferred_key) => {
                                let opened = if !preferred_key.is_empty() {
                                    t.open_readonly_preview(&preferred_key, cx)
                                } else {
                                    false
                                };
                                if !opened {
                                    t.open_first_readonly_preview(cx);
                                }
                            }
                        }
                    }
                    (changed, missed_exact)
                });
                if missed_exact {
                    let msg = wb.lang.t(
                        "该群当前没有运行中的 Claude 终端会话（可能已闲置回收或尚未启动）。",
                        "No live Claude PTY session for this room (it may have been evicted or not started yet).",
                    );
                    wb.notify_user_auto(Tone::Neutral, msg, cx);
                    cx.notify();
                } else if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Open the terminal drawer and jump to a live read-only Claude ConPTY preview tab.
    pub(crate) fn open_claude_pty_preview(
        &mut self,
        session_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_transient_popovers();
        self.terminal_open = true;
        let explicit_sid = session_id.filter(|s| !s.trim().is_empty());
        let pending = if let Some(sid) = explicit_sid {
            let key = terminal::claude_pty_preview_key(&sid);
            self.terminals.update(cx, |t, cx| {
                t.open_readonly_preview(&key, cx);
            });
            PendingClaudePtyOpen::Exact(key)
        } else {
            let preferred_key = self
                .room
                .as_ref()
                .and_then(|rv| rv.member(Vendor::Claude))
                .map(|m| m.native_session_id.clone())
                .filter(|s| !s.trim().is_empty())
                .as_deref()
                .map(terminal::claude_pty_preview_key)
                .unwrap_or_default();
            self.terminals.update(cx, |t, cx| {
                let opened = if !preferred_key.is_empty() {
                    t.open_readonly_preview(&preferred_key, cx)
                } else {
                    false
                };
                if !opened {
                    t.open_first_readonly_preview(cx);
                }
            });
            PendingClaudePtyOpen::Any(preferred_key)
        };
        self.pending_open_claude_pty = Some(pending);
        self.sync_claude_pty_previews(cx);
        // Focus `TerminalPanel` directly (not `focus_terminal`, which would focus an interactive
        // `TerminalView` that is about to unmount when switching to the read-only preview) so Esc
        // closes the drawer cleanly even when an interactive shell tab exists.
        let fh = self.terminals.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    pub(crate) fn focus_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminals.update(cx, |t, cx| t.focus_active(window, cx));
    }

    pub(crate) fn open_vendor_login(
        &mut self,
        vendor: Vendor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal = None;
        self.clear_transient_popovers();
        self.terminal_open = true;
        self.terminals
            .update(cx, |t, cx| t.open_vendor_login(vendor, window, cx));
        cx.notify();
    }

    /// Dismiss the topmost transient overlay (palette, modals, popovers, panels, edits, terminal).
    /// Returns true if an overlay was dismissed (and clears any armed double-Esc stop state).
    fn dismiss_overlay(&mut self, cx: &mut Context<Self>) -> bool {
        let dismissed = if self.palette_open {
            self.close_palette(cx);
            true
        } else if std::mem::take(&mut self.shortcuts_open) {
            true
        } else if self.image_preview.take().is_some() {
            true
        } else if self.close_modal_dropdown(cx) {
            true
        } else if self.modal.is_some() {
            self.try_close_modal(cx)
        } else if self.renaming_room.take().is_some() {
            true
        } else if let Some(m) = self.room_menu.as_mut() {
            if !m.deleting {
                self.room_menu = None;
            }
            true
        } else if self.menu.take().is_some() {
            true
        } else if self.collab_popover_open {
            self.collab_popover_open = false;
            true
        } else if self.member_popover.take().is_some() {
            true
        } else if self.mention.is_some() {
            self.mention_dismissed_pos = self.mention.as_ref().map(|m| m.start);
            self.close_mention(cx);
            true
        } else if self.file_drawer.take().is_some() || self.agent_panel.take().is_some() {
            true
        } else if self.drawer.take().is_some() {
            true
        } else if self.room_drawer_open {
            self.room_drawer_open = false;
            self.room_drawer_confirm_action = None;
            true
        } else if self.chat_selection.clear() {
            true
        } else if self.confirm.is_some() {
            self.set_confirm(None);
            true
        } else if self.abort_op_confirm {
            self.abort_op_confirm = false;
            true
        } else if self.pending_edit.is_some() {
            self.cancel_pending_edit(cx);
            true
        } else if self.terminal_open {
            self.terminal_open = false;
            true
        } else {
            false
        };
        if dismissed {
            self.esc_stop_armed = None;
        }
        dismissed
    }

    /// Dismiss the topmost transient UI overlay (or arm double-Esc stop);
    /// returns true if anything was handled.
    fn dismiss_top_overlay(&mut self, cx: &mut Context<Self>) -> bool {
        if self.dismiss_overlay(cx) {
            return true;
        }
        if let Some(rid) = self.current_room_id().map(str::to_string) {
            if self.is_room_busy(&rid) && !self.stopping_rooms.contains(&rid) {
                let armed = self
                    .esc_stop_armed
                    .as_ref()
                    .is_some_and(|(r, at)| r == &rid && at.elapsed() <= Duration::from_millis(1500));
                if armed {
                    self.esc_stop_armed = None;
                    self.stop_room(cx);
                } else {
                    self.esc_stop_armed = Some((rid, Instant::now()));
                    let msg = self.lang.t(
                        "再按一次 Esc 停止回复（或按 Ctrl+. 立即停止）",
                        "Press Esc again to stop (or Ctrl+. to stop immediately)",
                    );
                    self.notify_user_auto(Tone::Neutral, msg, cx);
                }
                return true;
            }
        }
        self.esc_stop_armed = None;
        false
    }

    fn on_close_overlay(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dismiss_top_overlay(cx) {
            cx.propagate();
            return;
        }
        let fh = self.composer.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    fn can_scroll_timeline(&self, window: &Window, cx: &App) -> bool {
        if self.room.is_none()
            || self.welcome.is_some()
            || self.modal.is_some()
            || self.image_preview.is_some()
            || self.renaming_room.is_some()
            || self.room_menu.is_some()
            || self.menu.is_some()
            || self.palette_open
            || self.shortcuts_open
            || self.member_popover.is_some()
            || self.collab_popover_open
            || self.mention.is_some()
        {
            return false;
        }
        if self.terminal_open && self.terminals.focus_handle(cx).contains_focused(window, cx) {
            return false;
        }
        true
    }

    fn on_scroll_timeline_up(&mut self, _: &ScrollTimelineUp, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_scroll_timeline(window, cx) {
            cx.propagate();
            return;
        }
        if let Some(rv) = self.room.as_ref() {
            let vp_h = rv.list.viewport_bounds().size.height;
            let page = (vp_h * 0.85).max(px(240.));
            // When anchored at bottom sentinel (`item_ix >= item_count`), GPUI's `scroll_by`
            // starts from `total_height` (viewport bottom) rather than `total_height - vp_h`,
            // so subtract `vp_h + page` to move up one full page cleanly on the first PageUp.
            let delta = if rv.list.logical_scroll_top().item_ix >= rv.list.item_count() {
                -(vp_h + page)
            } else {
                -page
            };
            rv.list.scroll_by(delta);
            cx.notify();
        }
    }

    fn on_scroll_timeline_down(&mut self, _: &ScrollTimelineDown, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_scroll_timeline(window, cx) {
            cx.propagate();
            return;
        }
        if let Some(rv) = self.room.as_mut() {
            let page = (rv.list.viewport_bounds().size.height * 0.85).max(px(240.));
            rv.list.scroll_by(page);
            if !rv.is_scrolled_away_from_tail() {
                rv.unread_below = 0;
            }
            cx.notify();
        }
    }

    fn on_scroll_timeline_top(&mut self, _: &ScrollTimelineTop, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_scroll_timeline(window, cx) {
            cx.propagate();
            return;
        }
        if let Some(rv) = self.room.as_ref() {
            rv.list.pause_following_tail();
            rv.list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    fn on_jump_to_latest(&mut self, _: &JumpToLatest, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_scroll_timeline(window, cx) {
            cx.propagate();
            return;
        }
        self.jump_to_latest(cx);
    }

    fn on_workbench_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.room.as_ref().is_some_and(|r| r.room.archived)
            || self.welcome.is_some()
            || self.modal.is_some()
            || self.image_preview.is_some()
            || self.renaming_room.is_some()
            || self.room_menu.is_some()
            || self.member_popover.is_some()
            || self.collab_popover_open
            || self.menu.is_some()
            || self.palette_open
            || self.shortcuts_open
            || self.composer.read(cx).is_focused(window)
        {
            return;
        }
        if self.terminal_open && self.terminals.focus_handle(cx).contains_focused(window, cx) {
            return;
        }
        let m = &ev.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        let Some(ch) = ev.keystroke.key_char.as_deref() else {
            return;
        };
        if ch.is_empty() || ch.chars().any(char::is_control) {
            return;
        }
        let fh = self.composer.focus_handle(cx);
        window.focus(&fh, cx);
        self.composer.update(cx, |t, cx| t.insert_text(ch, cx));
        cx.stop_propagation();
        cx.notify();
    }

    fn on_copy_chat_selection(
        &mut self,
        _: &CopyChatSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal.is_some() || self.image_preview.is_some() {
            cx.propagate();
            return;
        }
        if self.terminal_open && self.terminals.focus_handle(cx).contains_focused(window, cx) {
            cx.propagate();
            return;
        }
        if let Some(text) = self.chat_selection.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.show_copy_toast(self.lang.t("已复制选中内容", "Copied selection"), cx);
        } else {
            cx.propagate();
        }
    }
}

fn search_placeholder(l: Lang) -> &'static str {
    l.t("搜索群聊、消息，或输入操作", "Search chats and messages, or type a command")
}

fn toggle_pinned_id(pinned: &mut Vec<String>, room_id: &str) -> bool {
    if let Some(pos) = pinned.iter().position(|id| id == room_id) {
        pinned.remove(pos);
        false
    } else {
        pinned.insert(0, room_id.to_string());
        true
    }
}

fn rewind_toast_message(
    l: Lang,
    n: usize,
    rev: usize,
    has_text: bool,
    has_images: bool,
) -> String {
    let what_zh = match (has_text, has_images) {
        (true, true) => "原话与图片已放回输入框。",
        (false, true) => "原图片已放回输入框。",
        _ => "原话已放回输入框。",
    };
    let what_en = match (has_text, has_images) {
        (true, true) => "and restored your prompt and image(s).",
        (false, true) => "and restored your image(s).",
        _ => "and restored your prompt.",
    };
    match (l, rev > 0) {
        (Lang::Zh, true) => format!(
            "已撤回 {n} 条消息、还原 {rev} 处代码改动并清理底层会话，{what_zh}"
        ),
        (Lang::Zh, false) => format!(
            "已撤回 {n} 条消息并同步清理底层会话，{what_zh}"
        ),
        (Lang::En, true) => format!(
            "Rewound {n} messages, reverted {rev} code change(s), cleaned vendor sessions, {what_en}"
        ),
        (Lang::En, false) => format!(
            "Rewound {n} messages, cleaned vendor sessions, {what_en}"
        ),
    }
}

/// Parse the optional target argument after `/compact` or `/clear`.
///
/// Accepts empty or broadcast tokens (`@all`, `＠all`, `@everyone`, `@所有人`, `@全员`, `@大家`)
/// as `Ok(None)` (all members), and vendor mentions (`@Claude`, `＠Codex`, `@Agy`, `@Antigravity`)
/// as `Ok(Some(vendor))`.
pub(crate) fn parse_slash_target_arg(raw: &str) -> Result<Option<Vendor>, ()> {
    let arg = raw.trim().trim_start_matches(['@', '＠']).trim();
    if arg.is_empty()
        || arg.eq_ignore_ascii_case("all")
        || arg.eq_ignore_ascii_case("everyone")
        || matches!(arg, "所有人" | "全员" | "大家")
    {
        return Ok(None);
    }
    match arg.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Ok(Some(Vendor::Claude)),
        "codex" => Ok(Some(Vendor::Codex)),
        "agy" | "antigravity" => Ok(Some(Vendor::Agy)),
        _ => Err(()),
    }
}

/// Returns `(slash_start_byte, "/...")` when the composer has a leading `/command`
/// (either at the start of the single line, or right after leading `@Vendor` / `＠Vendor` /
/// broadcast mentions matching `parley_core::parse_skill_invocation`).
///
/// Built-in target completions (`/compact @...`, `/clear @...`) stay active across a space when
/// `/` starts the line; all other `/skill` tokens close once whitespace follows so arguments and
/// `@file` completions work normally.
pub(crate) fn slash_token(text: &str, caret: usize) -> Option<(usize, String)> {
    const LEADING_MENTIONS: [&str; 7] = [
        "antigravity",
        "claude-code",
        "claude",
        "codex",
        "agy",
        "everyone",
        "all",
    ];
    const ZH_BROADCASTS: [&str; 3] = ["所有人", "全员", "大家"];
    let is_sep = |c: char| {
        c.is_whitespace() || matches!(c, ',' | '，' | ':' | '：' | ';' | '；' | '、')
    };

    let caret = caret.min(text.len());
    if !text.is_char_boundary(caret) {
        return None;
    }
    let before = &text[..caret];
    if before.contains('\n') {
        return None;
    }
    let mut offset = 0usize;
    let mut saw_mention = false;
    loop {
        let rest = &before[offset..];
        let trimmed = rest.trim_start();
        offset += rest.len() - trimmed.len();
        let rest = &before[offset..];
        if rest.is_empty() {
            return None;
        }
        if rest.starts_with('/') {
            if !rest.chars().any(char::is_whitespace) {
                if rest.len() > 64 {
                    return None;
                }
                return Some((offset, rest.to_string()));
            }
            if !saw_mention {
                let first = rest.split_whitespace().next().unwrap_or("");
                if (first.eq_ignore_ascii_case("/compact") || first.eq_ignore_ascii_case("/clear"))
                    && rest.len() <= 40
                {
                    return Some((offset, rest.to_string()));
                }
            }
            return None;
        }
        if rest.starts_with('@') || rest.starts_with('＠') {
            let prefix_len = if rest.starts_with('@') { 1 } else { '＠'.len_utf8() };
            let after_at = &rest[prefix_len..];
            let matched_len = if let Some(kw) = ZH_BROADCASTS.iter().find(|&&k| after_at.starts_with(k)) {
                kw.len()
            } else {
                let end = after_at
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                    .unwrap_or(after_at.len());
                let word = after_at[..end].to_ascii_lowercase();
                if !LEADING_MENTIONS.contains(&word.as_str()) {
                    return None;
                }
                end
            };
            let after_word = &after_at[matched_len..];
            let after_sep = after_word.trim_start_matches(is_sep);
            if after_sep.len() == after_word.len() {
                // Must be followed by whitespace/separator (prevents matching `@claude/foo.rs`).
                return None;
            }
            let sep_len = after_word.len() - after_sep.len();
            offset += prefix_len + matched_len + sep_len;
            saw_mention = true;
            continue;
        }
        return None;
    }
}

/// Build ranked `/` completion entries: Built-ins -> Project skills -> Global & Plugin primary
/// skills -> sub-skill overrides (shown only when the user typed a non-empty filter query).
pub(crate) fn build_slash_completions(
    query: &str,
    allow_builtins: bool,
    catalog: Option<&SkillCatalogSnapshot>,
    l: Lang,
) -> Vec<Completion> {
    let q_lower = query.to_ascii_lowercase();
    let q_raw = query.trim_start_matches('/');
    let q_skill = q_raw.trim().to_ascii_lowercase();
    let has_space = q_raw.chars().any(char::is_whitespace);

    let mut out: Vec<Completion> = Vec::new();

    if allow_builtins {
        let base_builtins: [(&str, &str); 2] = [
            (
                "/compact",
                l.t(
                    "压缩当前群所有成员上下文（可附焦点）",
                    "Compact all members' context (optional focus)",
                ),
            ),
            (
                "/clear",
                l.t(
                    "清空所有成员上下文，开启全新会话",
                    "Clear all members' context for a fresh session",
                ),
            ),
        ];
        let target_builtins: [(&str, &str); 8] = [
            (
                "/compact @Claude",
                l.t("仅压缩 Claude 的上下文", "Compact only Claude's context"),
            ),
            (
                "/compact @Codex",
                l.t("仅压缩 Codex 的上下文", "Compact only Codex's context"),
            ),
            (
                "/compact @Antigravity",
                l.t("仅压缩 Antigravity 的上下文", "Compact only Antigravity's context"),
            ),
            (
                "/compact @all",
                l.t("压缩所有成员上下文", "Compact all members' context"),
            ),
            (
                "/clear @Claude",
                l.t("仅清空 Claude 的上下文", "Clear only Claude's context"),
            ),
            (
                "/clear @Codex",
                l.t("仅清空 Codex 的上下文", "Clear only Codex's context"),
            ),
            (
                "/clear @Antigravity",
                l.t("仅清空 Antigravity 的上下文", "Clear only Antigravity's context"),
            ),
            (
                "/clear @all",
                l.t("清空所有成员上下文", "Clear all members' context"),
            ),
        ];
        let builtins_iter: Box<dyn Iterator<Item = (&str, &str)>> = if has_space {
            Box::new(target_builtins.into_iter())
        } else {
            Box::new(base_builtins.into_iter())
        };
        for (cmd, desc) in builtins_iter {
            if cmd.to_ascii_lowercase().starts_with(&q_lower) {
                out.push(Completion::Slash {
                    cmd: cmd.to_string(),
                    desc: desc.to_string(),
                    arg_hint: None,
                    origin_badge: None,
                    scope_badge: Some(l.t("内置", "Built-in").to_string()),
                    has_hooks: false,
                    is_builtin: true,
                    is_project: false,
                    append_space: false,
                });
            }
        }
    }

    if !has_space {
        if let Some(snap) = catalog {
            let mut scored: Vec<(u8, u32, &parley_core::SkillDescriptor)> = snap
                .skills
                .iter()
                .filter(|s| s.user_invocable)
                .filter(|s| !(q_skill.is_empty() && s.is_sub_skill_override))
                .filter_map(|s| {
                    let score = parley_core::fuzzy_match_skill(s, &q_skill)?;
                    // Partition strictly into the 2 non-builtin UI sections (Project vs Skills & plugins)
                    // so `fuzzy_match_skill` ranks exact/prefix sub-skill queries above weak description matches.
                    let tier = if s.is_project_local || s.scope.is_project() {
                        0
                    } else {
                        1
                    };
                    Some((tier, score, s))
                })
                .collect();
            scored.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.invoke_name.cmp(&b.2.invoke_name))
                    .then_with(|| a.2.id.cmp(&b.2.id))
            });
            for (_, _, skill) in scored.into_iter().take(40) {
                let origin_badge = Some(match (skill.origin, l) {
                    (SkillOrigin::Claude, _) => "Claude".to_string(),
                    (SkillOrigin::Agy, _) => "Agy".to_string(),
                    (SkillOrigin::Codex, _) => "Codex".to_string(),
                    (SkillOrigin::Shared, Lang::Zh) => "共享".to_string(),
                    (SkillOrigin::Shared, Lang::En) => "Shared".to_string(),
                });
                let scope_badge = match &skill.scope {
                    SkillScope::Project => Some(l.t("项目", "Project").to_string()),
                    SkillScope::Plugin { plugin_name } => Some(plugin_name.clone()),
                    SkillScope::Global => None,
                    SkillScope::Builtin => Some(l.t("内置", "Built-in").to_string()),
                };
                let arg_hint = {
                    let trimmed = skill.argument_hint.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                };
                out.push(Completion::Slash {
                    cmd: format!("/{}", skill.invoke_name),
                    desc: skill.description.clone(),
                    arg_hint,
                    origin_badge,
                    scope_badge,
                    has_hooks: skill.has_hooks,
                    is_builtin: false,
                    is_project: skill.is_project_local || skill.scope.is_project(),
                    append_space: true,
                });
            }
        }
    }

    out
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

/// Who `@q` can mean. Everyone comes first on a bare `@`, and after the members it could be
/// confused with once something is typed (`@a` is Antigravity before `@all`).
fn member_completions(members: &[Vendor], q: &str) -> Vec<Completion> {
    let mut items: Vec<Completion> = members
        .iter()
        .copied()
        .filter(|v| member_aliases(*v).iter().any(|a| a.starts_with(q)))
        .map(Completion::Member)
        .collect();
    let everyone = ["所有人", "全员", "大家", "all", "everyone"].iter().any(|a| a.starts_with(q));
    if members.len() > 1 && everyone {
        items.insert(if q.is_empty() { 0 } else { items.len() }, Completion::Everyone);
    }
    items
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

fn turn_has_unsettled_card(rv: &RoomView, root_msg_id: i64) -> bool {
    let mut ids: HashSet<i64> = HashSet::new();
    ids.insert(root_msg_id);
    // Fixed-point loop captures direct replies & multi-hop auto-chat descendants regardless of msg_id order.
    loop {
        let mut added = false;
        for m in &rv.msgs {
            if !ids.contains(&m.rec.msg_id)
                && m.rec.reply_to_msg_id.is_some_and(|p| ids.contains(&p))
            {
                ids.insert(m.rec.msg_id);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    rv.msgs.iter().filter(|m| ids.contains(&m.rec.msg_id)).any(|m| {
        let Some(att) = m.rec.attachment.as_ref() else {
            return false;
        };
        match att.kind.as_str() {
            "code_change" => match att.edit_mode {
                parley_core::RoomEditMode::Isolated => {
                    !att.merged && att.unblocked_action != "discard"
                }
                parley_core::RoomEditMode::Direct => {
                    !att.reverted && !att.direct_snapshot_path.is_empty()
                }
            },
            "safety_blocked" => att.unblocked_action.is_empty(),
            _ => false,
        }
    })
}

fn format_completion_notification(
    vendor: Vendor,
    status: RoomMessageStatus,
    lang: Lang,
) -> String {
    let status_word = match (lang, status) {
        (Lang::Zh, RoomMessageStatus::Error) => "出错",
        (Lang::Zh, RoomMessageStatus::Cancelled) => "已停止",
        (Lang::Zh, _) => "已回复",
        (Lang::En, RoomMessageStatus::Error) => "errored",
        (Lang::En, RoomMessageStatus::Cancelled) => "stopped",
        (Lang::En, _) => "replied",
    };
    format!("{} {}", format::member_name(vendor), status_word)
}

fn merge_vendor_catalog_if_fresher(
    dst: &mut ModelCatalogSnapshot,
    vendor_key: &str,
    incoming: VendorModelCatalog,
) -> bool {
    if let Some(existing) = dst.vendors.get(vendor_key) {
        if !existing.fetched_at.is_empty()
            && !incoming.fetched_at.is_empty()
            && incoming.fetched_at < existing.fetched_at
        {
            return false;
        }
    }
    dst.vendors.insert(vendor_key.to_string(), incoming);
    true
}

fn merge_model_catalog_snapshot(
    dst: &mut ModelCatalogSnapshot,
    mut incoming: ModelCatalogSnapshot,
    req_seqs: &[(Vendor, u64)],
    latest_seqs: &HashMap<Vendor, u64>,
) {
    for &(vendor, seq) in req_seqs {
        let is_latest = latest_seqs.get(&vendor).copied().unwrap_or(0) == seq;
        if !is_latest {
            continue;
        }
        let key = vendor.as_str();
        if let Some(cat) = incoming.vendors.remove(key) {
            merge_vendor_catalog_if_fresher(dst, key, cat);
        }
    }
}

fn should_poll_claude_pty_on_tick(
    terminal_open: bool,
    mode: ClaudeExecutionMode,
    readonly_preview_count: usize,
) -> bool {
    terminal_open && (mode != ClaudeExecutionMode::HeadlessPrint || readonly_preview_count > 0)
}

fn apply_usage_result(
    current: &mut Load<UsageSnapshot>,
    latest_seq: u64,
    req_seq: u64,
    res: Result<UsageSnapshot, String>,
) -> bool {
    if req_seq == latest_seq {
        *current = match res {
            Ok(u) => Load::Ready(u),
            Err(e) => Load::Failed(e),
        };
        return true;
    }
    // An older slow full refresh (`agy usage`) finishing after a newer fast local refresh must
    // never overwrite newer Claude/Codex/local_stats back to `"pending"`; only opportunistically
    // merge a strictly fresher available `agy` snapshot.
    if let (Load::Ready(cur), Ok(old)) = (current, res) {
        if old.agy.available
            && (cur.agy.fetched_at.is_empty() || old.agy.fetched_at > cur.agy.fetched_at)
        {
            cur.agy = old.agy;
            return true;
        }
    }
    false
}

fn sync_auto_relay_cap_from_engine(
    local: &mut HashMap<String, AutoRelayCapPauseState>,
    room_id: &str,
    engine_pause: Option<AutoRelayCapPauseState>,
) {
    match engine_pause {
        Some(pause) => {
            local.insert(room_id.to_string(), pause);
        }
        None => {
            local.remove(room_id);
        }
    }
}

fn sync_quota_pause_from_engine(
    local: &mut HashMap<String, parley_core::engine::QuotaPause>,
    room_id: &str,
    engine_pause: Option<parley_core::engine::QuotaPause>,
) {
    match engine_pause {
        Some(pause) => {
            local.insert(room_id.to_string(), pause);
        }
        None => {
            local.remove(room_id);
        }
    }
}

fn apply_claude_quota_event_to_pauses(
    quota_paused: &mut HashMap<String, parley_core::engine::QuotaPause>,
    auto_relay_cap_paused: &mut HashMap<String, AutoRelayCapPauseState>,
    cleared: bool,
    end: f64,
    resets: u64,
    now: u64,
) {
    if cleared || end < 0.90 {
        for rid in quota_paused.keys() {
            auto_relay_cap_paused.remove(rid);
        }
        quota_paused.clear();
    } else {
        let expired: Vec<String> = quota_paused
            .iter()
            .filter(|(_, pause)| !pause.still_current(now))
            .map(|(rid, _)| rid.clone())
            .collect();
        for rid in expired {
            quota_paused.remove(&rid);
            auto_relay_cap_paused.remove(&rid);
        }
        for pause in quota_paused.values_mut() {
            if resets > 0 && pause.resets_at == resets {
                pause.util = end;
            }
        }
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_clear_image_cache {
            self.pending_clear_image_cache = false;
            self.pending_evict_images.clear();
            self.image_cache.update(cx, |cache, cx| cache.clear(window, cx));
        } else if !self.pending_evict_images.is_empty() {
            let evict = std::mem::take(&mut self.pending_evict_images);
            self.image_cache.update(cx, |cache, cx| {
                for path in evict {
                    let res = Resource::Path(Arc::from(path.as_path()));
                    cache.remove(&res, window, cx);
                }
            });
        }

        // Clear any stale tray hover tooltip as soon as the window regains focus (if no other rooms are unread).
        let is_active = window.is_window_active();
        if is_active && !self.was_window_active && self.unread_rooms.is_empty() {
            crate::desktop::update_tray_tooltip(cx, "Parley Workbench");
        }
        self.was_window_active = is_active;

        self.schedule_notice_auto_dismiss(cx);

        if let Some(rv) = self.room.as_mut() {
            if rv.unread_below > 0 && !rv.is_scrolled_away_from_tail() {
                rv.unread_below = 0;
            }
        }

        if self.pending_focus && self.welcome.is_none() && self.modal.is_none() && self.renaming_room.is_none() {
            self.pending_focus = false;
            let fh = self.composer.focus_handle(cx);
            window.focus(&fh, cx);
        }
        let top_notice = (!self.notice_in_timeline())
            .then(|| self.render_notice(px(60.), cx))
            .flatten();
        let copy_toast = self.render_copy_toast();
        let room_menu = self.render_room_menu_overlay(window, cx);
        let quota_card = self.render_quota_card(cx);
        self.track_moves(window);
        let mut held_back = false;
        if let Some(rv) = self.room.as_ref() {
            for m in rv.active_runs.iter().chain(rv.msgs.iter().filter(|m| m.is_flowing())) {
                held_back |= m.pace(cx.reduce_motion());
            }
        }
        if held_back {
            window.request_animation_frame();
        }
        let hidden = self.prefs.sidebar_collapsed;
        let gliding = self.moves.gliding();
        let rail = (!hidden || gliding).then(|| {
            div()
                .flex_none()
                .h_full()
                .child(self.render_rail(cx))
                .with_spring(
                    "rail-slide",
                    gpui::SpringAnimation::new(motion::glide())
                        .to(if hidden { 0.0f32 } else { 1. })
                        .from(if gliding && !hidden { 0. } else { 1. })
                        .with_epsilon(0.002),
                    move |el, v| {
                        let x = px((v - 1.) * rail::RAIL_W);
                        // On its way out it no longer takes part in the layout.
                        if hidden { el.absolute().top_0().left(x) } else { el.relative().left(x) }
                    },
                )
                .into_any_element()
        });
        let ghost = self.moves.ghost.filter(|_| !cx.reduce_motion()).map(|(seq, at, id, out)| motion::ghost(seq, at, id, out));
        div()
            .key_context("Workbench")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_workbench_key_down))
            .on_action(cx.listener(|wb, _: &NewRoom, _, cx| {
                // Never throw away a half-filled dialog.
                if wb.modal.is_none() {
                    wb.open_home(None, cx);
                }
            }))
            .on_action(cx.listener(|wb, _: &NewRoomForm, window, cx| {
                if wb.modal.is_none() {
                    wb.open_new_room(window, cx);
                }
            }))
            .on_action(cx.listener(|wb, _: &FocusSearch, window, cx| {
                if wb.palette_open {
                    wb.close_palette(cx);
                } else {
                    wb.open_palette(window, cx);
                }
            }))
            .on_action(cx.listener(|wb, _: &ToggleSidebar, _, cx| wb.toggle_sidebar(cx)))
            .on_action(cx.listener(|wb, _: &ToggleLatestChange, _, cx| wb.toggle_latest_change(cx)))
            .on_action(cx.listener(|wb, _: &ShowShortcuts, _, cx| {
                wb.clear_transient_popovers();
                wb.shortcuts_open = !wb.shortcuts_open;
                cx.notify();
            }))
            .on_action(cx.listener(|wb, _: &ToggleTerminal, window, cx| wb.toggle_terminal(window, cx)))
            .on_action(cx.listener(|wb, _: &ShowSettings, window, cx| wb.open_settings(window, cx)))
            .on_action(cx.listener(|wb, _: &StopRoom, _, cx| wb.stop_room(cx)))
            .on_action(cx.listener(Self::on_close_overlay))
            .on_action(cx.listener(Self::on_copy_chat_selection))
            .on_action(cx.listener(Self::on_scroll_timeline_up))
            .on_action(cx.listener(Self::on_scroll_timeline_down))
            .on_action(cx.listener(Self::on_scroll_timeline_top))
            .on_action(cx.listener(Self::on_jump_to_latest))
            .on_mouse_move(cx.listener(Self::drag_sheet))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(|wb, _, window, cx| wb.release_sheet(window, cx)))
            .relative()
            .flex()
            .size_full()
            .bg(c(theme::p().SIDEBAR))
            .text_color(c(theme::p().TEXT))
            .map(fonts::face)
            .text_size(px(theme::p().TEXT_MD))
            .when_some(rail, |d, r| d.child(r))
            .child(self.render_stage(window, cx))
            .when_some(ghost, |d, g| d.child(g))
            .when_some(room_menu, |d, m| d.child(m))
            .when_some(quota_card, |d, m| d.child(m))
            .when_some(self.render_modal(window, cx), |d, m| d.child(m))
            .when_some(self.render_image_preview_modal(cx), |d, m| d.child(m))
            .when_some(top_notice, |d, n| d.child(n))
            .when_some(copy_toast, |d, t| d.child(t))
            .when_some(self.render_palette(window, cx), |d, p| d.child(p))
            .when_some(self.render_shortcuts(cx), |d, s| d.child(s))
            .when_some(self.render_welcome(window, cx), |d, w| d.child(w))
            .child(titlebar::window_controls(window, gliding && self.modal.is_none() && !self.palette_open))
    }
}

fn parse_auto_state_payload(p: &Value) -> AutoState {
    let next_vendor = p
        .get("next_vendor")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Vendor>().ok());
    let mut next_vendors: Vec<Vendor> = p
        .get("next_vendors")
        .and_then(Value::as_array)
        .map(|arr| {
            let mut list = Vec::new();
            for v in arr
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|s| s.parse::<Vendor>().ok())
            {
                if !list.contains(&v) {
                    list.push(v);
                }
            }
            list
        })
        .unwrap_or_default();
    if next_vendors.is_empty() {
        if let Some(v) = next_vendor {
            next_vendors.push(v);
        }
    }
    AutoState {
        round: p.get("round").and_then(Value::as_u64).unwrap_or(0) as u8,
        max_rounds: p.get("max_rounds").and_then(Value::as_u64).unwrap_or(0) as u8,
        next_vendor: next_vendor.or_else(|| next_vendors.first().copied()),
        next_vendors,
    }
}

fn clear_arbiter_check(
    arbiter_active: &mut HashMap<String, ArbiterActiveState>,
    room_id: &str,
) {
    if let Some(st) = arbiter_active.get_mut(room_id) {
        st.check = None;
        if st.is_empty() {
            arbiter_active.remove(room_id);
        }
    }
}

fn parse_arbiter_decision_note(p: &Value) -> ArbiterLiveNote {
    let phase = p
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut decision = p
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if phase == "stop_loss" && decision.is_empty() {
        let has_cancelled_ids = p
            .get("cancelled_msg_ids")
            .and_then(Value::as_array)
            .map(|arr| !arr.is_empty());
        let has_cancel_vendors = p
            .get("cancel_vendors")
            .and_then(Value::as_array)
            .map(|arr| !arr.is_empty());
        decision = match has_cancelled_ids.or(has_cancel_vendors) {
            Some(false) => "keep".to_string(),
            Some(true) => "cancel".to_string(),
            None => String::new(),
        };
    }
    ArbiterLiveNote {
        phase,
        decision,
        summary: p
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        reason: p
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        backend_label: p
            .get("backend_label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        latency_ms: p.get("latency_ms").and_then(Value::as_u64).unwrap_or(0),
        used_fallback: p
            .get("used_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_arbiter_decision_event(
    arbiter_active: &mut HashMap<String, ArbiterActiveState>,
    last_arbiter_note: &mut HashMap<String, ArbiterLiveNote>,
    auto: &mut HashMap<String, AutoState>,
    room_id: &str,
    user_msg_id: Option<i64>,
    trigger_msg_id: Option<i64>,
    round: Option<u8>,
    room_has_active_msgs: bool,
    note: ArbiterLiveNote,
) {
    match note.phase.as_str() {
        "routing" => {
            arbiter_active.entry(room_id.to_string()).or_default().routing = Some(user_msg_id);
            last_arbiter_note.insert(room_id.to_string(), note);
        }
        "routing_cancelled" => {
            let matches_current = match (
                arbiter_active.get(room_id).and_then(|s| s.routing),
                user_msg_id,
            ) {
                (Some(Some(cur)), Some(ev_id)) => cur == ev_id,
                (Some(_), _) => true,
                (None, _) => false,
            };
            if matches_current {
                if let Some(st) = arbiter_active.get_mut(room_id) {
                    st.routing = None;
                    if st.is_empty() {
                        arbiter_active.remove(room_id);
                    }
                }
                if last_arbiter_note
                    .get(room_id)
                    .is_some_and(|n| n.phase == "routing")
                {
                    last_arbiter_note.remove(room_id);
                }
            }
        }
        "entry" => {
            let clear_routing = match (
                arbiter_active.get(room_id).and_then(|s| s.routing),
                user_msg_id,
            ) {
                (Some(Some(cur)), Some(ev_id)) => ev_id >= cur,
                (Some(_), _) => true,
                (None, _) => false,
            };
            if clear_routing {
                if let Some(st) = arbiter_active.get_mut(room_id) {
                    st.routing = None;
                }
            }
            // Defensively drop any stale prior-turn auto-relay state when a new turn enters.
            auto.remove(room_id);
            let routing_still_active = arbiter_active
                .get(room_id)
                .is_some_and(|s| s.routing.is_some());
            if !routing_still_active {
                clear_arbiter_check(arbiter_active, room_id);
                last_arbiter_note.insert(room_id.to_string(), note);
            }
        }
        "stop_loss_checking" => {
            let entry = arbiter_active.entry(room_id.to_string()).or_default();
            entry.check = Some(ArbiterCheckState::StopLossChecking(trigger_msg_id));
            if entry.routing.is_none() {
                last_arbiter_note.insert(room_id.to_string(), note);
            }
        }
        "stop_loss_cancelled" => {
            let matches_current = match (
                arbiter_active.get(room_id).and_then(|s| s.check.as_ref()),
                trigger_msg_id,
            ) {
                (Some(ArbiterCheckState::StopLossChecking(Some(cur))), Some(ev_id)) => *cur == ev_id,
                (Some(ArbiterCheckState::StopLossChecking(_)), _) => true,
                _ => false,
            };
            if matches_current {
                clear_arbiter_check(arbiter_active, room_id);
                if last_arbiter_note
                    .get(room_id)
                    .is_some_and(|n| n.phase == "stop_loss_checking")
                {
                    last_arbiter_note.remove(room_id);
                }
            }
        }
        "stop_loss" => {
            let clear_checking = match (
                arbiter_active.get(room_id).and_then(|s| s.check.as_ref()),
                trigger_msg_id,
            ) {
                (Some(ArbiterCheckState::StopLossChecking(Some(cur))), Some(ev_id)) => ev_id >= *cur,
                (Some(ArbiterCheckState::StopLossChecking(_)), _) => true,
                _ => false,
            };
            if clear_checking {
                clear_arbiter_check(arbiter_active, room_id);
            }
            let routing_active = arbiter_active
                .get(room_id)
                .is_some_and(|s| s.routing.is_some());
            if !routing_active {
                let is_keep = note.decision.eq_ignore_ascii_case("keep");
                if is_keep || !room_has_active_msgs {
                    if last_arbiter_note
                        .get(room_id)
                        .is_some_and(|n| n.phase == "stop_loss_checking")
                    {
                        last_arbiter_note.remove(room_id);
                    }
                } else {
                    last_arbiter_note.insert(room_id.to_string(), note);
                }
            }
        }
        "handoff_checking" => {
            let entry = arbiter_active.entry(room_id.to_string()).or_default();
            entry.check = Some(ArbiterCheckState::HandoffChecking(round));
            if entry.routing.is_none() {
                last_arbiter_note.insert(room_id.to_string(), note);
            }
        }
        "handoff_cancelled" => {
            let matches_current = match (
                arbiter_active.get(room_id).and_then(|s| s.check.as_ref()),
                round,
            ) {
                (Some(ArbiterCheckState::HandoffChecking(Some(cur))), Some(ev_r)) => *cur == ev_r,
                (Some(ArbiterCheckState::HandoffChecking(_)), _) => true,
                _ => false,
            };
            if matches_current {
                clear_arbiter_check(arbiter_active, room_id);
                if last_arbiter_note
                    .get(room_id)
                    .is_some_and(|n| n.phase == "handoff_checking")
                {
                    last_arbiter_note.remove(room_id);
                }
            }
        }
        "handoff" => {
            let clear_checking = match (
                arbiter_active.get(room_id).and_then(|s| s.check.as_ref()),
                round,
            ) {
                (Some(ArbiterCheckState::HandoffChecking(Some(cur))), Some(ev_r)) => ev_r >= *cur,
                (Some(ArbiterCheckState::HandoffChecking(_)), _) => true,
                _ => false,
            };
            if clear_checking {
                clear_arbiter_check(arbiter_active, room_id);
            }
            let terminal_idle = matches!(note.decision.as_str(), "done" | "ask_user");
            if terminal_idle {
                auto.remove(room_id);
            }
            let routing_active = arbiter_active
                .get(room_id)
                .is_some_and(|s| s.routing.is_some());
            if !routing_active {
                if terminal_idle && !room_has_active_msgs {
                    last_arbiter_note.remove(room_id);
                } else {
                    last_arbiter_note.insert(room_id.to_string(), note);
                }
            }
        }
        _ => {
            let routing_active = arbiter_active
                .get(room_id)
                .is_some_and(|s| s.routing.is_some());
            if !routing_active {
                last_arbiter_note.insert(room_id.to_string(), note);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        active_run_effective_start_ts, apply_arbiter_decision_event,
        apply_claude_quota_event_to_pauses, apply_usage_result, build_slash_completions, chat,
        format_completion_notification, member_completions, mention_token, merge_model_catalog_snapshot,
        merge_vendor_catalog_if_fresher, notice_renders_in_timeline, parse_arbiter_decision_note,
        parse_auto_state_payload, parse_slash_target_arg, should_poll_claude_pty_on_tick,
        slash_token, sync_auto_relay_cap_from_engine, sync_quota_pause_from_engine,
        ArbiterActiveState, ArbiterCheckState, ArbiterLiveNote, AutoState, ChatMsg, Completion,
        Load, RoomView,
    };
    use crate::ui::Lang;
    use gpui::{px, ListAlignment, ListState};
    use parley_core::{
        config::ClaudeExecutionMode, engine::QuotaPause, AgyUsageSnapshot, AutoRelayCapPauseState,
        CatalogSource, ModelCatalogSnapshot, RoomCollabMode, RoomMessageRecord, RoomMessageStatus,
        RoomRecord, RoomSender, RoomStepRecord, SkillCatalogSnapshot, SkillDescriptor, SkillFormat,
        SkillOrigin, SkillScope, StatsSnapshot, UsageSnapshot, Vendor, VendorModelCatalog,
        VendorQuotaSnapshot,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::time::{Duration, Instant};

    fn sample_cat(vendor: Vendor, fetched_at: &str, default_model: &str) -> VendorModelCatalog {
        VendorModelCatalog {
            vendor,
            source: CatalogSource::LiveCli,
            fetched_at: fetched_at.to_string(),
            default_model: default_model.to_string(),
            default_effort: String::new(),
            models: Vec::new(),
            error: String::new(),
        }
    }

    #[test]
    fn slash_token_matches_single_line_commands_and_after_leading_mentions() {
        assert_eq!(slash_token("/cl", 3), Some((0, "/cl".into())));
        assert_eq!(slash_token("/clear @Cl", 10), Some((0, "/clear @Cl".into())));
        assert_eq!(slash_token("/compact @Co", 12), Some((0, "/compact @Co".into())));
        assert_eq!(slash_token("/web args", 9), None);
        assert_eq!(slash_token("hi /clear", 9), None);
        assert_eq!(slash_token("/clear\nnext", 11), None);
        assert_eq!(slash_token("@Claude /web", 12), Some((8, "/web".into())));
        assert_eq!(
            slash_token("＠Claude @Codex /claude:web", "＠Claude @Codex /claude:web".len()),
            Some(("＠Claude @Codex ".len(), "/claude:web".into()))
        );
        assert_eq!(slash_token("@Claude /web args", 17), None);
        assert_eq!(slash_token("@Claude /clear @Co", 18), None);
        assert_eq!(slash_token("@all /web", 9), Some((5, "/web".into())));
        assert_eq!(
            slash_token("@所有人 /web", "@所有人 /web".len()),
            Some(("@所有人 ".len(), "/web".into()))
        );
        // Non-vendor file mentions or unseparated paths must NOT trigger slash completion.
        assert_eq!(slash_token("@src/main.rs /web", 17), None);
        assert_eq!(slash_token("@claude/foo.rs", 14), None);
    }

    #[test]
    fn parse_slash_target_arg_accepts_all_broadcast_and_fullwidth_mentions() {
        assert_eq!(parse_slash_target_arg(""), Ok(None));
        assert_eq!(parse_slash_target_arg("@all"), Ok(None));
        assert_eq!(parse_slash_target_arg("＠ALL"), Ok(None));
        assert_eq!(parse_slash_target_arg("@everyone"), Ok(None));
        assert_eq!(parse_slash_target_arg("@所有人"), Ok(None));
        assert_eq!(parse_slash_target_arg("@Claude"), Ok(Some(Vendor::Claude)));
        assert_eq!(parse_slash_target_arg("＠claude"), Ok(Some(Vendor::Claude)));
        assert_eq!(parse_slash_target_arg("@Codex"), Ok(Some(Vendor::Codex)));
        assert_eq!(parse_slash_target_arg("@Antigravity"), Ok(Some(Vendor::Agy)));
        assert_eq!(parse_slash_target_arg("@agy"), Ok(Some(Vendor::Agy)));
        assert_eq!(parse_slash_target_arg("@unknown"), Err(()));
    }

    #[test]
    fn build_slash_completions_ranks_sections_and_hides_sub_skills_on_bare_slash() {
        let mk_skill = |id: &str, name: &str, scope: SkillScope, sub: bool| SkillDescriptor {
            id: id.into(),
            name: name.into(),
            qualified_names: Vec::new(),
            invoke_name: name.into(),
            description: format!("desc {name}"),
            argument_hint: String::new(),
            origin: SkillOrigin::Claude,
            scope: scope.clone(),
            format: SkillFormat::SkillDir,
            file_path: format!("/skills/{name}/SKILL.md"),
            base_dir: format!("/skills/{name}"),
            plugin_root: None,
            disable_model_invocation: sub,
            user_invocable: true,
            is_sub_skill_override: sub,
            has_hooks: false,
            hooks: Vec::new(),
            is_project_local: scope.is_project(),
            allowed_tools: Vec::new(),
            also_in: Vec::new(),
        };
        let snap = SkillCatalogSnapshot {
            repo_path: "D:/repo".into(),
            scanned_at: String::new(),
            skills: vec![
                mk_skill("g1", "web", SkillScope::Global, false),
                mk_skill("s1", "sub-helper", SkillScope::Global, true),
                mk_skill("p1", "deploy", SkillScope::Project, false),
                mk_skill(
                    "pl1",
                    "plugin-tool",
                    SkillScope::Plugin { plugin_name: "demo".into() },
                    false,
                ),
            ],
            plugin_count: 1,
            has_collisions: false,
        };

        // Bare `/` shows Built-ins -> Project -> Primary Global/Plugin, and hides sub-skill overrides.
        let bare = build_slash_completions("/", true, Some(&snap), Lang::En);
        let cmds: Vec<&str> = bare
            .iter()
            .map(|c| match c {
                Completion::Slash { cmd, .. } => cmd.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(cmds, vec!["/compact", "/clear", "/deploy", "/web", "/plugin-tool"]);

        // Typing a query reveals matching sub-skill overrides cleanly.
        let filtered = build_slash_completions("/sub", true, Some(&snap), Lang::En);
        assert_eq!(filtered.len(), 1);
        assert!(matches!(&filtered[0], Completion::Slash { cmd, .. } if cmd == "/sub-helper"));

        // Exact/prefix sub-skill match must outrank a weak description match on a primary skill.
        let mut snap_rank = snap.clone();
        snap_rank.skills[0].description = "fetches sub-helper docs on the web".into();
        let ranked = build_slash_completions("/sub-helper", true, Some(&snap_rank), Lang::En);
        let ranked_cmds: Vec<&str> = ranked
            .iter()
            .map(|c| match c {
                Completion::Slash { cmd, .. } => cmd.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(ranked_cmds, vec!["/sub-helper", "/web"]);

        // After `@Claude /`, built-ins are excluded while project & user skills still appear.
        let after_mention = build_slash_completions("/", false, Some(&snap), Lang::En);
        let cmds2: Vec<&str> = after_mention
            .iter()
            .map(|c| match c {
                Completion::Slash { cmd, .. } => cmd.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(cmds2, vec!["/deploy", "/web", "/plugin-tool"]);
    }

    #[test]
    fn everyone_is_offered_first_but_never_steals_a_typed_name() {
        use Completion::{Everyone, Member};
        let two = [Vendor::Claude, Vendor::Agy];
        assert_eq!(member_completions(&two, ""), vec![Everyone, Member(Vendor::Claude), Member(Vendor::Agy)]);
        assert_eq!(member_completions(&two, "a"), vec![Member(Vendor::Agy), Everyone]);
        assert_eq!(member_completions(&two, "所"), vec![Everyone]);
        assert_eq!(member_completions(&two, "cl"), vec![Member(Vendor::Claude)]);
        // With one member there is nobody else to add.
        assert_eq!(member_completions(&[Vendor::Codex], ""), vec![Member(Vendor::Codex)]);
    }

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

    #[test]
    fn completion_notification_is_strictly_privacy_safe() {
        assert_eq!(
            format_completion_notification(Vendor::Claude, RoomMessageStatus::Done, Lang::Zh),
            "Claude 已回复"
        );
        assert_eq!(
            format_completion_notification(Vendor::Codex, RoomMessageStatus::Error, Lang::Zh),
            "Codex 出错"
        );
        assert_eq!(
            format_completion_notification(Vendor::Agy, RoomMessageStatus::Cancelled, Lang::En),
            "Antigravity stopped"
        );
    }

    #[test]
    fn model_refresh_seq_and_freshness_reject_stale_out_of_order_results() {
        let mut dst = ModelCatalogSnapshot {
            vendors: BTreeMap::new(),
        };
        dst.vendors.insert(
            "claude".to_string(),
            sample_cat(Vendor::Claude, "2026-12-14T00:00:02Z", "new-claude"),
        );

        // Older `models.updated` event must not overwrite newer catalog.
        assert!(!merge_vendor_catalog_if_fresher(
            &mut dst,
            "claude",
            sample_cat(Vendor::Claude, "2026-12-14T00:00:01Z", "old-claude")
        ));
        assert_eq!(dst.vendors["claude"].default_model, "new-claude");

        // Slow all-vendor refresh (seq=1) returning after a newer Claude refresh (seq=2)
        // must keep Claude at seq=2 while still accepting Agy at seq=1.
        let mut latest_seqs = HashMap::new();
        latest_seqs.insert(Vendor::Claude, 2);
        latest_seqs.insert(Vendor::Codex, 1);
        latest_seqs.insert(Vendor::Agy, 1);

        let mut incoming_vendors = BTreeMap::new();
        incoming_vendors.insert(
            "claude".to_string(),
            sample_cat(Vendor::Claude, "2026-12-14T00:00:03Z", "stale-seq-claude"),
        );
        incoming_vendors.insert(
            "agy".to_string(),
            sample_cat(Vendor::Agy, "2026-12-14T00:00:03Z", "fresh-agy"),
        );
        let req_seqs = vec![(Vendor::Claude, 1), (Vendor::Codex, 1), (Vendor::Agy, 1)];
        merge_model_catalog_snapshot(
            &mut dst,
            ModelCatalogSnapshot {
                vendors: incoming_vendors,
            },
            &req_seqs,
            &latest_seqs,
        );
        assert_eq!(
            dst.vendors["claude"].default_model, "new-claude",
            "stale seq=1 must never overwrite seq=2 even with same/later timestamp"
        );
        assert_eq!(
            dst.vendors["agy"].default_model, "fresh-agy",
            "non-superseded vendor in parallel refresh must still update"
        );
    }

    fn sample_usage(
        claude_status: &str,
        claude_available: bool,
        agy_available: bool,
        agy_fetched_at: &str,
    ) -> UsageSnapshot {
        UsageSnapshot {
            agy: AgyUsageSnapshot {
                available: agy_available,
                fetched_at: agy_fetched_at.to_string(),
                quotas: Vec::new(),
                raw: String::new(),
                error: String::new(),
            },
            claude: VendorQuotaSnapshot {
                available: claude_available,
                status: claude_status.to_string(),
                ..Default::default()
            },
            codex: VendorQuotaSnapshot::default(),
            local_stats: StatsSnapshot {
                total_jobs: 0,
                vendors: BTreeMap::new(),
            },
            note: String::new(),
        }
    }

    #[test]
    fn usage_seq_guard_blocks_stale_pending_overwrite_and_merges_fresh_agy() {
        let mut cur = Load::Ready(sample_usage("ok", true, false, ""));

        // Stale seq=1 finishing after seq=2 with `claude="pending"` and unavailable agy
        // must NOT overwrite newer `claude="ok"`.
        let stale_no_agy = sample_usage("pending", false, false, "");
        assert!(!apply_usage_result(&mut cur, 2, 1, Ok(stale_no_agy)));
        assert_eq!(cur.ready().unwrap().claude.status, "ok");
        assert!(cur.ready().unwrap().claude.available);

        // Stale seq=1 finishing after seq=2 with `claude="pending"` and fresh `agy`
        // upgrades `agy` without touching `claude="ok"`.
        let stale_with_agy = sample_usage("pending", false, true, "2026-12-15T10:00:00Z");
        assert!(apply_usage_result(&mut cur, 2, 1, Ok(stale_with_agy)));
        assert_eq!(cur.ready().unwrap().claude.status, "ok");
        assert!(cur.ready().unwrap().agy.available);
        assert_eq!(cur.ready().unwrap().agy.fetched_at, "2026-12-15T10:00:00Z");

        // Older agy timestamp must not overwrite a newer agy timestamp (even if newer fetch failed).
        let older_agy = sample_usage("pending", false, true, "2026-12-15T09:59:00Z");
        assert!(!apply_usage_result(&mut cur, 3, 1, Ok(older_agy)));
        assert_eq!(cur.ready().unwrap().agy.fetched_at, "2026-12-15T10:00:00Z");

        let mut newer_failed_agy = Load::Ready(sample_usage(
            "ok",
            true,
            false,
            "2026-12-15T10:05:00Z",
        ));
        let stale_ok_agy = sample_usage("pending", false, true, "2026-12-15T10:00:00Z");
        assert!(!apply_usage_result(&mut newer_failed_agy, 4, 1, Ok(stale_ok_agy)));
        assert!(!newer_failed_agy.ready().unwrap().agy.available);
        assert_eq!(
            newer_failed_agy.ready().unwrap().agy.fetched_at,
            "2026-12-15T10:05:00Z"
        );

        // Latest seq=3 (e.g. account switch clearing Claude quota to "pending") applies cleanly.
        let cleared = sample_usage("pending", false, true, "2026-12-15T10:00:00Z");
        assert!(apply_usage_result(&mut cur, 3, 3, Ok(cleared)));
        assert_eq!(cur.ready().unwrap().claude.status, "pending");
        assert!(!cur.ready().unwrap().claude.available);
    }

    #[test]
    fn engine_backed_pause_sync_prevents_lagged_resurrection_and_superseded_popback() {
        let mut local_cap: HashMap<String, AutoRelayCapPauseState> = HashMap::new();
        let pause = AutoRelayCapPauseState {
            room_id: "rm_1".into(),
            rounds: 3,
            cap: 3,
            write: true,
        };
        sync_auto_relay_cap_from_engine(&mut local_cap, "rm_1", Some(pause.clone()));
        assert_eq!(local_cap.get("rm_1"), Some(&pause));

        // Simulate lagged/duplicate broadcast event arriving AFTER engine dismissed/cleared pause:
        // engine reports `None`, so local map drops/refuses to resurrect it.
        sync_auto_relay_cap_from_engine(&mut local_cap, "rm_1", None);
        assert!(!local_cap.contains_key("rm_1"));

        // Same non-resurrection invariant for quota_paused.
        let mut local_quota: HashMap<String, QuotaPause> = HashMap::new();
        let qp = QuotaPause {
            util: 0.92,
            resets_at: 2_000,
            observed_at: 1_000,
            write: true,
        };
        sync_quota_pause_from_engine(&mut local_quota, "rm_1", Some(qp));
        assert!(local_quota.contains_key("rm_1"));
        sync_quota_pause_from_engine(&mut local_quota, "rm_1", None);
        assert!(!local_quota.contains_key("rm_1"));

        // When a quota pause clears (`cleared=true` or `< 90%`), any superseded auto-relay cap
        // on that room is also cleared, while an unrelated room's auto-relay cap stays intact.
        local_quota.insert("rm_1".into(), qp);
        local_cap.insert("rm_1".into(), pause.clone());
        local_cap.insert(
            "rm_2".into(),
            AutoRelayCapPauseState {
                room_id: "rm_2".into(),
                rounds: 2,
                cap: 2,
                write: false,
            },
        );
        apply_claude_quota_event_to_pauses(&mut local_quota, &mut local_cap, true, 0.0, 0, 1_500);
        assert!(local_quota.is_empty());
        assert!(!local_cap.contains_key("rm_1"));
        assert!(local_cap.contains_key("rm_2"));
    }

    #[test]
    fn claude_pty_tick_skips_headless_when_no_previews_exist() {
        assert!(!should_poll_claude_pty_on_tick(
            false,
            ClaudeExecutionMode::InteractivePty,
            1
        ));
        assert!(should_poll_claude_pty_on_tick(
            true,
            ClaudeExecutionMode::InteractivePty,
            0
        ));
        assert!(!should_poll_claude_pty_on_tick(
            true,
            ClaudeExecutionMode::HeadlessPrint,
            0
        ));
        assert!(should_poll_claude_pty_on_tick(
            true,
            ClaudeExecutionMode::HeadlessPrint,
            1
        ));
    }

    #[test]
    fn arbiter_routing_decision_lifecycle_handles_cancel_and_superseded_sends() {
        let mk = |phase: &str, decision: &str, summary: &str| ArbiterLiveNote {
            phase: phase.to_string(),
            decision: decision.to_string(),
            summary: summary.to_string(),
            reason: String::new(),
            backend_label: "cli:agy".to_string(),
            latency_ms: 0,
            used_fallback: false,
        };
        let sample_auto = || AutoState {
            round: 1,
            max_rounds: 0,
            next_vendor: Some(Vendor::Claude),
            next_vendors: vec![Vendor::Claude, Vendor::Agy],
        };
        let mut active: HashMap<String, ArbiterActiveState> = HashMap::new();
        let mut notes: HashMap<String, ArbiterLiveNote> = HashMap::new();
        let mut auto: HashMap<String, AutoState> = HashMap::new();

        // 1. Start routing for msg 10.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(10),
            None,
            None,
            false,
            mk("routing", "", "裁判正在规划本轮调度…"),
        );
        assert_eq!(active.get("rm_1").and_then(|s| s.routing), Some(Some(10)));
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));

        // 2. Superseded by newer send msg 11; stale routing_cancelled for msg 10 must NOT clear msg 11.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(11),
            None,
            None,
            false,
            mk("routing", "", "裁判正在规划本轮调度…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(10),
            None,
            None,
            false,
            mk("routing_cancelled", "", ""),
        );
        assert_eq!(active.get("rm_1").and_then(|s| s.routing), Some(Some(11)));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));

        // 3. Matching routing_cancelled for msg 11 clears routing & live routing note.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(11),
            None,
            None,
            false,
            mk("routing_cancelled", "", ""),
        );
        assert!(!active.contains_key("rm_1"));
        assert!(!notes.contains_key("rm_1"));

        // 4. Normal flow: routing (#12) -> entry (#12) clears routing, drops any stale prior-turn `auto`,
        //    and keeps entry note.
        auto.insert("rm_1".into(), sample_auto());
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(12),
            None,
            None,
            false,
            mk("routing", "", "裁判正在规划本轮调度…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(12),
            None,
            None,
            false,
            mk("entry", "", "并行讨论"),
        );
        assert!(!active.contains_key("rm_1"));
        assert!(!auto.contains_key("rm_1"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("entry"));

        // 5a. Stop-loss checking while sibling active -> actual cancellation keeps stop_loss note.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(37),
            None,
            true,
            mk("stop_loss_checking", "", "裁判正在评估是否止损…"),
        );
        assert_eq!(
            active.get("rm_1").and_then(|s| s.check.as_ref()),
            Some(&ArbiterCheckState::StopLossChecking(Some(37)))
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(37),
            None,
            true,
            mk("stop_loss", "cancel", "裁判止损：已取消 Antigravity #38"),
        );
        assert!(!active.contains_key("rm_1"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("stop_loss"));

        // 5b. No-op stop-loss (`decision == "keep"`) while sibling active clears `stop_loss_checking` note cleanly.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(39),
            None,
            true,
            mk("stop_loss_checking", "", "裁判正在评估是否止损…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(39),
            None,
            true,
            mk("stop_loss", "keep", "裁判止损：保留其余成员继续执行"),
        );
        assert!(!active.contains_key("rm_1"));
        assert!(!notes.contains_key("rm_1"));

        // 6. Handoff checking -> terminal `done` / `ask_user` clears active state, `auto`, and idle note.
        auto.insert("rm_1".into(), sample_auto());
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff_checking", "", "裁判正在决定下一步交接…"),
        );
        assert_eq!(
            active.get("rm_1").and_then(|s| s.check.as_ref()),
            Some(&ArbiterCheckState::HandoffChecking(Some(1)))
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff", "done", "裁判收尾：无需继续接力"),
        );
        assert!(!active.contains_key("rm_1"));
        assert!(!notes.contains_key("rm_1"));
        assert!(!auto.contains_key("rm_1"));

        auto.insert("rm_1".into(), sample_auto());
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff", "ask_user", "等待你确认"),
        );
        assert!(!auto.contains_key("rm_1"));
        assert!(!notes.contains_key("rm_1"));

        // 7. Handoff checking -> StartParallelDev (round increments 0 -> 1) clears checking & keeps note/auto.
        auto.insert("rm_1".into(), sample_auto());
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(0),
            false,
            mk("handoff_checking", "", "裁判正在决定下一步交接…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff", "start_parallel_dev", "裁判转入并行开发（Claude Code, Antigravity）"),
        );
        assert!(!active.contains_key("rm_1"));
        assert!(auto.contains_key("rm_1"));
        assert_eq!(
            notes.get("rm_1").map(|n| n.decision.as_str()),
            Some("start_parallel_dev")
        );

        // 8. Stale handoff_cancelled must NOT clobber a newer routing phase from a fresh user send.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff_checking", "", "裁判正在决定下一步交接…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(50),
            None,
            None,
            false,
            mk("routing", "", "裁判正在规划本轮调度…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff_cancelled", "", ""),
        );
        assert_eq!(active.get("rm_1").and_then(|s| s.routing), Some(Some(50)));
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));
    }

    #[test]
    fn overlapping_turn1_checks_never_clobber_or_clear_turn2_routing() {
        let mk = |phase: &str, decision: &str, summary: &str| ArbiterLiveNote {
            phase: phase.to_string(),
            decision: decision.to_string(),
            summary: summary.to_string(),
            reason: String::new(),
            backend_label: "cli:agy".to_string(),
            latency_ms: 0,
            used_fallback: false,
        };
        let mut active: HashMap<String, ArbiterActiveState> = HashMap::new();
        let mut notes: HashMap<String, ArbiterLiveNote> = HashMap::new();
        let mut auto: HashMap<String, AutoState> = HashMap::new();

        // Turn 2 starts async entry routing for user_msg_id=20 while Turn 1 still runs.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(20),
            None,
            None,
            true,
            mk("routing", "", "裁判正在规划本轮调度…"),
        );
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));

        // Turn 1 emits `stop_loss_checking` and then completes with `stop_loss`:
        // Turn 2's active `Routing(Some(20))` and its live note must remain intact throughout.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(15),
            None,
            true,
            mk("stop_loss_checking", "", "裁判正在评估是否止损…"),
        );
        assert_eq!(active.get("rm_1").and_then(|s| s.routing), Some(Some(20)));
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));

        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(15),
            None,
            true,
            mk("stop_loss", "cancel", "裁判止损：已取消 Codex #16"),
        );
        assert_eq!(active.get("rm_1").and_then(|s| s.routing), Some(Some(20)));
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));

        // Turn 1 also emits `handoff_checking` and `handoff` (`done`): still must not clear Turn 2 routing.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(0),
            false,
            mk("handoff_checking", "", "裁判正在决定下一步交接…"),
        );
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));

        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(0),
            false,
            mk("handoff", "done", "裁判收尾"),
        );
        assert_eq!(active.get("rm_1").and_then(|s| s.routing), Some(Some(20)));
        assert_eq!(active.get("rm_1").and_then(ArbiterActiveState::phase), Some("routing"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("routing"));

        // Even if Turn 1 leaves a lingering check open when Turn 2's `entry` arrives, `entry` clears both.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff_checking", "", "裁判正在决定下一步交接…"),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            Some(20),
            None,
            None,
            false,
            mk("entry", "discuss", "并行讨论"),
        );
        assert!(!active.contains_key("rm_1"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("entry"));

        // Late `handoff_cancelled` from Turn 1 after Turn 2 entered is a clean no-op.
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            None,
            Some(1),
            false,
            mk("handoff_cancelled", "", ""),
        );
        assert!(!active.contains_key("rm_1"));
        assert_eq!(notes.get("rm_1").map(|n| n.phase.as_str()), Some("entry"));
    }

    #[test]
    fn parse_arbiter_decision_note_infers_stop_loss_decision_fallback() {
        let explicit_keep = parse_arbiter_decision_note(&serde_json::json!({
            "phase": "stop_loss",
            "decision": "keep",
            "summary": "裁判止损：保留其余成员继续执行",
            "cancelled_msg_ids": [],
        }));
        assert_eq!(explicit_keep.decision, "keep");

        let explicit_cancel = parse_arbiter_decision_note(&serde_json::json!({
            "phase": "stop_loss",
            "decision": "cancel",
            "summary": "裁判止损：已取消 Antigravity #42",
            "cancelled_msg_ids": [42],
        }));
        assert_eq!(explicit_cancel.decision, "cancel");

        let fallback_keep = parse_arbiter_decision_note(&serde_json::json!({
            "phase": "stop_loss",
            "summary": "裁判止损：保留其余成员继续执行",
            "cancelled_msg_ids": [],
            "cancel_vendors": [],
        }));
        assert_eq!(fallback_keep.decision, "keep");

        let fallback_cancel = parse_arbiter_decision_note(&serde_json::json!({
            "phase": "stop_loss",
            "summary": "裁判止损：已取消 Antigravity #42",
            "cancelled_msg_ids": [42],
        }));
        assert_eq!(fallback_cancel.decision, "cancel");

        // Feeding fallback-inferred `keep` after `stop_loss_checking` clears the transient note.
        let mut active: HashMap<String, ArbiterActiveState> = HashMap::new();
        let mut notes: HashMap<String, ArbiterLiveNote> = HashMap::new();
        let mut auto: HashMap<String, AutoState> = HashMap::new();
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(41),
            None,
            true,
            parse_arbiter_decision_note(&serde_json::json!({
                "phase": "stop_loss_checking",
                "summary": "裁判正在评估是否止损…",
            })),
        );
        apply_arbiter_decision_event(
            &mut active,
            &mut notes,
            &mut auto,
            "rm_1",
            None,
            Some(41),
            None,
            true,
            fallback_keep,
        );
        assert!(!active.contains_key("rm_1"));
        assert!(!notes.contains_key("rm_1"));
    }

    #[test]
    fn auto_state_payload_parses_single_and_multi_vendor_batches() {
        let single = serde_json::json!({
            "round": 1,
            "max_rounds": 0,
            "next_vendor": "claude",
        });
        let st_single = parse_auto_state_payload(&single);
        assert_eq!(st_single.round, 1);
        assert_eq!(st_single.next_vendor, Some(Vendor::Claude));
        assert_eq!(st_single.next_vendors, vec![Vendor::Claude]);

        let multi = serde_json::json!({
            "round": 2,
            "max_rounds": 4,
            "next_vendor": "claude",
            "next_vendors": ["claude", "agy", "claude"],
        });
        let st_multi = parse_auto_state_payload(&multi);
        assert_eq!(st_multi.round, 2);
        assert_eq!(st_multi.max_rounds, 4);
        assert_eq!(st_multi.next_vendor, Some(Vendor::Claude));
        assert_eq!(st_multi.next_vendors, vec![Vendor::Claude, Vendor::Agy]);
    }

    #[test]
    fn rewind_toast_message_adapts_for_text_and_images() {
        use super::rewind_toast_message;

        let zh_img_only = rewind_toast_message(Lang::Zh, 2, 0, false, true);
        assert!(zh_img_only.contains("原图片已放回输入框"));
        let zh_both = rewind_toast_message(Lang::Zh, 2, 1, true, true);
        assert!(zh_both.contains("原话与图片已放回输入框"));
        let en_img_only = rewind_toast_message(Lang::En, 3, 0, false, true);
        assert!(en_img_only.contains("restored your image(s)"));
        let en_both = rewind_toast_message(Lang::En, 3, 1, true, true);
        assert!(en_both.contains("restored your prompt and image(s)"));
        let en_text_only = rewind_toast_message(Lang::En, 1, 0, true, false);
        assert!(en_text_only.contains("restored your prompt."));
    }

    fn test_room_record() -> RoomRecord {
        RoomRecord {
            room_id: "rm_test".into(),
            title: "Test".into(),
            repo_path: String::new(),
            base_branch: String::new(),
            edit_mode: parley_core::RoomEditMode::Isolated,
            auto_chat_enabled: true,
            auto_chat_max_rounds: 0,
            write_lock_sticky: false,
            archived: false,
            created_at: "2026-12-16T00:00:00Z".into(),
            updated_at: "2026-12-16T00:00:00Z".into(),
            last_message_at: "2026-12-16T00:00:00Z".into(),
            message_count: 0,
            last_message_preview: String::new(),
            active_run_count: 0,
            auto_chat_round: 0,
            custom_system_prompt: String::new(),
            title_is_default: false,
            is_git_repo: false,
            has_git_head: false,
            collab_mode: RoomCollabMode::Auto,
        }
    }

    fn test_msg(
        msg_id: i64,
        display_seq: Option<i64>,
        sender: RoomSender,
        status: RoomMessageStatus,
        created_at: &str,
        finished_at: &str,
    ) -> RoomMessageRecord {
        RoomMessageRecord {
            msg_id,
            display_seq,
            room_id: "rm_test".into(),
            sender,
            status,
            mode: parley_core::RoomTurnMode::Readonly,
            content_md: String::new(),
            mentions: Vec::new(),
            reply_to_msg_id: None,
            auto_round: 0,
            attachment: None,
            images: Vec::new(),
            steps: Vec::new(),
            duration_sec: 0.0,
            input_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            error: String::new(),
            created_at: created_at.into(),
            finished_at: finished_at.into(),
        }
    }

    #[test]
    fn room_view_split_orders_active_runs_streaming_first_never_vendor_all_and_promotes_by_display_seq() {
        // User #71 committed at display_seq 71; Claude #72 (Queued) and Agy #73 (Streaming)
        // start in the same batch. Agy must sort BEFORE Claude because Streaming precedes Queued.
        let user_71 = test_msg(71, Some(71), RoomSender::User, RoomMessageStatus::Done, "2026-12-16T02:00:00Z", "2026-12-16T02:00:00Z");
        let mut claude_72 = test_msg(72, None, RoomSender::Vendor(Vendor::Claude), RoomMessageStatus::Queued, "2026-12-16T02:00:01Z", "");
        claude_72.reply_to_msg_id = Some(71);
        let mut agy_73 = test_msg(73, None, RoomSender::Vendor(Vendor::Agy), RoomMessageStatus::Streaming, "2026-12-16T02:00:01Z", "");
        agy_73.reply_to_msg_id = Some(71);
        agy_73.steps.push(RoomStepRecord {
            id: 1,
            msg_id: 73,
            step_no: 1,
            kind: "thinking".into(),
            label: "Thinking".into(),
            detail: String::new(),
            ts: "2026-12-16T02:00:03Z".into(),
        });

        let (msgs, active_runs) = RoomView::split_hydrated(vec![
            ChatMsg::new(claude_72.clone()),
            ChatMsg::new(agy_73.clone()),
            ChatMsg::new(user_71.clone()),
        ]);
        let mut rv = RoomView {
            room: test_room_record(),
            members: Vec::new(),
            list: ListState::new(msgs.len() + 1, ListAlignment::Bottom, px(1600.)),
            msgs,
            active_runs,
            has_more: false,
            has_newer: false,
            loading_more: false,
            unread_below: 0,
        };

        assert_eq!(rv.msgs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![71]);
        // Agy (Streaming) is first, Claude (Queued) is second — never Vendor::ALL order.
        assert_eq!(rv.active_runs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![73, 72]);
        assert!(rv.has_active_descendant(71));

        // Even when Claude ALSO transitions to Streaming AFTER Agy, Agy stays first (`started_at` ASC).
        let t_earlier = Instant::now() - Duration::from_secs(5);
        let t_later = Instant::now();
        rv.active_runs[0].started_at = Some(t_earlier); // Agy #73
        rv.active_runs[1].rec.status = RoomMessageStatus::Streaming;
        rv.active_runs[1].started_at = Some(t_later); // Claude #72
        rv.sort_active_runs();
        assert_eq!(rv.active_runs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![73, 72]);

        // 1. Fast Agy #73 finishes first with display_seq = Some(72) -> promoted out of dock to tail of `msgs`.
        let mut agy_73_done = agy_73.clone();
        agy_73_done.display_seq = Some(72);
        agy_73_done.status = RoomMessageStatus::Done;
        agy_73_done.content_md = "Agy reply".into();
        agy_73_done.finished_at = "2026-12-16T02:00:08Z".into();
        rv.upsert(agy_73_done);
        assert_eq!(rv.msgs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![71, 73]);
        assert_eq!(rv.active_runs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![72]);
        assert!(rv.has_active_descendant(71));

        // 2. Mid-run user #74 arrives with display_seq = Some(73) -> commits after #73 while #72 stays in dock.
        let user_74 = test_msg(74, Some(73), RoomSender::User, RoomMessageStatus::Done, "2026-12-16T02:00:10Z", "2026-12-16T02:00:10Z");
        rv.upsert(user_74);
        assert_eq!(rv.msgs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![71, 73, 74]);
        assert_eq!(rv.active_runs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![72]);

        // 3. Slow Claude #72 cancels with empty `content_md` after streaming partial text and gets display_seq = Some(74):
        //    promoted cleanly at the bottom AFTER #74, preserving its streamed live buffer!
        rv.active_runs[0].live = "Partial Claude output".into();
        let mut claude_72_cancelled = claude_72.clone();
        claude_72_cancelled.display_seq = Some(74);
        claude_72_cancelled.status = RoomMessageStatus::Cancelled;
        claude_72_cancelled.finished_at = "2026-12-16T02:00:45Z".into();
        rv.upsert(claude_72_cancelled);

        assert_eq!(rv.msgs.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(), vec![71, 73, 74, 72]);
        assert!(rv.active_runs.is_empty());
        assert!(!rv.has_active_descendant(71));
        // `index_of` works even when `msg_id`s are out-of-order relative to `display_seq`!
        assert_eq!(rv.index_of(73), Some(1));
        assert_eq!(rv.index_of(72), Some(3));
        assert_eq!(rv.msgs[3].text(), "Partial Claude output");
    }

    #[test]
    fn completed_ai_timestamp_prefers_finished_at_and_active_start_skips_waiting_step() {
        let done_ai = test_msg(
            10,
            Some(10),
            RoomSender::Vendor(Vendor::Agy),
            RoomMessageStatus::Done,
            "2026-12-16T02:00:00Z",
            "2026-12-16T02:05:12Z",
        );
        assert_eq!(chat::display_message_timestamp(&done_ai), "2026-12-16T02:05:12Z");

        let done_ai_no_finish = test_msg(
            11,
            Some(11),
            RoomSender::Vendor(Vendor::Claude),
            RoomMessageStatus::Done,
            "2026-12-16T02:00:00Z",
            "",
        );
        assert_eq!(chat::display_message_timestamp(&done_ai_no_finish), "2026-12-16T02:00:00Z");

        let mut active_ai = test_msg(
            12,
            None,
            RoomSender::Vendor(Vendor::Codex),
            RoomMessageStatus::Streaming,
            "2026-12-16T02:00:00Z",
            "",
        );
        active_ai.steps.push(RoomStepRecord {
            id: 1,
            msg_id: 12,
            step_no: 1,
            kind: "info".into(),
            label: "Waiting for workspace lock".into(),
            detail: "等待工作区锁".into(),
            ts: "2026-12-16T02:00:01Z".into(),
        });
        active_ai.steps.push(RoomStepRecord {
            id: 2,
            msg_id: 12,
            step_no: 2,
            kind: "tool".into(),
            label: "Read".into(),
            detail: "src/main.rs".into(),
            ts: "2026-12-16T02:04:00Z".into(),
        });
        assert_eq!(active_run_effective_start_ts(&active_ai), "2026-12-16T02:04:00Z");
    }

    #[test]
    fn compare_active_runs_is_strict_total_order_across_mixed_hydrated_and_live_runs() {
        use super::compare_active_runs;
        use std::cmp::Ordering;

        let t0 = Instant::now() - Duration::from_secs(10);
        // Repro triple from verifier-8:
        // A: hydrated (`started_at = None`), effective_start_ts = 02:00:05Z
        // B: live (`started_at = Some(t0 + 2s)`), no non-waiting step -> created_at = 02:00:01Z
        // C: live (`started_at = Some(t0 + 1s)`), first step = 02:00:10Z
        let mut a = ChatMsg::new(test_msg(
            101,
            None,
            RoomSender::Vendor(Vendor::Claude),
            RoomMessageStatus::Streaming,
            "2026-12-16T02:00:05Z",
            "",
        ));
        a.started_at = None;

        let mut b = ChatMsg::new(test_msg(
            102,
            None,
            RoomSender::Vendor(Vendor::Codex),
            RoomMessageStatus::Streaming,
            "2026-12-16T02:00:01Z",
            "",
        ));
        b.started_at = Some(t0 + Duration::from_secs(2));

        let mut c_rec = test_msg(
            103,
            None,
            RoomSender::Vendor(Vendor::Agy),
            RoomMessageStatus::Streaming,
            "2026-12-16T02:00:01Z",
            "",
        );
        c_rec.steps.push(RoomStepRecord {
            id: 1,
            msg_id: 103,
            step_no: 1,
            kind: "thinking".into(),
            label: "Thinking".into(),
            detail: String::new(),
            ts: "2026-12-16T02:00:10Z".into(),
        });
        let mut c = ChatMsg::new(c_rec);
        c.started_at = Some(t0 + Duration::from_secs(1));

        let d = ChatMsg::new(test_msg(
            104,
            None,
            RoomSender::Vendor(Vendor::Claude),
            RoomMessageStatus::Queued,
            "2026-12-16T01:59:59Z",
            "",
        ));

        let items = [&a, &b, &c, &d];
        // Verify reflexivity, antisymmetry, and transitivity over every triple.
        for x in &items {
            assert_eq!(compare_active_runs(x, x), Ordering::Equal);
            for y in &items {
                assert_eq!(compare_active_runs(x, y), compare_active_runs(y, x).reverse());
                for z in &items {
                    if compare_active_runs(x, y) != Ordering::Greater
                        && compare_active_runs(y, z) != Ordering::Greater
                    {
                        assert_ne!(
                            compare_active_runs(x, z),
                            Ordering::Greater,
                            "transitivity violated for msg_ids ({}, {}, {})",
                            x.rec.msg_id,
                            y.rec.msg_id,
                            z.rec.msg_id
                        );
                    }
                }
            }
        }

        // Verify expected order: hydrated A < live earlier C < live later B < queued D.
        let mut sorted = vec![d, b, c, a];
        sorted.sort_by(compare_active_runs);
        assert_eq!(
            sorted.iter().map(|m| m.rec.msg_id).collect::<Vec<_>>(),
            vec![101, 103, 102, 104]
        );
    }

    #[test]
    fn an_answer_that_arrives_whole_is_still_written_out() {
        let rec = |status, seq: Option<i64>, text: &str| {
            let mut r = test_msg(1, seq, RoomSender::Vendor(Vendor::Claude), status, "2026-12-22T00:00:00Z", "");
            r.content_md = text.into();
            r
        };
        let running = ChatMsg::new(rec(RoomMessageStatus::Streaming, None, ""));
        let done = ChatMsg::new(rec(RoomMessageStatus::Done, Some(2), &"答案是把它放进配置。".repeat(30)));
        // Opening an old room shows everything at once.
        assert_eq!(done.visible(), done.text());
        done.write_on_from(&running);
        assert!(done.is_flowing() && done.visible().is_empty());
        assert!(done.pace(false));
        assert!(!done.visible().is_empty() && done.visible().len() < done.text().len());
        // Copying never waits for the animation.
        assert_eq!(done.text().chars().count(), 300);
        done.pace(true);
        assert!(!done.is_flowing());
        assert_eq!(done.visible(), done.text());

        // Failed replies show their error right away.
        let failed = ChatMsg::new(rec(RoomMessageStatus::Error, Some(3), "x"));
        failed.write_on_from(&running);
        assert!(!failed.is_flowing());
    }

    #[test]
    fn open_marks_wait_until_they_close() {
        assert_eq!(super::settled_prefix("看完了，**结论"), "看完了，");
        assert_eq!(super::settled_prefix("看完了，**结论**：重"), "看完了，**结论**：重");
        assert_eq!(super::settled_prefix("1. `max` 默认 3\n2. `time"), "1. `max` 默认 3\n2. ");
        // Code keeps every character, and a mark that never closes is not held back for ever.
        assert_eq!(super::settled_prefix("```ts\nlet a = `x"), "```ts\nlet a = `x");
        let long = format!("**{}", "字".repeat(40));
        assert_eq!(super::settled_prefix(&long), long);
    }

    #[test]
    fn streamed_text_flows_out_and_never_splits_a_character() {
        let mut m = ChatMsg::new(test_msg(
            1,
            None,
            RoomSender::Vendor(Vendor::Claude),
            RoomMessageStatus::Streaming,
            "2026-12-22T00:00:00Z",
            "",
        ));
        m.live = "你好，世界。".repeat(20);
        let mut frames = 0;
        while m.shown.get() < m.live.len() {
            assert!(m.pace(false));
            assert!(m.live.is_char_boundary(m.shown.get()));
            frames += 1;
            assert!(frames < 2000, "text must finish");
        }
        // Newest first, so ages only grow.
        let ages = m.wet_ages();
        assert!(!ages.is_empty() && ages.windows(2).all(|w| w[0] <= w[1]));
        assert!(frames > 1, "it flows instead of jumping");
        assert_eq!(m.visible(), m.live);
        // With animations off everything shows at once.
        m.live.push_str("再来一段");
        assert!(!m.pace(true));
        assert_eq!(m.visible(), m.live);
    }

    #[test]
    fn is_scrolled_away_from_tail_handles_has_newer_empty_following_and_unmeasured() {
        use super::is_scrolled_away_from_tail;
        use gpui::FollowMode;

        let empty = ListState::new(1, ListAlignment::Bottom, px(1600.));
        assert!(!is_scrolled_away_from_tail(&empty, false));
        assert!(is_scrolled_away_from_tail(&empty, true));

        let list = ListState::new(20, ListAlignment::Bottom, px(1600.));
        list.set_follow_mode(FollowMode::Tail);
        assert!(!is_scrolled_away_from_tail(&list, false));
        assert!(is_scrolled_away_from_tail(&list, true));

        // Before first paint (`viewport_bounds` height == 0), never falsely claim scrolled away.
        list.pause_following_tail();
        assert!(!is_scrolled_away_from_tail(&list, false));
    }

    #[test]
    fn toggle_pinned_id_inserts_at_front_and_removes_cleanly() {
        use super::toggle_pinned_id;

        let mut pinned = Vec::new();
        assert!(toggle_pinned_id(&mut pinned, "rm_a"));
        assert!(toggle_pinned_id(&mut pinned, "rm_b"));
        assert_eq!(pinned, vec!["rm_b", "rm_a"]);
        assert!(!toggle_pinned_id(&mut pinned, "rm_a"));
        assert_eq!(pinned, vec!["rm_b"]);
        assert!(!toggle_pinned_id(&mut pinned, "rm_b"));
        assert!(pinned.is_empty());
    }
}
