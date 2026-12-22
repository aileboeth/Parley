//! Home screen (Ctrl+N): one sentence says where, who and how; each part is a picker and has
//! its own colour instead of an underline.
//! The room is created when the first message is sent. The full "new room" form stays one click
//! away for titles and system instructions.

use std::path::Path;

use gpui::{div, prelude::*, px, AnyElement, Context, Div, ExternalPaths, Stateful, Window};
use parley_core::{
    CreateRoomRequest, RoomCollabMode, RoomDetail, SendRoomMessageRequest, UpdateRoomMemberRequest, Vendor,
};

use crate::host::ParleyHost;

use super::chat::{small_btn, COL};
use super::components::{brand, icon, tip, Tone};
use super::composer::{menu_row, ComposerMenu};
use super::format;
use super::motion;
use super::i18n::Lang;
use super::prefs::HomeModel;
use super::settings::SettingsTab;
use super::theme::{self, c};
use super::titlebar::{drag_region, BAR_H, CONTROLS_W};
use super::{SendRestore, Workbench};

/// Draft key of the home composer (room ids start with `rm_`).
pub(crate) const HOME_KEY: &str = "@home";

impl Workbench {
    /// Key under which the composer's text, images and files are kept right now.
    pub(crate) fn composer_key(&self) -> String {
        self.current_room_id().unwrap_or(HOME_KEY).to_string()
    }

    /// Leave the open room for the home screen. `repo` preselects a project (empty = none);
    /// without it the current room's project carries over.
    pub(crate) fn open_home(&mut self, repo: Option<String>, cx: &mut Context<Self>) {
        self.modal = None;
        self.room_menu = None;
        self.renaming_room = None;
        // A room still loading must not replace the home screen.
        self.room_load_seq = self.room_load_seq.wrapping_add(1);
        self.loading_room_id = None;
        if let Some((prev, prev_repo)) = self
            .room
            .as_ref()
            .map(|rv| (rv.room.room_id.clone(), rv.room.repo_path.clone()))
        {
            self.save_current_room_draft(&prev, cx);
            self.set_home_repo((!prev_repo.is_empty()).then_some(prev_repo));
            self.leave_room(cx);
            self.restore_draft(HOME_KEY, cx);
        }
        if let Some(repo) = repo {
            self.set_home_repo((!repo.is_empty()).then_some(repo));
        }
        self.clear_transient_popovers();
        self.load_repos(cx);
        self.update_placeholder(cx);
        self.pending_focus = true;
        cx.notify();
    }

    pub(crate) fn set_home_repo(&mut self, repo: Option<String>) {
        if self.home_repo != repo {
            self.home_repo = repo;
            self.invalidate_room_skills(HOME_KEY);
        }
    }

    /// Members the next room starts with: the user's pick, else every installed and signed-in CLI.
    pub(crate) fn home_member_list(&self) -> Vec<Vendor> {
        if let Some(picked) = &self.home_members {
            return picked.clone();
        }
        let ready: Vec<Vendor> = match self.doctor.ready() {
            Some(rep) => Vendor::ALL
                .into_iter()
                .filter(|v| {
                    rep.vendors
                        .get(v.as_str())
                        .is_some_and(|d| d.available && d.auth_initialized != Some(false))
                })
                .collect(),
            None => Vec::new(),
        };
        if ready.is_empty() {
            Vendor::ALL.to_vec()
        } else {
            ready
        }
    }

    pub(crate) fn toggle_home_member(&mut self, v: Vendor, cx: &mut Context<Self>) {
        let current = self.home_member_list();
        let next: Vec<Vendor> = Vendor::ALL
            .into_iter()
            .filter(|x| current.contains(x) != (*x == v))
            .collect();
        if !next.is_empty() {
            self.home_members = Some(next);
        }
        cx.notify();
    }

    /// Saved model and effort of one member for the next room (both empty = the CLI's default).
    pub(crate) fn home_model(&self, v: Vendor) -> (String, String) {
        self.prefs
            .home_models
            .get(&v)
            .map(|m| (m.model.clone(), m.effort.clone()))
            .unwrap_or_default()
    }

    pub(crate) fn set_home_model(&mut self, v: Vendor, model: String, effort: String, cx: &mut Context<Self>) {
        let pick = HomeModel { model: model.trim().to_string(), effort: effort.trim().to_string() };
        if pick == HomeModel::default() {
            self.prefs.home_models.remove(&v);
        } else {
            self.prefs.home_models.insert(v, pick);
        }
        self.save_prefs_async(cx);
        cx.notify();
    }

