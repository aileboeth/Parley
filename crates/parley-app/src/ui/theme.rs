//! Two switchable visual systems (Settings → 界面风格), both picked by the user from rendered
//! comparisons:
//! - `Crisp` "清爽工具" (default): Linear / Raycast register, white + cool grey, hairlines,
//!   colour only for state. Contract: `.impeccable/surfaces/crates-parley-app-src-ui.md`.
//! - `Ivory` "米白": anthropic.com register, ivory / oat grounds, ink text and buttons, one clay
//!   accent, serif titles and (optionally) serif AI replies. Mockup: `.impeccable/mocks/chat/ivory.html`.
//!
//! Call sites read the active palette through `p()`; switching re-renders the windows.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{hsla, point, px, rgb, BoxShadow, Hsla, Rgba};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeKind {
    #[default]
    Crisp,
    Ivory,
}

#[allow(non_snake_case)]
pub struct Palette {
    // Surfaces
    pub BG: u32,
    pub SIDEBAR: u32,
    pub SUBTLE: u32,
    pub HOVER: u32,
    pub SELECTED: u32,
    pub NAV_SELECTED: u32,
    pub SEGMENT_BG: u32,
    pub CODE_BG: u32,
    pub CARD_BG: u32,
    pub TAG_BG: u32,
    // Lines
    pub BORDER: u32,
    pub BORDER_SOFT: u32,
    pub BORDER_CONTROL: u32,
    pub BORDER_CHIP: u32,
    pub FOCUS_BORDER: u32,
    // Text
    pub TEXT: u32,
    pub TEXT_2: u32,
    pub MUTED: u32,
    pub FAINT: u32,
    pub DISABLED: u32,
    pub PLACEHOLDER: u32,
    pub ICON: u32,
    // State and actions ("BLUE" is the live / focus accent: blue in Crisp, clay in Ivory)
    pub BLUE: u32,
    pub RED: u32,
    pub RED_TEXT: u32,
    pub RED_HOVER: u32,
    pub RED_ACTIVE: u32,
    pub INK: u32,
    pub INK_HOVER: u32,
    pub INK_ACTIVE: u32,
    pub ON_INK: u32,
    pub SEND: u32,
    pub SEND_HOVER: u32,
    pub SWITCH_OFF: u32,
    pub SWITCH_DISABLED: u32,
    pub KNOB: u32,
    // Callout tints
    pub RED_TINT: u32,
    pub RED_LINE: u32,
    pub RED_INK: u32,
    pub AMBER_TINT: u32,
    pub AMBER_LINE: u32,
    pub AMBER_INK: u32,
    pub GREEN_TINT: u32,
    pub GREEN_LINE: u32,
    pub GREEN_INK: u32,
    pub BLUE_TINT: u32,
    pub BLUE_INK: u32,
    // User chat bubble (WeChat-inspired right-aligned accent)
    pub USER_BUBBLE_BG: u32,
    pub USER_BUBBLE_BORDER: u32,
    pub USER_BUBBLE_TEXT: u32,
    // Diff
    pub DIFF_ADD_BG: u32,
    pub DIFF_ADD_FG: u32,
    pub DIFF_DEL_BG: u32,
    pub DIFF_DEL_FG: u32,
    pub DIFF_HUNK_BG: u32,
    /// RGB used for shadows and scrims (alpha applied by `shade`).
    pub SHADOW_RGB: u32,
    // Faces (DirectWrite falls back to Microsoft YaHei UI for CJK under Segoe UI)
    pub FONT_UI: &'static str,
    pub FONT_MONO: &'static str,
    /// Room titles, dialog titles, Markdown headings.
    pub FONT_DISPLAY: &'static str,
    pub TITLE_SIZE: f32,
    // Type scale (px)
    pub TEXT_XS: f32,
    pub TEXT_SM: f32,
    pub TEXT_MD: f32,
    pub TEXT_LG: f32,
    // Shape
    pub R_CONTROL: f32,
    pub R_CARD: f32,
    pub R_COMPOSER: f32,
    /// Avatar corner radius as a share of its size (0.5 = circle).
    pub AVATAR_ROUND: f32,
    /// Repository swatches, picked by name hash.
    pub SWATCHES: [u32; 6],
    /// Asset folder of the circular status glyphs.
    pub GLYPHS: &'static str,
}

