//! Parley workbench UI (calm Linear/Raycast-style tool: white surfaces, hairlines, small
//! radii, ink primary actions). Owned by Claude Code; the engine, IPC and desktop bridge it
//! talks to live in `parley-core`, `parley-ipc` and `crate::host`.

pub mod assets;
pub mod components;
mod consult;
mod diff_view;
pub mod format;
pub mod i18n;
mod jobs;
pub mod prefs;
mod rail;
mod settings;
mod terminal;
pub mod text_input;
pub mod theme;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    actions, div, prelude::*, px, App, Context, Entity, FocusHandle, Focusable, KeyBinding,
    ScrollHandle, SharedString, Subscription, Task, Window,
};
use parley_core::{
    ConsultGroup, DoctorReport, JobDetail, JobFilter, JobKind, JobRecord, JobStatus, MergePreview,
    ParleyEngine, ParleyEvent, RepoDetail, StructuredDiff, UsageSnapshot, Vendor,
};
use serde_json::Value;

use crate::host::ParleyHost;
use components::Tone;
use i18n::Lang;
use prefs::UiPrefs;
use terminal::TerminalPanel;
use text_input::{InputEvent, TextInput};
use theme::c;

actions!(parley_workbench, [NewJob, ShowJobs, ShowConsult, ShowTerminal, ShowSettings, FocusSearch]);

