//! Dialogs: create a room, edit a room (binding, edit mode, members, auto-chat, archive,
//! reset sessions, delete) and the Settings dialog frame.

use gpui::{
    div, prelude::*, px, relative, AnyElement, Context, Entity, Focusable, FontWeight, SharedString,
    Subscription, Window,
};
use parley_core::{CreateRoomRequest, RoomEditMode, UpdateRoomMemberRequest, UpdateRoomRequest, Vendor};

use super::components::{brand, button, button_disabled, button_icon, check_box, field_label, icon, icon_button, segment, segmented, BtnKind, Tone};
use super::format;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c};
use super::{Load, Modal, Workbench};
use crate::host::ParleyHost;

pub struct RoomForm {
    /// The room being edited; `None` while creating one.
    pub editing: Option<String>,
    pub title: Entity<TextInput>,
    /// Repository to bind; `None` = discussion only.
    pub repo: Option<String>,
    pub edit_mode: RoomEditMode,
    pub members: [bool; 3],
    pub auto_chat: bool,
    pub max_rounds: u8,
    pub archived: bool,
    pub error: Option<SharedString>,
    pub saving: bool,
    pub confirm_delete: bool,
    _sub: Subscription,
}

fn member_ix(v: Vendor) -> usize {
    match v {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Agy => 2,
    }
}

