//! Embedded ConPTY terminal. The engine keeps the screen (`vt100`); this view paints its
//! snapshots on a cell grid and sends keystrokes back. Printable text arrives through the
//! platform input handler (so Chinese IMEs work); keys with control meaning are encoded here.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;

use gpui::{
    canvas, div, fill, font, point, prelude::*, px, size, App, Bounds, ClipboardItem, Context,
    CursorStyle, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, Font, FontStyle, FontWeight, Hsla, KeyDownEvent, Keystroke, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollEvent,
    ScrollHandle, ShapedLine, SharedString, Subscription, Task, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window,
};
use parley_core::{
    runners::claude_pty::ClaudePtySnapshot, ParleyConfig, TermColor, TerminalEvent,
    TerminalScreenSnapshot, TerminalSpawnRequest, Vendor,
};

use super::components::{brand, button, button_icon, icon, tip, BtnKind};
use super::format;
use super::i18n::Lang;
use super::theme::{self, c};
use crate::host::ParleyHost;

const FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 18.0;
const PAD: f32 = 10.0;

// Light-ground ANSI palette: every foreground stays readable on the white panel.
const ANSI_FG: [u32; 16] = [
    0x141515, 0xC8261B, 0x1A7546, 0x8A6100, 0x1F4FB5, 0x8E3AA3, 0x0F7480, 0x666A68,
    0x4A4E4C, 0xD93A26, 0x23904F, 0xA06E00, 0x2F6BF0, 0xA94DC1, 0x1593A0, 0x3D403F,
];
const ANSI_BG: [u32; 16] = [
    0x141515, 0xFBD9D5, 0xD5EEDD, 0xFFEDB3, 0xD6E3FA, 0xF0DCF5, 0xD3EEF0, 0xE9EBE7,
    0x5A5E5C, 0xF7C4BD, 0xBFE5CC, 0xFFE07A, 0xBDD1FB, 0xE4C6EE, 0xBCE5E8, 0xF5F6F3,
];

type Cell = (u16, u16);

#[derive(Clone, Copy, Default)]
struct Grid {
    origin: Point<Pixels>,
    cell_w: Pixels,
    line_h: Pixels,
    cols: u16,
    rows: u16,
}

pub struct TerminalView {
    session_id: String,
    label: SharedString,
    request: TerminalSpawnRequest,
    focus_handle: FocusHandle,
    scrollback: usize,
    scrollback_len: usize,
    exited: Option<Option<i32>>,
    grid: Grid,
    applied: (u16, u16),
    anchor: Option<Cell>,
    head: Option<Cell>,
    selecting: bool,
    marked: String,
    cursor_bounds: Option<Bounds<Pixels>>,
}

impl EventEmitter<TerminalCloseRequested> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    fn new(cx: &mut Context<Self>, session_id: String, label: SharedString, request: TerminalSpawnRequest) -> Self {
        Self {
            session_id,
            label,
            request,
            focus_handle: cx.focus_handle(),
            scrollback: 0,
            scrollback_len: 0,
            exited: None,
            grid: Grid::default(),
            applied: (0, 0),
            anchor: None,
            head: None,
            selecting: false,
            marked: String::new(),
            cursor_bounds: None,
        }
    }

    fn write(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if self.exited.is_some() {
            return;
        }
        let terms = cx.global::<ParleyHost>().terminals().clone();
        let _ = terms.write(&self.session_id, bytes);
        self.scrollback = 0;
        self.anchor = None;
        self.head = None;
        cx.notify();
    }

    fn selection(&self) -> Option<(Cell, Cell)> {
        let (a, h) = (self.anchor?, self.head?);
        if a == h {
            return None;
        }
        Some(if a <= h { (a, h) } else { (h, a) })
    }

    fn cell_at(&self, pos: Point<Pixels>) -> Cell {
        let g = self.grid;
        if g.cell_w <= px(0.) || g.line_h <= px(0.) {
            return (0, 0);
        }
        let col = ((pos.x - g.origin.x) / g.cell_w).floor().clamp(0.0, g.cols as f32) as u16;
        let row = ((pos.y - g.origin.y) / g.line_h).floor().clamp(0.0, g.rows.saturating_sub(1) as f32) as u16;
        (row, col)
    }

    fn selection_text(&self, cx: &App) -> Option<String> {
        let ((r1, c1), (r2, c2)) = self.selection()?;
        let snap = cx
            .global::<ParleyHost>()
            .terminals()
            .screen_snapshot(&self.session_id, self.scrollback)
            .ok()?;
        let mut out = Vec::new();
        for r in r1..=r2 {
            let Some(row) = snap.lines.get(r as usize) else { break };
            let mut col: u16 = 0;
            let mut line = String::new();
            for span in &row.spans {
                for ch in span.text.chars() {
                    let inside = (r > r1 || col >= c1) && (r < r2 || col < c2);
                    if inside {
                        line.push(ch);
                    }
                    col += char_cols(ch) as u16;
                }
            }
            out.push(line.trim_end().to_string());
        }
        Some(out.join("\r\n"))
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selection_text(cx) else { return false };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.anchor = None;
        self.head = None;
        cx.notify();
        true
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace("\r\n", "\r").replace('\n', "\r");
            self.write(text.as_bytes(), cx);
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let key = ks.key.to_ascii_lowercase();
        if m.control && m.shift && key == "c" {
            self.copy_selection(cx);
            cx.stop_propagation();
            return;
        }
        if (m.control && m.shift && key == "v") || (m.shift && key == "insert") {
            self.paste(cx);
            cx.stop_propagation();
            return;
        }
        // Bare Escape requests closing the terminal drawer (use Shift+Escape or Ctrl+[ to send
        // raw ESC `\x1b` to the shell).
        if key == "escape" && !m.shift && !m.control && !m.alt {
            self.anchor = None;
            self.head = None;
            cx.emit(TerminalCloseRequested);
            cx.stop_propagation();
            return;
        }
        // Ctrl+C with a selection copies (like Windows Terminal) instead of interrupting.
        if m.control && !m.shift && !m.alt && key == "c" && self.selection().is_some() {
            self.copy_selection(cx);
            cx.stop_propagation();
            return;
        }
        if let Some(seq) = key_sequence(ks) {
            self.write(&seq, cx);
            cx.stop_propagation();
        }
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let cell = self.cell_at(ev.position);
        self.anchor = Some(cell);
        self.head = Some(cell);
        self.selecting = true;
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            self.head = Some(self.cell_at(ev.position));
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        cx.notify();
    }

    /// Right click copies the active selection, if any. Never silently pastes & executes
    /// clipboard text when nothing is selected (use Ctrl+Shift+V or Shift+Insert to paste).
    fn on_right_click(&mut self, _: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.copy_selection(cx);
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dy = ev.delta.pixel_delta(px(LINE_HEIGHT)).y;
        let lines = (dy / px(LINE_HEIGHT)).round() as i64;
        if lines > 0 {
            self.scrollback = (self.scrollback + lines as usize).min(self.scrollback_len);
        } else if lines < 0 {
            self.scrollback = self.scrollback.saturating_sub((-lines) as usize);
        }
        cx.notify();
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(&mut self, _: Range<usize>, _: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        None
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn set_selected_text_range(&mut self, _: Range<usize>, _: &mut Window, _: &mut Context<Self>) {}

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(0)
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked.clear();
        cx.notify();
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.marked.clear();
        if !text.is_empty() {
            self.write(text.as_bytes(), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = new_text.to_string();
        cx.notify();
    }

    fn bounds_for_range(&mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        self.cursor_bounds
    }

    fn selection_bounds_for_range(&mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Vec<Bounds<Pixels>> {
        self.cursor_bounds.into_iter().collect()
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

struct Frame {
    grid: Grid,
    applied: (u16, u16),
    scrollback_len: usize,
    quads: Vec<PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<Bounds<Pixels>>,
    marked: Option<(Point<Pixels>, ShapedLine)>,
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let entity = cx.entity();
        let focus = self.focus_handle.clone();
        let session = self.session_id.clone();
        let scrollback = self.scrollback;
        let applied = self.applied;
        let selection = self.selection();
        let marked = self.marked.clone();
        let exited = self.exited.is_some();
        div()
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_click))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .cursor(CursorStyle::IBeam)
            .size_full()
            .bg(c(theme::p().BG))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        prepaint_terminal(bounds, &session, scrollback, applied, selection, focused && !exited, &marked, window, cx)
                    },
                    move |bounds, frame, window, cx| paint_terminal(bounds, frame, &entity, &focus, window, cx),
                )
                .size_full(),
            )
    }
}

