//! Sidebar: plain text on the page. Chats grouped by project (pinned first, archived last, groups
//! fold); the open one is set in ink. Below, the quota rings and Settings.

use gpui::{
    div, prelude::*, px, AnyElement, Context, Div, FontWeight, MouseButton, SharedString, Stateful, Window,
};
use parley_core::{RoomRecord, ENGINE_VERSION};

use super::chat::{small_btn, small_solid};
use super::components::{bar_button, icon, live_dot, tip};
use super::format;
use super::motion;
use super::i18n::Lang;
use super::settings::SettingsTab;
use super::theme::{self, c};
use super::titlebar::{drag_region, BAR_H};
use super::{Modal, RenameTarget, UnreadKind, Workbench};

/// Sidebar width.
pub(crate) const RAIL_W: f32 = 232.;
/// Left edge of its text; state dots sit in the gutter before it.
const TEXT_X: f32 = 24.;

/// Fold keys for the two groups that are not a project path.
const FOLD_PINNED: &str = "#pinned";
const FOLD_UNBOUND: &str = "#unbound";

struct RailGroup<'a> {
    /// Project path, or one of the `FOLD_*` keys.
    key: String,
    rooms: Vec<&'a RoomRecord>,
}

/// Pinned chats first, then one group per project in order of latest activity (`rooms` comes
/// newest first). Archived chats are left out.
fn group_rooms<'a>(rooms: &'a [RoomRecord], pinned: &[String]) -> Vec<RailGroup<'a>> {
    let mut pins = RailGroup { key: FOLD_PINNED.into(), rooms: Vec::new() };
    let mut groups: Vec<RailGroup<'a>> = Vec::new();
    for r in rooms.iter().filter(|r| !r.archived) {
        if pinned.contains(&r.room_id) {
            pins.rooms.push(r);
            continue;
        }
        let key = if r.repo_path.is_empty() { FOLD_UNBOUND } else { r.repo_path.as_str() };
        match groups.iter_mut().find(|g| g.key.eq_ignore_ascii_case(key)) {
            Some(g) => g.rooms.push(r),
            None => groups.push(RailGroup { key: key.to_string(), rooms: vec![r] }),
        }
    }
    // Pins keep the order the user gave them.
    pins.rooms.sort_by_key(|r| pinned.iter().position(|id| id == &r.room_id));
    if !pins.rooms.is_empty() {
        groups.insert(0, pins);
    }
    groups
}

