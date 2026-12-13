//! Shared primitives for the "清爽工具" look: icons, brand marks, status glyphs, buttons,
//! chips, segmented controls, check boxes and callouts.

use gpui::{
    div, img, prelude::*, px, svg, AnyView, App, Context, Div, ElementId, FontWeight, Img,
    SharedString, Stateful, Svg, Window,
};
use parley_core::Vendor;

use super::theme::{self, c};

/// Small ink tooltip bubble.
pub struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(320.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(theme::p().R_CONTROL))
            .bg(c(theme::p().INK))
            .text_color(c(theme::p().ON_INK))
            .text_size(px(theme::p().TEXT_SM))
            .font_family(theme::p().FONT_UI)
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
    let track = if !enabled {
        t.SWITCH_DISABLED
    } else if on {
        t.INK
    } else {
        t.SWITCH_OFF
    };
    div()
        .relative()
        .flex_none()
        .w(px(26.))
        .h(px(15.))
        .rounded(px(8.))
        .bg(c(track))
        .child(
            div()
                .absolute()
                .top(px(2.))
                .left(px(if on { 13. } else { 2. }))
                .size(px(11.))
                .rounded_full()
                .bg(c(t.KNOB))
                .shadow_xs(),
        )
}

/// Brand mark on a white hairline tile (message avatars, member toggles).
pub fn avatar(vendor: Vendor, tile: f32) -> Div {
    div()
        .size(px(tile))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px((tile * theme::p().AVATAR_ROUND).round()))
        .border_1()
        .border_color(c(theme::p().BORDER))
        .bg(c(theme::p().CARD_BG))
        .child(brand(vendor, (tile * 0.6).round()))
}

/// The user's own avatar: a grey tile with a person glyph.
pub fn user_avatar(tile: f32) -> Div {
    div()
        .size(px(tile))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px((tile * theme::p().AVATAR_ROUND).round()))
        .bg(c(theme::p().SEGMENT_BG))
        .child(icon("user", (tile * 0.55).round(), theme::p().MUTED))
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
        .rounded(px(theme::p().R_CONTROL))
        .cursor_pointer()
        .when(active, |d| d.bg(c(theme::p().SEGMENT_BG)))
        .hover(|s| s.bg(c(theme::p().HOVER)))
        .child(icon(name, 16., if active { theme::p().TEXT } else { theme::p().ICON }))
}

/// Small "live" dot (blue / clay) with a soft halo.
pub fn live_dot() -> Div {
    div()
        .size(px(6.))
        .flex_none()
        .rounded_full()
        .bg(c(theme::p().BLUE))
        .shadow(theme::focus_ring())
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

/// The Parley mark: two overlapping rounded squares (two parties at one table).
pub fn parley_mark(size: f32) -> Img {
    img("brands/parley.svg").size(px(size)).flex_none()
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
    button_base(id, kind).pl(px(8.)).child(icon(name, 14., tint)).child(label.into())
}

/// Button shell without content, for a leading brand mark: add the mark, then the label.
pub fn button_base(id: impl Into<ElementId>, kind: BtnKind) -> Stateful<Div> {
    let base = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .h(px(28.))
        .px(px(10.))
        .rounded(px(theme::p().R_CONTROL))
        .text_size(px(theme::p().TEXT_MD))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer();
    match kind {
        BtnKind::Primary => base
            .bg(c(theme::p().INK))
            .text_color(c(theme::p().ON_INK))
            .shadow_xs()
            .hover(|s| s.bg(c(theme::p().INK_HOVER)))
            .active(|s| s.bg(c(theme::p().INK_ACTIVE))),
        BtnKind::Secondary => base
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .text_color(c(theme::p().TEXT))
            .shadow_xs()
            .hover(|s| s.bg(c(theme::p().HOVER)))
            .active(|s| s.bg(c(theme::p().NAV_SELECTED))),
        BtnKind::Danger => base
            .text_color(c(theme::p().RED_TEXT))
            .hover(|s| s.bg(c(theme::p().RED_TINT)))
            .active(|s| s.bg(c(theme::p().RED_LINE))),
        BtnKind::Confirm => base
            .bg(c(theme::p().RED))
            .text_color(c(theme::p().ON_INK))
            .shadow_xs()
            .hover(|s| s.bg(c(theme::p().RED_HOVER)))
            .active(|s| s.bg(c(theme::p().RED_ACTIVE))),
    }
}

/// Same footprint as a button, quiet and inert.
pub fn button_disabled(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(px(28.))
        .px(px(10.))
        .rounded(px(theme::p().R_CONTROL))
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

/// One segment of a segmented control (the caller adds `.on_click`).
pub fn segment(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(9.))
        .h(px(22.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .text_size(px(theme::p().TEXT_SM))
        .cursor_pointer()
        .when(on, |d| d.bg(c(theme::p().BG)).text_color(c(theme::p().TEXT)).font_weight(FontWeight::MEDIUM).shadow(theme::segment_shadow()))
        .when(!on, |d| d.text_color(c(theme::p().MUTED)).hover(|s| s.text_color(c(theme::p().TEXT))))
        .child(label.into())
}

/// Track that holds segments.
pub fn segmented() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .p(px(2.))
        .gap(px(2.))
        .rounded(px(theme::p().R_CONTROL))
        .bg(c(theme::p().SEGMENT_BG))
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
