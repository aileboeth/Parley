//! Room header: title, one quiet project chip, live relay state, and the three panel toggles
//! (latest change, terminal, room info). Members, models and auto-chat live in the composer.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, Window};

use super::chat::{select_header_status_indicator, tag, HeaderStatusIndicator};
use super::components::{bar_button, icon, live_dot, tip};
use super::format;
use super::i18n::Lang;
use super::theme::{self, c};
use super::titlebar::{drag_region, BAR_H, CONTROLS_W};
use super::{RenameTarget, Workbench};

impl Workbench {
    pub(crate) fn render_header(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let narrow = window.viewport_size().width < px(1020.);
        let Some(rv) = self.room.as_ref() else { return div().into_any_element() };
        let room = &rv.room;
        let room_id = room.room_id.clone();

        let renaming = self
            .renaming_room
            .as_ref()
            .filter(|rn| matches!(&rn.target, RenameTarget::Header(rid) if rid == &room_id));
        let title_el: AnyElement = if let Some(rn) = renaming {
            div()
                .w(px(if narrow { 180. } else { 260. }))
                .min_w(px(100.))
                .child(rn.input.clone())
                .into_any_element()
        } else {
            let menu_id = room_id.clone();
            let open = self.room_menu.as_ref().is_some_and(|m| m.room_id == room_id);
            div()
                .id("room-title")
                .flex()
                .flex_shrink(1.)
                .min_w(px(72.))
                .max_w(px(if narrow { 220. } else { 360. }))
                .items_center()
                .gap(px(4.))
                .h(px(28.))
                .pl(px(6.))
                .pr(px(4.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .when(open, |d| d.bg(c(theme::p().SELECTED)))
                .hover(|s| s.bg(c(theme::p().HOVER)))
                .on_click(cx.listener(move |wb, ev: &gpui::ClickEvent, _, cx| {
                    if let Some((prev, at)) = wb.room_menu_dismissed.take() {
                        if prev == menu_id && at.elapsed() < std::time::Duration::from_millis(300) {
                            return;
                        }
                    }
                    wb.clear_transient_popovers();
                    wb.open_room_menu(menu_id.clone(), ev.position(), cx);
                }))
                .tooltip(tip(format!("{}\n{}", room.title, l.t("重命名、置顶、归档、删除", "Rename, pin, archive, delete"))))
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .font_family(super::fonts::display())
                        .text_size(px(super::fonts::title_size()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(room.title.clone()),
                )
                .child(icon("chevron-down", 13., theme::p().FAINT))
                .into_any_element()
        };

        // Where this chat works: name, branch, and how edits land. A label; room info changes it.
        let (name, chip_tip, mode_label) = if rv.is_bound() {
            let direct = !room.supports_isolated_git() || room.edit_mode == parley_core::RoomEditMode::Direct;
            let (label, how) = if !room.is_git_repo {
                (
                    l.t("普通文件夹", "Folder"),
                    l.t(
                        "普通文件夹：改动直接写入此目录，每轮都能看 Diff 并一键撤回。",
                        "Local folder: edits write directly here, with per-turn diff and one-click revert.",
                    ),
                )
            } else if !room.has_git_head {
                (
                    l.t("直接改 · 空仓", "Direct · empty"),
                    l.t(
                        "仓库还没有提交，改动暂时直接写入工作区；有了首个提交后可启用隔离分支。",
                        "No commits yet, so edits write directly; isolated branches need an initial commit.",
                    ),
                )
            } else if direct {
                (
                    l.t("直接改", "Direct"),
                    l.t("改动直接写进工作区，每一轮都能撤回。", "Edits land in the working tree; each turn can be reverted."),
                )
            } else {
                (
                    l.t("隔离分支", "Isolated"),
                    l.t("改动先放在每家自己的分支，看过 Diff 再合并。", "Edits go to each member's own branch; review, then merge."),
                )
            };
            (format::repo_name(&room.repo_path), format!("{}\n{how}", room.repo_path), Some(label))
        } else {
            (
                l.t("默认工作区", "Default workspace").to_string(),
                l.t("没有绑定项目，成员在这个群自己的工作区里读写文件。", "No project bound; members work in this room's own workspace.")
                    .to_string(),
                None,
            )
        };
        let mut detail: Vec<String> = Vec::new();
        if !narrow && !room.base_branch.is_empty() {
            detail.push(room.base_branch.clone());
        }
        if let Some(m) = mode_label {
            detail.push(m.to_string());
        }
        let project = div()
            .id("project-chip")
            .flex()
            .flex_shrink(1.)
            .min_w(px(60.))
            .items_center()
            .gap(px(6.))
            .h(px(26.))
            .px(px(7.))
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().MUTED))
            .tooltip(tip(chip_tip))
            .child(div().min_w(px(32.)).max_w(px(160.)).truncate().child(name))
            .when(!detail.is_empty(), |d| {
                d.child(div().min_w(px(0.)).truncate().text_color(c(theme::p().FAINT)).child(detail.join(" · ")))
            });

        // Only relay / arbiter state: who is replying is already visible in the timeline.
        let status = match select_header_status_indicator(
            self.auto.get(&room_id),
            self.replying_in(&room_id).len(),
            self.room_arbiter_active_phase(&room_id),
            narrow,
            l,
        ) {
            Some(HeaderStatusIndicator::Arbiter { label, tooltip }) => Some((label, tooltip)),
            Some(HeaderStatusIndicator::Auto { label }) => Some((label.clone(), label)),
            Some(HeaderStatusIndicator::Replying { .. }) | None => None,
        };

        let latest_change = rv
            .msgs
            .iter()
            .rev()
            .find(|m| {
                m.rec
                    .attachment
                    .as_ref()
                    .is_some_and(|a| matches!(a.kind.as_str(), "code_change" | "safety_blocked"))
            })
            .map(|m| m.rec.msg_id);
        let archived = room.archived;
        let panel_open = self.drawer.is_some();

        div()
            .h(px(BAR_H))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .pl(px(if self.prefs.sidebar_collapsed { 10. } else { self.page_pad() - 6. }))
            .pr(px(CONTROLS_W + 8.))
            .when_some(self.collapsed_rail_buttons(cx), |d, b| d.child(b))
            .child(title_el)
            .when(archived, |d| {
                d.child(tag(Some("archive"), l.t("已归档", "Archived"), theme::p().SEGMENT_BG, theme::p().MUTED))
            })
            .child(project)
            .child(drag_region())
            .when_some(status, |d, (label, tooltip)| {
                d.child(
                    div()
                        .id("relay-status")
                        .flex()
                        .flex_shrink(1.)
                        .min_w(px(0.))
                        .max_w(px(if narrow { 140. } else { 220. }))
                        .items_center()
                        .gap(px(6.))
                        .mr(px(6.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().BLUE_INK))
                        .tooltip(tip(tooltip))
                        .child(live_dot())
                        .child(div().min_w(px(0.)).truncate().child(label)),
                )
            })
            .when_some(latest_change, |d, id| {
                d.child(
                    bar_button("open-latest-change", "diff", panel_open)
                        .tooltip(tip(match l {
                            Lang::Zh => "最新改动（Ctrl+D）",
                            Lang::En => "Latest change (Ctrl+D)",
                        }))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.toggle_change_panel(id, cx))),
                )
            })
            .child(
                bar_button("toggle-terminal", "term", self.terminal_open)
                    .tooltip(tip(l.t("终端（Ctrl+`）", "Terminal (Ctrl+`)")))
                    .on_click(cx.listener(|wb, _, window, cx| wb.toggle_terminal(window, cx))),
            )
            .child(
                bar_button("room-drawer-toggle", "panel-right", self.room_drawer_open && !panel_open && self.file_drawer.is_none())
                    .tooltip(tip(l.t("群信息", "Room info")))
                    .on_click(cx.listener(|wb, _, _, cx| wb.toggle_room_info(cx))),
            )
            .into_any_element()
    }

    /// Room info shares the right side with the diff / file panel; opening one closes the other.
    pub(crate) fn toggle_room_info(&mut self, cx: &mut Context<Self>) {
        let covered = self.drawer.is_some() || self.file_drawer.is_some();
        self.drawer = None;
        self.file_drawer = None;
        self.room_drawer_open = covered || !self.room_drawer_open;
        self.room_drawer_confirm_action = None;
        self.clear_transient_popovers();
        cx.notify();
    }

    pub(crate) fn toggle_change_panel(&mut self, msg_id: i64, cx: &mut Context<Self>) {
        if self.drawer.take().is_none() {
            self.open_diff(msg_id, cx);
        }
        cx.notify();
    }

    /// Ctrl+D: open (or close) the newest code change of the room.
    pub(crate) fn toggle_latest_change(&mut self, cx: &mut Context<Self>) {
        let latest = self.room.as_ref().and_then(|rv| {
            rv.msgs
                .iter()
                .rev()
                .find(|m| {
                    m.rec
                        .attachment
                        .as_ref()
                        .is_some_and(|a| matches!(a.kind.as_str(), "code_change" | "safety_blocked"))
                })
                .map(|m| m.rec.msg_id)
        });
        match latest {
            Some(id) => self.toggle_change_panel(id, cx),
            None => {
                let msg = self.lang.t("这个群还没有代码改动。", "No code changes in this room yet.");
                self.notify_user_auto(super::Tone::Neutral, msg, cx);
                cx.notify();
            }
        }
    }
}