#[allow(clippy::too_many_arguments)]
fn prepaint_terminal(
    bounds: Bounds<Pixels>,
    session: &str,
    scrollback: usize,
    applied: (u16, u16),
    selection: Option<(Cell, Cell)>,
    show_cursor: bool,
    marked: &str,
    window: &mut Window,
    cx: &mut App,
) -> Frame {
    let terms = cx.global::<ParleyHost>().terminals().clone();
    let base = font(theme::p().FONT_MONO);
    let font_size = px(FONT_SIZE);
    let line_h = px(LINE_HEIGHT);
    let ink: Hsla = c(theme::p().TEXT).into();
    let probe = window.text_system().shape_line(
        "MMMMMMMMMM".into(),
        font_size,
        &[TextRun { len: 10, font: base.clone(), color: ink, background_color: None, underline: None, strikethrough: None }],
        None,
    );
    let cell_w = (probe.width / 10.0).max(px(4.));
    let origin = bounds.origin + point(px(PAD), px(PAD));
    let cols = (((bounds.size.width - px(PAD * 2.)) / cell_w).floor() as i64).clamp(20, 1000) as u16;
    let rows = (((bounds.size.height - px(PAD * 2.)) / line_h).floor() as i64).clamp(5, 500) as u16;
    let mut applied = applied;
    if (cols, rows) != applied && terms.resize(session, cols, rows).is_ok() {
        applied = (cols, rows);
    }
    let grid = Grid { origin, cell_w, line_h, cols, rows };
    let mut frame = Frame { grid, applied, scrollback_len: 0, quads: Vec::new(), lines: Vec::new(), cursor: None, marked: None };
    let Ok(snap) = terms.screen_snapshot(session, scrollback) else { return frame };
    frame.scrollback_len = snap.scrollback_len;

    // Selection highlight under the text.
    if let Some(((r1, c1), (r2, c2))) = selection {
        let sel: Hsla = Hsla::from(c(theme::p().BLUE)).opacity(0.2);
        for r in r1..=r2.min(rows.saturating_sub(1)) {
            let start = if r == r1 { c1 } else { 0 };
            let end = if r == r2 { c2 } else { cols };
            if end > start {
                frame.quads.push(fill(
                    Bounds::new(
                        point(origin.x + cell_w * start as f32, origin.y + line_h * r as f32),
                        size(cell_w * (end - start) as f32, line_h),
                    ),
                    sel,
                ));
            }
        }
    }

    paint_rows(&snap, &base, font_size, grid, window, &mut frame);

    if show_cursor && scrollback == 0 && snap.cursor_visible {
        let at = point(origin.x + cell_w * snap.cursor_col as f32, origin.y + line_h * snap.cursor_row as f32);
        frame.cursor = Some(Bounds::new(at, size(px(2.), line_h)));
        if !marked.is_empty() {
            let run = TextRun {
                len: marked.len(),
                font: base.clone(),
                color: ink,
                background_color: Some(c(theme::p().BLUE_TINT).into()),
                underline: Some(UnderlineStyle { color: Some(ink), thickness: px(1.), wavy: false }),
                strikethrough: None,
            };
            let line = window.text_system().shape_line(marked.to_string().into(), font_size, &[run], None);
            frame.marked = Some((at, line));
        }
    }
    frame
}