pub static CRISP: Palette = Palette {
    BG: 0xFFFFFF,
    SIDEBAR: 0xF8F8F9,
    SUBTLE: 0xFAFAFB,
    HOVER: 0xF4F4F6,
    SELECTED: 0xF1F2F4,
    NAV_SELECTED: 0xEBEBEE,
    SEGMENT_BG: 0xF0F0F2,
    CODE_BG: 0xF3F3F5,
    CARD_BG: 0xFFFFFF,
    TAG_BG: 0xEDEDF0,
    BORDER: 0xEDEDF0,
    BORDER_SOFT: 0xF3F3F5,
    BORDER_CONTROL: 0xE3E3E7,
    BORDER_CHIP: 0xEBEBEF,
    FOCUS_BORDER: 0xB9CBEF,
    TEXT: 0x1C1D21,
    TEXT_2: 0x3C3F45,
    MUTED: 0x6B6F76,
    FAINT: 0x8A8F98,
    DISABLED: 0xA3A6AD,
    PLACEHOLDER: 0x767A81,
    ICON: 0x7C8088,
    BLUE: 0x2D6BE0,
    RED: 0xD93025,
    RED_TEXT: 0xC93A2F,
    RED_HOVER: 0xC22A1F,
    RED_ACTIVE: 0xA8241A,
    INK: 0x1C1D21,
    INK_HOVER: 0x2E3036,
    INK_ACTIVE: 0x000000,
    ON_INK: 0xFFFFFF,
    SEND: 0x1C1D21,
    SEND_HOVER: 0x2E3036,
    SWITCH_OFF: 0xD5D6DB,
    SWITCH_DISABLED: 0xECECEF,
    KNOB: 0xFFFFFF,
    RED_TINT: 0xFEF3F2,
    RED_LINE: 0xF7D4CF,
    RED_INK: 0xB42318,
    AMBER_TINT: 0xFFFAEB,
    AMBER_LINE: 0xF5DFA6,
    AMBER_INK: 0x93370D,
    GREEN_TINT: 0xEFF8F2,
    GREEN_LINE: 0xC9E9D4,
    GREEN_INK: 0x18703D,
    BLUE_TINT: 0xEFF4FE,
    BLUE_INK: 0x1F55C0,
    USER_BUBBLE_BG: 0xD9F4CA,
    USER_BUBBLE_BORDER: 0xBEE4AA,
    USER_BUBBLE_TEXT: 0x163314,
    DIFF_ADD_BG: 0xE9F6EE,
    DIFF_ADD_FG: 0x1A6B3C,
    DIFF_DEL_BG: 0xFDEDEB,
    DIFF_DEL_FG: 0xA3261B,
    DIFF_HUNK_BG: 0xF6F7F9,
    SHADOW_RGB: 0x10182A,
    FONT_UI: "Segoe UI",
    FONT_MONO: "Cascadia Mono",
    FONT_DISPLAY: "Segoe UI",
    TITLE_SIZE: 14.0,
    TEXT_XS: 11.5,
    TEXT_SM: 12.0,
    TEXT_MD: 13.0,
    TEXT_LG: 14.0,
    R_CONTROL: 6.0,
    R_CARD: 8.0,
    R_COMPOSER: 8.0,
    AVATAR_ROUND: 0.28,
    SWATCHES: [0x2D6BE0, 0xD97757, 0x1F8A4C, 0x8E6CC9, 0xC58A10, 0x3B9AA8],
    GLYPHS: "status",
};

