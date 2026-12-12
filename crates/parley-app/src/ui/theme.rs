//! "清爽工具" visual system (Linear / Raycast register), chosen by the user from rendered
//! comparisons. Direction contract: `.impeccable/surfaces/crates-parley-app-src-ui.md`.
//! Colour carries state only (small glyphs and their words); structure is hairlines and space.

use gpui::{hsla, point, px, rgb, BoxShadow, Hsla, Rgba};

// Surfaces
pub const BG: u32 = 0xFFFFFF; // content
pub const SIDEBAR: u32 = 0xF8F8F9;
pub const SUBTLE: u32 = 0xFAFAFB; // chips, note cards
pub const HOVER: u32 = 0xF4F4F6;
pub const SELECTED: u32 = 0xF1F2F4; // selected list row
pub const NAV_SELECTED: u32 = 0xEBEBEE; // selected sidebar item
pub const SEGMENT_BG: u32 = 0xF0F0F2; // segmented control track, code chips
pub const CODE_BG: u32 = 0xF3F3F5;

// Lines
pub const BORDER: u32 = 0xEDEDF0; // hairline separators
pub const BORDER_SOFT: u32 = 0xF3F3F5; // log row separators
pub const BORDER_CONTROL: u32 = 0xE3E3E7; // buttons, inputs
pub const BORDER_CHIP: u32 = 0xEBEBEF;

// Text (contrast on white: TEXT 16:1, TEXT_2 10:1, MUTED 5.1:1, FAINT 3.4:1 for counts only)
pub const TEXT: u32 = 0x1C1D21;
pub const TEXT_2: u32 = 0x3C3F45;
pub const MUTED: u32 = 0x6B6F76;
pub const FAINT: u32 = 0x8A8F98;
pub const DISABLED: u32 = 0xA3A6AD;
pub const PLACEHOLDER: u32 = 0x767A81; // 4.6:1 on white
pub const ICON: u32 = 0x7C8088;

// State colours (glyphs, words, callouts)
pub const BLUE: u32 = 0x2D6BE0; // running, links, focus
pub const AMBER: u32 = 0xD97706; // needs you
pub const RED: u32 = 0xD93025; // blocked, failed
pub const RED_TEXT: u32 = 0xC93A2F; // destructive actions
pub const INK: u32 = 0x1C1D21; // primary button, merged (green lives in the ok glyph and GREEN_*)

// Callout tints
pub const RED_TINT: u32 = 0xFEF3F2;
pub const RED_LINE: u32 = 0xF7D4CF;
pub const RED_INK: u32 = 0xB42318;
pub const AMBER_TINT: u32 = 0xFFFAEB;
pub const AMBER_LINE: u32 = 0xF5DFA6;
pub const AMBER_INK: u32 = 0x93370D;
pub const GREEN_TINT: u32 = 0xEFF8F2;
pub const GREEN_LINE: u32 = 0xC9E9D4;
pub const GREEN_INK: u32 = 0x18703D;
pub const BLUE_TINT: u32 = 0xEFF4FE;
pub const BLUE_INK: u32 = 0x1F55C0;

// Diff
pub const DIFF_ADD_BG: u32 = 0xE9F6EE;
pub const DIFF_ADD_FG: u32 = 0x1A6B3C;
pub const DIFF_DEL_BG: u32 = 0xFDEDEB;
pub const DIFF_DEL_FG: u32 = 0xA3261B;
pub const DIFF_HUNK_BG: u32 = 0xF6F7F9;

// Faces (Windows system fonts; DirectWrite falls back to Microsoft YaHei UI for CJK)
pub const FONT_UI: &str = "Segoe UI";
pub const FONT_MONO: &str = "Cascadia Mono";

// Type scale (px)
pub const TEXT_XS: f32 = 11.5;
pub const TEXT_SM: f32 = 12.0;
pub const TEXT_MD: f32 = 13.0;
pub const TEXT_LG: f32 = 14.0;
pub const TEXT_TITLE: f32 = 20.0;

// Radii
pub const R_CONTROL: f32 = 6.0;
pub const R_CARD: f32 = 8.0;

/// Repository swatch colours, picked by name hash (calm, distinct).
pub const SWATCHES: [u32; 6] = [0x2D6BE0, 0xD97757, 0x1F8A4C, 0x8E6CC9, 0xC58A10, 0x3B9AA8];

pub fn c(hex: u32) -> Rgba {
    rgb(hex)
}

pub fn swatch(name: &str) -> u32 {
    let h = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    SWATCHES[(h as usize) % SWATCHES.len()]
}

/// Focus ring for inputs: a 3px soft blue halo.
pub fn focus_ring() -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: Hsla::from(rgb(BLUE)).opacity(0.16),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(3.),
        inset: false,
    }]
}

/// Soft lift for the selected segment in a segmented control.
pub fn segment_shadow() -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: hsla(220. / 360., 0.3, 0.1, 0.08),
        offset: point(px(0.), px(1.)),
        blur_radius: px(2.),
        spread_radius: px(0.),
        inset: false,
    }]
}
