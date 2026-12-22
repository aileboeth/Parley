//! Shared primitives for the "清爽工具" look: icons, brand marks, status glyphs, buttons,
//! chips, segmented controls, check boxes and callouts.

use std::{cell::RefCell, collections::HashMap};

use gpui::{
    div, img, prelude::*, px, svg, AnimationExt, AnyView, App, Context, Div, ElementId, FontWeight, Img,
    ScrollHandle, SharedString, SpringAnimation, Stateful, Svg, Window,
};
use parley_core::Vendor;

use super::motion;
use super::theme::{self, c};

thread_local! {
    static OWN_SCROLLS: RefCell<HashMap<(&'static str, i64), ScrollHandle>> = RefCell::default();
}

/// Position of a box made with [`OwnWheel::own_wheel`].
pub fn own_scroll(name: &'static str, id: i64) -> ScrollHandle {
    OWN_SCROLLS.with(|m| m.borrow_mut().entry((name, id)).or_default().clone())
}

/// A scrolling box inside something that scrolls too. GPUI hands the wheel to both; this one keeps
/// it until it reaches its end, then lets the outer one go on.
pub trait OwnWheel: StatefulInteractiveElement + Sized {
    fn own_wheel(self, name: &'static str, id: i64) -> Self {
        let scroll = own_scroll(name, id);
        self.track_scroll(&scroll).on_scroll(move |e, window, cx| {
            // Runs after the box itself has moved.
            let dy = f32::from(e.delta.pixel_delta(window.line_height()).y);
            if keeps_wheel(f32::from(scroll.offset().y) - dy, f32::from(scroll.max_offset().y), dy) {
                cx.stop_propagation();
            }
        })
    }
}

impl<E: StatefulInteractiveElement> OwnWheel for E {}

/// `before`: offset ahead of this wheel step, 0 at the top and `-max` at the bottom.
fn keeps_wheel(before: f32, max: f32, dy: f32) -> bool {
    if dy < 0. {
        before > 0.5 - max
    } else {
        dy > 0. && before < -0.5
    }
}

/// Small ink tooltip bubble.
pub struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(320.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(theme::p().R_CONTROL))
            .bg(c(theme::p().TIP_BG))
            .text_color(c(0xFFFFFF))
            .text_size(px(theme::p().TEXT_SM))
            .map(super::fonts::face)
            .child(self.0.clone())
    }
}

/// Builder for `.tooltip(...)`.
pub fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tip(text.clone())).into()
}

/// 26×15 toggle switch (ink when on). The caller adds the id and `.on_click`.
pub fn switch(on: bool, enabled: bool) -> Div {
    let t = theme::p();
    let off = if enabled { t.SWITCH_OFF } else { t.SWITCH_DISABLED };
    let layer = |col: u32| div().absolute().inset_0().rounded(px(8.)).bg(c(col));
    div()
        .relative()
        .flex_none()
        .w(px(26.))
        .h(px(15.))
        .child(layer(off))
        // The ink fades in while the knob travels; both ride the same spring.
        .child(layer(t.INK).with_spring(
            "switch-track",
            SpringAnimation::new(motion::snappy()).to(if on && enabled { 1.0f32 } else { 0. }).with_epsilon(0.01),
            |el, v| el.opacity(v.clamp(0., 1.)),
        ))
        .child(
            div().absolute().top(px(2.)).h(px(11.)).rounded_full().bg(c(t.KNOB)).shadow_xs().with_spring(
                "switch-knob",
                SpringAnimation::new(motion::bouncy()).to(if on { 1.0f32 } else { 0. }).with_epsilon(0.005),
                |el, v| {
                    // Stretches a little while it moves, like a drop.
                    let stretch = (v * (1. - v)).max(0.) * 12.;
                    el.left(px(2. + v * 11. - stretch / 2.)).w(px(11. + stretch))
                },
            ),
        )
}

/// Square icon-only button (28px), quiet until hovered.
pub fn icon_button(id: impl Into<ElementId>, name: &'static str, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(28.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .relative()
        .rounded(px(theme::p().R_CONTROL))
        .cursor_pointer()
        .when(active, |d| d.bg(c(theme::p().SEGMENT_BG)))
        .child(motion::face(theme::p().R_CONTROL))
        .child(icon(name, 16., if active { theme::p().TEXT } else { theme::p().ICON }))
}

