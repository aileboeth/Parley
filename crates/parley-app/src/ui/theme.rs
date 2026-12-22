//! Two switchable looks (Settings → 界面风格) with one structure: a flat page, no tinted panels,
//! no shadows on it, hierarchy from type size, weight and white space.
//! - `Crisp` "素白": white page, ink text, neutral greys (default).
//! - `Ivory` "米白": ivory page, clay accent.
//!
//! Call sites read the active palette through `p()`; switching re-renders the windows.

use std::sync::atomic::{AtomicU8, Ordering};

use gpui::{point, px, rgb, BoxShadow, Hsla, Rgba};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeKind {
    #[default]
    Crisp,
    Ivory,
}

impl ThemeKind {
    pub const ALL: [ThemeKind; 2] = [ThemeKind::Crisp, ThemeKind::Ivory];

    pub fn next(self) -> Self {
        let ix = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(ix + 1) % Self::ALL.len()]
    }

    pub fn palette(self) -> &'static Palette {
        match self {
            ThemeKind::Crisp => &CRISP,
            ThemeKind::Ivory => &IVORY,
        }
    }
}

#[allow(non_snake_case)]
pub struct Palette {
    // Surfaces
    pub BG: u32,
    pub SIDEBAR: u32,
    pub TIP_BG: u32,
    pub SUBTLE: u32,
    pub HOVER: u32,
    pub SELECTED: u32,
    /// Ground of the chosen entry in a row of choices; its text is BLUE_INK.
    pub PICKED: u32,
    pub SEGMENT_BG: u32,
    pub CODE_BG: u32,
    pub CARD_BG: u32,
    /// A member's chat bubble, and inline code on it (the user's own bubble is INK).
    pub BUBBLE: u32,
    pub BUBBLE_CODE: u32,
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
    pub INK: u32,
    pub INK_HOVER: u32,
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
    // Diff
    pub DIFF_ADD_BG: u32,
    pub DIFF_ADD_FG: u32,
    pub DIFF_DEL_BG: u32,
    pub DIFF_DEL_FG: u32,
    pub DIFF_HUNK_BG: u32,
    /// RGB used for shadows and scrims (alpha applied by `shade`).
    pub SHADOW_RGB: u32,
    // Code face; the others are the user's choice, see `fonts`
    pub FONT_MONO: &'static str,
    // Type scale (px)
    pub TEXT_XS: f32,
    pub TEXT_SM: f32,
    pub TEXT_MD: f32,
    pub TEXT_LG: f32,
    // Shape
    pub R_CONTROL: f32,
    pub R_CARD: f32,
    pub R_COMPOSER: f32,
    /// Repository swatches, picked by name hash.
    pub SWATCHES: [u32; 6],
    /// Asset folder of the circular status glyphs.
    pub GLYPHS: &'static str,
}