fn paint_rows(snap: &TerminalScreenSnapshot, base: &Font, font_size: Pixels, grid: Grid, window: &mut Window, frame: &mut Frame) {
    for (r, row) in snap.lines.iter().enumerate() {
        let y = grid.origin.y + grid.line_h * r as f32;
        let mut col: usize = 0;
        for span in &row.spans {
            let (mut fg, mut bg) = (term_fg(span.fg), term_bg(span.bg));
            if span.inverse {
                let fg_as_bg = fg;
                fg = bg.unwrap_or(theme::p().BG);
                bg = Some(fg_as_bg);
            }
            let fg = readable_on(fg, bg.unwrap_or(theme::p().BG));
            let span_cols: usize = span.text.chars().map(char_cols).sum();
            if let Some(bg) = bg {
                frame.quads.push(fill(
                    Bounds::new(point(grid.origin.x + grid.cell_w * col as f32, y), size(grid.cell_w * span_cols as f32, grid.line_h)),
                    c(bg),
                ));
            }
            let span_font = Font {
                weight: if span.bold { FontWeight::BOLD } else { FontWeight::NORMAL },
                style: if span.italic { FontStyle::Italic } else { FontStyle::Normal },
                ..base.clone()
            };
            let color: Hsla = c(fg).into();
            // Shape narrow and wide runs separately, each glyph forced to its cell width, so
            // CJK text stays on the vt100 column grid.
            let mut seg = String::new();
            let mut seg_wide = false;
            let mut seg_col = col;
            let mut cursor_col = col;
            let flush = |seg: &mut String, wide: bool, at_col: usize, frame: &mut Frame, window: &mut Window| {
                if seg.trim().is_empty() {
                    seg.clear();
                    return;
                }
                let run = TextRun {
                    len: seg.len(),
                    font: span_font.clone(),
                    color,
                    background_color: None,
                    underline: span.underline.then_some(UnderlineStyle { color: Some(color), thickness: px(1.), wavy: false }),
                    strikethrough: None,
                };
                let width = if wide { grid.cell_w * 2.0 } else { grid.cell_w };
                let line = window.text_system().shape_line(std::mem::take(seg).into(), font_size, &[run], Some(width));
                frame.lines.push((point(grid.origin.x + grid.cell_w * at_col as f32, y), line));
            };
            for ch in span.text.chars() {
                let w = char_cols(ch);
                let wide = w == 2;
                if !seg.is_empty() && wide != seg_wide {
                    flush(&mut seg, seg_wide, seg_col, frame, window);
                }
                if seg.is_empty() {
                    seg_wide = wide;
                    seg_col = cursor_col;
                }
                seg.push(ch);
                cursor_col += w;
            }
            flush(&mut seg, seg_wide, seg_col, frame, window);
            col += span_cols;
        }
    }
}

fn paint_terminal(
    bounds: Bounds<Pixels>,
    mut frame: Frame,
    entity: &Entity<TerminalView>,
    focus: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) {
    window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
        for quad in frame.quads.drain(..) {
            window.paint_quad(quad);
        }
        for (origin, line) in &frame.lines {
            let _ = line.paint(*origin, frame.grid.line_h, TextAlign::Left, None, window, cx);
        }
        if let Some(cur) = frame.cursor {
            window.paint_quad(fill(cur, c(theme::p().TEXT)));
        }
        if let Some((origin, line)) = &frame.marked {
            let _ = line.paint(*origin, frame.grid.line_h, TextAlign::Left, None, window, cx);
        }
    });
    window.handle_input(focus, ElementInputHandler::new(bounds, entity.clone()), cx);
    let cursor_bounds = frame.cursor;
    entity.update(cx, |view, _| {
        view.grid = frame.grid;
        view.applied = frame.applied;
        view.scrollback_len = frame.scrollback_len;
        if cursor_bounds.is_some() {
            view.cursor_bounds = cursor_bounds;
        }
    });
}

/// Encode a keystroke that has a control meaning for the shell. Printable text is not
/// handled here: it reaches the terminal through the platform input handler.
fn key_sequence(ks: &Keystroke) -> Option<Vec<u8>> {
    let m = ks.modifiers;
    let code = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
    let csi = |f: char| if code > 1 { format!("\x1b[1;{code}{f}") } else { format!("\x1b[{f}") };
    let tilde = |n: u8| if code > 1 { format!("\x1b[{n};{code}~") } else { format!("\x1b[{n}~") };
    let key = ks.key.to_ascii_lowercase();
    let s: String = match key.as_str() {
        "enter" => if m.alt { "\x1b\r".into() } else { "\r".into() },
        "backspace" => if m.control { "\x17".into() } else if m.alt { "\x1b\x7f".into() } else { "\x7f".into() },
        "tab" => if m.shift { "\x1b[Z".into() } else { "\t".into() },
        "escape" => "\x1b".into(),
        "up" => csi('A'),
        "down" => csi('B'),
        "right" => csi('C'),
        "left" => csi('D'),
        "home" => csi('H'),
        "end" => csi('F'),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "delete" => tilde(3),
        "insert" => tilde(2),
        "f1" => "\x1bOP".into(),
        "f2" => "\x1bOQ".into(),
        "f3" => "\x1bOR".into(),
        "f4" => "\x1bOS".into(),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        k if m.control && !m.alt && !m.shift && k.chars().count() == 1 => {
            let ch = k.chars().next()?;
            match ch {
                'a'..='z' => ((ch as u8 - b'a' + 1) as char).to_string(),
                '[' => "\x1b".into(),
                '\\' => "\x1c".into(),
                ']' => "\x1d".into(),
                _ => return None,
            }
        }
        k if m.alt && !m.control && k.chars().count() == 1 => {
            format!("\x1b{}", ks.key_char.clone().unwrap_or_else(|| k.to_string()))
        }
        _ => return None,
    };
    Some(s.into_bytes())
}

