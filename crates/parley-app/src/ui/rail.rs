//! Rooms sidebar (240px): Parley mark, "new room", search, the room list (two lines each:
//! repo swatch or a "discussion" ring + title + time, then the last line or who is
//! replying), archived rooms, vendor status lines and the terminal / settings triggers.

use gpui::{div, prelude::*, px, Context, FontWeight, SharedString, Window};
use parley_core::{RoomRecord, Vendor, ENGINE_VERSION};

use super::components::{brand, icon, kbd, live_dot, parley_mark, tip};
use super::format;
use super::i18n::Lang;
use super::markdown;
use super::theme::{self, c};
use super::{Modal, Workbench};

impl Workbench {
    pub(crate) fn render_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let search_focused = self.search.read(cx).is_focused(window);

        let search = div()
            .id("search-box")
            .flex()
            .items_center()
            .gap(px(8.))
            .mt(px(8.))
            .mb(px(4.))
            .px(px(8.))
            .h(px(30.))
            .rounded(px(theme::p().R_CONTROL))
            .when(search_focused, |d| d.bg(c(theme::p().BG)).border_1().border_color(c(theme::p().BLUE)).shadow(theme::focus_ring()))
            .when(!search_focused, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
            .child(icon("search", 14., theme::p().FAINT))
            .child(div().flex_1().min_w(px(0.)).child(self.search.clone()))
            .when(!search_focused, |d| d.child(kbd("Ctrl K")));

        let rooms = self.visible_rooms(cx);
        let live: Vec<&RoomRecord> = rooms.iter().filter(|r| !r.archived).collect();
        let archived: Vec<&RoomRecord> = rooms.iter().filter(|r| r.archived).collect();

        let mut list = div().flex().flex_col().gap(px(1.));
        for r in &live {
            list = list.child(self.room_row(r, cx));
        }
        if live.is_empty() {
            let q = !self.search.read(cx).text().trim().is_empty();
            list = list.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().MUTED))
                    .child(if q { l.t("没有匹配的群。", "No matching rooms.") } else { l.t("还没有群。点上面的「新建群」开始。", "No rooms yet. Click \"New room\" above.") }),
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
                list = list.child(
                    div()
                        .id(SharedString::from(format!("hit-{}", h.msg_id)))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(theme::p().R_CARD))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .on_click(cx.listener(move |wb, _, window, cx| {
                            wb.open_room(rid.clone(), cx);
                            let fh = gpui::Focusable::focus_handle(wb.composer.read(cx), cx);
                            window.focus(&fh, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().MUTED))
                                .child(div().min_w(px(0.)).truncate().font_weight(FontWeight::MEDIUM).child(h.room_title))
                                .child(div().flex_none().text_color(c(theme::p().FAINT)).child(h.sender.display_label())),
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
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.modal = Some(Modal::Settings);
                            wb.load_doctor(cx);
                            cx.notify();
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
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.modal = Some(Modal::Settings);
                                wb.load_doctor(cx);
                                cx.notify();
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
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.modal = Some(Modal::Settings);
                                wb.load_doctor(cx);
                                cx.notify();
                            }))
                            .child(format!("v{ENGINE_VERSION}")),
                    ),
            )
    }

    fn room_row(&self, r: &RoomRecord, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let on = self.current_room_id() == Some(r.room_id.as_str());
        let unread = !on && self.unread_rooms.contains(&r.room_id);
        let replying = self.replying_in(&r.room_id);
        let pure = r.repo_path.is_empty();
        let id = r.room_id.clone();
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
        } else {
            let preview = if r.last_message_preview.trim().is_empty() {
                l.t("还没有消息", "No messages yet").to_string()
            } else {
                format::one_line(&markdown::plain_text(&r.last_message_preview), 60)
            };
            div().min_w(px(0.)).truncate().child(preview)
        };
        div()
            .id(SharedString::from(format!("room-{}", r.room_id)))
            .flex()
            .flex_col()
            .gap(px(1.))
            .px(px(8.))
            .py(px(7.))
            .rounded(px(theme::p().R_CARD))
            .cursor_pointer()
            .when(on, |d| d.bg(c(theme::p().NAV_SELECTED)))
            .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
            .on_click(cx.listener(move |wb, _, window, cx| {
                wb.open_room(id.clone(), cx);
                let fh = gpui::Focusable::focus_handle(wb.composer.read(cx), cx);
                window.focus(&fh, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w(px(0.))
                    .child(mark)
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
                                .child(l.t("纯讨论", "talk")),
                        )
                    })
                    .child(div().flex_1())
                    .when(unread, |d| {
                        d.child(div().size(px(7.)).flex_none().rounded_full().bg(c(theme::p().BLUE)))
                    })
                    .child(div().flex_none().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(format::when_short(&r.last_message_at, l))),
            )
            .child(div().pl(px(16.)).flex().min_w(px(0.)).text_size(px(theme::p().TEXT_SM)).line_height(px(18.)).text_color(c(theme::p().MUTED)).child(second))
    }

    fn render_vendor_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let doctor = self.doctor.ready();
        let agy_quota = self.usage.ready().and_then(|u| {
            if !u.agy.available {
                return None;
            }
            u.agy
                .quotas
                .iter()
                .filter_map(|q| q.remaining_pct)
                .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        });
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
            let quota = (v == Vendor::Agy).then_some(agy_quota).flatten().map(|p| format!("{} {p:.0}%", l.t("额度", "quota")));
            let claude_login = v == Vendor::Claude && signed_out;
            let claude_isolated = diag.and_then(|d| d.isolated_from_ide).unwrap_or(false);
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
                    .when(claude_login || missing, |d| {
                        d.cursor_pointer().hover(|s| s.bg(c(theme::p().HOVER))).tooltip(tip(if claude_login {
                            if claude_isolated {
                                l.t("点击在内置终端运行 `claude auth login`（独立账号目录）", "Click to run `claude auth login` in the built-in terminal (isolated home)")
                            } else {
                                l.t("点击在内置终端运行 `claude auth login` 登录 Claude Code", "Click to run `claude auth login` in the built-in terminal")
                            }
                        } else {
                            l.t("没找到这家的命令行，点击查看设置里的诊断", "CLI not found; click for diagnostics in Settings")
                        }))
                    })
                    .on_click(cx.listener(move |wb, _, window, cx| {
                        if claude_login {
                            wb.open_claude_login(window, cx);
                        } else if missing {
                            wb.modal = Some(Modal::Settings);
                            cx.notify();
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