pub static CRISP: Palette = Palette {
    BG: 0xFFFFFF,
    SIDEBAR: 0xFFFFFF,
    TIP_BG: 0x2A2A28,
    SUBTLE: 0xFAFAF9,
    HOVER: 0xF5F5F3,
    SELECTED: 0xF0F0ED,
    PICKED: 0xE6EEFD,
    SEGMENT_BG: 0xF1F1EE,
    CODE_BG: 0xF5F4F2,
    CARD_BG: 0xFFFFFF,
    BUBBLE: 0xF4F3F0,
    BUBBLE_CODE: 0xE6E4DE,
    BORDER: 0xE9E9E6,
    BORDER_SOFT: 0xF0F0ED,
    BORDER_CONTROL: 0xDDDDD9,
    BORDER_CHIP: 0xE6E6E2,
    FOCUS_BORDER: 0xA9A9A3,
    TEXT: 0x1B1B1A,
    TEXT_2: 0x3F3F3D,
    MUTED: 0x6C6B67,
    FAINT: 0x8E8D88,
    DISABLED: 0xB4B3AE,
    PLACEHOLDER: 0x85847F,
    ICON: 0x767570,
    BLUE: 0x2D6BE0,
    RED: 0xD93025,
    RED_TEXT: 0xC93A2F,
    RED_HOVER: 0xC22A1F,
    INK: 0x1B1B1A,
    INK_HOVER: 0x363634,
    ON_INK: 0xFFFFFF,
    SEND: 0x1B1B1A,
    SEND_HOVER: 0x363634,
    SWITCH_OFF: 0xD4D4CF,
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
    DIFF_ADD_BG: 0xE9F6EE,
    DIFF_ADD_FG: 0x1A6B3C,
    DIFF_DEL_BG: 0xFDEDEB,
    DIFF_DEL_FG: 0xA3261B,
    DIFF_HUNK_BG: 0xF6F7F9,
    SHADOW_RGB: 0x1B1B1A,
    FONT_MONO: "Cascadia Mono",
    TEXT_XS: 12.0,
    TEXT_SM: 12.5,
    TEXT_MD: 13.5,
    TEXT_LG: 15.0,
    R_CONTROL: 7.0,
    R_CARD: 8.0,
    R_COMPOSER: 10.0,
    SWATCHES: [0x2D6BE0, 0xD97757, 0x1F8A4C, 0x8E6CC9, 0xC58A10, 0x3B9AA8],
    GLYPHS: "status",
};

pub static IVORY: Palette = Palette {
    BG: 0xFAF9F5,
    SIDEBAR: 0xFAF9F5,
    TIP_BG: 0x141413,
    SUBTLE: 0xF5F3EC,
    HOVER: 0xEDEBE3,
    SELECTED: 0xEDEAE0,
    PICKED: 0xF6E6DE,
    SEGMENT_BG: 0xEDEAE0,
    CODE_BG: 0xEDEAE0,
    CARD_BG: 0xFFFFFF,
    BUBBLE: 0xEFECE2,
    BUBBLE_CODE: 0xE0DCCE,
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
    INK: 0x141413,
    INK_HOVER: 0x2B2B29,
    ON_INK: 0xFAF9F5,
    SEND: 0x141413,
    SEND_HOVER: 0x2B2B29,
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
    DIFF_ADD_BG: 0xEEF2E6,
    DIFF_ADD_FG: 0x4D6A2E,
    DIFF_DEL_BG: 0xF8E9E4,
    DIFF_DEL_FG: 0xA2402F,
    DIFF_HUNK_BG: 0xF3F1EA,
    SHADOW_RGB: 0x141413,
    FONT_MONO: "Cascadia Mono",
    TEXT_XS: 12.0,
    TEXT_SM: 12.5,
    TEXT_MD: 13.5,
    TEXT_LG: 15.0,
    R_CONTROL: 8.0,
    R_CARD: 8.0,
    R_COMPOSER: 10.0,
    SWATCHES: [0x6A9BCC, 0xD97757, 0x788C5D, 0xC46686, 0xB8843E, 0x8E8BB8],
    GLYPHS: "status-warm",
};

static KIND: AtomicU8 = AtomicU8::new(0);

/// Choose the look; the caller re-renders the windows.
pub fn set(kind: ThemeKind) {
    let ix = ThemeKind::ALL.iter().position(|k| *k == kind).unwrap_or(0);
    KIND.store(ix as u8, Ordering::Relaxed);
}

pub fn kind() -> ThemeKind {
    ThemeKind::ALL[KIND.load(Ordering::Relaxed) as usize % ThemeKind::ALL.len()]
}

/// The active palette.
pub fn p() -> &'static Palette {
    kind().palette()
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

/// Barely-there lift for the home composer, the one raised thing on that page.
pub fn soft_shadow() -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: shade(0.06),
        offset: point(px(0.), px(6.)),
        blur_radius: px(24.),
        spread_radius: px(0.),
        inset: false,
    }]
}