/// Display columns a character takes on the vt100 grid (CJK, full-width forms, emoji: 2).
fn char_cols(ch: char) -> usize {
    let c = ch as u32;
    let wide = matches!(c,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD);
    if wide { 2 } else { 1 }
}

fn index_color(i: u8, table: &[u32; 16]) -> u32 {
    match i {
        0..=15 => table[i as usize],
        16..=231 => {
            let i = i - 16;
            let lv = |v: u8| -> u32 { if v == 0 { 0 } else { 55 + 40 * v as u32 } };
            (lv(i / 36) << 16) | (lv((i / 6) % 6) << 8) | lv(i % 6)
        }
        _ => {
            let g = 8 + 10 * (i - 232) as u32;
            (g << 16) | (g << 8) | g
        }
    }
}

fn term_fg(color: TermColor) -> u32 {
    match color {
        TermColor::Default => theme::p().TEXT,
        TermColor::Indexed { index } => index_color(index, &ANSI_FG),
        TermColor::Rgb { r, g, b } => ((r as u32) << 16) | ((g as u32) << 8) | b as u32,
    }
}

fn term_bg(color: TermColor) -> Option<u32> {
    match color {
        TermColor::Default => None,
        TermColor::Indexed { index } => Some(index_color(index, &ANSI_BG)),
        TermColor::Rgb { r, g, b } => Some(((r as u32) << 16) | ((g as u32) << 8) | b as u32),
    }
}

fn luminance(hex: u32) -> f32 {
    let ch = |s: u32| ((hex >> s) & 0xFF) as f32 / 255.0;
    0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0)
}

/// Programs written for dark terminals sometimes put dark text on dark backgrounds.
fn readable_on(fg: u32, bg: u32) -> u32 {
    let (lf, lb) = (luminance(fg), luminance(bg));
    if lb < 0.35 && lf < 0.5 {
        0xFFFFFF
    } else if lb > 0.65 && lf > 0.75 {
        theme::p().TEXT
    } else {
        fg
    }
}

// --- panel with tabs ---

/// Emitted when any embedded terminal tab exits (so `Workbench` can refresh CLI auth diagnostics).
#[derive(Clone, Copy, Debug)]
pub struct TerminalExited;

/// Emitted when the user presses Escape inside the terminal panel to dismiss the drawer.
#[derive(Clone, Copy, Debug)]
pub struct TerminalCloseRequested;

struct TerminalTab {
    view: Entity<TerminalView>,
    _sub: Subscription,
}

/// Read-only snapshot of an active managed agent ConPTY screen (e.g. Claude interactive ConPTY)
/// surfaced as a non-interactive tab inside the terminal drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyPtyPreview {
    pub key: String,
    pub label: SharedString,
    pub subtitle: SharedString,
    pub alive: bool,
    pub screen_lines: Vec<String>,
    pub updated_at: SharedString,
}

pub fn claude_pty_preview_key(session_id: &str) -> String {
    format!("claude-pty:{}", session_id.trim())
}

