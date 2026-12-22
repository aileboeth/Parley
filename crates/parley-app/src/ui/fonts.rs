//! The five typefaces of Settings → 字体. They travel inside the exe, packed by
//! `tools/pack-fonts.ps1`; only the chosen one is unpacked and loaded.

use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use anyhow::Result;
use gpui::{App, FontFallbacks, Styled};
use serde::{Deserialize, Serialize};

use super::i18n::Lang;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FontKind {
    #[default]
    MiSans,
    Sans,
    WenKai,
    Serif,
    XiHei,
}

/// GPUI looks up fallback families among the installed fonts only, so Inter can lead just where
/// Windows has this one; elsewhere our own copy sets the Latin letters as well.
const NOTO: &str = "Noto Sans SC";
static NOTO_INSTALLED: OnceLock<bool> = OnceLock::new();
static KIND: AtomicU8 = AtomicU8::new(0);

pub const LICENSES: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/fonts/LICENSES.txt"));

#[derive(Clone, Copy)]
struct Packed {
    name: &'static str,
    data: &'static [u8],
}

macro_rules! packed {
    ($id:ident, $file:literal) => {
        static $id: Packed = Packed {
            name: $file,
            data: include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/fonts/", $file, ".lz")),
        };
    };
}
packed!(INTER, "Inter");
packed!(NOTO_SANS, "NotoSansSC");
/// Empty in builds from the public sources, which cannot include the file.
static MISANS: Packed = Packed { name: "MiSans", data: include_bytes!(concat!(env!("OUT_DIR"), "/MiSans.lz")) };
packed!(WENKAI, "LXGWWenKai");
packed!(NOTO_SERIF, "NotoSerifSC");
packed!(XIHEI, "LXGWNeoXiHei");

impl FontKind {
    const ALL: [FontKind; 5] =
        [FontKind::MiSans, FontKind::Sans, FontKind::WenKai, FontKind::Serif, FontKind::XiHei];

    /// The ones this build includes.
    pub fn choices() -> impl Iterator<Item = FontKind> {
        Self::ALL.into_iter().filter(|k| *k != FontKind::MiSans || !MISANS.data.is_empty())
    }

    pub fn name(self, l: Lang) -> &'static str {
        match self {
            FontKind::MiSans => "MiSans",
            FontKind::Sans => l.t("思源黑体", "Noto Sans"),
            FontKind::WenKai => l.t("霞鹜文楷", "WenKai"),
            FontKind::Serif => l.t("思源宋体", "Noto Serif"),
            FontKind::XiHei => l.t("新晰黑", "Neo XiHei"),
        }
    }

    /// The MiSans licence asks for the notice in its line.
    pub fn about(self, l: Lang) -> &'static str {
        match self {
            FontKind::MiSans => l.t(
                "笔画饱满，中英文是一套。本软件使用了 MiSans 字体，由小米提供。",
                "Full strokes, one design for Chinese and Latin. This software uses the MiSans font by Xiaomi.",
            ),
            FontKind::Sans => l.t("干净端正。", "Clean and even."),
            FontKind::WenKai => l.t("像手写，读起来温和。", "Handwritten feel, gentle to read."),
            FontKind::Serif => l.t(
                "回复和标题用宋体，按钮和列表用黑体。",
                "Serif for replies and titles, sans for buttons and lists.",
            ),
            FontKind::XiHei => l.t("笔画清爽，字形宽松。", "Light strokes and open shapes."),
        }
    }

    fn files(self, noto_installed: bool) -> Vec<&'static Packed> {
        let sans = if noto_installed { &INTER } else { &NOTO_SANS };
        match self {
            FontKind::MiSans => vec![&MISANS],
            FontKind::Sans => vec![sans],
            FontKind::WenKai => vec![&WENKAI],
            FontKind::Serif => vec![sans, &NOTO_SERIF],
            FontKind::XiHei => vec![&XIHEI],
        }
    }
}

fn noto_installed() -> bool {
    NOTO_INSTALLED.get().copied().unwrap_or(false)
}

