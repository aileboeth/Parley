//! The integrated title bar: `main.rs` opens the window with a transparent native title bar, so
//! the sidebar and the room header reach the top edge. This module draws the caption buttons and
//! the drag regions; Windows handles them through hit-test areas (Snap layouts keep working).

use gpui::{div, prelude::*, px, Context, Div, Pixels, Point, Window, WindowControlArea};

use super::components::{icon, bar_button, tip};
use super::theme::{self, c};
use super::Workbench;

/// Height of the top strip (sidebar head, room header, home strip).
pub(crate) const BAR_H: f32 = 52.;
const CONTROL_W: f32 = 44.;
/// Space the caption buttons take at the top right of the window.
pub(crate) const CONTROLS_W: f32 = CONTROL_W * 3.;

/// Empty stretch of the top strip that moves the window (double click maximises).
pub(crate) fn drag_region() -> Div {
    div()
        .flex_1()
        .h_full()
        .min_w(px(8.))
        .window_control_area(WindowControlArea::Drag)
}

/// True when `at` lies on the caption buttons: minimising must not count as "clicked outside" and
/// close a half-filled dialog.
pub(crate) fn over_controls(at: Point<Pixels>, window: &Window) -> bool {
    at.y < px(BAR_H) && at.x > window.viewport_size().width - px(CONTROLS_W)
}

/// Minimise / maximise / close, painted above every overlay.
/// `cover` hides header buttons that slide past below during a transition.
pub(crate) fn window_controls(window: &Window, cover: bool) -> Div {
    let max_icon = if window.is_maximized() { "win-restore" } else { "win-max" };
    let control = |id: &'static str, name: &'static str, area: WindowControlArea| {
        let close = area == WindowControlArea::Close;
        div()
            .id(id)
            .group(id)
            .occlude()
            .window_control_area(area)
            .w(px(CONTROL_W))
            .h(px(BAR_H))
            .flex()
            .items_center()
            .justify_center()
            .hover(move |s| s.bg(c(if close { 0xC42B1C } else { theme::p().HOVER })))
            .child(icon(name, 16., theme::p().TEXT_2).when(close, |s| {
                s.group_hover(id, |s| s.text_color(c(0xFFFFFF)))
            }))
    };
    div()
        .absolute()
        .top_0()
        .right_0()
        .flex()
        .when(cover, |d| d.bg(c(theme::p().BG)))
        .child(control("win-min", "win-min", WindowControlArea::Min))
        .child(control("win-max", max_icon, WindowControlArea::Max))
        .child(control("win-close", "win-close", WindowControlArea::Close))
}

impl Workbench {
    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.prefs.sidebar_collapsed = !self.prefs.sidebar_collapsed;
        self.room_menu = None;
        self.save_prefs_async(cx);
        cx.notify();
    }

    /// Sidebar toggle plus "new chat", shown at the left of the top strip while the sidebar is
    /// hidden.
    pub(crate) fn collapsed_rail_buttons(&self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.prefs.sidebar_collapsed {
            return None;
        }
        let l = self.lang;
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(2.))
                .child(
                    bar_button("rail-expand", "panel-left", false)
                        .tooltip(tip(l.t("展开侧边栏（Ctrl+B）", "Show sidebar (Ctrl+B)")))
                        .on_click(cx.listener(|wb, _, _, cx| wb.toggle_sidebar(cx))),
                )
                .child(
                    bar_button("strip-new-chat", "square-pen", false)
                        .tooltip(tip(l.t("新群聊（Ctrl+N）", "New chat (Ctrl+N)")))
                        .on_click(cx.listener(|wb, _, _, cx| wb.open_home(None, cx))),
                ),
        )
    }
}
