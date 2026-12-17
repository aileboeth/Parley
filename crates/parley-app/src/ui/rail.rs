//! Rooms sidebar (240px): Parley mark, "new room", search with jump-to-message hits,
//! the room list with cached previews, error/unread dots, hover `...` & right-click quick
//! actions (rename / archive / fork / delete), archived rooms, clickable 3-vendor status
//! lines, and terminal / settings triggers.

use gpui::{
    div, prelude::*, px, AnyElement, Context, Focusable, FontWeight, MouseButton, SharedString,
    Window,
};
use parley_core::{RoomRecord, Vendor, ENGINE_VERSION};

use super::chat::{small_btn, small_solid};
use super::components::{brand, icon, kbd, live_dot, parley_mark, tip};
use super::format;
use super::i18n::Lang;
use super::room_modal::default_model_hint;
use super::settings::{default_login_cmd, SettingsTab};
use super::theme::{self, c};
use super::{Modal, RenameTarget, UnreadKind, Workbench};

impl Workbench {
    pub(crate) fn render_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let search_focused = self.search.read(cx).is_focused(window);
        let search_has_text = !self.search.read(cx).text().trim().is_empty();

        let search = div()
            .id("search-box")
            .flex()
            .items_center()
            .gap(px(6.))
            .mt(px(8.))
            .mb(px(4.))
            .px(px(8.))
            .h(px(30.))
            .rounded(px(theme::p().R_CONTROL))
            .when(search_focused, |d| {
                d.bg(c(theme::p().BG))
                    .border_1()
                    .border_color(c(theme::p().BLUE))
                    .shadow(theme::focus_ring())
            })
            .when(!search_focused, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
            .child(icon("search", 14., theme::p().FAINT))
            .child(div().flex_1().min_w(px(0.)).child(self.search.clone()))
            .when(search_has_text, |d| {
                d.child(
                    div()
                        .id("search-clear")
                        .size(px(18.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .tooltip(tip(l.t("清空搜索（Esc）", "Clear search (Esc)")))
                        .on_click(cx.listener(|wb, _, window, cx| {
                            wb.search.update(cx, |t, cx| t.set_text("", cx));
                            wb.search_hits.clear();
                            let fh = wb.composer.focus_handle(cx);
                            window.focus(&fh, cx);
                            cx.notify();
                        }))
                        .child(icon("x", 12., theme::p().FAINT)),
                )
            })
            .when(!search_focused && !search_has_text, |d| d.child(kbd("Ctrl K")));

        let rooms = self.visible_rooms(cx);
        let live: Vec<&RoomRecord> = rooms.iter().filter(|r| !r.archived).collect();
        let archived: Vec<&RoomRecord> = rooms.iter().filter(|r| r.archived).collect();

        let mut list = div().flex().flex_col().gap(px(1.));
        for r in &live {
            list = list.child(self.room_row(r, cx));
        }
        if live.is_empty() {
            list = list.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().MUTED))
                    .child(if search_has_text {
                        l.t("没有匹配的群。", "No matching rooms.")
                    } else {
                        l.t("还没有群。点上面的「新建群」开始。", "No rooms yet. Click \"New room\" above.")
                    }),
            );
        }
        if !self.search_hits.is_empty() {
            let hits = self.search_hits.clone();
            list = list.child(
                div()
                    .px(px(8.))
                    .pt(px(10.))
                    .pb(px(4.))
                    .text_size(px(theme::p().TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(theme::p().FAINT))
                    .child(match l {
                        Lang::Zh => format!("历史消息命中 {}", hits.len()),
                        Lang::En => format!("Message matches {}", hits.len()),
                    }),
            );
            for h in hits {
                let rid = h.room_id.clone();
                let msg_id = h.msg_id;
                list = list.child(
                    div()
                        .id(SharedString::from(format!("hit-{msg_id}")))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(theme::p().R_CARD))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .on_click(cx.listener(move |wb, _, window, cx| {
                            wb.jump_to_message(rid.clone(), msg_id, window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().MUTED))
                                .child(div().min_w(px(0.)).truncate().font_weight(FontWeight::MEDIUM).child(h.room_title))
                                .child(div().flex_none().text_color(c(theme::p().FAINT)).child(match h.sender {
                                    parley_core::RoomSender::User => l.t("你", "You"),
                                    parley_core::RoomSender::System => l.t("系统", "System"),
                                    parley_core::RoomSender::Vendor(v) => format::member_name(v),
                                })),
                        )
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().TEXT_2))
                                .child(h.snippet),
                        ),
                );
            }
        }
        if !archived.is_empty() {
            let open = self.show_archived;
            list = list.child(
                div()
                    .id("archived-toggle")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .mt(px(8.))
                    .px(px(8.))
                    .h(px(26.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().FAINT))
                    .hover(|s| s.text_color(c(theme::p().TEXT_2)))
                    .on_click(cx.listener(|wb, _, _, cx| {
                        wb.show_archived = !wb.show_archived;
                        wb.schedule_search_hits(cx);
                        cx.notify();
                    }))
                    .child(icon(if open { "chevron-down" } else { "chevron-right" }, 12., theme::p().FAINT))
                    .child(format!("{} {}", l.t("已归档", "Archived"), archived.len())),
            );
            if open {
                for r in &archived {
                    list = list.child(self.room_row(r, cx));
                }
            }
        }

        div()
            .w(px(240.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .px(px(8.))
            .pt(px(10.))
            .pb(px(8.))
            .bg(c(theme::p().SIDEBAR))
            .border_r_1()
            .border_color(c(theme::p().BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .px(px(8.))
                    .py(px(4.))
                    .child(parley_mark(20.))
                    .child(div().font_family(theme::p().FONT_DISPLAY).text_size(px(theme::p().TITLE_SIZE)).font_weight(FontWeight::SEMIBOLD).child("Parley"))
                    .child(div().flex_1())
                    .when(!self.ipc_online, |d| {
                        d.child(
                            div()
                                .id("ipc-offline")
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().AMBER_INK))
                                .tooltip(tip(l.t("命名管道没有启动，parley 命令行连不上这个窗口", "The named pipe is down; the parley CLI cannot reach this window")))
                                .child(l.t("CLI 未连接", "CLI offline")),
                        )
                    }),
            )
            .child(
                div()
                    .id("new-room")
                    .mt(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .h(px(30.))
                    .pl(px(10.))
                    .pr(px(8.))
                    .rounded(px(theme::p().R_CONTROL))
                    .border_1()
                    .border_color(c(theme::p().BORDER_CONTROL))
                    .bg(c(theme::p().BG))
                    .shadow_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .on_click(cx.listener(|wb, _, window, cx| wb.open_new_room(window, cx)))
                    .child(icon("plus", 14., theme::p().TEXT))
                    .child(div().flex_1().child(l.t("新建群", "New room")))
                    .child(kbd("Ctrl N")),
            )
            .child(search)
            .child(
                div()
                    .flex()
                    .px(px(8.))
                    .pt(px(8.))
                    .pb(px(4.))
                    .text_size(px(theme::p().TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(theme::p().FAINT))
                    .child(div().flex_1().child(l.t("群聊", "Rooms")))
                    .child(SharedString::from(live.len().to_string())),
            )
            .child(div().id("room-list").flex_1().min_h(px(0.)).overflow_y_scroll().child(list))
            .child(self.render_vendor_list(cx))
            .when_some(self.settings.update.rail_banner_label(l), |d, label| {
                d.child(
                    div()
                        .id("rail-update-banner")
                        .mb(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(px(theme::p().R_CONTROL))
                        .bg(c(theme::p().BLUE_TINT))
                        .border_1()
                        .border_color(c(theme::p().BORDER_CONTROL))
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
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER))
                    .child(footer_btn("foot-term", "term", l.t("终端", "Terminal"), self.terminal_open).on_click(cx.listener(|wb, _, window, cx| wb.toggle_terminal(window, cx))))
                    .child(
                        footer_btn("foot-settings", "settings", l.t("设置", "Settings"), matches!(self.modal, Some(Modal::Settings)))
                            .when(self.settings.update.has_attention(), |d| {
                                d.child(div().size(px(6.)).flex_none().rounded_full().bg(c(theme::p().BLUE)))
                            })
                            .on_click(cx.listener(|wb, _, window, cx| {
                                wb.open_settings_tab(SettingsTab::General, window, cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("foot-version")
                            .px(px(6.))
                            .h(px(24.))
                            .flex()
                            .items_center()
                            .rounded(px(theme::p().R_CONTROL))
                            .cursor_pointer()
                            .font_family(theme::p().FONT_MONO)
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().FAINT))
                            .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT_2)))
                            .tooltip(tip(format!("Parley v{ENGINE_VERSION} · {}", l.t("检查更新与关于", "Updates & About"))))
                            .on_click(cx.listener(|wb, _, window, cx| {
                                wb.open_settings_tab(SettingsTab::StorageUpdates, window, cx);
                            }))
                            .child(format!("v{ENGINE_VERSION}")),
                    ),
            )
    }

    fn room_row(&self, r: &RoomRecord, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let on = self.current_room_id() == Some(r.room_id.as_str());
        let unread = (!on).then(|| self.unread_rooms.get(&r.room_id).copied()).flatten();
        let replying = self.replying_in(&r.room_id);
        let pure = r.repo_path.is_empty();
        let id = r.room_id.clone();
        let id_menu = r.room_id.clone();
        let id_right = r.room_id.clone();
        let row_group: SharedString = format!("room-row-{}", r.room_id).into();
        let menu_open_here = self.room_menu.as_ref().map(|m| m.room_id.as_str()) == Some(r.room_id.as_str());
        let renaming_here = self
            .renaming_room
            .as_ref()
            .filter(|rn| matches!(&rn.target, RenameTarget::Sidebar(rid) if rid == &r.room_id));

        let mark = if pure {
            div().size(px(8.)).flex_none().rounded(px(2.5)).border_1().border_color(c(theme::p().DISABLED))
        } else {
            div().size(px(8.)).flex_none().rounded(px(2.5)).bg(c(theme::swatch(&format::repo_name(&r.repo_path))))
        };
        let second = if !replying.is_empty() {
            let names: Vec<&str> = replying.iter().map(|v| format::member_name(*v)).collect();
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .min_w(px(0.))
                .text_color(c(theme::p().BLUE_INK))
                .child(live_dot())
                .child(div().min_w(px(0.)).truncate().child(match l {
                    Lang::Zh => format!("{} 正在回复…", names.join("、")),
                    Lang::En => format!("{} replying…", names.join(", ")),
                }))
        } else if let Some(phase) = self.room_arbiter_active_phase(&r.room_id) {
            let label = match phase {
                "stop_loss_checking" => l.t("裁判评估止损中…", "Arbiter checking stop-loss…"),
                "handoff_checking" => l.t("裁判决定交接中…", "Arbiter deciding handoff…"),
                _ => l.t("裁判正在规划调度…", "Arbiter routing…"),
            };
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .min_w(px(0.))
                .text_color(c(theme::p().BLUE_INK))
                .child(live_dot())
                .child(div().min_w(px(0.)).truncate().child(label))
        } else {
            let preview = self.cached_room_preview(r);
            div().min_w(px(0.)).truncate().child(preview)
        };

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
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(if on { theme::p().TEXT } else { theme::p().TEXT_2 }))
                        .when(r.archived, |d| d.text_color(c(theme::p().MUTED)))
                        .child(r.title.clone()),
                )
                .when(pure, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .px(px(5.))
                            .rounded(px(4.))
                            .bg(c(theme::p().TAG_BG))
                            .text_size(px(11.))
                            .text_color(c(theme::p().MUTED))
                            .child(l.t("默认工作区", "workspace")),
                    )
                })
                .into_any_element()
        };

        let row_tip = if pure {
            r.title.clone()
        } else {
            format!("{}\n{}", r.title, r.repo_path)
        };

        div()
            .id(SharedString::from(format!("room-{}", r.room_id)))
            .group(row_group.clone())
            .flex()
            .flex_col()
            .gap(px(1.))
            .px(px(8.))
            .py(px(7.))
            .rounded(px(theme::p().R_CARD))
            .cursor_pointer()
            .when(self.room_menu.is_none(), |d| d.tooltip(tip(row_tip)))
            .when(on || menu_open_here, |d| d.bg(c(theme::p().NAV_SELECTED)))
            .when(!on && !menu_open_here, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
            .on_click(cx.listener(move |wb, _, window, cx| {
                wb.room_menu = None;
                wb.open_room(id.clone(), cx);
                let fh = wb.composer.focus_handle(cx);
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
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .min_w(px(0.))
                    .child(mark)
                    .child(title_el)
                    .when_some(unread, |d, kind| {
                        let dot_color = match kind {
                            UnreadKind::Error => theme::p().RED,
                            UnreadKind::Normal => theme::p().BLUE,
                        };
                        d.child(div().size(px(7.)).flex_none().rounded_full().bg(c(dot_color)))
                    })
                    .when(renaming_here.is_none(), |d| {
                        d.child(
                            div()
                                .relative()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_end()
                                .min_w(px(20.))
                                .h(px(20.))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(theme::p().TEXT_XS))
                                        .text_color(c(theme::p().FAINT))
                                        .when(menu_open_here, |d| d.opacity(0.))
                                        .when(!menu_open_here, |d| {
                                            d.group_hover(row_group.clone(), |s| s.opacity(0.))
                                        })
                                        .child(format::when_short(&r.last_message_at, l)),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("room-more-{}", r.room_id)))
                                        .absolute()
                                        .right_0()
                                        .top_0()
                                        .bottom_0()
                                        .my_auto()
                                        .size(px(20.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .when(menu_open_here, |d| {
                                            d.opacity(1.).bg(c(theme::p().HOVER))
                                        })
                                        .when(!menu_open_here, |d| {
                                            d.opacity(0.)
                                                .group_hover(row_group.clone(), |s| s.opacity(1.))
                                        })
                                        .hover(|s| s.bg(c(theme::p().SELECTED)))
                                        .when(self.room_menu.is_none(), |d| {
                                            d.tooltip(tip(l.t(
                                                "群设置、重命名、归档或删除",
                                                "Room settings, rename, archive or delete",
                                            )))
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                        .on_click(cx.listener(move |wb, ev: &gpui::ClickEvent, _, cx| {
                                            cx.stop_propagation();
                                            if let Some((prev, at)) = wb.room_menu_dismissed.take() {
                                                if prev == id_menu
                                                    && at.elapsed() < std::time::Duration::from_millis(300)
                                                {
                                                    return;
                                                }
                                            }
                                            if wb.room_menu.as_ref().map(|m| m.room_id.as_str()) == Some(id_menu.as_str()) {
                                                wb.room_menu = None;
                                                cx.notify();
                                            } else {
                                                wb.open_room_menu(id_menu.clone(), ev.position(), cx);
                                            }
                                        }))
                                        .child(icon("more", 13., theme::p().ICON)),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .pl(px(15.))
                    .flex()
                    .min_w(px(0.))
                    .text_size(px(theme::p().TEXT_SM))
                    .line_height(px(18.))
                    .text_color(c(theme::p().MUTED))
                    .child(second),
            )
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
        let confirm_delete = menu.confirm_delete;
        let deleting = menu.deleting;

        let vp = window.viewport_size();
        let menu_h = if confirm_delete { px(244.) } else { px(194.) };
        let top = menu.anchor.y.clamp(px(48.), (vp.height - menu_h - px(12.)).max(px(48.)));
        let left = menu.anchor.x.clamp(px(16.), px(236.));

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

        let rid_settings = rid.clone();
        let rid_rename = rid.clone();
        let rid_archive = rid.clone();
        let rid_fork = rid.clone();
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
                menu_item("rmenu-settings", "sliders", l.t("群设置", "Room settings"), false).on_click(
                    cx.listener(move |wb, _, window, cx| {
                        wb.room_menu = None;
                        wb.open_edit_room_by_id(rid_settings.clone(), window, cx);
                    }),
                ),
            )
            .child(
                menu_item("rmenu-rename", "pencil", l.t("重命名", "Rename"), false).on_click(
                    cx.listener(move |wb, _, window, cx| {
                        wb.room_menu = None;
                        wb.start_rename_room(RenameTarget::Sidebar(rid_rename.clone()), window, cx);
                    }),
                ),
            )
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
            .child(
                menu_item("rmenu-fork", "git-branch", l.t("带摘要分叉", "Fork with summary"), false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.fork_room_by_id(rid_fork.clone(), None, cx);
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
                .child(card)
                .into_any_element(),
        )
    }

    fn render_vendor_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let claude_mode = Self::engine(cx).config_snapshot().claude_execution_mode;
        let doctor = self.doctor.ready();
        let usage = self.usage.ready();
        let active_agy_model = self
            .room
            .as_ref()
            .and_then(|rv| rv.member(Vendor::Agy))
            .map(|m| m.model.as_str())
            .unwrap_or("");
        let agy_pool = parley_core::usage::agy_pool_for_model(active_agy_model);
        let agy_quota = usage.and_then(|u| {
            if !u.agy.available {
                return None;
            }
            parley_core::usage::agy_pool_remaining_pct(&u.agy.quotas, agy_pool)
        });
        let vendor_quota_summary = |v: Vendor| -> (Option<String>, Option<String>) {
            let Some(u) = usage else { return (None, None) };
            match v {
                Vendor::Agy => {
                    if !u.agy.available {
                        return (None, None);
                    }
                    let pill = agy_quota.map(|p| format!("{} {p:.0}%", l.t("额度", "quota")));
                    let fmt_pool = |pool: parley_core::usage::AgyQuotaPool, title: &str| -> Option<String> {
                        let rows = parley_core::usage::agy_pool_rows(&u.agy.quotas, pool);
                        if rows.is_empty() {
                            return None;
                        }
                        let parts: Vec<String> = rows
                            .iter()
                            .filter_map(|r| {
                                let pct = r.remaining_pct?;
                                let m = r.metric.to_ascii_lowercase();
                                let lbl = if m.contains("five") || m.contains("5") {
                                    l.t("5小时", "5h")
                                } else if m.contains("week") || m.contains("7") {
                                    l.t("每周", "weekly")
                                } else {
                                    r.metric.as_str()
                                };
                                Some(format!("{lbl} {pct:.0}%"))
                            })
                            .collect();
                        (!parts.is_empty()).then(|| format!("{title}：{}", parts.join(" · ")))
                    };
                    let mut lines = Vec::new();
                    if let Some(g) = fmt_pool(parley_core::usage::AgyQuotaPool::Gemini, "Gemini") {
                        lines.push(g);
                    }
                    if let Some(c) = fmt_pool(parley_core::usage::AgyQuotaPool::ClaudeAndGpt, "Claude/GPT") {
                        lines.push(c);
                    }
                    let detail = (!lines.is_empty()).then(|| lines.join("\n"));
                    (pill, detail)
                }
                Vendor::Claude => format_rail_vendor_quota(Vendor::Claude, &u.claude, claude_mode, l),
                Vendor::Codex => format_rail_vendor_quota(Vendor::Codex, &u.codex, claude_mode, l),
            }
        };
        let mut list = div().flex().flex_col().pt(px(6.)).pb(px(4.)).border_t_1().border_color(c(theme::p().BORDER));
        for v in Vendor::ALL {
            let busy = self.vendor_busy(v);
            let diag = doctor.and_then(|d| d.vendors.get(v.as_str()));
            let missing = diag.map(|d| !d.available).unwrap_or(false);
            let signed_out = diag.map(|d| d.available && d.auth_initialized == Some(false)).unwrap_or(false);
            let (line, tone): (String, u32) = if busy > 0 {
                (
                    match l {
                        Lang::Zh if busy > 1 => format!("回复中 ×{busy}"),
                        Lang::Zh => "回复中".to_string(),
                        Lang::En if busy > 1 => format!("replying ×{busy}"),
                        Lang::En => "replying".to_string(),
                    },
                    theme::p().BLUE_INK,
                )
            } else if missing {
                (l.t("未安装", "not installed").to_string(), theme::p().RED_INK)
            } else if signed_out {
                (l.t("未登录", "signed out").to_string(), theme::p().AMBER_INK)
            } else {
                (l.t("空闲", "idle").to_string(), theme::p().FAINT)
            };
            let (quota, quota_tip) = vendor_quota_summary(v);
            let claude_isolated = v == Vendor::Claude && diag.and_then(|d| d.isolated_from_ide).unwrap_or(false);
            let login_cmd = diag
                .and_then(|d| d.login_command.clone())
                .unwrap_or_else(|| default_login_cmd(v).to_string());
            let default_m = default_model_hint(self.model_catalog_for(v));
            let base_tip = if signed_out {
                if claude_isolated {
                    l.t(
                        "点击在内置终端运行 `claude auth login`（独立账号目录）",
                        "Click to run `claude auth login` in the built-in terminal (isolated home)",
                    )
                    .to_string()
                } else {
                    match l {
                        Lang::Zh => format!("点击在内置终端运行 `{login_cmd}` 登录 {}", format::vendor_name(v)),
                        Lang::En => format!("Click to run `{login_cmd}` in the built-in terminal"),
                    }
                }
            } else if missing {
                l.t("没找到这家的命令行，点击查看设置里的代理诊断", "CLI not found; click for diagnostics in Settings")
                    .to_string()
            } else if let Some(m) = default_m {
                match l {
                    Lang::Zh => format!("默认模型：{m} · 点击查看代理与模型检测"),
                    Lang::En => format!("Default model: {m} · click for agent & model settings"),
                }
            } else {
                l.t("点击查看代理诊断与模型检测", "Click for agent diagnostics & models")
                    .to_string()
            };
            let row_tip = match quota_tip {
                Some(qt) if !signed_out && !missing => format!("{qt}\n{base_tip}"),
                _ => base_tip,
            };

            list = list.child(
                div()
                    .id(("vendor", v as usize))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(theme::p().R_CONTROL))
                    .text_size(px(12.5))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .tooltip(tip(row_tip))
                    .on_click(cx.listener(move |wb, _, window, cx| {
                        if signed_out {
                            wb.open_vendor_login(v, window, cx);
                        } else {
                            wb.open_settings_tab(SettingsTab::Agents, window, cx);
                        }
                    }))
                    .child(brand(v, 16.))
                    .child(div().flex_1().min_w(px(0.)).truncate().text_color(c(theme::p().TEXT_2)).child(format::vendor_name(v)))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(tone))
                            .when(busy > 0, |d| d.child(live_dot()))
                            .child(line)
                            .when_some(quota, |d, q| d.child(div().text_color(c(theme::p().FAINT)).child(format!("· {q}")))),
                    ),
            );
        }
        list
    }
}

fn format_rail_vendor_quota(
    v: Vendor,
    q: &parley_core::VendorQuotaSnapshot,
    claude_mode: parley_core::config::ClaudeExecutionMode,
    l: Lang,
) -> (Option<String>, Option<String>) {
    if q.available && !q.windows.is_empty() {
        let min_pct = q
            .windows
            .iter()
            .map(|w| w.remaining_pct)
            .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let pill = min_pct.map(|p| format!("{} {p:.0}%", l.t("额度", "quota")));
        let parts: Vec<String> = q
            .windows
            .iter()
            .map(|w| {
                let lbl = match w.label.as_str() {
                    "5h" => l.t("5小时", "5h"),
                    "weekly" => l.t("每周", "weekly"),
                    other => other,
                };
                format!("{lbl} {:.0}%", w.remaining_pct)
            })
            .collect();
        let prefix = if v == Vendor::Claude && !q.plan.is_empty() {
            format!("{}（{}）", l.t("额度", "Quota"), q.plan)
        } else {
            l.t("额度", "Quota").to_string()
        };
        return (pill, Some(format!("{prefix}：{}", parts.join(" · "))));
    }

    match (v, q.status.as_str()) {
        (Vendor::Claude, "pending") => (
            None,
            Some(
                match claude_mode {
                    parley_core::config::ClaudeExecutionMode::InteractivePty => l.t(
                        "额度：待首轮对话后通过官方 statusLine 更新",
                        "Quota: updates after first Claude turn via official statusLine",
                    ),
                    parley_core::config::ClaudeExecutionMode::HeadlessPrint => l.t(
                        "额度：待首轮对话后从本轮回报更新",
                        "Quota: updates after first Claude turn from turn telemetry",
                    ),
                }
                .to_string(),
            ),
        ),
        (Vendor::Codex, "custom_provider") => (
            Some(l.t("自定义 API", "Custom API").to_string()),
            Some(match l {
                Lang::Zh => format!(
                    "使用自定义服务商（{}），按 API 计费，无 ChatGPT 订阅额度",
                    if q.plan.is_empty() { "API" } else { q.plan.as_str() }
                ),
                Lang::En => format!(
                    "Using custom provider ({}); no ChatGPT subscription quota",
                    if q.plan.is_empty() { "API" } else { q.plan.as_str() }
                ),
            }),
        ),
        (Vendor::Codex, "pending") => (
            None,
            Some(
                l.t(
                    "额度：待首轮对话后从本地会话日志更新",
                    "Quota: updates after first Codex turn from local session logs",
                )
                .to_string(),
            ),
        ),
        _ => (None, None),
    }
}

fn footer_btn(id: &'static str, icon_name: &'static str, label: &'static str, on: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.))
        .h(px(28.))
        .px(px(8.))
        .rounded(px(theme::p().R_CONTROL))
        .cursor_pointer()
        .text_size(px(12.5))
        .text_color(c(if on { theme::p().TEXT } else { theme::p().TEXT_2 }))
        .when(on, |d| d.bg(c(theme::p().NAV_SELECTED)))
        .hover(|s| s.bg(c(theme::p().HOVER)))
        .child(icon(icon_name, 14., if on { theme::p().TEXT } else { theme::p().ICON }))
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use parley_core::{QuotaWindow, VendorQuotaSnapshot};

    #[test]
    fn rail_vendor_quota_handles_pending_ok_and_custom_provider() {
        let pending = VendorQuotaSnapshot {
            available: false,
            status: "pending".into(),
            plan: String::new(),
            fetched_at: String::new(),
            windows: Vec::new(),
            source: "Claude local telemetry".into(),
            error: String::new(),
        };
        let (pill, tip) = format_rail_vendor_quota(
            Vendor::Claude,
            &pending,
            parley_core::config::ClaudeExecutionMode::InteractivePty,
            Lang::Zh,
        );
        assert!(pill.is_none(), "pending must not render an alarm pill in sidebar");
        assert!(tip.as_deref().unwrap_or("").contains("statusLine"));

        let (pill_en, tip_en) = format_rail_vendor_quota(
            Vendor::Claude,
            &pending,
            parley_core::config::ClaudeExecutionMode::InteractivePty,
            Lang::En,
        );
        assert!(pill_en.is_none());
        assert!(tip_en.as_deref().unwrap_or("").contains("statusLine"));

        let (hp_pill_zh, hp_tip_zh) = format_rail_vendor_quota(
            Vendor::Claude,
            &pending,
            parley_core::config::ClaudeExecutionMode::HeadlessPrint,
            Lang::Zh,
        );
        assert!(hp_pill_zh.is_none());
        assert!(!hp_tip_zh.as_deref().unwrap_or("").contains("statusLine"));
        assert!(hp_tip_zh.as_deref().unwrap_or("").contains("本轮回报"));

        let (hp_pill_en, hp_tip_en) = format_rail_vendor_quota(
            Vendor::Claude,
            &pending,
            parley_core::config::ClaudeExecutionMode::HeadlessPrint,
            Lang::En,
        );
        assert!(hp_pill_en.is_none());
        assert!(!hp_tip_en.as_deref().unwrap_or("").contains("statusLine"));
        assert!(hp_tip_en.as_deref().unwrap_or("").contains("turn telemetry"));

        let (codex_pill, codex_tip) = format_rail_vendor_quota(
            Vendor::Codex,
            &pending,
            parley_core::config::ClaudeExecutionMode::InteractivePty,
            Lang::En,
        );
        assert!(codex_pill.is_none());
        assert!(codex_tip.as_deref().unwrap_or("").contains("local session"));

        let ok = VendorQuotaSnapshot {
            available: true,
            status: "ok".into(),
            plan: "Max".into(),
            fetched_at: String::new(),
            windows: vec![
                QuotaWindow {
                    label: "5h".into(),
                    remaining_pct: 64.0,
                    resets_at: String::new(),
                    group: String::new(),
                },
                QuotaWindow {
                    label: "weekly".into(),
                    remaining_pct: 88.0,
                    resets_at: String::new(),
                    group: String::new(),
                },
            ],
            source: "statusLine".into(),
            error: String::new(),
        };
        let (ok_pill, ok_tip) = format_rail_vendor_quota(
            Vendor::Claude,
            &ok,
            parley_core::config::ClaudeExecutionMode::InteractivePty,
            Lang::En,
        );
        assert_eq!(ok_pill.as_deref(), Some("quota 64%"));
        assert!(ok_tip.as_deref().unwrap_or("").contains("5h 64%"));
        assert!(ok_tip.as_deref().unwrap_or("").contains("weekly 88%"));
    }
}