pub fn init(cx: &mut App) {
    text_input::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-n", NewJob, Some("Workbench")),
        KeyBinding::new("ctrl-k", FocusSearch, Some("Workbench")),
        KeyBinding::new("ctrl-1", ShowJobs, Some("Workbench")),
        KeyBinding::new("ctrl-2", ShowConsult, Some("Workbench")),
        KeyBinding::new("ctrl-3", ShowTerminal, Some("Workbench")),
        KeyBinding::new("ctrl-,", ShowSettings, Some("Workbench")),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainView {
    Jobs,
    Consult,
    Terminal,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListFilter {
    All,
    Active,
    Review,
    Attention,
    Merged,
}

impl ListFilter {
    fn matches(self, s: JobStatus) -> bool {
        match self {
            ListFilter::All => true,
            ListFilter::Active => s.is_active(),
            ListFilter::Review => matches!(s, JobStatus::AwaitingReview | JobStatus::Completed),
            ListFilter::Attention => matches!(s, JobStatus::Blocked | JobStatus::Failed),
            ListFilter::Merged => s == JobStatus::Merged,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailTab {
    Log,
    Diff,
    Tests,
    Turns,
    Findings,
}

pub enum Load<T> {
    Idle,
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

#[derive(Clone)]
pub struct LogLine {
    pub ts: SharedString,
    pub kind: SharedString,
    pub text: SharedString,
    pub raw: SharedString,
}

impl LogLine {
    fn from_parsed(ts: &str, parsed: &Value, raw: &str) -> Self {
        let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("raw");
        let text = parsed.get("text").and_then(Value::as_str).unwrap_or("");
        Self {
            ts: if ts.is_empty() { SharedString::default() } else { format::clock(ts).into() },
            kind: kind.to_string().into(),
            text: text.to_string().into(),
            raw: raw.to_string().into(),
        }
    }
}

/// Inline form shown in the detail pane (no modal dialogs for routine work).
pub enum Composer {
    NewJob {
        vendor: Vendor,
        task: Entity<TextInput>,
        base: Entity<TextInput>,
        scope: Entity<TextInput>,
    },
    Resume {
        job_id: String,
        task: Entity<TextInput>,
    },
    Review {
        target: String,
        reviewer: Vendor,
        notes: Entity<TextInput>,
    },
}

pub struct MergePanel {
    pub job_id: String,
    pub preview: Load<MergePreview>,
    pub delete_branch: bool,
    pub cleanup: bool,
}

pub struct Notice {
    pub tone: Tone,
    pub text: SharedString,
}

pub struct Workbench {
    pub(crate) lang: Lang,
    pub(crate) prefs: UiPrefs,
    pub(crate) parley_home: PathBuf,
    pub(crate) ipc_online: bool,
    pub(crate) view: MainView,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) search: Entity<TextInput>,

    // repositories
    pub(crate) repos: Load<Vec<RepoDetail>>,
    pub(crate) repo: Option<String>,

    // jobs
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) active_all: Vec<JobRecord>,
    pub(crate) filter: ListFilter,
    pub(crate) selected: Option<String>,
    pub(crate) detail: Option<JobDetail>,
    pub(crate) log: Vec<LogLine>,
    pub(crate) raw_log: bool,
    pub(crate) follow_log: bool,
    pub(crate) tab: DetailTab,
    pub(crate) diff: Load<StructuredDiff>,
    pub(crate) diff_key: Option<(String, String)>,
    pub(crate) diff_file: usize,
    pub(crate) merge: Option<MergePanel>,
    pub(crate) composer: Option<Composer>,
    pub(crate) composer_subs: Vec<Subscription>,
    pub(crate) confirm: Option<String>,
    pub(crate) busy: Option<String>,

    // consult
    pub(crate) groups: Vec<ConsultGroup>,
    pub(crate) group: Option<String>,
    pub(crate) consult_raw: bool,
    pub(crate) consult_form: Option<consult::ConsultForm>,

    // side panels
    pub(crate) terminals: Entity<TerminalPanel>,
    pub(crate) settings: settings::SettingsState,
    pub(crate) doctor: Load<DoctorReport>,
    pub(crate) usage: Load<UsageSnapshot>,

    pub(crate) notice: Option<Notice>,
    pub(crate) list_scroll: ScrollHandle,
    pub(crate) log_scroll: ScrollHandle,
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
        let lang = prefs.lang;
        let mut events = host.subscribe_events();
        let settings = settings::SettingsState::new(window, cx, lang);
        let terminals = cx.new(|cx| TerminalPanel::new(cx, lang));
        let search = cx.new(|cx| TextInput::single(cx, lang.t("搜索任务、分支", "Search jobs, branches")).bare());
        let search_sub = cx.subscribe(&search, |wb, input, ev: &InputEvent, cx| match ev {
            InputEvent::Changed => {
                if wb.view != MainView::Jobs && !input.read(cx).text().is_empty() {
                    wb.view = MainView::Jobs;
                }
                cx.notify();
            }
            InputEvent::Submit => {
                if let Some(id) = wb.visible_jobs(cx).first().map(|j| j.job_id.clone()) {
                    wb.select_job(id, cx);
                }
            }
            InputEvent::Cancel => {
                input.update(cx, |t, cx| t.set_text("", cx));
                cx.notify();
            }
        });

        let mut wb = Self {
            lang,
            prefs: prefs.clone(),
            parley_home,
            ipc_online,
            view: MainView::Jobs,
            focus_handle: cx.focus_handle(),
            search,
            repos: Load::Loading,
            repo: prefs.last_repo.clone(),
            jobs: Vec::new(),
            active_all: Vec::new(),
            filter: ListFilter::All,
            selected: None,
            detail: None,
            log: Vec::new(),
            raw_log: false,
            follow_log: true,
            tab: DetailTab::Log,
            diff: Load::Idle,
            diff_key: None,
            diff_file: 0,
            merge: None,
            composer: None,
            composer_subs: Vec::new(),
            confirm: None,
            busy: None,
            groups: Vec::new(),
            group: None,
            consult_raw: false,
            consult_form: None,
            terminals,
            settings,
            doctor: Load::Loading,
            usage: Load::Loading,
            notice: None,
            list_scroll: ScrollHandle::new(),
            log_scroll: ScrollHandle::new(),
            _subs: vec![search_sub],
            _tasks: Vec::new(),
        };

        // Live engine events (durable milestones + per-line agent output).
        let event_task = cx.spawn(async move |this, cx| loop {
            match events.recv().await {
                Ok(ev) => {
                    if this.update(cx, |wb, cx| wb.on_event(ev, cx)).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if this.update(cx, |wb, cx| wb.reload_jobs(cx)).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        });

        // One-second tick while anything is running (elapsed clocks), quota every 5 minutes.
        let tick_task = cx.spawn(async move |this, cx| {
            let mut n: u64 = 0;
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                n += 1;
                let alive = this.update(cx, |wb, cx| {
                    if !wb.active_all.is_empty() {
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

        wb.load_repos(cx);
        wb.reload_jobs(cx);
        wb.load_doctor(cx);
        wb.load_usage(false, cx);
        window.focus(&wb.focus_handle, cx);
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

    // --- data loading ---

    pub(crate) fn load_repos(&mut self, cx: &mut Context<Self>) {
        self.run_blocking(cx, |eng| eng.list_repos(), |wb, res, cx| match res {
            Ok(repos) => {
                let valid = wb
                    .repo
                    .as_ref()
                    .map(|p| repos.iter().any(|r| &r.path == p))
                    .unwrap_or(false);
                if !valid {
                    wb.repo = repos.first().map(|r| r.path.clone());
                }
                wb.repos = Load::Ready(repos);
                wb.reload_jobs(cx);
            }
            Err(e) => wb.repos = Load::Failed(e),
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

    /// Job lists come from SQLite only (milliseconds), so they load on the UI thread.
    pub(crate) fn reload_jobs(&mut self, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        self.active_all = engine
            .list_jobs(&JobFilter { status: Some(JobStatus::Running), limit: Some(20), ..Default::default() })
            .unwrap_or_default();
        self.active_all.extend(
            engine
                .list_jobs(&JobFilter { status: Some(JobStatus::Queued), limit: Some(50), ..Default::default() })
                .unwrap_or_default(),
        );
        self.jobs = match &self.repo {
            Some(repo) => engine
                .list_jobs(&JobFilter { repo_path: Some(repo.clone()), limit: Some(300), ..Default::default() })
                .unwrap_or_default()
                .into_iter()
                .filter(|j| j.kind != JobKind::Consult)
                .collect(),
            None => Vec::new(),
        };
        self.groups = match &self.repo {
            Some(repo) => engine.list_consults(Some(repo), 60).unwrap_or_default(),
            None => Vec::new(),
        };
        if self.selected.is_none() {
            self.selected = self.jobs.first().map(|j| j.job_id.clone());
            self.reload_detail(true, cx);
        }
        if self.group.is_none() {
            self.group = self.groups.first().map(|g| g.group_id.clone());
        }
        cx.notify();
    }

    pub(crate) fn reload_detail(&mut self, reset_log: bool, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            self.detail = None;
            self.log.clear();
            return;
        };
        let engine = Self::engine(cx);
        match engine.get_job_detail(&id, 400) {
            Ok(detail) => {
                if reset_log {
                    self.log = detail
                        .log_tail
                        .iter()
                        .map(|e| LogLine::from_parsed("", &e.parsed, &e.raw))
                        .collect();
                    coalesce_deltas(&mut self.log);
                    self.follow_log = true;
                    self.log_scroll.scroll_to_bottom();
                }
                let key = (detail.job.job_id.clone(), detail.job.updated_at.clone());
                if self.diff_key.as_ref().map(|k| k.0 != key.0).unwrap_or(false) {
                    self.diff = Load::Idle;
                    self.diff_key = None;
                }
                if self.tab == DetailTab::Findings && detail.job.kind != JobKind::Review {
                    self.tab = DetailTab::Log;
                }
                self.detail = Some(detail);
                if self.tab == DetailTab::Diff {
                    self.ensure_diff(cx);
                }
            }
            Err(e) => {
                self.detail = None;
                self.notify_user(Tone::Danger, e.to_string());
            }
        }
    }

    pub(crate) fn select_repo(&mut self, path: String, cx: &mut Context<Self>) {
        if self.repo.as_deref() == Some(path.as_str()) {
            return;
        }
        self.repo = Some(path.clone());
        self.prefs.last_repo = Some(path);
        self.prefs.save(&self.parley_home);
        self.selected = None;
        self.detail = None;
        self.group = None;
        self.composer = None;
        self.merge = None;
        self.consult_form = None;
        self.reload_jobs(cx);
    }

    pub(crate) fn select_job(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_deref() == Some(id.as_str()) && self.composer.is_none() {
            return;
        }
        self.selected = Some(id);
        self.composer = None;
        self.merge = None;
        self.confirm = None;
        self.diff_file = 0;
        self.reload_detail(true, cx);
        cx.notify();
    }

    pub(crate) fn set_lang(&mut self, lang: Lang, cx: &mut Context<Self>) {
        self.lang = lang;
        self.prefs.lang = lang;
        self.prefs.save(&self.parley_home);
        self.terminals.update(cx, |t, cx| t.set_lang(lang, cx));
        self.settings.hotkey.update(cx, |t, cx| {
            t.set_placeholder(lang.t("例如 Ctrl+Alt+P；留空表示不绑定", "e.g. Ctrl+Alt+P; leave empty to unbind"), cx)
        });
        self.search.update(cx, |t, cx| t.set_placeholder(lang.t("搜索任务、分支", "Search jobs, branches"), cx));
        // Open forms were labelled in the old language; close them rather than mix languages.
        self.composer = None;
        self.consult_form = None;
        self.composer_subs.clear();
        cx.notify();
    }

    pub(crate) fn ensure_diff(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.detail.as_ref().map(|d| d.job.clone()) else { return };
        if job.kind != JobKind::Delegate && job.kind != JobKind::Review {
            return;
        }
        let key = (job.job_id.clone(), job.updated_at.clone());
        if self.diff_key.as_ref() == Some(&key) && !matches!(self.diff, Load::Idle) {
            return;
        }
        self.diff_key = Some(key.clone());
        self.diff = Load::Loading;
        let id = job.job_id.clone();
        // A job stopped by the safety scan has nothing on its branch: show the blocked patch.
        let blocked_patch = job.status == JobStatus::Blocked && !job.blocked_patch_path.is_empty();
        let load = move |eng: ParleyEngine| -> parley_core::Result<StructuredDiff> {
            if blocked_patch {
                let text = eng.get_job_blocked_patch(&id)?;
                Ok(parley_core::diff_parser::parse_unified_diff(&text, 2000))
            } else {
                eng.get_job_structured_diff(&id)
            }
        };
        self.run_blocking(cx, load, move |wb, res, _| {
            if wb.diff_key.as_ref() != Some(&key) {
                return;
            }
            wb.diff = match res {
                Ok(d) => Load::Ready(d),
                Err(e) => Load::Failed(e),
            };
        });
    }

    // --- live events ---

    fn on_event(&mut self, ev: ParleyEvent, cx: &mut Context<Self>) {
        if ev.event_type == "job.log_line" {
            if self.selected.as_deref() == Some(ev.job_id.as_str()) {
                let parsed = ev.payload.get("parsed").cloned().unwrap_or(Value::Null);
                let raw = ev.payload.get("raw").and_then(Value::as_str).unwrap_or("");
                self.log.push(LogLine::from_parsed(&ev.ts, &parsed, raw));
                coalesce_tail(&mut self.log);
                if self.log.len() > 4000 {
                    self.log.drain(..1000);
                }
                if self.follow_log {
                    self.log_scroll.scroll_to_bottom();
                }
                cx.notify();
            }
            return;
        }

        match ev.event_type.as_str() {
            "repo.updated" => self.load_repos(cx),
            "settings.updated" => {}
            "job.safety_warning" | "job.test_started" | "job.test_finished" | "job.safety_blocked"
            | "job.turn_started" | "job.status_changed" | "job.created" | "job.merged" | "job.cleaned" => {
                self.reload_jobs(cx);
                if self.selected.as_deref() == Some(ev.job_id.as_str()) {
                    // A new turn starts a fresh log file.
                    let new_turn = ev.event_type == "job.turn_started";
                    if new_turn {
                        self.log.clear();
                    }
                    self.reload_detail(false, cx);
                    if matches!(ev.event_type.as_str(), "job.status_changed" | "job.merged")
                        && self.tab == DetailTab::Diff
                    {
                        self.diff_key = None;
                        self.ensure_diff(cx);
                    }
                }
                if ev.event_type == "job.status_changed" || ev.event_type == "job.turn_started" {
                    self.load_usage(false, cx);
                }
            }
            _ => self.reload_jobs(cx),
        }
        cx.notify();
    }

    pub(crate) fn repo_detail(&self) -> Option<&RepoDetail> {
        let repo = self.repo.as_ref()?;
        self.repos.ready()?.iter().find(|r| &r.path == repo)
    }

    /// Running/queued job per vendor across all repositories (fixed vendor furniture).
    pub(crate) fn vendor_activity(&self) -> BTreeMap<Vendor, (Option<JobRecord>, usize)> {
        let mut map: BTreeMap<Vendor, (Option<JobRecord>, usize)> = BTreeMap::new();
        for v in Vendor::ALL {
            map.insert(v, (None, 0));
        }
        for j in &self.active_all {
            let entry = map.entry(j.vendor).or_insert((None, 0));
            if j.status == JobStatus::Running {
                entry.0 = Some(j.clone());
            } else {
                entry.1 += 1;
            }
        }
        map
    }

    fn on_new_job(&mut self, _: &NewJob, window: &mut Window, cx: &mut Context<Self>) {
        self.view = MainView::Jobs;
        self.open_new_job(window, cx);
    }
}

/// Antigravity streams one event per text delta; show them as one growing note.
fn coalesce_deltas(lines: &mut Vec<LogLine>) {
    let mut out: Vec<LogLine> = Vec::with_capacity(lines.len());
    for l in lines.drain(..) {
        match out.last_mut() {
            Some(prev) if prev.kind == "delta" && l.kind == "delta" => {
                prev.text = format!("{}{}", prev.text, l.text).into();
                prev.raw = format!("{}\n{}", prev.raw, l.raw).into();
            }
            _ => out.push(l),
        }
    }
    *lines = out;
}

fn coalesce_tail(lines: &mut Vec<LogLine>) {
    let n = lines.len();
    if n >= 2 && lines[n - 1].kind == "delta" && lines[n - 2].kind == "delta" {
        let last = lines.pop().expect("len checked");
        let prev = lines.last_mut().expect("len checked");
        prev.text = format!("{}{}", prev.text, last.text).into();
        prev.raw = format!("{}\n{}", prev.raw, last.raw).into();
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let main = match self.view {
            MainView::Jobs => self.render_jobs(window, cx).into_any_element(),
            MainView::Consult => self.render_consult(window, cx).into_any_element(),
            MainView::Terminal => self.render_terminal(window, cx).into_any_element(),
            MainView::Settings => self.render_settings(window, cx).into_any_element(),
        };
        div()
            .key_context("Workbench")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_new_job))
            .on_action(cx.listener(|wb, _: &FocusSearch, window, cx| {
                window.focus(&wb.search.focus_handle(cx), cx);
                cx.notify();
            }))
            .on_action(cx.listener(|wb, _: &ShowJobs, _, cx| {
                wb.view = MainView::Jobs;
                cx.notify();
            }))
            .on_action(cx.listener(|wb, _: &ShowConsult, _, cx| {
                wb.view = MainView::Consult;
                cx.notify();
            }))
            .on_action(cx.listener(|wb, _: &ShowTerminal, _, cx| {
                wb.view = MainView::Terminal;
                cx.notify();
            }))
            .on_action(cx.listener(|wb, _: &ShowSettings, _, cx| {
                wb.view = MainView::Settings;
                cx.notify();
            }))
            .flex()
            .size_full()
            .bg(c(theme::BG))
            .text_color(c(theme::TEXT))
            .font_family(theme::FONT_UI)
            .text_size(px(theme::TEXT_MD))
            .child(self.render_rail(window, cx))
            .child(div().flex_1().min_w(px(0.)).h_full().flex().flex_col().child(main))
    }
}