/// Map live `ClaudePtySnapshot` items from `ParleyEngine::active_claude_pty_snapshots()` into
/// read-only preview tabs, placing the currently open room's Claude session first.
pub fn read_only_previews_from_claude_snapshots(
    mut snapshots: Vec<ClaudePtySnapshot>,
    active_room_session_id: Option<&str>,
    l: Lang,
) -> Vec<ReadOnlyPtyPreview> {
    let active_sid = active_room_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    snapshots.sort_by(|a, b| {
        let a_here = active_sid == Some(a.session_id.as_str());
        let b_here = active_sid == Some(b.session_id.as_str());
        b_here
            .cmp(&a_here)
            .then_with(|| b.alive.cmp(&a.alive))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    let mut non_current_folder_counts: HashMap<String, usize> = HashMap::new();
    for snap in &snapshots {
        if active_sid != Some(snap.session_id.as_str()) {
            let folder = format::repo_name(&snap.cwd);
            if !folder.is_empty() {
                *non_current_folder_counts.entry(folder).or_insert(0) += 1;
            }
        }
    }
    snapshots
        .into_iter()
        .map(|snap| {
            let is_here = active_sid == Some(snap.session_id.as_str());
            let short_sid: String = snap.session_id.chars().take(8).collect();
            let folder = format::repo_name(&snap.cwd);
            let label = if is_here {
                l.t("Claude PTY · 当前群", "Claude PTY · Room").to_string()
            } else if !folder.is_empty() {
                if non_current_folder_counts.get(&folder).copied().unwrap_or(0) > 1
                    && !short_sid.is_empty()
                {
                    format!("Claude PTY · {folder} · {short_sid}")
                } else {
                    format!("Claude PTY · {folder}")
                }
            } else if !short_sid.is_empty() {
                format!("Claude PTY · {short_sid}")
            } else {
                "Claude PTY".to_string()
            };
            let mut sub_parts = Vec::new();
            if !snap.model.trim().is_empty() {
                sub_parts.push(snap.model.trim().to_string());
            }
            if !snap.cwd.trim().is_empty() {
                sub_parts.push(snap.cwd.trim().to_string());
            }
            if !short_sid.is_empty() {
                sub_parts.push(short_sid);
            }
            let updated_at = {
                let formatted = format::when(&snap.updated_at);
                if formatted.is_empty() {
                    snap.updated_at
                } else {
                    formatted
                }
            };
            ReadOnlyPtyPreview {
                key: claude_pty_preview_key(&snap.session_id),
                label: label.into(),
                subtitle: sub_parts.join(" · ").into(),
                alive: snap.alive,
                screen_lines: snap.screen_lines,
                updated_at: updated_at.into(),
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActiveTerminalTab {
    Interactive(usize),
    ReadOnly(String),
}

fn reconcile_active_terminal_tab(
    current: &ActiveTerminalTab,
    interactive_len: usize,
    readonly_keys: &[String],
) -> ActiveTerminalTab {
    match current {
        ActiveTerminalTab::Interactive(ix) => {
            if *ix < interactive_len {
                ActiveTerminalTab::Interactive(*ix)
            } else if interactive_len > 0 {
                ActiveTerminalTab::Interactive(interactive_len - 1)
            } else if let Some(first_ro) = readonly_keys.first() {
                ActiveTerminalTab::ReadOnly(first_ro.clone())
            } else {
                ActiveTerminalTab::Interactive(0)
            }
        }
        ActiveTerminalTab::ReadOnly(key) => {
            if readonly_keys.iter().any(|k| k == key) {
                ActiveTerminalTab::ReadOnly(key.clone())
            } else if let Some(first_ro) = readonly_keys.first() {
                ActiveTerminalTab::ReadOnly(first_ro.clone())
            } else {
                ActiveTerminalTab::Interactive(interactive_len.saturating_sub(1))
            }
        }
    }
}

fn default_shell_cwd(cfg: &ParleyConfig) -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir());
    if let Some(dir) = home {
        return dir;
    }
    let _ = std::fs::create_dir_all(&cfg.parley_home);
    cfg.parley_home.clone()
}

pub struct TerminalPanel {
    lang: Lang,
    focus_handle: FocusHandle,
    tabs: Vec<TerminalTab>,
    readonly_previews: Vec<ReadOnlyPtyPreview>,
    readonly_scroll: ScrollHandle,
    active_tab: ActiveTerminalTab,
    error: Option<SharedString>,
    _events: Task<()>,
}

impl EventEmitter<TerminalExited> for TerminalPanel {}
impl EventEmitter<TerminalCloseRequested> for TerminalPanel {}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalPanel {
    pub fn new(cx: &mut Context<Self>, lang: Lang) -> Self {
        let mut rx = cx.global::<ParleyHost>().subscribe_terminal_events();
        let events = cx.spawn(async move |this, cx| loop {
            match rx.recv().await {
                Ok(TerminalEvent::ScreenUpdated { session_id }) => {
                    if this.update(cx, |p, cx| p.on_screen(&session_id, cx)).is_err() {
                        break;
                    }
                }
                Ok(TerminalEvent::Exited { session_id, exit_code }) => {
                    if this.update(cx, |p, cx| p.on_exit(&session_id, exit_code, cx)).is_err() {
                        break;
                    }
                }
                Ok(TerminalEvent::Output { .. }) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if this.update(cx, |p, cx| p.repaint_all(cx)).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        });
        Self {
            lang,
            focus_handle: cx.focus_handle(),
            tabs: Vec::new(),
            readonly_previews: Vec::new(),
            readonly_scroll: ScrollHandle::new(),
            active_tab: ActiveTerminalTab::Interactive(0),
            error: None,
            _events: events,
        }
    }

    /// Give keyboard focus to the visible interactive tab, or the panel container when showing a
    /// read-only preview or empty state.
    pub fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let ActiveTerminalTab::Interactive(ix) = self.active_tab {
            if let Some(tab) = self.tabs.get(ix) {
                window.focus(&tab.view.focus_handle(cx), cx);
                return;
            }
        }
        window.focus(&self.focus_handle, cx);
    }

    /// Update the list of read-only managed PTY previews (e.g. live Claude ConPTY sessions)
    /// without interrupting interactive shells. Returns `true` when the preview list changed.
    pub fn sync_readonly_previews(
        &mut self,
        previews: Vec<ReadOnlyPtyPreview>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.readonly_previews == previews {
            return false;
        }
        self.readonly_previews = previews;
        let keys: Vec<String> = self.readonly_previews.iter().map(|p| p.key.clone()).collect();
        self.active_tab = reconcile_active_terminal_tab(&self.active_tab, self.tabs.len(), &keys);
        cx.notify();
        true
    }

    pub fn has_readonly_preview(&self, key: &str) -> bool {
        self.readonly_previews.iter().any(|p| p.key == key)
    }

    /// Select a read-only preview tab by `key` if present.
    pub fn open_readonly_preview(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        if self.readonly_previews.iter().any(|p| p.key == key) {
            self.active_tab = ActiveTerminalTab::ReadOnly(key.to_string());
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Select the first available read-only preview tab (already sorted with the active room first).
    pub fn open_first_readonly_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(first) = self.readonly_previews.first().map(|p| p.key.clone()) else {
            return false;
        };
        self.active_tab = ActiveTerminalTab::ReadOnly(first);
        cx.notify();
        true
    }

    pub fn readonly_preview_count(&self) -> usize {
        self.readonly_previews.len()
    }

    pub fn set_lang(&mut self, lang: Lang, cx: &mut Context<Self>) {
        self.lang = lang;
        cx.notify();
    }

    pub fn open_shell(&mut self, cwd: PathBuf, label: String, window: &mut Window, cx: &mut Context<Self>) {
        self.spawn(TerminalSpawnRequest::shell(cwd, label), window, cx);
    }

    /// Open a generic interactive shell (works even in pure-discussion rooms with no bound repo).
    pub fn open_default_shell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = cx.global::<ParleyHost>().engine.config_snapshot();
        let cwd = default_shell_cwd(&cfg);
        let label = self.lang.t("终端", "Shell").to_string();
        self.open_shell(cwd, label, window, cx);
    }

    /// Spawn an interactive CLI sign-in terminal for any supported vendor (Claude, Codex, Agy).
    pub fn open_vendor_login(&mut self, vendor: Vendor, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = cx.global::<ParleyHost>().engine.config_snapshot();
        let bin = match vendor {
            Vendor::Claude => parley_core::runners::claude::find_claude_binary(),
            Vendor::Codex => parley_core::runners::codex::find_codex_binary(),
            Vendor::Agy => parley_core::runners::agy::find_agy_binary(),
        };
        let req = TerminalSpawnRequest::vendor_login(vendor, &cfg, bin.as_deref());
        self.spawn(req, window, cx);
    }

    #[allow(dead_code)]
    pub fn open_claude_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_vendor_login(Vendor::Claude, window, cx);
    }

    fn spawn(&mut self, req: TerminalSpawnRequest, window: &mut Window, cx: &mut Context<Self>) {
        let terms = cx.global::<ParleyHost>().terminals().clone();
        match terms.spawn(req.clone()) {
            Ok(info) => {
                let view = cx.new(|cx| TerminalView::new(cx, info.session_id.clone(), info.label.clone().into(), req));
                let sub = cx.subscribe(&view, |_, _, _: &TerminalCloseRequested, cx| {
                    cx.emit(TerminalCloseRequested);
                });
                window.focus(&view.focus_handle(cx), cx);
                self.tabs.push(TerminalTab { view, _sub: sub });
                self.active_tab = ActiveTerminalTab::Interactive(self.tabs.len() - 1);
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string().into()),
        }
        cx.notify();
    }

    fn close(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(ix);
        let id = tab.view.read(cx).session_id.clone();
        let _ = cx.global::<ParleyHost>().terminals().kill(&id);
        let ro_keys: Vec<String> = self.readonly_previews.iter().map(|p| p.key.clone()).collect();
        if let ActiveTerminalTab::Interactive(cur) = self.active_tab {
            let adjusted = if cur > ix { cur - 1 } else { cur };
            self.active_tab = reconcile_active_terminal_tab(
                &ActiveTerminalTab::Interactive(adjusted),
                self.tabs.len(),
                &ro_keys,
            );
        }
        cx.notify();
    }

    fn reopen(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else { return };
        let req = tab.view.read(cx).request.clone();
        self.close(ix, cx);
        self.spawn(req, window, cx);
    }

    fn on_screen(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let ActiveTerminalTab::Interactive(ix) = self.active_tab {
            if let Some(tab) = self.tabs.get(ix) {
                if tab.view.read(cx).session_id == session_id {
                    tab.view.update(cx, |_, cx| cx.notify());
                }
            }
        }
    }

    fn on_exit(&mut self, session_id: &str, code: Option<i32>, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if tab.view.read(cx).session_id == session_id {
                tab.view.update(cx, |v, cx| {
                    v.exited = Some(code);
                    cx.notify();
                });
            }
        }
        cx.emit(TerminalExited);
        cx.notify();
    }

    fn repaint_all(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            tab.view.update(cx, |_, cx| cx.notify());
        }
    }

    fn on_panel_key_down(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if ev.keystroke.key.eq_ignore_ascii_case("escape") && !m.shift && !m.control && !m.alt {
            cx.emit(TerminalCloseRequested);
            cx.stop_propagation();
        }
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let mut tabs = div()
            .flex()
            .flex_none()
            .items_end()
            .gap(px(18.))
            .px(px(2.))
            .border_b_1()
            .border_color(c(theme::p().BORDER));
        for (ix, tab) in self.tabs.iter().enumerate() {
            let v = tab.view.read(cx);
            let on = self.active_tab == ActiveTerminalTab::Interactive(ix);
            let exited = v.exited.is_some();
            tabs = tabs.child(
                div()
                    .id(("term-tab", ix))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pb(px(8.))
                    .cursor_pointer()
                    .when(on, |d| d.border_b_2().border_color(c(theme::p().INK)).text_color(c(theme::p().TEXT)).font_weight(FontWeight::MEDIUM))
                    .when(!on, |d| d.text_color(c(theme::p().MUTED)).hover(|s| s.text_color(c(theme::p().TEXT))))
                    .on_click(cx.listener(move |p, _, window, cx| {
                        p.active_tab = ActiveTerminalTab::Interactive(ix);
                        if let Some(t) = p.tabs.get(ix) {
                            window.focus(&t.view.focus_handle(cx), cx);
                        }
                        cx.notify();
                    }))
                    .child(icon("terminal", 13., if on { theme::p().TEXT } else { theme::p().ICON }))
                    .child(v.label.clone())
                    .when(exited, |d| d.child(div().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).font_weight(FontWeight::NORMAL).child(l.t("已退出", "exited"))))
                    .child(
                        div()
                            .id(("term-close", ix))
                            .ml(px(2.))
                            .p(px(2.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |p, _, _, cx| {
                                cx.stop_propagation();
                                p.close(ix, cx);
                            }))
                            .child(icon("x", 12., theme::p().ICON)),
                    ),
            );
        }
        for (rix, ro) in self.readonly_previews.iter().enumerate() {
            let on = matches!(&self.active_tab, ActiveTerminalTab::ReadOnly(k) if k == &ro.key);
            let ro_key = ro.key.clone();
            tabs = tabs.child(
                div()
                    .id(("term-ro-tab", rix))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pb(px(8.))
                    .cursor_pointer()
                    .when(on, |d| d.border_b_2().border_color(c(theme::p().INK)).text_color(c(theme::p().TEXT)).font_weight(FontWeight::MEDIUM))
                    .when(!on, |d| d.text_color(c(theme::p().MUTED)).hover(|s| s.text_color(c(theme::p().TEXT))))
                    .on_click(cx.listener(move |p, _, window, cx| {
                        p.active_tab = ActiveTerminalTab::ReadOnly(ro_key.clone());
                        window.focus(&p.focus_handle, cx);
                        cx.notify();
                    }))
                    .when(ro.key.starts_with("claude-pty:"), |d| d.child(brand(Vendor::Claude, 13.)))
                    .when(!ro.key.starts_with("claude-pty:"), |d| {
                        d.child(icon("eye", 13., if on { theme::p().TEXT } else { theme::p().ICON }))
                    })
                    .child(ro.label.clone())
                    .child(
                        div()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(c(theme::p().SEGMENT_BG))
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().MUTED))
                            .font_weight(FontWeight::NORMAL)
                            .child(l.t("只读", "read-only")),
                    ),
            );
        }
        tabs = tabs.child(
            div()
                .id("term-new-shell-tab")
                .mb(px(5.))
                .px(px(6.))
                .h(px(22.))
                .flex()
                .items_center()
                .gap(px(4.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().MUTED))
                .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                .tooltip(tip(l.t("新建终端", "New shell")))
                .on_click(cx.listener(|p, _, window, cx| p.open_default_shell(window, cx)))
                .child(icon("plus", 12., theme::p().ICON))
                .child(l.t("新建终端", "New shell")),
        );

        let body = match &self.active_tab {
            ActiveTerminalTab::Interactive(ix) if *ix < self.tabs.len() => {
                let view = self.tabs[*ix].view.clone();
                let exited = view.read(cx).exited;
                let active = *ix;
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .mt(px(12.))
                    .rounded(px(theme::p().R_CARD))
                    .border_1()
                    .border_color(c(theme::p().BORDER))
                    .overflow_hidden()
                    .child(view)
                    .when_some(exited, |d, code| {
                        d.child(
                            div()
                                .absolute()
                                .bottom(px(12.))
                                .right(px(14.))
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .pl(px(12.))
                                .pr(px(6.))
                                .py(px(6.))
                                .rounded(px(theme::p().R_CARD))
                                .bg(c(theme::p().BG))
                                .border_1()
                                .border_color(c(theme::p().BORDER_CONTROL))
                                .shadow_md()
                                .text_color(c(theme::p().TEXT_2))
                                .child(format!(
                                    "{} {}",
                                    l.t("进程已退出，退出码", "The process exited with code"),
                                    code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
                                ))
                                .child(button("term-reopen", l.t("重新打开", "Reopen"), BtnKind::Secondary).on_click(cx.listener(move |p, _, window, cx| p.reopen(active, window, cx)))),
                        )
                    })
                    .into_any_element()
            }
            ActiveTerminalTab::ReadOnly(key)
                if self.readonly_previews.iter().any(|p| &p.key == key) =>
            {
                let preview = self
                    .readonly_previews
                    .iter()
                    .find(|p| &p.key == key)
                    .expect("preview exists")
                    .clone();
                let copy_text = preview.screen_lines.join("\r\n");
                let mut lines_col = div()
                    .flex()
                    .flex_col()
                    .min_w_full()
                    .p(px(10.))
                    .font_family(theme::p().FONT_MONO)
                    .text_size(px(12.5))
                    .line_height(px(18.))
                    .text_color(c(theme::p().TEXT));
                if preview.screen_lines.is_empty() {
                    lines_col = lines_col.child(
                        div()
                            .font_family(super::fonts::ui())
                            .text_color(c(theme::p().MUTED))
                            .child(l.t("暂无屏幕输出。", "No screen output yet.")),
                    );
                } else {
                    for line in &preview.screen_lines {
                        lines_col = lines_col.child(
                            div()
                                .whitespace_nowrap()
                                .child(if line.is_empty() { " ".to_string() } else { line.clone() }),
                        );
                    }
                }
                let scroll = self.readonly_scroll.clone();
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .mt(px(12.))
                    .rounded(px(theme::p().R_CARD))
                    .border_1()
                    .border_color(c(theme::p().BORDER))
                    .bg(c(theme::p().BG))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(10.))
                            .py(px(6.))
                            .border_b_1()
                            .border_color(c(theme::p().BORDER_SOFT))
                            .bg(c(theme::p().SUBTLE))
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().MUTED))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .font_family(theme::p().FONT_MONO)
                                    .child(preview.subtitle),
                            )
                            .child(div().flex_none().child(if preview.alive {
                                l.t("运行中 · 只读预览", "Live · read-only")
                            } else {
                                l.t("已停止 · 只读预览", "Stopped · read-only")
                            }))
                            .when(!preview.updated_at.is_empty(), |d| {
                                d.child(div().flex_none().font_family(theme::p().FONT_MONO).child(preview.updated_at))
                            })
                            .child(
                                button_icon("term-ro-copy", "copy", l.t("复制屏幕", "Copy screen"), BtnKind::Secondary)
                                    .h(px(22.))
                                    .text_size(px(theme::p().TEXT_XS))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("term-ro-scroll")
                            .track_scroll(&scroll)
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_scroll()
                            .child(lines_col),
                    )
                    .into_any_element()
            }
            _ => div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .rounded(px(theme::p().R_CARD))
                .bg(c(theme::p().SUBTLE))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .child(icon("terminal", 20., theme::p().ICON))
                .child(div().font_weight(FontWeight::MEDIUM).child(l.t("还没有打开终端", "No terminal open")))
                .child(div().max_w(px(460.)).text_center().text_color(c(theme::p().MUTED)).child(l.t(
                    "可新建一个通用终端，或在内置终端登录 Claude / Codex / Antigravity（按 Esc 收起）。",
                    "Open a new shell, or sign in to Claude, Codex, or Antigravity in the built-in terminal (press Esc to hide).",
                )))
                .child(
                    div().pt(px(4.)).flex().items_center().gap(px(8.)).child(
                        button_icon("term-empty-new-shell", "plus", l.t("新建终端", "New shell"), BtnKind::Secondary)
                            .on_click(cx.listener(|p, _, window, cx| p.open_default_shell(window, cx))),
                    ),
                )
                .into_any_element(),
        };

        let has_any_tab = !self.tabs.is_empty() || !self.readonly_previews.is_empty();
        div()
            .key_context("TerminalPanel")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_panel_key_down))
            .flex()
            .flex_col()
            .size_full()
            .when(has_any_tab, |d| d.child(tabs))
            .when_some(self.error.clone(), |d, e| d.child(div().py(px(6.)).text_color(c(theme::p().RED_TEXT)).child(e)))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_active_terminal_tab_handles_interactive_and_readonly_transitions() {
        let ro_keys = vec!["claude-1".to_string(), "claude-2".to_string()];

        // Keep valid interactive selection.
        assert_eq!(
            reconcile_active_terminal_tab(&ActiveTerminalTab::Interactive(1), 2, &ro_keys),
            ActiveTerminalTab::Interactive(1)
        );

        // When last interactive tab closes and read-only previews exist, fall back to first preview.
        assert_eq!(
            reconcile_active_terminal_tab(&ActiveTerminalTab::Interactive(0), 0, &ro_keys),
            ActiveTerminalTab::ReadOnly("claude-1".to_string())
        );

        // Keep active read-only preview across refreshes.
        assert_eq!(
            reconcile_active_terminal_tab(
                &ActiveTerminalTab::ReadOnly("claude-2".to_string()),
                1,
                &ro_keys
            ),
            ActiveTerminalTab::ReadOnly("claude-2".to_string())
        );

        // When active read-only preview disappears, fall back cleanly to remaining preview or interactive tab.
        assert_eq!(
            reconcile_active_terminal_tab(
                &ActiveTerminalTab::ReadOnly("claude-gone".to_string()),
                2,
                &[]
            ),
            ActiveTerminalTab::Interactive(1)
        );
    }

    #[test]
    fn claude_pty_snapshots_map_prioritizes_active_room_session() {
        let snaps = vec![
            ClaudePtySnapshot {
                session_id: "aaaa1111-0000".into(),
                cwd: r"D:\repos\other".into(),
                model: "sonnet".into(),
                alive: true,
                screen_lines: vec!["other line".into()],
                updated_at: "2026-12-15T07:30:00Z".into(),
            },
            ClaudePtySnapshot {
                session_id: "bbbb2222-9999".into(),
                cwd: r"D:\repos\parley".into(),
                model: "opus".into(),
                alive: true,
                screen_lines: vec!["room line".into()],
                updated_at: "2026-12-15T07:31:00Z".into(),
            },
        ];

        let previews = read_only_previews_from_claude_snapshots(
            snaps,
            Some("bbbb2222-9999"),
            Lang::Zh,
        );
        assert_eq!(previews.len(), 2);
        assert_eq!(previews[0].key, claude_pty_preview_key("bbbb2222-9999"));
        assert_eq!(previews[0].label.as_ref(), "Claude PTY · 当前群");
        assert!(previews[0].subtitle.contains("opus"));
        assert!(previews[0].subtitle.contains("parley"));
        assert_eq!(previews[1].label.as_ref(), "Claude PTY · other");
    }

    #[test]
    fn claude_pty_snapshots_disambiguate_duplicate_non_current_repo_labels() {
        let snaps = vec![
            ClaudePtySnapshot {
                session_id: "aaaa1111-0000".into(),
                cwd: r"D:\repos\shared".into(),
                model: "sonnet".into(),
                alive: true,
                screen_lines: vec![],
                updated_at: "2026-12-15T07:30:00Z".into(),
            },
            ClaudePtySnapshot {
                session_id: "bbbb2222-9999".into(),
                cwd: r"D:\repos\shared".into(),
                model: "opus".into(),
                alive: true,
                screen_lines: vec![],
                updated_at: "2026-12-15T07:31:00Z".into(),
            },
            ClaudePtySnapshot {
                session_id: "cccc3333-8888".into(),
                cwd: r"D:\repos\unique".into(),
                model: "sonnet".into(),
                alive: true,
                screen_lines: vec![],
                updated_at: "2026-12-15T07:32:00Z".into(),
            },
            ClaudePtySnapshot {
                session_id: "dddd4444-7777".into(),
                cwd: r"D:\repos\shared".into(),
                model: "opus".into(),
                alive: true,
                screen_lines: vec![],
                updated_at: "2026-12-15T07:33:00Z".into(),
            },
        ];

        let previews = read_only_previews_from_claude_snapshots(
            snaps,
            Some("dddd4444-7777"),
            Lang::En,
        );
        assert_eq!(previews.len(), 4);
        assert_eq!(previews[0].label.as_ref(), "Claude PTY · Room");
        assert_eq!(previews[1].label.as_ref(), "Claude PTY · shared · aaaa1111");
        assert_eq!(previews[2].label.as_ref(), "Claude PTY · shared · bbbb2222");
        assert_eq!(previews[3].label.as_ref(), "Claude PTY · unique");
    }
}