/// Slightly larger `icon_button` for the title strip and the sidebar head.
pub fn bar_button(id: impl Into<ElementId>, name: &'static str, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(30.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .relative()
        .rounded(px(theme::p().R_CONTROL + 1.))
        .cursor_pointer()
        .when(active, |d| d.bg(c(theme::p().SELECTED)))
        .when(!active, |d| d.child(motion::face(theme::p().R_CONTROL + 1.)))
        .child(icon(name, 16., if active { theme::p().TEXT } else { theme::p().ICON }))
}

/// Small "live" dot (blue / clay) that sends out ripples.
pub fn live_dot() -> Div {
    div()
        .relative()
        .size(px(6.))
        .flex_none()
        .child(motion::ping(6., theme::p().BLUE))
        .child(div().size_full().rounded_full().bg(c(theme::p().BLUE)))
}

pub fn icon(name: &'static str, size: f32, color: u32) -> Svg {
    svg()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .size(px(size))
        .flex_none()
        .text_color(c(color))
}

/// Real lobe-icons brand mark; never a letter stand-in.
pub fn brand(vendor: Vendor, size: f32) -> Img {
    let path = match vendor {
        Vendor::Claude => "brands/claude.svg",
        Vendor::Codex => "brands/codex.svg",
        Vendor::Agy => "brands/antigravity.svg",
    };
    img(path).size(px(size)).flex_none()
}

/// Circular status glyph (full-colour SVG): queued, running, review, blocked, failed, ok,
/// merged, consult, cancelled.
pub fn glyph(name: &'static str, size: f32) -> Img {
    img(SharedString::from(format!("{}/{name}.svg", theme::p().GLYPHS))).size(px(size)).flex_none()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtnKind {
    /// Solid ink: the one action the screen is for.
    Primary,
    /// White with a hairline border.
    Secondary,
    /// Text-only red, for destructive first clicks.
    Danger,
    /// Solid red: the confirming second click of a destructive action.
    Confirm,
}

pub fn button(id: impl Into<ElementId>, label: impl Into<SharedString>, kind: BtnKind) -> Stateful<Div> {
    button_base(id, kind).child(label.into())
}

/// Button with a leading icon tinted to match its kind.
pub fn button_icon(id: impl Into<ElementId>, name: &'static str, label: impl Into<SharedString>, kind: BtnKind) -> Stateful<Div> {
    let tint = match kind {
        BtnKind::Primary | BtnKind::Confirm => theme::p().ON_INK,
        BtnKind::Secondary => theme::p().ICON,
        BtnKind::Danger => theme::p().RED_TEXT,
    };
    button_base(id, kind).pl(px(11.)).child(icon(name, 14., tint)).child(label.into())
}

/// Button shell without content, for a leading brand mark: add the mark, then the label.
pub fn button_base(id: impl Into<ElementId>, kind: BtnKind) -> Stateful<Div> {
    let r = 14.; // Fully round at this height.
    let base = div()
        .id(id)
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .h(px(28.))
        .px(px(14.))
        .text_size(px(theme::p().TEXT_MD))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer();
    let p = theme::p();
    let (ground, ink) = match kind {
        BtnKind::Primary => (motion::face(r).solid(p.INK, p.INK_HOVER), p.ON_INK),
        BtnKind::Secondary => (motion::face(r).outlined(), p.TEXT),
        BtnKind::Danger => (motion::face(r).tinted(p.RED_TINT), p.RED_TEXT),
        BtnKind::Confirm => (motion::face(r).solid(p.RED, p.RED_HOVER), p.ON_INK),
    };
    base.text_color(c(ink)).child(ground.give(1.4))
}

/// Same footprint as a button, quiet and inert.
pub fn button_disabled(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(px(28.))
        .px(px(14.))
        .rounded_full()
        .bg(c(theme::p().SUBTLE))
        .border_1()
        .border_color(c(theme::p().BORDER))
        .text_color(c(theme::p().DISABLED))
        .text_size(px(theme::p().TEXT_MD))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .child(label.into())
}

/// Property chip: a small bordered label (status, vendor, branch, usage).
pub fn chip() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .h(px(24.))
        .px(px(8.))
        .rounded(px(theme::p().R_CONTROL))
        .border_1()
        .border_color(c(theme::p().BORDER_CHIP))
        .bg(c(theme::p().SUBTLE))
        .text_size(px(theme::p().TEXT_SM))
        .text_color(c(theme::p().TEXT_2))
        .whitespace_nowrap()
}

/// Inline code chip for ids, paths and commands.
pub fn code(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .rounded(px(4.))
        .bg(c(theme::p().CODE_BG))
        .font_family(theme::p().FONT_MONO)
        .text_size(px(theme::p().TEXT_SM))
        .text_color(c(theme::p().TEXT_2))
        .child(text.into())
}