    pub(crate) fn home_collab_mode(&self, cx: &gpui::App) -> RoomCollabMode {
        self.home_mode.unwrap_or_else(|| {
            if Self::engine(cx).config_snapshot().arbiter.is_enabled() {
                RoomCollabMode::Auto
            } else {
                RoomCollabMode::Discuss
            }
        })
    }

    /// Create the room, then send the text and images into it.
    pub(crate) fn send_home(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let text = self.composer.read(cx).text().trim().to_string();
        if self.home_creating
            || self.loading_room_id.is_some()
            || (text.is_empty() && self.current_draft_images().is_empty())
        {
            return;
        }
        let low = text.to_ascii_lowercase();
        if low.starts_with("/clear") || low.starts_with("/compact") {
            self.notify_user_auto(
                Tone::Neutral,
                l.t("这条命令要在群聊里用。", "That command works inside a chat."),
                cx,
            );
            cx.notify();
            return;
        }
        if self.composer_targets(cx).0.is_empty() {
            self.notify_user(
                Tone::Warn,
                l.t("被 @ 的成员没有参加，先在上面那句话里把 TA 加进来。", "The @mentioned member is not in; add them in the sentence above."),
            );
            cx.notify();
            return;
        }
        self.close_mention(cx);
        self.clear_transient_popovers();
        self.home_creating = true;
        let repo = self.home_repo.clone().unwrap_or_default();
        let mode = self.home_collab_mode(cx);
        let title = if repo.is_empty() {
            l.t("新的讨论", "New discussion").to_string()
        } else {
            format!("{} · {}", format::repo_name(&repo), l.t("讨论", "talk"))
        };
        let req = CreateRoomRequest {
            title,
            repo_path: repo,
            base_branch: String::new(),
            edit_mode: parley_core::RoomEditMode::Isolated,
            members: self.home_member_list(),
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(0),
            write_lock_sticky: false,
            custom_system_prompt: None,
            collab_mode: Some(mode),
        };
        let files: Vec<String> = self
            .attach_files
            .iter()
            .filter(|f| text.contains(f.as_str()))
            .cloned()
            .collect();
        let models = self.prefs.home_models.clone();
        self.run_blocking(
            cx,
            move |eng| {
                let mut detail = eng.create_room(req)?;
                let mut failed = Vec::new();
                // Before the first message, so the first replies already use them.
                for (v, pick) in models {
                    let saved = eng.update_room_member(
                        &detail.room.room_id,
                        v,
                        UpdateRoomMemberRequest {
                            enabled: None,
                            model: Some(pick.model),
                            effort: Some(pick.effort),
                        },
                    );
                    match saved {
                        Ok(rec) => {
                            if let Some(m) = detail.members.iter_mut().find(|m| m.vendor == v) {
                                *m = rec;
                            }
                        }
                        Err(e) => failed.push(format!("{}: {e}", format::member_name(v))),
                    }
                }
                Ok((detail, failed))
            },
            move |wb, res, cx| {
                wb.home_creating = false;
                match res {
                    Ok((detail, failed)) => {
                        wb.start_created_room(detail, text, files, mode, cx);
                        if !failed.is_empty() {
                            wb.notify_user(
                                Tone::Warn,
                                match l {
                                    Lang::Zh => format!("有成员的模型没设上，先用默认模型：{}", failed.join("；")),
                                    Lang::En => format!("Some models could not be set, using defaults: {}", failed.join("; ")),
                                },
                            );
                        }
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
        cx.notify();
    }

    fn start_created_room(
        &mut self,
        detail: RoomDetail,
        text: String,
        files: Vec<String>,
        mode: RoomCollabMode,
        cx: &mut Context<Self>,
    ) {
        let rid = detail.room.room_id.clone();
        let staged = self.draft_images.remove(HOME_KEY).unwrap_or_default();
        self.drafts.remove(HOME_KEY);
        self.draft_attach_files.remove(HOME_KEY);
        // The user may have opened another room meanwhile; then send in the background.
        if self.room.is_none() && self.loading_room_id.is_none() {
            self.composer.update(cx, |t, cx| t.set_text("", cx));
            self.attach_files.clear();
            self.show_room(detail, true, cx);
        }
        self.reload_rooms(cx);
        let req = SendRoomMessageRequest {
            room_id: rid,
            text: text.clone(),
            targets: Vec::new(),
            allow_write: mode.allows_write(),
            reply_to_msg_id: None,
            files: files.clone(),
            images: staged.iter().map(|s| s.path.to_string_lossy().into_owned()).collect(),
            timeout_sec: None,
            collab_mode: Some(mode),
        };
        let restore = SendRestore {
            text,
            allow_write: mode.allows_write(),
            attach_files: files,
            staged_images: staged,
            choice_msg_ids: Vec::new(),
        };
        self.dispatch(req, Some(restore), cx);
    }

    fn pick_home_folder(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let pick = cx.global::<ParleyHost>().pick_repo_folder(self.lang.t(
            "选择项目文件夹（普通文件夹或 Git 仓库均可）",
            "Choose a project folder (plain folder or Git repo)",
        ));
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = pick.await else { return };
            let _ = this.update(cx, |wb, cx| {
                wb.run_blocking(
                    cx,
                    move |_| {
                        parley_core::git_ops::validate_workspace_dir(Path::new(&path))?;
                        Ok(parley_core::normalize_path(&path).to_string_lossy().to_string())
                    },
                    |wb, res, _| match res {
                        Ok(path) => {
                            wb.set_home_repo(Some(path));
                            wb.pending_focus = true;
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    },
                );
            });
        })
        .detach();
        cx.notify();
    }

    fn render_project_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.menu != Some(ComposerMenu::Project) {
            return None;
        }
        let l = self.lang;
        let mut repos: Vec<(String, String)> = self
            .repos
            .ready()
            .map(|list| list.iter().filter(|r| r.exists).map(|r| (r.last_used_at.clone(), r.path.clone())).collect())
            .unwrap_or_default();
        repos.sort_by(|a, b| b.0.cmp(&a.0));
        if let Some(cur) = &self.home_repo {
            if !repos.iter().any(|(_, p)| p.eq_ignore_ascii_case(cur)) {
                repos.insert(0, (String::new(), cur.clone()));
            }
        }
        let check = |on: bool| div().w(px(14.)).flex_none().when(on, |d| d.child(icon("check", 13., theme::p().TEXT)));
        let mut list = div().id("project-list").max_h(px(230.)).overflow_y_scroll().flex().flex_col().gap(px(1.));
        for (ix, (_, path)) in repos.into_iter().enumerate() {
            let on = self.home_repo.as_ref().is_some_and(|r| r.eq_ignore_ascii_case(&path));
            let dir = Path::new(&path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            let pick = path.clone();
            list = list.child(
                div()
                    .id(("project", ix))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .h(px(32.))
                    .px(px(8.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.menu = None;
                        wb.set_home_repo(Some(pick.clone()));
                        wb.pending_focus = true;
                        cx.notify();
                    }))
                    .child(icon("folder", 14., theme::p().ICON))
                    .child(div().flex_none().max_w(px(150.)).truncate().child(format::repo_name(&path)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().FAINT))
                            .child(dir),
                    )
                    .child(check(on)),
            );
        }
        let card = self
            .menu_card("project-menu", 340., cx)
            .child(list)
            .child(
                menu_row("project-none", "message", l.t("不绑定项目", "No project"))
                    .on_click(cx.listener(|wb, _, _, cx| {
                        wb.menu = None;
                        wb.set_home_repo(None);
                        wb.pending_focus = true;
                        cx.notify();
                    }))
                    .child(check(self.home_repo.is_none())),
            )
            .child(div().h(px(1.)).my(px(3.)).bg(c(theme::p().BORDER_SOFT)))
            .child(
                menu_row("project-pick", "folder-plus", l.t("选择文件夹…", "Choose a folder…"))
                    .on_click(cx.listener(|wb, _, _, cx| wb.pick_home_folder(cx))),
            );
        Some(self.pop_place("project-in", card))
    }

    /// One pickable part of the home sentence. Its colour sets it apart; no underline.
    fn sentence_word(&self, id: &'static str, ink: u32) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .cursor_pointer()
            .text_color(c(ink))
            .hover(|s| s.opacity(0.7))
    }

    /// "In <project>, let <members> <do it this way>".
    fn render_sentence(&self, cx: &mut Context<Self>) -> Div {
        let l = self.lang;
        let line = || {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(9.))
                .font_family(super::fonts::display())
                .text_size(px(30.))
                .line_height(px(48.))
                .text_color(c(theme::p().FAINT))
        };
        let project = match &self.home_repo {
            Some(p) => format::repo_name(p),
            None => l.t("临时工作区", "a scratch folder").to_string(),
        };
        // Each name carries its brand mark; the joining words stay plain.
        let members = self.home_member_list();
        let count = members.len();
        let who_words: Vec<AnyElement> = members
            .into_iter()
            .enumerate()
            .map(|(ix, v)| {
                let join = match l {
                    Lang::Zh if ix + 1 < count => "、",
                    Lang::En if ix + 2 < count => ",",
                    Lang::En if ix + 1 < count => "\u{a0}and",
                    _ => "",
                };
                div()
                    .flex()
                    .items_center()
                    .child(div().mr(px(9.)).child(brand(v, 25.)))
                    .child(format::member_name(v))
                    .when(!join.is_empty(), |d| d.child(div().mr(px(10.)).whitespace_nowrap().text_color(c(theme::p().FAINT)).child(join)))
                    .into_any_element()
            })
            .collect();
        let how = match self.home_collab_mode(cx) {
            RoomCollabMode::Discuss => l.t("一起讨论", "discuss"),
            RoomCollabMode::ParallelDev => l.t("同时开发", "build in parallel"),
            RoomCollabMode::SequentialDev => l.t("轮流接力", "take turns"),
            RoomCollabMode::Auto => l.t("自动安排", "sort it out"),
        };
        let menu = self.menu;
        let part = |word: Stateful<Div>, pop: Option<AnyElement>| {
            // Popups are ordinary UI text again.
            div().relative().child(word).when_some(pop, |d, p| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .bottom_0()
                        .font_family(super::fonts::ui())
                        .text_size(px(theme::p().TEXT_MD))
                        .line_height(px(20.))
                        .text_color(c(theme::p().TEXT))
                        .child(p),
                )
            })
        };
        let where_ = part(
            self.sentence_word("home-project", theme::p().BLUE)
                .child(div().max_w(px(420.)).truncate().child(project))
                .when_some(self.home_repo.clone().filter(|_| menu.is_none()), |d, p| d.tooltip(tip(p)))
                .on_click(cx.listener(|wb, _, _, cx| wb.toggle_menu(ComposerMenu::Project, cx))),
            self.render_project_menu(cx),
        );
        let who = part(
            self.sentence_word("home-members", theme::p().TEXT)
                .children(who_words)
                .on_click(cx.listener(|wb, _, _, cx| wb.toggle_members_menu(cx))),
            self.render_members_menu(cx).or_else(|| self.render_member_popover(cx)),
        );
        let how = part(
            self.sentence_word("home-mode", theme::p().SWATCHES[3])
                .child(how)
                .on_click(cx.listener(|wb, _, _, cx| wb.toggle_collab_popover(cx))),
            self.render_collab_mode_popover(cx),
        );
        div()
            .flex()
            .flex_col()
            .child(motion::enter(line().child(l.t("在", "In")).child(where_).child(l.t("里，", ",")), "home-line-1", 0, 18.))
            .child(motion::enter(line().child(l.t("让", "let")).child(who).child(how), "home-line-2", 1, 18.))
    }

    pub(crate) fn render_home(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let sentence = self.render_sentence(cx);
        let room_for_recent = window.viewport_size().height > px(if self.terminal_open { 980. } else { 640. });
        self.chat_w = self.stage_width(window);
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(c(theme::p().BLUE_TINT)))
            .on_drop(cx.listener(|wb, paths: &ExternalPaths, _, cx| {
                wb.stage_local_image_paths(paths.paths().to_vec(), cx);
            }))
            .child(
                div()
                    .h(px(BAR_H))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(10.))
                    .pr(px(CONTROLS_W))
                    .when_some(self.collapsed_rail_buttons(cx), |d, b| d.child(b))
                    .child(drag_region()),
            )
            .child(div().flex_grow(2.).flex_basis(px(0.)))
            .child(
                div().flex_none().w_full().px(px(self.page_pad())).flex().justify_center().child(
                    div()
                        .w_full()
                        .max_w(px(COL))
                        .flex()
                        .flex_col()
                        .child(sentence.pb(px(24.)))
                        .child(motion::enter(div().child(self.render_composer(window, cx)), "home-box", 3, 18.))
                        .when_some(self.render_readiness(cx), |d, s| d.child(s))
                        .when(room_for_recent, |d| d.child(self.render_home_lists(window, cx))),
                ),
            )
            .child(div().flex_grow(3.).flex_basis(px(0.)))
            .into_any_element()
    }

    /// Under the box: ways to start that fit the sentence above, and the last chats.
    fn render_home_lists(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let starters: [&'static str; 3] = match (self.home_repo.is_some(), self.home_collab_mode(cx)) {
            (false, _) => [
                l.t("比较两个方案，各说优缺点：", "Compare two options, with pros and cons: "),
                l.t("我有个想法，帮我挑毛病：", "Poke holes in this idea: "),
                l.t("把这件事讲到我能听懂：", "Explain this until I get it: "),
            ],
            (true, RoomCollabMode::ParallelDev | RoomCollabMode::SequentialDev) => [
                l.t("找一个真实存在的 bug，修好并补上测试", "Find a real bug, fix it and add a test"),
                l.t("给最缺测试的地方补上测试", "Add tests where they are missing most"),
                l.t("整理最乱的一个文件，行为保持不变", "Clean up the messiest file without changing behaviour"),
            ],
            (true, _) => [
                l.t("这个项目最该先改哪三个地方？", "Which three things should this project fix first?"),
                l.t("看看最近的改动，哪里可能出错？", "Review the latest changes: what could break?"),
                l.t("讲讲项目结构，我该从哪里读起？", "Explain the structure: where should I start reading?"),
            ],
        };
        let narrow = self.chat_w < 680.;
        // Stacked on a short window the chats would fall off the page; the sidebar has them too.
        let show_recent = !narrow || window.viewport_size().height > px(880.);
        let column = |title: &'static str| {
            div().min_w(px(0.)).when(!narrow, |d| d.flex_1().flex_basis(px(0.))).flex().flex_col().child(motion::enter(
                div()
                    .pb(px(8.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().FAINT))
                    .child(title),
                title,
                4,
                14.,
            ))
        };
        let line = |id: (&'static str, usize)| {
            div()
                .id(id)
                .h(px(34.))
                .flex()
                .items_center()
                .gap(px(12.))
                .cursor_pointer()
                .text_color(c(theme::p().TEXT_2))
                .hover(|s| s.text_color(c(theme::p().TEXT)))
        };

        let mut start = column(l.t("可以这样开始", "Ways to start"));
        for (ix, text) in starters.into_iter().enumerate() {
            start = start.child(motion::enter(
                line(("home-start", ix))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.composer.update(cx, |t, cx| t.set_text(text, cx));
                        wb.pending_focus = true;
                        cx.notify();
                    }))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(text)),
                ("home-start-in", ix),
                5 + ix,
                14.,
            ));
        }

        let rooms: Vec<_> = self.rooms.iter().filter(|r| !r.archived && !r.last_message_at.is_empty()).take(3).collect();
        let recent = (show_recent && !rooms.is_empty()).then(|| {
            let mut list = column(l.t("接着聊", "Pick up again"));
            for (ix, r) in rooms.into_iter().enumerate() {
                let id = r.room_id.clone();
                let project = (!r.repo_path.is_empty()).then(|| format::repo_name(&r.repo_path));
                let when = format::when_short(&r.last_message_at, l);
                list = list.child(motion::enter(
                    line(("home-recent", ix))
                        .tooltip(tip(self.cached_room_preview(r)))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            wb.open_room(id.clone(), cx);
                            wb.pending_focus = true;
                        }))
                        .child(div().flex_1().min_w(px(0.)).truncate().child(r.title.clone()))
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(170.))
                                .truncate()
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().FAINT))
                                .child(match project {
                                    Some(p) => format!("{p} · {when}"),
                                    None => when,
                                }),
                        ),
                    ("home-recent-in", ix),
                    6 + ix,
                    14.,
                ));
            }
            list
        });
        div()
            .pt(px(44.))
            .w_full()
            .flex()
            .gap(px(48.))
            .when(narrow, |d| d.flex_col().gap(px(26.)))
            .child(start)
            .children(recent)
            .into_any_element()
    }

    /// Vendors that are missing or signed out, with the fix next to each. Hidden when all is well.
    fn render_readiness(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let rep = self.doctor.ready()?;
        let mut row = div().pt(px(18.)).flex().flex_wrap().gap(px(14.));
        let mut any = false;
        for v in Vendor::ALL {
            let Some(d) = rep.vendors.get(v.as_str()) else { continue };
            let missing = !d.available;
            if !missing && d.auth_initialized != Some(false) {
                continue;
            }
            any = true;
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().MUTED))
                    .child(brand(v, 15.))
                    .child(format::vendor_name(v))
                    .child(if missing { l.t("未安装", "not installed") } else { l.t("未登录", "signed out") })
                    .child(
                        small_btn(("home-ready", v as usize), false)
                            .on_click(cx.listener(move |wb, _, window, cx| {
                                if missing {
                                    wb.open_settings_tab(SettingsTab::Agents, window, cx);
                                } else {
                                    wb.open_vendor_login(v, window, cx);
                                }
                            }))
                            .child(if missing { l.t("查看诊断", "Diagnostics") } else { l.t("登录", "Sign in") }),
                    ),
            );
        }
        any.then(|| motion::enter(row, "home-ready-in", 4, 14.).into_any_element())
    }
}