impl Workbench {
    pub(crate) fn render_rail(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let mut list = div().flex().flex_col().gap(px(1.)).pb(px(8.));
        let groups = group_rooms(&self.rooms, &self.prefs.pinned_rooms);
        if groups.is_empty() {
            list = list.child(
                div()
                    .px(px(TEXT_X))
                    .py(px(10.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().MUTED))
                    .child(l.t("还没有群聊。在右边直接说要做什么就行。", "No chats yet. Just say what you need on the right.")),
            );
        }
        for (gix, g) in groups.iter().enumerate() {
            let folded = self.prefs.folded_projects.iter().any(|k| k.eq_ignore_ascii_case(&g.key));
            list = list.child(self.group_header(gix, g, folded, cx));
            for r in &g.rooms {
                // A folded group still shows the open chat and whatever needs the user.
                let on = self.current_room_id() == Some(r.room_id.as_str());
                if !folded || on || self.unread_rooms.contains_key(&r.room_id) {
                    list = list.child(self.room_row(r, cx));
                }
            }
        }
        let archived: Vec<&RoomRecord> = self.rooms.iter().filter(|r| r.archived).collect();
        if !archived.is_empty() {
            let open = self.show_archived;
            list = list.child(
                div()
                    .id("archived-toggle")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .mt(px(14.))
                    .px(px(TEXT_X))
                    .h(px(26.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().FAINT))
                    .hover(|s| s.text_color(c(theme::p().TEXT_2)))
                    .on_click(cx.listener(|wb, _, _, cx| {
                        wb.show_archived = !wb.show_archived;
                        cx.notify();
                    }))
                    .child(format!("{} {}", l.t("已归档", "Archived"), archived.len()))
                    .child(icon(if open { "chevron-down" } else { "chevron-right" }, 11., theme::p().FAINT)),
            );
            if open {
                for r in archived {
                    list = list.child(self.room_row(r, cx));
                }
            }
        }

        div()
            .w(px(RAIL_W))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .pb(px(12.))
            .bg(c(theme::p().SIDEBAR))
            .border_r_1()
            .border_color(c(theme::p().BORDER))
            .child(
                div()
                    .h(px(BAR_H))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(TEXT_X))
                    .pr(px(10.))
                    .child(
                        div()
                            .font_family(super::fonts::display())
                            .text_size(px(super::fonts::title_size()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Parley"),
                    )
                    .child(drag_region())
                    .when(!self.ipc_online, |d| {
                        d.child(
                            div()
                                .id("ipc-offline")
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().AMBER_INK))
                                .tooltip(tip(l.t("命名管道没有启动，parley 命令行连不上这个窗口", "The named pipe is down; the parley CLI cannot reach this window")))
                                .child(l.t("CLI 未连接", "CLI offline")),
                        )
                    })
                    .child(
                        bar_button("search-open", "search", false)
                            .tooltip(tip(l.t("搜索群聊、消息和操作（Ctrl+K）", "Search chats, messages, actions (Ctrl+K)")))
                            .on_click(cx.listener(|wb, _, window, cx| wb.open_palette(window, cx))),
                    )
                    .child(
                        bar_button("new-room", "square-pen", self.room.is_none())
                            .tooltip(tip(l.t("新群聊（Ctrl+N）", "New chat (Ctrl+N)")))
                            .on_click(cx.listener(|wb, _, _, cx| wb.open_home(None, cx))),
                    )
                    .child(
                        bar_button("rail-collapse", "panel-left", false)
                            .tooltip(tip(l.t("收起侧边栏（Ctrl+B）", "Hide sidebar (Ctrl+B)")))
                            .on_click(cx.listener(|wb, _, _, cx| wb.toggle_sidebar(cx))),
                    ),
            )
            .child(
                div()
                    .id("room-list")
                    .mt(px(4.))
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(list),
            )
            .when_some(self.settings.update.rail_banner_label(l), |d, label| {
                d.child(
                    div()
                        .id("rail-update-banner")
                        .mx(px(12.))
                        .mb(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .h(px(30.))
                        .px(px(12.))
                        .rounded(px(theme::p().R_CONTROL))
                        .bg(c(theme::p().BG))
                        .cursor_pointer()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(theme::p().BLUE_INK))
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .on_click(cx.listener(|wb, _, window, cx| {
                            wb.open_settings_tab(SettingsTab::StorageUpdates, window, cx);
                        }))
                        .child(icon("package", 13., theme::p().BLUE_INK))
                        .child(div().flex_1().min_w(px(0.)).truncate().child(label)),
                )
            })
            .child(
                div()
                    .flex_none()
                    .pt(px(6.))
                    .pl(px(TEXT_X - 8.))
                    .pr(px(12.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(self.quota_rings(cx))
                    .child(
                        bar_button("foot-settings", "settings", matches!(self.modal, Some(Modal::Settings)))
                            .tooltip(tip(format!("{}（Ctrl+,）\nParley v{ENGINE_VERSION}", l.t("设置", "Settings"))))
                            .on_click(cx.listener(|wb, _, window, cx| {
                                wb.open_settings_tab(SettingsTab::General, window, cx);
                            }))
                            .when(self.settings.update.has_attention(), |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .top(px(5.))
                                        .right(px(5.))
                                        .size(px(6.))
                                        .rounded_full()
                                        .bg(c(theme::p().BLUE)),
                                )
                            }),
                    ),
            )
    }

    /// Project name (click folds) with a hover "+" that starts a chat in that project.
    fn group_header(&self, gix: usize, g: &RailGroup, folded: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let l = self.lang;
        let (label, path) = match g.key.as_str() {
            FOLD_PINNED => (l.t("置顶", "Pinned").to_string(), None),
            FOLD_UNBOUND => (l.t("没有项目", "No project").to_string(), Some(String::new())),
            path => (format::repo_name(path), Some(path.to_string())),
        };
        let key = g.key.clone();
        let group: SharedString = format!("rail-group-{gix}").into();
        let tooltip = path.clone().filter(|p| !p.is_empty());
        div()
            .id(("rail-group", gix))
            .group(group.clone())
            .flex()
            .items_center()
            .gap(px(5.))
            .mt(px(if gix == 0 { 10. } else { 18. }))
            .pl(px(TEXT_X))
            .pr(px(10.))
            .h(px(26.))
            .cursor_pointer()
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().FAINT))
            .hover(|s| s.text_color(c(theme::p().TEXT)))
            .when_some(tooltip, |d, p| d.tooltip(tip(p)))
            .on_click(cx.listener(move |wb, _, _, cx| {
                let folds = &mut wb.prefs.folded_projects;
                match folds.iter().position(|k| k.eq_ignore_ascii_case(&key)) {
                    Some(ix) => {
                        folds.remove(ix);
                    }
                    None => folds.push(key.clone()),
                }
                wb.save_prefs_async(cx);
                cx.notify();
            }))
            .child(div().min_w(px(0.)).truncate().child(label))
            .child(
                icon(if folded { "chevron-right" } else { "chevron-down" }, 11., theme::p().FAINT)
                    .when(!folded, |s| s.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.))),
            )
            .child(div().flex_1())
            .when_some(path, |d, path| {
                d.child(
                    div()
                        .id(("rail-group-new", gix))
                        .size(px(22.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(theme::p().R_CONTROL))
                        .opacity(0.)
                        .group_hover(group, |s| s.opacity(1.))
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .tooltip(tip(l.t("在这里开新群聊", "New chat here")))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            cx.stop_propagation();
                            wb.open_home(Some(path.clone()), cx);
                        }))
                        .child(icon("plus", 13., theme::p().ICON)),
                )
            })
    }

    /// One chat, one line. The slot on the left says what is going on; details are in the tooltip.
    fn room_row(&self, r: &RoomRecord, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let on = self.current_room_id() == Some(r.room_id.as_str());
        let unread = (!on).then(|| self.unread_rooms.get(&r.room_id).copied()).flatten();
        let replying = self.replying_in(&r.room_id);
        let waiting = !on
            && (self.quota_paused.contains_key(&r.room_id)
                || self.auto_relay_cap_paused.contains_key(&r.room_id));
        let has_draft = !on
            && (self.drafts.get(&r.room_id).is_some_and(|s| !s.trim().is_empty())
                || self.draft_images.get(&r.room_id).is_some_and(|v| !v.is_empty())
                || self.draft_attach_files.get(&r.room_id).is_some_and(|v| !v.is_empty()));
        let id = r.room_id.clone();
        let id_menu = r.room_id.clone();
        let id_right = r.room_id.clone();
        let row_group: SharedString = format!("room-row-{}", r.room_id).into();
        let menu_open_here = self.room_menu.as_ref().map(|m| m.room_id.as_str()) == Some(r.room_id.as_str());
        let renaming_here = self
            .renaming_room
            .as_ref()
            .filter(|rn| matches!(&rn.target, RenameTarget::Sidebar(rid) if rid == &r.room_id));

        let dot = |color: u32| div().size(px(7.)).rounded_full().bg(c(color)).into_any_element();
        let (mark, state): (Option<AnyElement>, Option<String>) = if !replying.is_empty() {
            let names: Vec<&str> = replying.iter().map(|v| format::member_name(*v)).collect();
            (
                Some(live_dot().into_any_element()),
                Some(match l {
                    Lang::Zh => format!("{} 正在回复", names.join("、")),
                    Lang::En => format!("{} replying", names.join(", ")),
                }),
            )
        } else if let Some(phase) = self.room_arbiter_active_phase(&r.room_id) {
            (
                Some(live_dot().into_any_element()),
                Some(super::chat::arbiter_checking_status_line(phase, l).to_string()),
            )
        } else if unread == Some(UnreadKind::Error) {
            (Some(dot(theme::p().RED)), Some(l.t("有回复出错", "A reply failed").to_string()))
        } else if waiting {
            (
                Some(dot(theme::p().AMBER_INK)),
                Some(l.t("已暂停，等你确认继续", "Paused, waiting for you to continue").to_string()),
            )
        } else if unread.is_some() {
            (Some(dot(theme::p().BLUE)), Some(l.t("有新回复", "New replies").to_string()))
        } else if has_draft {
            (
                Some(icon("pencil", 11., theme::p().FAINT).into_any_element()),
                Some(l.t("有未发送的草稿", "Unsent draft").to_string()),
            )
        } else {
            (None, None)
        };
        let strong = unread.is_some() || waiting;

        let title_el: AnyElement = if let Some(rn) = renaming_here {
            div()
                .flex_1()
                .min_w(px(0.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(rn.input.clone())
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .when(on, |d| d.font_weight(FontWeight::SEMIBOLD))
                .text_color(c(if r.archived {
                    theme::p().FAINT
                } else if on || strong {
                    theme::p().TEXT
                } else {
                    theme::p().MUTED
                }))
                .child(r.title.clone())
                .into_any_element()
        };

        let mut row_tip = r.title.clone();
        for line in [Some(format::when_short(&r.last_message_at, l)), state, Some(self.cached_room_preview(r).to_string())].into_iter().flatten() {
            if !line.trim().is_empty() {
                row_tip.push('\n');
                row_tip.push_str(&line);
            }
        }

        div()
            .id(SharedString::from(format!("room-{}", r.room_id)))
            .group(row_group.clone())
            .flex()
            .items_center()
            .h(px(30.))
            .pl(px(TEXT_X - 14.))
            .pr(px(10.))
            .cursor_pointer()
            .when(self.room_menu.is_none(), |d| d.tooltip(tip(row_tip)))
            .when(menu_open_here && !on, |d| d.bg(c(theme::p().HOVER)))
            .when(!on && !menu_open_here, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
            .on_click(cx.listener(move |wb, _, window, cx| {
                if wb
                    .renaming_room
                    .as_ref()
                    .is_some_and(|rn| rn.target.room_id() == id)
                {
                    return;
                }
                wb.room_menu = None;
                wb.open_room(id.clone(), cx);
                let fh = gpui::Focusable::focus_handle(wb.composer.read(cx), cx);
                window.focus(&fh, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |wb, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    wb.open_room_menu(id_right.clone(), ev.position, cx);
                }),
            )
            .child(
                div()
                    .w(px(14.))
                    .pr(px(5.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .children(mark),
            )
            .child(title_el)
            .when(renaming_here.is_none(), |d| {
                d.child(
                    div()
                        .relative()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_end()
                        .min_w(px(22.))
                        .h(px(22.))
                        .child(
                            div()
                                .id(SharedString::from(format!("room-more-{}", r.room_id)))
                                .absolute()
                                .right_0()
                                .top_0()
                                .size(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(theme::p().R_CONTROL))
                                .cursor_pointer()
                                .when(!menu_open_here, |d| d.opacity(0.).group_hover(row_group.clone(), |s| s.opacity(1.)))
                                .hover(|s| s.bg(c(theme::p().SELECTED)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |wb, ev: &gpui::ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    if let Some((prev, at)) = wb.room_menu_dismissed.take() {
                                        if prev == id_menu && at.elapsed() < std::time::Duration::from_millis(300) {
                                            return;
                                        }
                                    }
                                    wb.open_room_menu(id_menu.clone(), ev.position(), cx);
                                }))
                                .child(icon("more", 14., theme::p().ICON)),
                        ),
                )
            })
    }

    /// Floating anchored context menu for any sidebar room (rendered outside `overflow_y_scroll`
    /// so it is never clipped by the sidebar scroll viewport).
    pub(crate) fn render_room_menu_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.room_menu.as_ref()?;
        let room = self.rooms.iter().find(|r| r.room_id == menu.room_id)?;
        let l = self.lang;
        let rid = room.room_id.clone();
        let archived = room.archived;
        let pinned = self.is_room_pinned(&rid);
        let show_pin = !archived || pinned;
        let confirm_delete = menu.confirm_delete;
        let deleting = menu.deleting;

        let vp = window.viewport_size();
        let extra_pin_h = if show_pin { 30. } else { 0. };
        let menu_h = if confirm_delete {
            px(184. + extra_pin_h)
        } else {
            px(134. + extra_pin_h)
        };
        let top = menu.anchor.y.clamp(px(48.), (vp.height - menu_h - px(12.)).max(px(48.)));
        // Opened from the sidebar, or from the title in the header.
        let from_header = self.prefs.sidebar_collapsed || menu.anchor.x > px(RAIL_W);
        let left = if from_header {
            menu.anchor.x.clamp(px(16.), (vp.width - px(230.)).max(px(16.)))
        } else {
            menu.anchor.x.clamp(px(16.), px(RAIL_W - 16.))
        };

        let menu_item = |id: &'static str, icon_name: &'static str, label: &'static str, danger: bool| {
            let fg = if danger { theme::p().RED_TEXT } else { theme::p().TEXT_2 };
            let ic = if danger { theme::p().RED_TEXT } else { theme::p().ICON };
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(theme::p().R_CONTROL - 1.))
                .cursor_pointer()
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(fg))
                .hover(move |s| {
                    s.bg(c(if danger { theme::p().RED_TINT } else { theme::p().HOVER }))
                })
                .child(icon(icon_name, 13., ic))
                .child(label)
        };

        let rid_rename = rid.clone();
        let rid_pin = rid.clone();
        let rid_archive = rid.clone();
        let rid_delete = rid.clone();

        let card = div()
            .id("room-menu-card")
            .occlude()
            .w(px(210.))
            .p(px(5.))
            .rounded(px(theme::p().R_CARD))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(2.))
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                if !wb.room_menu.as_ref().map(|m| m.deleting).unwrap_or(false) {
                    if let Some(m) = wb.room_menu.take() {
                        wb.room_menu_dismissed = Some((m.room_id, std::time::Instant::now()));
                        cx.notify();
                    }
                }
            }))
            .child(
                menu_item("rmenu-rename", "pencil", l.t("重命名", "Rename"), false).on_click(
                    cx.listener(move |wb, _, window, cx| {
                        wb.room_menu = None;
                        let target = if from_header {
                            RenameTarget::Header(rid_rename.clone())
                        } else {
                            RenameTarget::Sidebar(rid_rename.clone())
                        };
                        wb.start_rename_room(target, window, cx);
                    }),
                ),
            )
            .when(show_pin, |d| {
                let rid_pin = rid_pin.clone();
                d.child(
                    menu_item(
                        "rmenu-pin",
                        "pin",
                        if pinned { l.t("取消置顶", "Unpin") } else { l.t("置顶", "Pin") },
                        false,
                    )
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.room_menu = None;
                        wb.toggle_pin_room(rid_pin.clone(), cx);
                    })),
                )
            })
            .child(
                menu_item(
                    "rmenu-archive",
                    "archive",
                    if archived { l.t("恢复群聊", "Restore room") } else { l.t("归档", "Archive") },
                    false,
                )
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.archive_room_by_id(rid_archive.clone(), !archived, cx);
                })),
            )
            .child(div().h(px(1.)).my(px(3.)).bg(c(theme::p().BORDER_SOFT)))
            .when(!confirm_delete, |d| {
                d.child(
                    menu_item("rmenu-delete", "trash", l.t("删除群", "Delete room"), true)
                        .on_click(cx.listener(|wb, _, _, cx| {
                            if let Some(m) = wb.room_menu.as_mut() {
                                m.confirm_delete = true;
                            }
                            cx.notify();
                        })),
                )
            })
            .when(confirm_delete, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .p(px(6.))
                        .rounded(px(theme::p().R_CONTROL))
                        .bg(c(theme::p().RED_TINT))
                        .child(
                            div()
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().RED_INK))
                                .child(l.t(
                                    "删除该群的聊天记录、会话及未合并分支？",
                                    "Delete transcript, sessions & unmerged branches?",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(6.))
                                .when(!deleting, |row| {
                                    row.child(
                                        small_btn("rmenu-del-cancel", false)
                                            .on_click(cx.listener(|wb, _, _, cx| {
                                                if let Some(m) = wb.room_menu.as_mut() {
                                                    m.confirm_delete = false;
                                                }
                                                cx.notify();
                                            }))
                                            .child(l.t("取消", "Cancel")),
                                    )
                                })
                                .child(
                                    small_solid("rmenu-del-confirm", true)
                                        .on_click(cx.listener(move |wb, _, _, cx| {
                                            if wb.room_menu.as_ref().map(|m| m.deleting).unwrap_or(false) {
                                                return;
                                            }
                                            wb.delete_room_by_id(rid_delete.clone(), cx);
                                        }))
                                        .child(if deleting {
                                            l.t("删除中…", "Deleting…")
                                        } else {
                                            l.t("确认删除", "Confirm delete")
                                        }),
                                ),
                        ),
                )
            });

        Some(
            div()
                .absolute()
                .top(top)
                .left(left)
                .child(motion::Morph::new("room-menu-in", motion::Source::TopLeft, super::composer::bare(card)))
                .into_any_element(),
        )
    }
}