/// Small muted label above a field.
pub fn field_label(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(theme::p().TEXT_SM))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(theme::p().MUTED))
        .child(text.into())
}

/// One choice of a `segmented` row (the caller adds `.on_click`).
pub fn segment(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .h(px(28.))
        .px(px(12.))
        .flex()
        .flex_none()
        .items_center()
        .text_size(px(theme::p().TEXT_MD))
        .cursor_pointer()
        .when(on, |d| d.child(motion::chosen()).text_color(c(theme::p().BLUE_INK)).font_weight(FontWeight::MEDIUM))
        .when(!on, |d| d.text_color(c(theme::p().MUTED)).hover(|s| s.text_color(c(theme::p().TEXT))))
        .child(label.into())
}

/// A row of choices. No track: only the chosen one has a ground, a pill in the accent tint, and it
/// glides to the next.
#[track_caller]
pub fn segmented() -> Div {
    div()
        .relative()
        .min_w(px(0.))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(2.))
        .child(motion::choice_ground(std::panic::Location::caller()))
}

pub fn check_box(id: impl Into<ElementId>, checked: bool, label: impl Into<SharedString>) -> Stateful<Div> {
    let label: SharedString = label.into();
    let has_label = !label.is_empty();
    div()
        .id(id)
        .flex()
        .min_w(px(0.))
        .max_w_full()
        .when(has_label, |d| d.items_start())
        .when(!has_label, |d| d.items_center())
        .gap(px(8.))
        .cursor_pointer()
        .text_size(px(theme::p().TEXT_MD))
        .child(
            div()
                .size(px(16.))
                .flex_none()
                .when(has_label, |d| d.mt(px(2.)))
                .rounded(px(4.))
                .border_1()
                .border_color(c(if checked { theme::p().INK } else { theme::p().BORDER_CONTROL }))
                .bg(c(if checked { theme::p().INK } else { theme::p().BG }))
                .flex()
                .items_center()
                .justify_center()
                .when(checked, |d| d.child(icon("check", 12., theme::p().ON_INK))),
        )
        .when(has_label, |d| d.child(div().flex_1().min_w(px(0.)).child(label)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Warn,
    Danger,
    Success,
}

/// Inline callout (errors, warnings, safety blocks, results). Full tinted box, never a side
/// stripe.
pub fn callout(tone: Tone, body: impl IntoElement) -> Div {
    let (bg, line, ink, glyph_icon) = match tone {
        Tone::Danger => (theme::p().RED_TINT, theme::p().RED_LINE, theme::p().RED_INK, "alert"),
        Tone::Warn => (theme::p().AMBER_TINT, theme::p().AMBER_LINE, theme::p().AMBER_INK, "alert"),
        Tone::Success => (theme::p().GREEN_TINT, theme::p().GREEN_LINE, theme::p().GREEN_INK, "check"),
        Tone::Neutral => (theme::p().SUBTLE, theme::p().BORDER_CHIP, theme::p().TEXT_2, "eye"),
    };
    div()
        .flex()
        .items_start()
        .gap(px(10.))
        .px(px(12.))
        .py(px(9.))
        .rounded(px(theme::p().R_CARD))
        .border_1()
        .border_color(c(line))
        .bg(c(bg))
        .text_color(c(ink))
        .child(div().pt(px(2.)).child(icon(glyph_icon, 15., ink)))
        .child(div().flex_1().min_w(px(0.)).child(body))
}

/// Keyboard hint, e.g. "Ctrl K".
pub fn kbd(text: &'static str) -> Div {
    div()
        .flex_none()
        .px(px(5.))
        .rounded(px(4.))
        .border_1()
        .border_color(c(theme::p().BORDER_CONTROL))
        .text_size(px(theme::p().TEXT_XS))
        .text_color(c(theme::p().FAINT))
        .child(text)
}

/// A flexible text cell that is allowed to shrink and wrap inside a flex row.
pub fn grow() -> Div {
    div().flex_1().min_w(px(0.))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_inner_box_keeps_the_wheel_until_its_end() {
        assert!(super::keeps_wheel(0., 100., -20.));
        assert!(super::keeps_wheel(-50., 100., 20.));
        assert!(!super::keeps_wheel(-100., 100., -20.), "at the bottom the outer one goes on");
        assert!(!super::keeps_wheel(0., 100., 20.), "at the top too");
        assert!(!super::keeps_wheel(0., 0., -20.), "nothing to scroll");
        assert!(!super::keeps_wheel(-50., 100., 0.), "sideways");
    }
}
