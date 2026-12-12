//! Shared primitives for the "清爽工具" look: icons, brand marks, status glyphs, buttons,
//! chips, segmented controls, check boxes and callouts.

use gpui::{div, img, prelude::*, px, svg, Div, ElementId, FontWeight, Img, SharedString, Stateful, Svg};
use parley_core::Vendor;

use super::theme::{self, c};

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
    img(SharedString::from(format!("status/{name}.svg"))).size(px(size)).flex_none()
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
        BtnKind::Primary | BtnKind::Confirm => 0xFFFFFF,
        BtnKind::Secondary => theme::ICON,
        BtnKind::Danger => theme::RED_TEXT,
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
        .rounded(px(theme::R_CONTROL))
        .text_size(px(theme::TEXT_MD))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer();
    match kind {
        BtnKind::Primary => base
            .bg(c(theme::INK))
            .text_color(c(0xFFFFFF))
            .shadow_xs()
            .hover(|s| s.bg(c(0x2E3036)))
            .active(|s| s.bg(c(0x000000))),
        BtnKind::Secondary => base
            .bg(c(theme::BG))
            .border_1()
            .border_color(c(theme::BORDER_CONTROL))
            .text_color(c(theme::TEXT))
            .shadow_xs()
            .hover(|s| s.bg(c(theme::HOVER)))
            .active(|s| s.bg(c(theme::NAV_SELECTED))),
        BtnKind::Danger => base
            .text_color(c(theme::RED_TEXT))
            .hover(|s| s.bg(c(theme::RED_TINT)))
            .active(|s| s.bg(c(theme::RED_LINE))),
        BtnKind::Confirm => base
            .bg(c(theme::RED))
            .text_color(c(0xFFFFFF))
            .shadow_xs()
            .hover(|s| s.bg(c(0xC22A1F)))
            .active(|s| s.bg(c(0xA8241A))),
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
        .rounded(px(theme::R_CONTROL))
        .bg(c(theme::SUBTLE))
        .border_1()
        .border_color(c(theme::BORDER))
        .text_color(c(theme::DISABLED))
        .text_size(px(theme::TEXT_MD))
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
        .rounded(px(theme::R_CONTROL))
        .border_1()
        .border_color(c(theme::BORDER_CHIP))
        .bg(c(theme::SUBTLE))
        .text_size(px(theme::TEXT_SM))
        .text_color(c(theme::TEXT_2))
        .whitespace_nowrap()
}

/// Inline code chip for ids, paths and commands.
pub fn code(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .rounded(px(4.))
        .bg(c(theme::CODE_BG))
        .font_family(theme::FONT_MONO)
        .text_size(px(theme::TEXT_SM))
        .text_color(c(theme::TEXT_2))
        .child(text.into())
}

/// Small muted label above a field.
pub fn field_label(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(theme::TEXT_SM))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(theme::MUTED))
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
        .text_size(px(theme::TEXT_SM))
        .cursor_pointer()
        .when(on, |d| d.bg(c(theme::BG)).text_color(c(theme::TEXT)).font_weight(FontWeight::MEDIUM).shadow(theme::segment_shadow()))
        .when(!on, |d| d.text_color(c(theme::MUTED)).hover(|s| s.text_color(c(theme::TEXT))))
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
        .rounded(px(theme::R_CONTROL))
        .bg(c(theme::SEGMENT_BG))
}

pub fn check_box(id: impl Into<ElementId>, checked: bool, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .text_size(px(theme::TEXT_MD))
        .child(
            div()
                .size(px(16.))
                .flex_none()
                .rounded(px(4.))
                .border_1()
                .border_color(c(if checked { theme::INK } else { theme::BORDER_CONTROL }))
                .bg(c(if checked { theme::INK } else { theme::BG }))
                .flex()
                .items_center()
                .justify_center()
                .when(checked, |d| d.child(icon("check", 12., 0xFFFFFF))),
        )
        .child(label.into())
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
        Tone::Danger => (theme::RED_TINT, theme::RED_LINE, theme::RED_INK, "alert"),
        Tone::Warn => (theme::AMBER_TINT, theme::AMBER_LINE, theme::AMBER_INK, "alert"),
        Tone::Success => (theme::GREEN_TINT, theme::GREEN_LINE, theme::GREEN_INK, "check"),
        Tone::Neutral => (theme::SUBTLE, theme::BORDER_CHIP, theme::TEXT_2, "eye"),
    };
    div()
        .flex()
        .items_start()
        .gap(px(10.))
        .px(px(12.))
        .py(px(9.))
        .rounded(px(theme::R_CARD))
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
        .border_color(c(theme::BORDER_CONTROL))
        .text_size(px(theme::TEXT_XS))
        .text_color(c(theme::FAINT))
        .child(text)
}

/// A flexible text cell that is allowed to shrink and wrap inside a flex row.
pub fn grow() -> Div {
    div().flex_1().min_w(px(0.))
}