impl Workbench {
    fn new_form(&mut self, editing: Option<String>, title: String, window: &mut Window, cx: &mut Context<Self>) -> RoomForm {
        let l = self.lang;
        let input = cx.new(|cx| {
            let mut t = TextInput::single(cx, l.t("例如：终端拖选复制、发布流程", "e.g. Terminal selection, release process"));
            t.set_text(title, cx);
            t
        });
        let sub = cx.subscribe(&input, |wb, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => wb.save_room_form(cx),
            InputEvent::Cancel => {
                wb.modal = None;
                cx.notify();
            }
            _ => {}
        });
        let fh = input.focus_handle(cx);
        window.focus(&fh, cx);
        RoomForm {
            editing,
            title: input,
            repo: None,
            edit_mode: RoomEditMode::Isolated,
            members: [true; 3],
            auto_chat: false,
            max_rounds: 3,
            archived: false,
            error: None,
            saving: false,
            confirm_delete: false,
            _sub: sub,
        }
    }

    pub(crate) fn open_new_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut form = self.new_form(None, String::new(), window, cx);
        // Start from the repository of the room in view, if it has one.
        form.repo = self.room.as_ref().filter(|r| r.is_bound()).map(|r| r.room.repo_path.clone());
        self.modal = Some(Modal::NewRoom(form));
        self.load_repos(cx);
        cx.notify();
    }

    pub(crate) fn open_edit_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_ref() else { return };
        let room = rv.room.clone();
        let mut members = [false; 3];
        for m in &rv.members {
            members[member_ix(m.vendor)] = m.enabled;
        }
        let mut form = self.new_form(Some(room.room_id.clone()), room.title.clone(), window, cx);
        form.repo = (!room.repo_path.is_empty()).then(|| room.repo_path.clone());
        form.edit_mode = room.edit_mode;
        form.members = members;
        form.auto_chat = room.auto_chat_enabled;
        form.max_rounds = room.auto_chat_max_rounds.clamp(1, 6);
        form.archived = room.archived;
        self.modal = Some(Modal::EditRoom(form));
        self.load_repos(cx);
        cx.notify();
    }

    fn form_mut(&mut self) -> Option<&mut RoomForm> {
        match self.modal.as_mut()? {
            Modal::NewRoom(f) | Modal::EditRoom(f) => Some(f),
            Modal::Settings => None,
        }
    }

    fn save_room_form(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(form) = self.form_mut() else { return };
        if form.saving {
            return;
        }
        let enabled: Vec<Vendor> = Vendor::ALL.into_iter().filter(|v| form.members[member_ix(*v)]).collect();
        if enabled.is_empty() {
            form.error = Some(l.t("至少选一位成员。", "Pick at least one member.").into());
            cx.notify();
            return;
        }
        let mut title = form.title.read(cx).text().trim().to_string();
        if title.is_empty() {
            title = match &form.repo {
                Some(r) => format!("{} · {}", format::repo_name(r), l.t("讨论", "talk")),
                None => l.t("新的讨论", "New discussion").to_string(),
            };
        }
        form.saving = true;
        form.error = None;
        let repo = form.repo.clone().unwrap_or_default();
        let mode = form.edit_mode;
        let auto = form.auto_chat;
        let rounds = form.max_rounds;
        let members = form.members;
        match form.editing.clone() {
            None => {
                let req = CreateRoomRequest {
                    title,
                    repo_path: repo,
                    base_branch: String::new(),
                    edit_mode: mode,
                    members: enabled,
                    auto_chat_enabled: auto,
                    auto_chat_max_rounds: Some(rounds),
                    write_lock_sticky: false,
                    custom_system_prompt: None,
                };
                self.run_blocking(cx, move |eng| eng.create_room(req), |wb, res, cx| match res {
                    Ok(detail) => {
                        wb.modal = None;
                        wb.reload_rooms(cx);
                        wb.open_room(detail.room.room_id, cx);
                        wb.pending_focus = true;
                    }
                    Err(e) => {
                        if let Some(f) = wb.form_mut() {
                            f.saving = false;
                            f.error = Some(e.into());
                        }
                    }
                });
            }
            Some(room_id) => {
                let current = self.room.as_ref().filter(|r| r.room.room_id == room_id).map(|r| (r.room.clone(), r.members.clone()));
                let Some((room, old_members)) = current else { return };
                let req = UpdateRoomRequest {
                    title: (title != room.title).then_some(title),
                    repo_path: (repo != room.repo_path).then(|| repo.clone()),
                    edit_mode: (mode != room.edit_mode && !repo.is_empty()).then_some(mode),
                    auto_chat_enabled: (auto != room.auto_chat_enabled).then_some(auto),
                    auto_chat_max_rounds: (rounds != room.auto_chat_max_rounds).then_some(rounds),
                    ..Default::default()
                };
                let changes: Vec<(Vendor, bool)> = Vendor::ALL
                    .into_iter()
                    .filter_map(|v| {
                        let want = members[member_ix(v)];
                        let had = old_members.iter().find(|m| m.vendor == v).map(|m| m.enabled).unwrap_or(false);
                        (want != had).then_some((v, want))
                    })
                    .collect();
                let id = room_id.clone();
                self.run_blocking(
                    cx,
                    move |eng| {
                        let room = eng.update_room(&id, req)?;
                        for (v, on) in changes {
                            eng.update_room_member(&id, v, UpdateRoomMemberRequest { enabled: Some(on), ..Default::default() })?;
                        }
                        Ok(room)
                    },
                    move |wb, res, cx| match res {
                        Ok(_) => {
                            wb.modal = None;
                            wb.reload_rooms(cx);
                            if wb.current_room_id() == Some(room_id.as_str()) {
                                wb.load_room(room_id, false, cx);
                                wb.pending_focus = true;
                            }
                        }
                        Err(e) => {
                            if let Some(f) = wb.form_mut() {
                                f.saving = false;
                                f.error = Some(e.into());
                            }
                        }
                    },
                );
            }
        }
        cx.notify();
    }

    fn pick_repo_for_form(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let pick = cx.global::<ParleyHost>().pick_repo_folder(l.t("选择 git 仓库", "Select a git repository"));
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = pick.await else { return };
            let path_str = path.to_string_lossy().to_string();
            let _ = this.update(cx, |wb, cx| {
                wb.run_blocking(cx, move |eng| eng.register_repo(&path_str, ""), |wb, res, cx| match res {
                    Ok(detail) => {
                        if let Some(f) = wb.form_mut() {
                            f.repo = Some(detail.path.clone());
                        }
                        wb.load_repos(cx);
                    }
                    Err(e) => {
                        if let Some(f) = wb.form_mut() {
                            f.error = Some(e.into());
                        }
                    }
                });
            });
        })
        .detach();
    }

    fn archive_room(&mut self, archived: bool, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        self.run_blocking(cx, move |eng| eng.update_room(&id, UpdateRoomRequest { archived: Some(archived), ..Default::default() }), move |wb, res, cx| match res {
            Ok(room) => {
                wb.modal = None;
                wb.reload_rooms(cx);
                if archived {
                    wb.show_archived = true;
                }
                if wb.current_room_id() == Some(room.room_id.as_str()) {
                    wb.load_room(room.room_id, false, cx);
                }
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    fn reset_sessions(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.reset_room_sessions(&id, None).await }, move |wb, res, _| match res {
            Ok(_) => {
                wb.modal = None;
                wb.notify_user(Tone::Neutral, l.t("已重置三家在这个群的会话；聊天记录保留，下一轮会带上最近的上下文重新开始。", "Sessions reset for this room; the transcript stays and the next turn starts fresh with recent context."));
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    fn delete_room(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        let engine = Self::engine(cx);
        if let Some(f) = self.form_mut() {
            f.saving = true;
        }
        self.run_async(cx, async move { engine.delete_room(&id).await }, |wb, res, cx| match res {
            Ok(_) => {
                wb.modal = None;
                wb.reload_rooms(cx);
            }
            Err(e) => {
                if let Some(f) = wb.form_mut() {
                    f.saving = false;
                    f.error = Some(e.into());
                }
            }
        });
    }

    // --- rendering ---

    pub(crate) fn render_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let (title, width, body, footer): (SharedString, f32, AnyElement, AnyElement) = match self.modal.as_ref()? {
            Modal::Settings => (
                l.t("设置", "Settings").into(),
                680.,
                self.render_settings_body(window, cx).into_any_element(),
                div()
                    .flex()
                    .gap(px(8.))
                    .child(button("recheck", l.t("重新检测", "Check again"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                        wb.doctor = Load::Loading;
                        wb.load_doctor(cx);
                        wb.load_usage(true, cx);
                        cx.notify();
                    })))
                    .child(button("settings-done", l.t("完成", "Done"), BtnKind::Primary).on_click(cx.listener(|wb, _, _, cx| {
                        wb.modal = None;
                        wb.pending_focus = true;
                        cx.notify();
                    })))
                    .into_any_element(),
            ),
            Modal::NewRoom(_) => (l.t("新建群", "New room").into(), 560., self.render_room_form(cx), self.room_form_footer(false, cx)),
            Modal::EditRoom(_) => (l.t("群设置", "Room settings").into(), 560., self.render_room_form(cx), self.room_form_footer(true, cx)),
        };

        let card = div()
            .id("modal-card")
            .w(px(width))
            .max_h(relative(0.88))
            .flex()
            .flex_col()
            .rounded(px(10.))
            .bg(c(theme::p().BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                // Clicking the backdrop closes the dialog (not while a save is running).
                let saving = wb.form_mut().map(|f| f.saving).unwrap_or(false);
                if !saving {
                    wb.modal = None;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .h(px(52.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(22.))
                    .pr(px(10.))
                    .border_b_1()
                    .border_color(c(theme::p().BORDER))
                    .child(div().flex_1().font_family(theme::p().FONT_DISPLAY).text_size(px(theme::p().TITLE_SIZE.max(15.))).font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(icon_button("modal-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
                        wb.modal = None;
                        cx.notify();
                    }))),
            )
            .child(div().id("modal-body").flex_1().min_h(px(0.)).overflow_y_scroll().child(body))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .px(px(18.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER))
                    .child(footer),
            );

        Some(
            div()
                .id("modal-overlay")
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .occlude()
                .bg(theme::shade(0.18))
                .flex()
                .items_center()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }

    fn render_room_form(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        // Registered repositories, then any other repository an existing room is bound to.
        let mut repos: Vec<(String, String, String)> = self
            .repos
            .ready()
            .map(|list| list.iter().map(|r| (r.repo_id.clone(), r.name.clone(), r.path.clone())).collect())
            .unwrap_or_default();
        for r in &self.rooms {
            if !r.repo_path.is_empty() && !repos.iter().any(|(_, _, p)| p.eq_ignore_ascii_case(&r.repo_path)) {
                repos.push((format!("room-{}", r.room_id), format::repo_name(&r.repo_path), r.repo_path.clone()));
            }
        }
        let Some(form) = (match self.modal.as_ref() {
            Some(Modal::NewRoom(f)) | Some(Modal::EditRoom(f)) => Some(f),
            _ => None,
        }) else {
            return div().into_any_element();
        };
        let editing = form.editing.is_some();
        let chosen = form.repo.clone();

        // Repository choice: discussion only, a registered repository, or another folder.
        let row = |id: SharedString, on: bool| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .when(on, |d| d.bg(c(theme::p().SELECTED)))
                .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                .child(
                    div()
                        .size(px(14.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(c(if on { theme::p().INK } else { theme::p().BORDER_CONTROL }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(on, |d| d.child(div().size(px(6.)).rounded_full().bg(c(theme::p().INK)))),
                )
        };
        let mut repo_list = div()
            .id("repo-choices")
            .flex()
            .flex_col()
            .gap(px(1.))
            .p(px(4.))
            .max_h(px(220.))
            .overflow_y_scroll()
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(theme::p().BORDER))
            .child(
                row("repo-none".into(), chosen.is_none())
                    .on_click(cx.listener(|wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            f.repo = None;
                        }
                        cx.notify();
                    }))
                    .child(icon("message", 14., theme::p().ICON))
                    .child(div().flex_1().child(l.t("纯讨论，不绑定仓库", "Discussion only, no repository"))),
            );
        let mut listed_chosen = false;
        for (key, name, path) in &repos {
            let on = chosen.as_deref().map(|c| c.eq_ignore_ascii_case(path)).unwrap_or(false);
            listed_chosen |= on;
            let pick = path.clone();
            repo_list = repo_list.child(
                row(SharedString::from(format!("repo-{key}")), on)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            f.repo = Some(pick.clone());
                        }
                        cx.notify();
                    }))
                    .child(div().size(px(8.)).flex_none().rounded(px(2.5)).bg(c(theme::swatch(name))))
                    .child(div().flex_none().child(name.clone()))
                    .child(div().flex_1().min_w(px(0.)).truncate().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(path.clone())),
            );
        }
        if let (Some(p), false) = (&chosen, listed_chosen) {
            repo_list = repo_list.child(
                row("repo-current".into(), true)
                    .child(div().size(px(8.)).flex_none().rounded(px(2.5)).bg(c(theme::swatch(&format::repo_name(p)))))
                    .child(div().flex_none().child(format::repo_name(p)))
                    .child(div().flex_1().min_w(px(0.)).truncate().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(p.clone())),
            );
        }
        repo_list = repo_list.child(
            div()
                .id("repo-pick")
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .text_color(c(theme::p().MUTED))
                .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                .on_click(cx.listener(|wb, _, _, cx| wb.pick_repo_for_form(cx)))
                .child(icon("folder-plus", 14., theme::p().ICON))
                .child(l.t("选择其他文件夹…", "Choose another folder…")),
        );

        let mode = form.edit_mode;
        let mode_block = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(field_label(l.t("代码怎么改", "How code changes land")))
            .child(
                div().flex().child(
                    segmented()
                        .child(segment("mode-iso", l.t("隔离分支（推荐）", "Isolated branch (recommended)"), mode == RoomEditMode::Isolated).on_click(cx.listener(|wb, _, _, cx| {
                            if let Some(f) = wb.form_mut() {
                                f.edit_mode = RoomEditMode::Isolated;
                            }
                            cx.notify();
                        })))
                        .child(segment("mode-direct", l.t("直接改工作区", "Edit working tree"), mode == RoomEditMode::Direct).on_click(cx.listener(|wb, _, _, cx| {
                            if let Some(f) = wb.form_mut() {
                                f.edit_mode = RoomEditMode::Direct;
                            }
                            cx.notify();
                        }))),
                ),
            )
            .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(if mode == RoomEditMode::Isolated {
                l.t("每家在自己的后台分支上改，改完出一张卡片：看 Diff、预览合并、再合并到主分支。", "Each member works on its own background branch; a card lets you diff, preview the merge and merge.")
            } else {
                l.t("改动直接写进仓库的工作区，每一轮都能一键撤回（不会动你自己没提交的改动）。", "Edits land in the working tree; each turn can be reverted in one click (your own uncommitted edits stay).")
            }))
            .when(editing, |d| d.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(l.t("切换后三家会带着最近的聊天记录重新开始会话。", "Switching restarts the members' sessions with the recent transcript."))));

        let mut members = div().flex().gap(px(18.));
        for v in Vendor::ALL {
            let on = form.members[member_ix(v)];
            members = members.child(
                check_box(("member-check", v as usize), on, "")
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            f.members[member_ix(v)] = !f.members[member_ix(v)];
                        }
                        cx.notify();
                    }))
                    .child(brand(v, 16.))
                    .child(format::member_name(v)),
            );
        }

        let auto = form.auto_chat;
        let rounds = form.max_rounds;
        let auto_block = div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                check_box("auto-chat", auto, l.t("AI 在回复里 @ 别人时，让对方接着说（只读）", "When an AI @mentions another, let it answer (read-only)")).on_click(cx.listener(|wb, _, _, cx| {
                    if let Some(f) = wb.form_mut() {
                        f.auto_chat = !f.auto_chat;
                    }
                    cx.notify();
                })),
            )
            .child(div().flex_1())
            .when(auto, |d| {
                d.child(
                    segmented().children((1u8..=6).map(|n| {
                        segment(("rounds", n as usize), n.to_string(), n == rounds).on_click(cx.listener(move |wb, _, _, cx| {
                            if let Some(f) = wb.form_mut() {
                                f.max_rounds = n;
                            }
                            cx.notify();
                        }))
                    })),
                )
                .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(l.t("轮", "rounds")))
            });

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .px(px(22.))
            .py(px(18.))
            .child(div().flex().flex_col().gap(px(8.)).child(field_label(l.t("群名", "Name"))).child(form.title.clone()))
            .child(div().flex().flex_col().gap(px(8.)).child(field_label(l.t("仓库", "Repository"))).child(repo_list))
            .when(chosen.is_some(), |d| d.child(mode_block))
            .child(div().flex().flex_col().gap(px(10.)).child(field_label(l.t("成员", "Members"))).child(members))
            .child(div().flex().flex_col().gap(px(10.)).child(field_label(l.t("自动互聊", "Auto-chat"))).child(auto_block));

        if editing {
            let archived = form.archived;
            let confirm = form.confirm_delete;
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .pt(px(14.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER))
                    .child(field_label(l.t("其他", "More")))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(button_icon("reset-sessions", "refresh", l.t("重置会话", "Reset sessions"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| wb.reset_sessions(cx))))
                            .child(
                                button_icon("archive", "archive", if archived { l.t("恢复这个群", "Restore room") } else { l.t("归档", "Archive") }, BtnKind::Secondary)
                                    .on_click(cx.listener(move |wb, _, _, cx| wb.archive_room(!archived, cx))),
                            )
                            .child(div().flex_1())
                            .child(
                                button_icon("delete-room", "trash", if confirm { l.t("确认删除", "Confirm delete") } else { l.t("删除群", "Delete room") }, if confirm { BtnKind::Confirm } else { BtnKind::Danger })
                                    .on_click(cx.listener(|wb, _, _, cx| {
                                        let go = wb.form_mut().map(|f| f.confirm_delete).unwrap_or(false);
                                        if go {
                                            wb.delete_room(cx);
                                        } else if let Some(f) = wb.form_mut() {
                                            f.confirm_delete = true;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(if confirm {
                        l.t("删除会停掉进行中的回复，清掉三家在这个群的会话和工作目录，聊天记录也一起删除。", "Deleting stops running replies and removes the members' sessions, room workspace and the transcript.")
                    } else {
                        l.t("重置会话：三家各自开新会话，聊天记录保留。", "Reset sessions: each member starts a new session; the transcript stays.")
                    })),
            );
        }
        if let Some(e) = &form.error {
            col = col.child(super::components::callout(Tone::Danger, div().text_size(px(theme::p().TEXT_SM)).child(e.clone())));
        }
        col.into_any_element()
    }

    fn room_form_footer(&mut self, editing: bool, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let saving = self.form_mut().map(|f| f.saving).unwrap_or(false);
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(if editing { "" } else { l.t("Enter 创建", "Enter to create") }))
            .child(button("form-cancel", l.t("取消", "Cancel"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                wb.modal = None;
                cx.notify();
            })))
            .child(if saving {
                button_disabled("form-save", l.t("正在保存…", "Saving…"))
            } else {
                button("form-save", if editing { l.t("保存", "Save") } else { l.t("创建", "Create") }, BtnKind::Primary)
                    .on_click(cx.listener(|wb, _, _, cx| wb.save_room_form(cx)))
            })
            .into_any_element()
    }
}