pub static IVORY: Palette = Palette {
    BG: 0xFAF9F5,
    SIDEBAR: 0xF3F1EA,
    SUBTLE: 0xF5F3EC,
    HOVER: 0xEDEBE3,
    SELECTED: 0xEDEAE0,
    NAV_SELECTED: 0xE8E5DA,
    SEGMENT_BG: 0xEDEAE0,
    CODE_BG: 0xEDEAE0,
    CARD_BG: 0xFFFFFF,
    TAG_BG: 0xE8E5DA,
    BORDER: 0xE8E6DC,
    BORDER_SOFT: 0xEEEBE2,
    BORDER_CONTROL: 0xDDDACF,
    BORDER_CHIP: 0xE3E0D5,
    FOCUS_BORDER: 0xDCC3B5,
    TEXT: 0x141413,
    TEXT_2: 0x3D3D3A,
    MUTED: 0x6B6A64,
    FAINT: 0x87867F,
    DISABLED: 0xACA99F,
    PLACEHOLDER: 0x7F7D76,
    ICON: 0x7D7B74,
    BLUE: 0xC6613F,
    RED: 0xB5473A,
    RED_TEXT: 0xA8402F,
    RED_HOVER: 0x9E3D31,
    RED_ACTIVE: 0x87342A,
    INK: 0x141413,
    INK_HOVER: 0x2B2B29,
    INK_ACTIVE: 0x000000,
    ON_INK: 0xFAF9F5,
    SEND: 0xC6613F,
    SEND_HOVER: 0xB35535,
    SWITCH_OFF: 0xD6D3C8,
    SWITCH_DISABLED: 0xE8E5DA,
    KNOB: 0xFFFFFF,
    RED_TINT: 0xF8EAE6,
    RED_LINE: 0xEBCBC2,
    RED_INK: 0xA2402F,
    AMBER_TINT: 0xF6EBDD,
    AMBER_LINE: 0xE8D3B6,
    AMBER_INK: 0x8A5A2B,
    GREEN_TINT: 0xEEF2E6,
    GREEN_LINE: 0xD3DEC2,
    GREEN_INK: 0x4D6A2E,
    BLUE_TINT: 0xF6E9E2,
    BLUE_INK: 0xA9502E,
    USER_BUBBLE_BG: 0xE2EDD4,
    USER_BUBBLE_BORDER: 0xC8DAB4,
    USER_BUBBLE_TEXT: 0x1B2B14,
    DIFF_ADD_BG: 0xEEF2E6,
    DIFF_ADD_FG: 0x4D6A2E,
    DIFF_DEL_BG: 0xF8E9E4,
    DIFF_DEL_FG: 0xA2402F,
    DIFF_HUNK_BG: 0xF3F1EA,
    SHADOW_RGB: 0x141413,
    FONT_UI: "Segoe UI",
    FONT_MONO: "Cascadia Mono",
    FONT_DISPLAY: "Noto Serif SC",
    TITLE_SIZE: 17.0,
    TEXT_XS: 11.5,
    TEXT_SM: 12.0,
    TEXT_MD: 13.0,
    TEXT_LG: 14.0,
    R_CONTROL: 8.0,
    R_CARD: 10.0,
    R_COMPOSER: 14.0,
    AVATAR_ROUND: 0.5,
    SWATCHES: [0x6A9BCC, 0xD97757, 0x788C5D, 0xC46686, 0xB8843E, 0x8E8BB8],
    GLYPHS: "status-warm",
};

static IVORY_ON: AtomicBool = AtomicBool::new(false);
static SERIF_AI: AtomicBool = AtomicBool::new(true);

/// Choose the look; the caller re-renders the windows.
pub fn set(kind: ThemeKind, serif_ai: bool) {
    IVORY_ON.store(kind == ThemeKind::Ivory, Ordering::Relaxed);
    SERIF_AI.store(serif_ai, Ordering::Relaxed);
}

pub fn kind() -> ThemeKind {
    if IVORY_ON.load(Ordering::Relaxed) {
        ThemeKind::Ivory
    } else {
        ThemeKind::Crisp
    }
}

/// The active palette.
pub fn p() -> &'static Palette {
    if IVORY_ON.load(Ordering::Relaxed) {
        &IVORY
    } else {
        &CRISP
    }
}

/// Face, size and line height of an AI reply's body text (serif in Ivory when enabled).
pub fn ai_body() -> (&'static str, f32, f32) {
    if IVORY_ON.load(Ordering::Relaxed) && SERIF_AI.load(Ordering::Relaxed) {
        ("Noto Serif SC", 15.0, 26.0)
    } else {
        (p().FONT_UI, 14.0, 23.0)
    }
}

pub fn c(hex: u32) -> Rgba {
    rgb(hex)
}

/// Shadow / scrim colour of the active palette at `alpha`.
pub fn shade(alpha: f32) -> Hsla {
    Hsla::from(rgb(p().SHADOW_RGB)).opacity(alpha)
}

pub fn swatch(name: &str) -> u32 {
    let h = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    let s = &p().SWATCHES;
    s[(h as usize) % s.len()]
}

/// Focus ring for inputs: a 3px soft halo in the accent colour.
pub fn focus_ring() -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: Hsla::from(rgb(p().BLUE)).opacity(0.16),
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