/// Load what `kind` needs and use it from the next frame on. The caller re-renders the windows.
pub fn set(kind: FontKind, cx: &App) {
    let kind = FontKind::choices().find(|k| *k == kind).unwrap_or(FontKind::Sans);
    thread_local! {
        static LOADED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }
    // Asked before any of ours is added, or our own copy would count as installed.
    let installed =
        *NOTO_INSTALLED.get_or_init(|| cx.text_system().all_font_names().iter().any(|n| n == NOTO));
    let loaded = LOADED.with(|loaded| -> Result<()> {
        let mut loaded = loaded.borrow_mut();
        for file in kind.files(installed) {
            if !loaded.contains(&file.name) {
                cx.text_system().add_fonts(vec![Cow::Owned(unpack(file.data)?)])?;
                loaded.push(file.name);
            }
        }
        Ok(())
    });
    if let Err(e) = loaded {
        // Unknown families fall back to the system font, so the app stays readable.
        tracing::warn!("Could not load the font {kind:?}: {e}");
    }
    let ix = FontKind::ALL.iter().position(|k| *k == kind).unwrap_or(0);
    KIND.store(ix as u8, Ordering::Relaxed);
}

pub fn kind() -> FontKind {
    FontKind::ALL[KIND.load(Ordering::Relaxed) as usize % FontKind::ALL.len()]
}

/// Buttons, lists, the user's own messages.
pub fn ui() -> &'static str {
    match kind() {
        FontKind::MiSans => "MiSans VF",
        FontKind::Sans | FontKind::Serif if noto_installed() => "Inter",
        FontKind::Sans | FontKind::Serif => NOTO,
        FontKind::WenKai => "LXGW WenKai",
        FontKind::XiHei => "LXGW Neo XiHei",
    }
}

/// Room and dialog titles, Markdown headings.
pub fn display() -> &'static str {
    if kind() == FontKind::Serif {
        "Noto Serif SC"
    } else {
        ui()
    }
}

pub fn title_size() -> f32 {
    if matches!(kind(), FontKind::Serif | FontKind::WenKai) {
        15.5
    } else {
        14.5
    }
}

/// Face, size and line height of an AI reply.
pub fn ai_body() -> (&'static str, f32, f32) {
    match kind() {
        FontKind::WenKai => (ui(), 15.5, 27.),
        FontKind::Serif => (display(), 15., 27.),
        _ => (ui(), 14.5, 26.),
    }
}

/// Set the UI face on a window's root element.
pub fn face<E: Styled>(mut el: E) -> E {
    if noto_installed() {
        el.style().text.font_fallbacks = Some(FontFallbacks::from_fonts(vec![NOTO.to_string()]));
    }
    el.font_family(ui())
}

#[cfg(windows)]
fn unpack(packed: &[u8]) -> Result<Vec<u8>> {
    use windows::Win32::Storage::Compression::{
        CloseDecompressor, CreateDecompressor, Decompress, COMPRESS_ALGORITHM_LZMS, DECOMPRESSOR_HANDLE,
    };
    let mut handle = DECOMPRESSOR_HANDLE::default();
    let src = Some(packed.as_ptr().cast());
    let mut len = 0usize;
    // SAFETY: both buffers outlive the calls and are passed with their real lengths.
    unsafe {
        CreateDecompressor(COMPRESS_ALGORITHM_LZMS, None, &mut handle)?;
        // Without an output buffer this fails, but reports the size it needs.
        let _ = Decompress(handle, src, packed.len(), None, 0, Some(&mut len));
        let mut out = vec![0u8; len];
        let done = Decompress(handle, src, packed.len(), Some(out.as_mut_ptr().cast()), len, Some(&mut len));
        let _ = CloseDecompressor(handle);
        done?;
        Ok(out)
    }
}

#[cfg(not(windows))]
fn unpack(_: &[u8]) -> Result<Vec<u8>> {
    anyhow::bail!("packed fonts need Windows")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn every_packed_font_unpacks_to_a_truetype_file() {
        for file in FontKind::choices().flat_map(|k| [k.files(true), k.files(false)].concat()) {
            let font = unpack(file.data).unwrap();
            assert_eq!(font[..4], [0, 1, 0, 0], "{}", file.name);
            assert!(font.len() > file.data.len(), "{}", file.name);
        }
    }
}
