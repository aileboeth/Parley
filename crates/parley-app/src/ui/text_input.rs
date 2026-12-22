//! Single-line and soft-wrapping multi-line text input for GPUI 0.3, with IME support
//! (Chinese input methods), selection, clipboard and keyboard navigation.

use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    actions, div, fill, point, prelude::*, px, relative, size, App, Bounds, ClipboardEntry,
    ClipboardItem, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, Image, ImageFormat,
    KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    Pixels, Point, ScrollEvent, SharedString, Style, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine,
};
use unicode_segmentation::UnicodeSegmentation;

use super::theme::{self, c};

actions!(
    parley_input,
    [
        Backspace, Delete, DeleteWordLeft, DeleteWordRight,
        Left, Right, Up, Down, WordLeft, WordRight,
        SelectLeft, SelectRight, SelectUp, SelectDown, SelectWordLeft, SelectWordRight,
        SelectAll, Home, End, SelectHome, SelectEnd,
        Undo, Redo,
        Paste, Cut, Copy, Enter, Newline, Submit, Cancel, Tab
    ]
);

const CONTEXT: &str = "TextInput";
const IME_COMPOSING_CONTEXT: &str = "TextInput ImeComposing";
const MAX_UNDO_HISTORY: usize = 100;

pub fn bind_keys(cx: &mut App) {
    let ctx = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("ctrl-backspace", DeleteWordLeft, ctx),
        KeyBinding::new("ctrl-delete", DeleteWordRight, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("ctrl-left", WordLeft, ctx),
        KeyBinding::new("ctrl-right", WordRight, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-up", SelectUp, ctx),
        KeyBinding::new("shift-down", SelectDown, ctx),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, ctx),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, ctx),
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("shift-home", SelectHome, ctx),
        KeyBinding::new("shift-end", SelectEnd, ctx),
        KeyBinding::new("ctrl-z", Undo, ctx),
        KeyBinding::new("ctrl-y", Redo, ctx),
        KeyBinding::new("ctrl-shift-z", Redo, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("shift-insert", Paste, ctx),
        KeyBinding::new("ctrl-x", Cut, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("enter", Enter, ctx),
        KeyBinding::new("shift-enter", Newline, ctx),
        KeyBinding::new("ctrl-enter", Submit, ctx),
        KeyBinding::new("escape", Cancel, ctx),
        KeyBinding::new("tab", Tab, ctx),
    ]);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Changed,
    /// Enter in a single-line or enter-to-submit multi-line input, or Ctrl+Enter.
    Submit,
    Cancel,
    /// While a completion list is open (`set_capture_nav(true)`): Up / Down move in it,
    /// Enter or Tab accepts the highlighted entry.
    NavUp,
    NavDown,
    Accept,
    /// Up / Down when the input is empty and not capturing completion navigation (composer history).
    HistoryUp,
    HistoryDown,
    /// Clipboard image pasted into an input with `accept_images(true)`.
    PasteImage(Arc<Image>),
    /// Clipboard external file path(s) containing supported image(s) (`accept_images(true)`).
    PasteImagePaths(Vec<PathBuf>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditSnapshot {
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

#[derive(Default)]
struct EditHistory {
    undo: VecDeque<EditSnapshot>,
    redo: VecDeque<EditSnapshot>,
}

impl EditHistory {
    fn push(&mut self, snap: EditSnapshot) {
        if self.undo.back() == Some(&snap) {
            return;
        }
        if self.undo.len() >= MAX_UNDO_HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(snap);
        self.redo.clear();
    }

    fn undo(&mut self, current: EditSnapshot) -> Option<EditSnapshot> {
        let prev = self.undo.pop_back()?;
        if self.redo.len() >= MAX_UNDO_HISTORY {
            self.redo.pop_front();
        }
        self.redo.push_back(current);
        Some(prev)
    }

    fn redo(&mut self, current: EditSnapshot) -> Option<EditSnapshot> {
        let next = self.redo.pop_back()?;
        if self.undo.len() >= MAX_UNDO_HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(current);
        Some(next)
    }

    fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}

struct LaidLine {
    start: usize,
    end: usize,
    y: Pixels,
    height: Pixels,
    line: WrappedLine,
}

struct InputLayout {
    lines: Vec<LaidLine>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    placeholder: bool,
    mask_map: Option<MaskOffsetMap>,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: String,
    placeholder: SharedString,
    multiline: bool,
    enter_to_submit: bool,
    accept_images: bool,
    rows: usize,
    /// Grow with the content up to this many rows (multi-line only; `rows` is the minimum).
    max_rows: usize,
    /// Rows the content occupied at the last paint (wrapped lines included).
    visual_rows: usize,
    capture_nav: bool,
    history_active: bool,
    font_px: f32,
    line_px: f32,
    mono: bool,
    bare: bool,
    masked: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    history: EditHistory,
    pre_mark_snapshot: Option<EditSnapshot>,
    layout: Option<InputLayout>,
    scroll: Point<Pixels>,
    is_selecting: bool,
}

impl EventEmitter<InputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextInput {
    pub fn single(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self::build(cx, placeholder.into(), false, 1)
    }

    pub fn multi(cx: &mut Context<Self>, placeholder: impl Into<SharedString>, rows: usize) -> Self {
        Self::build(cx, placeholder.into(), true, rows.max(2))
    }

    fn build(cx: &mut Context<Self>, placeholder: SharedString, multiline: bool, rows: usize) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: String::new(),
            placeholder,
            multiline,
            enter_to_submit: false,
            accept_images: false,
            rows,
            max_rows: rows,
            visual_rows: 1,
            capture_nav: false,
            history_active: false,
            font_px: theme::p().TEXT_MD,
            line_px: 20.,
            mono: false,
            bare: false,
            masked: false,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            history: EditHistory::default(),
            pre_mark_snapshot: None,
            layout: None,
            scroll: Point::default(),
            is_selecting: false,
        }
    }

    /// Text size and line height (default 13 / 20).
    pub fn text_px(mut self, size: f32, line: f32) -> Self {
        self.font_px = size;
        self.line_px = line;
        self
    }

    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    /// Mask displayed characters (for API keys / secrets); disables copy/cut of plaintext.
    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }

    /// No border, background or padding: the parent draws the field (sidebar search).
    pub fn bare(mut self) -> Self {
        self.bare = true;
        self
    }

    /// Multi-line: start at `rows` and grow with the content up to `max_rows`, then scroll.
    pub fn auto_grow(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows.max(self.rows);
        self
    }

    /// Multi-line: bare `Enter` emits `InputEvent::Submit` (`Shift+Enter` inserts `\n`;
    /// `Ctrl+Enter` also emits `Submit`). Defaults to `false` so modal textareas keep `Enter`
    /// as newline.
    pub fn enter_to_submit(mut self, on: bool) -> Self {
        self.enter_to_submit = on;
        self
    }

    /// Intercept clipboard image entries / image file paths on paste and emit
    /// `InputEvent::PasteImage` / `InputEvent::PasteImagePaths`.
    pub fn accept_images(mut self, on: bool) -> Self {
        self.accept_images = on;
        self
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    /// Byte offset of the caret.
    pub fn cursor(&self) -> usize {
        self.cursor_offset()
    }

    /// True when a non-empty text range is currently selected.
    pub fn has_selection(&self) -> bool {
        !self.selected_range.is_empty()
    }

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn apply_snapshot(&mut self, snap: EditSnapshot) {
        self.content = snap.content;
        let len = self.content.len();
        let s = clamp_char_boundary(&self.content, snap.selected_range.start.min(len));
        let e = clamp_char_boundary(&self.content, snap.selected_range.end.min(len)).max(s);
        self.selected_range = s..e;
        self.selection_reversed = snap.selection_reversed;
        self.marked_range = None;
        self.pre_mark_snapshot = None;
    }

    /// Insert text at the current selection (replacing any selection) and put caret after it.
    pub fn insert_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let range = clamp_range(&self.content, self.selected_range.clone());
        let text = if self.multiline {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text.replace(['\r', '\n'], " ")
        };
        self.replace_range(range, &text, cx);
    }

    /// Replace a byte range (e.g. a half-typed `@co`) and put the caret after the new text.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let start = clamp_char_boundary(&self.content, range.start);
        let end = clamp_char_boundary(&self.content, range.end).max(start);
        let before = self.pre_mark_snapshot.take().unwrap_or_else(|| self.snapshot());
        let next_content = format!("{}{}{}", &self.content[..start], text, &self.content[end..]);
        if next_content != before.content {
            self.history.push(before);
        }
        self.content = next_content;
        let caret = start + text.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        self.history_active = false;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    /// Route Up / Down / Enter / Tab to the owner's completion list instead of the text.
    pub fn set_capture_nav(&mut self, on: bool) {
        self.capture_nav = on;
    }

    /// Keep Up / Down emitting `HistoryUp` / `HistoryDown` while cycling recalled prompts
    /// (call after `set_text`; automatically cleared on the next user edit).
    pub fn set_history_active(&mut self, active: bool) {
        self.history_active = active;
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.content = text.into();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.pre_mark_snapshot = None;
        self.history_active = false;
        self.history.clear();
        self.scroll = Point::default();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    // --- editing actions ---

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if let Some(ev) = vertical_key_event(self.capture_nav, self.content.is_empty(), self.history_active, true) {
            cx.emit(ev);
            return;
        }
        let target = self.vertical_target(-1.0);
        self.move_to(target, cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if let Some(ev) = vertical_key_event(self.capture_nav, self.content.is_empty(), self.history_active, false) {
            cx.emit(ev);
            return;
        }
        let target = self.vertical_target(1.0);
        self.move_to(target, cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        let target = prev_word_boundary(&self.content, self.cursor_offset());
        self.move_to(target, cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        let target = next_word_boundary(&self.content, self.cursor_offset());
        self.move_to(target, cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        let target = prev_word_boundary(&self.content, self.cursor_offset());
        self.select_to(target, cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        let target = next_word_boundary(&self.content, self.cursor_offset());
        self.select_to(target, cx);
    }

    fn tab(&mut self, _: &Tab, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.capture_nav {
            cx.emit(InputEvent::Accept);
        } else {
            cx.propagate();
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(-1.0);
        self.select_to(target, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(1.0);
        self.select_to(target, cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        if self.capture_nav {
            cx.emit(InputEvent::Changed);
        }
        cx.notify();
    }

    fn line_start(&self, offset: usize) -> usize {
        line_bounds(&self.content, offset).start
    }

    fn line_end(&self, offset: usize) -> usize {
        line_bounds(&self.content, offset).end
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        if should_propagate_home_end(self.marked_range.is_some(), self.content.is_empty()) {
            cx.propagate();
            return;
        }
        let line_start = self.line_start(self.cursor_offset());
        self.move_to(line_start, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        if should_propagate_home_end(self.marked_range.is_some(), self.content.is_empty()) {
            cx.propagate();
            return;
        }
        let line_end = self.line_end(self.cursor_offset());
        self.move_to(line_end, cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        let line_start = self.line_start(self.cursor_offset());
        self.select_to(line_start, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        let line_end = self.line_end(self.cursor_offset());
        self.select_to(line_end, cx);
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        let current = self.snapshot();
        if let Some(prev) = self.history.undo(current) {
            self.apply_snapshot(prev);
            self.history_active = false;
            cx.emit(InputEvent::Changed);
            cx.notify();
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        let current = self.snapshot();
        if let Some(next) = self.history.redo(current) {
            self.apply_snapshot(next);
            self.history_active = false;
            cx.emit(InputEvent::Changed);
            cx.notify();
        }
    }

    fn delete_word_left(&mut self, _: &DeleteWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.selected_range.is_empty() {
            let prev = prev_word_boundary(&self.content, self.cursor_offset());
            if prev == self.cursor_offset() {
                return;
            }
            self.select_to(prev, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_word_right(&mut self, _: &DeleteWordRight, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.selected_range.is_empty() {
            let next = next_word_boundary(&self.content, self.cursor_offset());
            if next == self.cursor_offset() {
                return;
            }
            self.select_to(next, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if prev == self.cursor_offset() {
                return;
            }
            self.select_to(prev, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if next == self.cursor_offset() {
                return;
            }
            self.select_to(next, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn enter(&mut self, _: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        match enter_action_decision(
            self.marked_range.is_some(),
            self.capture_nav,
            self.multiline,
            self.enter_to_submit,
        ) {
            EnterDecision::PropagateForIme => cx.propagate(),
            EnterDecision::AcceptCompletion => cx.emit(InputEvent::Accept),
            EnterDecision::Submit => cx.emit(InputEvent::Submit),
            EnterDecision::InsertNewline => self.replace_text_in_range(None, "\n", window, cx),
        }
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        match newline_action_decision(self.marked_range.is_some(), self.multiline) {
            NewlineDecision::PropagateForIme => cx.propagate(),
            NewlineDecision::InsertNewline => self.replace_text_in_range(None, "\n", window, cx),
            NewlineDecision::Ignore => {}
        }
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        match submit_action_decision(self.marked_range.is_some()) {
            SubmitDecision::PropagateForIme => cx.propagate(),
            SubmitDecision::Submit => cx.emit(InputEvent::Submit),
        }
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        cx.emit(InputEvent::Cancel);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            cx.propagate();
            return;
        }
        let Some(item) = cx.read_from_clipboard() else { return };
        match classify_clipboard_paste(&item, self.accept_images) {
            PastePayload::Image(img) => {
                if img.format == ImageFormat::Svg {
                    if let Some(raster_bytes) = crate::desktop::read_clipboard_raster_fallback_bytes() {
                        let fmt = sniff_gpui_raster_format(&raster_bytes);
                        cx.emit(InputEvent::PasteImage(Arc::new(Image::from_bytes(
                            fmt,
                            raster_bytes,
                        ))));
                        return;
                    }
                }
                cx.emit(InputEvent::PasteImage(img));
            }
            PastePayload::ImagePaths(paths) => cx.emit(InputEvent::PasteImagePaths(paths)),
            PastePayload::Text(text) => {
                let text = text.replace("\r\n", "\n");
                let text = if self.multiline { text } else { text.replace('\n', " ") };
                self.replace_text_in_range(None, &text, window, cx);
            }
            PastePayload::None => {}
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        match copy_action_decision(self.masked, !self.selected_range.is_empty()) {
            CopyDecision::IgnoreMasked => {}
            CopyDecision::PropagateEmpty => cx.propagate(),
            CopyDecision::CopySelection => {
                let range = clamp_range(&self.content, self.selected_range.clone());
                if !range.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.content[range].to_string(),
                    ));
                } else {
                    cx.propagate();
                }
            }
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            if !self.masked {
                let range = clamp_range(&self.content, self.selected_range.clone());
                if !range.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.content[range].to_string(),
                    ));
                }
            }
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    // --- mouse ---

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        let offset = self.offset_for_window_point(event.position);
        if event.modifiers.shift {
            self.select_to(offset, cx);
        } else if event.click_count >= 3 {
            self.select_line_at(offset, cx);
        } else if event.click_count == 2 {
            self.select_word_at(offset, cx);
        } else {
            self.move_to(offset, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            let offset = self.offset_for_window_point(event.position);
            self.select_to(offset, cx);
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multiline {
            return;
        }
        let Some(layout) = &self.layout else { return };
        let delta = event.delta.pixel_delta(window.line_height());
        let content_h = layout.lines.last().map(|l| l.y + l.height).unwrap_or(px(0.));
        let max = (content_h - layout.bounds.size.height).max(px(0.));
        let prev_y = self.scroll.y;
        self.scroll.y = (self.scroll.y - delta.y).clamp(px(0.), max);
        if max > px(0.) && self.scroll.y != prev_y {
            cx.stop_propagation();
        }
        cx.notify();
    }

    // --- offsets ---

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = clamp_char_boundary(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.history_active = false;
        if self.capture_nav {
            cx.emit(InputEvent::Changed);
        }
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = clamp_char_boundary(&self.content, offset);
        self.selected_range = clamp_range(&self.content, self.selected_range.clone());
        self.history_active = false;
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        if self.capture_nav {
            cx.emit(InputEvent::Changed);
        }
        cx.notify();
    }

    fn select_line_at(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.history_active = false;
        if self.masked {
            self.selected_range = 0..self.content.len();
            self.selection_reversed = false;
            if self.capture_nav {
                cx.emit(InputEvent::Changed);
            }
            cx.notify();
            return;
        }
        let range = line_bounds(&self.content, offset);
        self.selected_range = range;
        self.selection_reversed = false;
        if self.capture_nav {
            cx.emit(InputEvent::Changed);
        }
        cx.notify();
    }

    fn select_word_at(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.history_active = false;
        if self.masked {
            self.selected_range = 0..self.content.len();
            self.selection_reversed = false;
            if self.capture_nav {
                cx.emit(InputEvent::Changed);
            }
            cx.notify();
            return;
        }
        let offset = clamp_char_boundary(&self.content, offset);
        let mut start = 0;
        for (idx, word) in self.content.split_word_bound_indices() {
            if idx <= offset && offset <= idx + word.len() {
                start = idx;
                self.selected_range = start..idx + word.len();
                self.selection_reversed = false;
                if self.capture_nav {
                    cx.emit(InputEvent::Changed);
                }
                cx.notify();
                return;
            }
        }
        self.move_to(start, cx);
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    /// Cursor position relative to the text origin (before scrolling).
    fn point_for_offset(&self, offset: usize) -> Option<Point<Pixels>> {
        let layout = self.layout.as_ref()?;
        if layout.placeholder {
            return Some(point(px(0.), px(0.)));
        }
        let display_offset =
            resolve_raw_offset_to_display(&self.content, layout.mask_map.as_ref(), offset);
        let laid = layout
            .lines
            .iter()
            .find(|l| display_offset >= l.start && display_offset <= l.end)
            .or(layout.lines.last())?;
        let local = display_offset
            .saturating_sub(laid.start)
            .min(laid.end - laid.start);
        let p = laid.line.position_for_index(local, layout.line_height)?;
        Some(point(p.x, p.y + laid.y))
    }

    fn offset_for_point(&self, p: Point<Pixels>) -> usize {
        let Some(layout) = self.layout.as_ref() else { return 0 };
        if layout.placeholder || self.content.is_empty() {
            return 0;
        }
        if p.y < px(0.) {
            return 0;
        }
        let Some(laid) = layout
            .lines
            .iter()
            .find(|l| p.y >= l.y && p.y < l.y + l.height)
            .or(layout.lines.last())
        else {
            return 0;
        };
        let local_y = (p.y - laid.y).clamp(px(0.), (laid.height - px(1.)).max(px(0.)));
        let local = point(p.x.max(px(0.)), local_y);
        let ix = match laid.line.closest_index_for_position(local, layout.line_height) {
            Ok(i) | Err(i) => i,
        };
        let display_offset = (laid.start + ix).min(laid.end);
        resolve_display_offset_to_raw(&self.content, layout.mask_map.as_ref(), display_offset)
    }

    fn offset_for_window_point(&self, position: Point<Pixels>) -> usize {
        let Some(layout) = self.layout.as_ref() else { return 0 };
        let local = position - layout.bounds.origin + self.scroll;
        self.offset_for_point(local)
    }

    fn vertical_target(&self, rows: f32) -> usize {
        let cur = self.cursor_offset();
        let (Some(layout), Some(p)) = (self.layout.as_ref(), self.point_for_offset(cur)) else {
            return cur;
        };
        if !self.multiline {
            return if rows < 0.0 { 0 } else { self.content.len() };
        }
        let y = p.y + layout.line_height * rows + layout.line_height * 0.5;
        if y < px(0.) {
            return 0;
        }
        self.offset_for_point(point(p.x, y))
    }

    // --- utf16 ---

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in self.content.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.content.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += ch.len_utf8();
            utf16 += ch.len_utf16();
        }
        utf16
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(&mut self, range_utf16: Range<usize>, _: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        self.pre_mark_snapshot = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_text = if self.multiline {
            new_text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            new_text.replace(['\r', '\n'], " ")
        };
        let raw_range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let before = self.pre_mark_snapshot.take().unwrap_or_else(|| self.snapshot());
        let (next_content, caret) = apply_text_edit(&self.content, raw_range, &new_text);
        if next_content != before.content {
            self.history.push(before);
        }
        self.content = next_content;
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        self.history_active = false;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.history_active = false;
        if self.marked_range.is_none() && self.pre_mark_snapshot.is_none() {
            self.pre_mark_snapshot = Some(self.snapshot());
        }
        let raw_range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let range = clamp_range(&self.content, raw_range);
        let (next_content, caret) = apply_text_edit(&self.content, range.clone(), new_text);
        self.content = next_content;
        self.marked_range = if new_text.is_empty() {
            None
        } else {
            Some(range.start..caret)
        };
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_len_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|sel| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + sel.start.min(inserted_len_utf16)
                        ..insertion_start_utf16 + sel.end.min(inserted_len_utf16)),
                )
            })
            .unwrap_or_else(|| caret..caret);
        self.selection_reversed = false;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let start = self.point_for_offset(range.start)?;
        let end = self.point_for_offset(range.end).unwrap_or(start);
        let line_height = self.layout.as_ref()?.line_height;
        let origin = element_bounds.origin + start - self.scroll;
        let width = if end.y == start.y { (end.x - start.x).max(px(2.)) } else { px(2.) };
        Some(Bounds::new(origin, size(width, line_height)))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, element_bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let ix = self.offset_for_window_point(p);
        Some(self.offset_to_utf16(ix))
    }
}

struct InputElement {
    input: Entity<TextInput>,
}

struct InputPrepaint {
    lines: Vec<LaidLine>,
    line_height: Pixels,
    placeholder: bool,
    mask_map: Option<MaskOffsetMap>,
    scroll: Point<Pixels>,
    selection: Vec<PaintQuad>,
    cursor: Option<PaintQuad>,
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = InputPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let input = self.input.read(cx);
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let rows = if input.multiline { input.visual_rows.clamp(input.rows, input.max_rows) } else { input.rows };
        style.size.height = (window.line_height() * rows as f32).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> InputPrepaint {
        let input = self.input.read(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let placeholder = input.content.is_empty();
        let (text, color, mask_map): (SharedString, gpui::Hsla, Option<MaskOffsetMap>) =
            if placeholder {
                (input.placeholder.clone(), c(theme::p().PLACEHOLDER).into(), None)
            } else if input.masked {
                let (masked_text, map) = mask_display_text_with_map(&input.content);
                (masked_text.into(), style.color, Some(map))
            } else {
                (input.content.clone().into(), style.color, None)
            };
        let to_display = |raw_offset: usize| -> usize {
            resolve_raw_offset_to_display(&input.content, mask_map.as_ref(), raw_offset)
                .min(text.len())
        };
        let base = TextRun {
            len: text.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs: Vec<TextRun> = match input.marked_range.as_ref().filter(|_| !placeholder) {
            Some(m) => {
                let m_start = to_display(m.start);
                let m_end = to_display(m.end).clamp(m_start, text.len());
                vec![
                    TextRun { len: m_start, ..base.clone() },
                    TextRun {
                        len: m_end - m_start,
                        underline: Some(UnderlineStyle {
                            color: Some(color),
                            thickness: px(1.),
                            wavy: false,
                        }),
                        ..base.clone()
                    },
                    TextRun { len: text.len() - m_end, ..base },
                ]
                .into_iter()
                .filter(|r| r.len > 0)
                .collect()
            }
            None => vec![base],
        };
        let wrap = if input.multiline { Some(bounds.size.width) } else { None };
        let shaped = window
            .text_system()
            .shape_text(text.clone(), font_size, &runs, wrap, None)
            .unwrap_or_default();

        let mut lines = Vec::with_capacity(shaped.len());
        let mut y = px(0.);
        let mut start = 0usize;
        for line in shaped {
            let len = line.len();
            let height = line.size(line_height).height;
            lines.push(LaidLine { start, end: start + len, y, height, line });
            y += height;
            start += len + 1;
        }
        let content_h = y;

        // Cursor / selection geometry (relative to the text origin; offsets are display bytes).
        let point_for_display = |display_offset: usize| -> Point<Pixels> {
            if placeholder {
                return point(px(0.), px(0.));
            }
            let laid = lines
                .iter()
                .find(|l| display_offset >= l.start && display_offset <= l.end)
                .or(lines.last());
            match laid {
                Some(l) => {
                    let local = display_offset
                        .saturating_sub(l.start)
                        .min(l.end - l.start);
                    let p = l.line.position_for_index(local, line_height).unwrap_or_default();
                    point(p.x, p.y + l.y)
                }
                None => point(px(0.), px(0.)),
            }
        };
        let cursor_pt = point_for_display(to_display(input.cursor_offset()));

        // Keep the cursor visible.
        let mut scroll = input.scroll;
        if input.multiline {
            let max = (content_h - bounds.size.height).max(px(0.));
            if cursor_pt.y < scroll.y {
                scroll.y = cursor_pt.y;
            } else if cursor_pt.y + line_height > scroll.y + bounds.size.height {
                scroll.y = cursor_pt.y + line_height - bounds.size.height;
            }
            scroll.y = scroll.y.clamp(px(0.), max);
            scroll.x = px(0.);
        } else {
            let width = bounds.size.width - px(2.);
            if cursor_pt.x < scroll.x {
                scroll.x = cursor_pt.x;
            } else if cursor_pt.x > scroll.x + width {
                scroll.x = cursor_pt.x - width;
            }
            scroll.y = px(0.);
        }

        let origin = bounds.origin - scroll;
        let sel_color = gpui::Hsla::from(c(theme::p().BLUE)).opacity(0.2);
        let mut selection = Vec::new();
        let mut cursor = None;
        if input.selected_range.is_empty() || placeholder {
            cursor = Some(fill(
                Bounds::new(origin + cursor_pt, size(px(1.5), line_height)),
                c(theme::p().TEXT),
            ));
        } else {
            let s = to_display(input.selected_range.start);
            let e = to_display(input.selected_range.end).max(s);
            for l in &lines {
                if e < l.start || s > l.end {
                    continue;
                }
                let ls = s.max(l.start);
                let le = e.min(l.end);
                let p1 = point_for_display(ls);
                let p2 = point_for_display(le);
                let row_w = if input.multiline { bounds.size.width } else { l.line.width() };
                let mut y = p1.y;
                while y <= p2.y {
                    let x0 = if y == p1.y { p1.x } else { px(0.) };
                    let x1 = if y == p2.y { p2.x } else { row_w };
                    let x1 = if x1 <= x0 { x0 + px(4.) } else { x1 };
                    selection.push(fill(
                        Bounds::from_corners(origin + point(x0, y), origin + point(x1, y + line_height)),
                        sel_color,
                    ));
                    y += line_height;
                }
            }
        }

        InputPrepaint { lines, line_height, placeholder, mask_map, scroll, selection, cursor }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut InputPrepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(&focus_handle, ElementInputHandler::new(bounds, self.input.clone()), cx);
        let origin = bounds.origin - prepaint.scroll;
        let line_height = prepaint.line_height;
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in prepaint.selection.drain(..) {
                window.paint_quad(quad);
            }
            for l in &prepaint.lines {
                let _ = l.line.paint(origin + point(px(0.), l.y), line_height, TextAlign::Left, None, window, cx);
            }
            if focus_handle.is_focused(window) {
                if let Some(cursor) = prepaint.cursor.take() {
                    window.paint_quad(cursor);
                }
            }
        });

        let lines = std::mem::take(&mut prepaint.lines);
        let placeholder = prepaint.placeholder;
        let mask_map = prepaint.mask_map.take();
        let scroll = prepaint.scroll;
        let content_h = lines.last().map(|l| l.y + l.height).unwrap_or(line_height);
        let rows = if placeholder { 1 } else { ((content_h / line_height).ceil() as usize).max(1) };
        let grew = self.input.update(cx, |input, _| {
            input.scroll = scroll;
            input.layout = Some(InputLayout { lines, bounds, line_height, placeholder, mask_map });
            let changed = input.multiline && input.max_rows > input.rows && input.visual_rows != rows;
            input.visual_rows = rows;
            changed
        });
        if grew {
            window.refresh();
        }
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        div()
            .key_context(if self.marked_range.is_some() {
                IME_COMPOSING_CONTEXT
            } else {
                CONTEXT
            })
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_word_right))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::tab))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll(cx.listener(Self::on_scroll))
            .w_full()
            .text_color(c(theme::p().TEXT))
            .text_size(px(self.font_px))
            .line_height(px(self.line_px))
            .when(!self.bare, |d| {
                d.px(px(10.))
                    .py(px(5.))
                    .bg(c(theme::p().BG))
                    .rounded(px(theme::p().R_CONTROL))
                    .border_1()
                    .border_color(c(if focused { theme::p().BLUE } else { theme::p().BORDER_CONTROL }))
                    .when(focused, |d| d.shadow(theme::focus_ring()))
                    .when(!focused, |d| d.shadow_xs())
            })
            .when(self.mono, |d| d.font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)))
            .child(InputElement { input: cx.entity() })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnterDecision {
    PropagateForIme,
    AcceptCompletion,
    Submit,
    InsertNewline,
}

fn enter_action_decision(
    has_marked_range: bool,
    capture_nav: bool,
    multiline: bool,
    enter_to_submit: bool,
) -> EnterDecision {
    if has_marked_range {
        EnterDecision::PropagateForIme
    } else if capture_nav {
        EnterDecision::AcceptCompletion
    } else if !multiline || enter_to_submit {
        EnterDecision::Submit
    } else {
        EnterDecision::InsertNewline
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewlineDecision {
    PropagateForIme,
    InsertNewline,
    Ignore,
}

fn newline_action_decision(has_marked_range: bool, multiline: bool) -> NewlineDecision {
    if has_marked_range {
        NewlineDecision::PropagateForIme
    } else if multiline {
        NewlineDecision::InsertNewline
    } else {
        NewlineDecision::Ignore
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmitDecision {
    PropagateForIme,
    Submit,
}

fn submit_action_decision(has_marked_range: bool) -> SubmitDecision {
    if has_marked_range {
        SubmitDecision::PropagateForIme
    } else {
        SubmitDecision::Submit
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyDecision {
    IgnoreMasked,
    PropagateEmpty,
    CopySelection,
}

fn copy_action_decision(masked: bool, has_selection: bool) -> CopyDecision {
    if masked {
        CopyDecision::IgnoreMasked
    } else if !has_selection {
        CopyDecision::PropagateEmpty
    } else {
        CopyDecision::CopySelection
    }
}

/// True when `path` has a supported image file extension (`.png`, `.jpg`, `.jpeg`, `.gif`,
/// `.webp`, `.bmp`, case-insensitive).
pub(crate) fn is_supported_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
            )
        })
        .unwrap_or(false)
}

#[derive(Debug, PartialEq, Eq)]
enum PastePayload {
    Text(String),
    ImagePaths(Vec<PathBuf>),
    Image(Arc<Image>),
    None,
}

fn sniff_gpui_raster_format(bytes: &[u8]) -> ImageFormat {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ImageFormat::Png
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ImageFormat::Jpeg
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ImageFormat::Gif
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ImageFormat::Webp
    } else {
        ImageFormat::Bmp
    }
}

fn classify_clipboard_paste(item: &ClipboardItem, accept_images: bool) -> PastePayload {
    if !accept_images {
        return item.text().map(PastePayload::Text).unwrap_or(PastePayload::None);
    }

    // 1. Prefer meaningful text entries (e.g. Excel/Word copies include both text and CF_DIB),
    //    while ignoring whitespace-only or U+FFFC object-replacement placeholder strings that
    //    browsers/WebViews/RichEdit place alongside clipboard images.
    let mut text = String::new();
    for entry in item.entries() {
        if let ClipboardEntry::String(s) = entry {
            text.push_str(&s.text);
        }
    }
    let has_meaningful_text = !text
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{FFFC}')
        .is_empty();
    if has_meaningful_text {
        return PastePayload::Text(text);
    }

    // 2. External file paths containing at least one supported image extension (Explorer / WeChat).
    let mut image_paths = Vec::new();
    for entry in item.entries() {
        if let ClipboardEntry::ExternalPaths(ext) = entry {
            for p in ext.paths() {
                if is_supported_image_path(p) {
                    image_paths.push(p.clone());
                }
            }
        }
    }
    if !image_paths.is_empty() {
        return PastePayload::ImagePaths(image_paths);
    }

    // 3. Direct image entry (Win+Shift+S, PrintScreen, browser "Copy Image").
    for entry in item.entries() {
        if let ClipboardEntry::Image(img) = entry {
            return PastePayload::Image(Arc::new(img.clone()));
        }
    }

    // 4. Fall back to GPUI's default text extraction (e.g. non-image external paths).
    item.text().map(PastePayload::Text).unwrap_or(PastePayload::None)
}

fn should_propagate_home_end(has_marked_range: bool, is_empty: bool) -> bool {
    has_marked_range || is_empty
}

fn line_bounds(content: &str, offset: usize) -> Range<usize> {
    let cur = clamp_char_boundary(content, offset);
    let start = content[..cur].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = content[cur..]
        .find('\n')
        .map(|i| cur + i)
        .unwrap_or(content.len());
    start..end
}

fn vertical_key_event(
    capture_nav: bool,
    is_empty: bool,
    history_active: bool,
    is_up: bool,
) -> Option<InputEvent> {
    if capture_nav {
        return Some(if is_up { InputEvent::NavUp } else { InputEvent::NavDown });
    }
    if is_up {
        (is_empty || history_active).then_some(InputEvent::HistoryUp)
    } else {
        history_active.then_some(InputEvent::HistoryDown)
    }
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharKind {
    Newline,
    Space,
    AsciiWord,
    OtherWord,
    Punct,
}

fn char_kind(ch: char) -> CharKind {
    if ch == '\n' || ch == '\r' {
        CharKind::Newline
    } else if ch.is_whitespace() {
        CharKind::Space
    } else if ch.is_ascii_alphanumeric() || ch == '_' {
        CharKind::AsciiWord
    } else if ch.is_alphanumeric() {
        CharKind::OtherWord
    } else {
        CharKind::Punct
    }
}

/// Move left to the previous word boundary (`Ctrl+Left`, `Ctrl+Backspace`).
pub(crate) fn prev_word_boundary(s: &str, offset: usize) -> usize {
    let mut i = clamp_char_boundary(s, offset);
    if i == 0 {
        return 0;
    }
    // 1. Skip horizontal spaces immediately before the caret.
    let mut skipped_space = false;
    while i > 0 {
        let Some((idx, ch)) = s[..i].char_indices().next_back() else { break };
        if char_kind(ch) == CharKind::Space {
            i = idx;
            skipped_space = true;
        } else {
            break;
        }
    }
    if i == 0 {
        return 0;
    }
    let Some((last_idx, last_ch)) = s[..i].char_indices().next_back() else {
        return 0;
    };
    let kind = char_kind(last_ch);
    if kind == CharKind::Newline {
        return if skipped_space { i } else { last_idx };
    }
    // 2. Step across the contiguous run of the same non-space kind.
    i = last_idx;
    while i > 0 {
        let Some((idx, ch)) = s[..i].char_indices().next_back() else { break };
        if char_kind(ch) == kind {
            i = idx;
        } else {
            break;
        }
    }
    i
}

/// Move right to the next word boundary (`Ctrl+Right`, `Ctrl+Delete`).
pub(crate) fn next_word_boundary(s: &str, offset: usize) -> usize {
    let len = s.len();
    let mut i = clamp_char_boundary(s, offset);
    if i >= len {
        return len;
    }
    // 1. Skip horizontal spaces immediately at the caret.
    let mut skipped_space = false;
    while i < len {
        let Some(ch) = s[i..].chars().next() else { break };
        if char_kind(ch) == CharKind::Space {
            i += ch.len_utf8();
            skipped_space = true;
        } else {
            break;
        }
    }
    if i >= len {
        return len;
    }
    let Some(first_ch) = s[i..].chars().next() else {
        return len;
    };
    let kind = char_kind(first_ch);
    if kind == CharKind::Newline {
        return if skipped_space { i } else { i + first_ch.len_utf8() };
    }
    // 2. Step across the contiguous run of the same non-space kind.
    i += first_ch.len_utf8();
    while i < len {
        let Some(ch) = s[i..].chars().next() else { break };
        if char_kind(ch) == kind {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i
}

const MASK_CHAR: char = '•';
const MASK_CHAR_LEN: usize = MASK_CHAR.len_utf8();

/// Bidirectional `raw_byte <-> display_byte` mapping for masked `TextInput`, where every
/// Unicode scalar (`char`) in raw content renders as a single uniform `'•'`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MaskOffsetMap {
    /// Sorted UTF-8 byte offsets in raw text: one per `char` plus `raw.len()`.
    /// Entry `i` corresponds to display byte offset `i * MASK_CHAR_LEN`.
    raw_boundaries: Vec<usize>,
}

impl MaskOffsetMap {
    fn from_raw(raw: &str) -> Self {
        let mut raw_boundaries = Vec::with_capacity(raw.chars().count() + 1);
        for (idx, _) in raw.char_indices() {
            raw_boundaries.push(idx);
        }
        raw_boundaries.push(raw.len());
        Self { raw_boundaries }
    }

    fn raw_to_display(&self, raw_offset: usize) -> usize {
        let char_idx = match self.raw_boundaries.binary_search(&raw_offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        char_idx * MASK_CHAR_LEN
    }

    fn display_to_raw(&self, display_offset: usize) -> usize {
        let last = self.raw_boundaries.len().saturating_sub(1);
        let char_idx = (display_offset / MASK_CHAR_LEN).min(last);
        self.raw_boundaries[char_idx]
    }
}

fn clamp_range(content: &str, range: Range<usize>) -> Range<usize> {
    let start = clamp_char_boundary(content, range.start);
    let end = clamp_char_boundary(content, range.end).max(start);
    start..end
}

fn apply_text_edit(content: &str, range: Range<usize>, new_text: &str) -> (String, usize) {
    let range = clamp_range(content, range);
    let next = format!("{}{}{}", &content[..range.start], new_text, &content[range.end..]);
    let caret = range.start + new_text.len();
    (next, caret)
}

fn resolve_raw_offset_to_display(
    content: &str,
    mask_map: Option<&MaskOffsetMap>,
    raw_offset: usize,
) -> usize {
    match mask_map {
        Some(map) => map.raw_to_display(raw_offset),
        None => clamp_char_boundary(content, raw_offset),
    }
}

fn resolve_display_offset_to_raw(
    content: &str,
    mask_map: Option<&MaskOffsetMap>,
    display_offset: usize,
) -> usize {
    let raw = match mask_map {
        Some(map) => map.display_to_raw(display_offset),
        None => display_offset,
    };
    clamp_char_boundary(content, raw)
}

/// Produce a masked display string (one uniform `'•'` per `char`) along with its
/// explicit `raw_byte <-> display_byte` mapping.
fn mask_display_text_with_map(raw: &str) -> (String, MaskOffsetMap) {
    let map = MaskOffsetMap::from_raw(raw);
    let char_count = map.raw_boundaries.len().saturating_sub(1);
    let mut out = String::with_capacity(char_count * MASK_CHAR_LEN);
    for _ in 0..char_count {
        out.push(MASK_CHAR);
    }
    (out, map)
}

#[cfg(test)]
fn mask_display_text(raw: &str) -> String {
    mask_display_text_with_map(raw).0
}

#[cfg(test)]
mod tests {
    use super::{
        apply_text_edit, clamp_char_boundary, clamp_range, mask_display_text,
        mask_display_text_with_map, next_word_boundary, prev_word_boundary,
        resolve_display_offset_to_raw, resolve_raw_offset_to_display, vertical_key_event,
        EditHistory, EditSnapshot, InputEvent, MAX_UNDO_HISTORY,
    };

    #[test]
    fn vertical_key_event_supports_multi_step_history_and_completion_priority() {
        // Completion nav always takes precedence.
        assert_eq!(vertical_key_event(true, true, true, true), Some(InputEvent::NavUp));
        assert_eq!(vertical_key_event(true, false, true, false), Some(InputEvent::NavDown));

        // Empty composer starts history on Up; Down does nothing when not browsing history.
        assert_eq!(vertical_key_event(false, true, false, true), Some(InputEvent::HistoryUp));
        assert_eq!(vertical_key_event(false, true, false, false), None);

        // Once history_active is true, non-empty recalled prompts continue cycling both ways.
        assert_eq!(vertical_key_event(false, false, true, true), Some(InputEvent::HistoryUp));
        assert_eq!(vertical_key_event(false, false, true, false), Some(InputEvent::HistoryDown));

        // Once user edits (history_active cleared), Up/Down revert to normal caret movement.
        assert_eq!(vertical_key_event(false, false, false, true), None);
        assert_eq!(vertical_key_event(false, false, false, false), None);
    }

    #[test]
    fn clamp_char_boundary_never_splits_multibyte_utf8() {
        let s = "你好@co";
        assert_eq!(clamp_char_boundary(s, 0), 0);
        assert_eq!(clamp_char_boundary(s, 1), 0);
        assert_eq!(clamp_char_boundary(s, 2), 0);
        assert_eq!(clamp_char_boundary(s, 3), 3);
        assert_eq!(clamp_char_boundary(s, 4), 3);
        assert_eq!(clamp_char_boundary(s, 99), s.len());
    }

    #[test]
    fn word_boundaries_ascii_paths_and_newlines() {
        let s = "hello world";
        assert_eq!(prev_word_boundary(s, 11), 6);
        assert_eq!(prev_word_boundary(s, 6), 0);
        assert_eq!(prev_word_boundary(s, 0), 0);
        assert_eq!(next_word_boundary(s, 0), 5);
        assert_eq!(next_word_boundary(s, 5), 11);
        assert_eq!(next_word_boundary(s, 11), 11);

        let path = "src/main.rs";
        assert_eq!(prev_word_boundary(path, 11), 9); // "rs"
        assert_eq!(prev_word_boundary(path, 9), 8); // "."
        assert_eq!(prev_word_boundary(path, 8), 4); // "main"
        assert_eq!(prev_word_boundary(path, 4), 3); // "/"
        assert_eq!(prev_word_boundary(path, 3), 0); // "src"

        let ml = "foo  \nbar";
        assert_eq!(prev_word_boundary(ml, 6), 5); // across '\n' only
        assert_eq!(prev_word_boundary(ml, 5), 0); // skip spaces + "foo"
        assert_eq!(next_word_boundary(ml, 3), 5); // skip spaces, stop before '\n'
        assert_eq!(next_word_boundary(ml, 5), 6); // step across '\n'
        assert_eq!(next_word_boundary(ml, 6), 9); // "bar"
    }

    #[test]
    fn word_boundaries_cjk_and_mixed_bilingual() {
        let s = "修改main.rs，添加测试";
        let end = s.len();
        let p1 = prev_word_boundary(s, end);
        assert_eq!(&s[p1..end], "添加测试");
        let p2 = prev_word_boundary(s, p1);
        assert_eq!(&s[p2..p1], "，");
        let p3 = prev_word_boundary(s, p2);
        assert_eq!(&s[p3..p2], "rs");
        let p4 = prev_word_boundary(s, p3);
        assert_eq!(&s[p4..p3], ".");
        let p5 = prev_word_boundary(s, p4);
        assert_eq!(&s[p5..p4], "main");
        let p6 = prev_word_boundary(s, p5);
        assert_eq!(&s[p6..p5], "修改");
        assert_eq!(p6, 0);

        let n1 = next_word_boundary(s, 0);
        assert_eq!(&s[..n1], "修改");
        let n2 = next_word_boundary(s, n1);
        assert_eq!(&s[n1..n2], "main");
    }

    #[test]
    fn edit_history_undo_redo_cap_and_clear() {
        let snap = |text: &str| EditSnapshot {
            content: text.to_string(),
            selected_range: text.len()..text.len(),
            selection_reversed: false,
        };
        let mut h = EditHistory::default();
        h.push(snap(""));
        h.push(snap("a"));
        h.push(snap("ab"));

        let cur = snap("abc");
        let u1 = h.undo(cur).unwrap();
        assert_eq!(u1.content, "ab");
        let u2 = h.undo(u1).unwrap();
        assert_eq!(u2.content, "a");

        // Redo walks forward again.
        let r1 = h.redo(u2).unwrap();
        assert_eq!(r1.content, "ab");

        // Pushing a new edit clears redo stack.
        h.push(r1);
        assert!(h.redo(snap("abX")).is_none());

        // Cap at MAX_UNDO_HISTORY.
        h.clear();
        for i in 0..(MAX_UNDO_HISTORY + 25) {
            h.push(snap(&format!("v{i}")));
        }
        assert_eq!(h.undo.len(), MAX_UNDO_HISTORY);
        assert_eq!(h.undo.front().unwrap().content, "v25");

        // Clear wipes both stacks.
        h.clear();
        assert!(h.undo(snap("x")).is_none());
        assert!(h.redo(snap("x")).is_none());
    }

    #[test]
    fn mask_display_text_uses_uniform_bullets_and_bidirectional_utf8_mapping() {
        for s in ["", "sk-test-1234", "café", "aé中🔑b", "秘钥abc🔑£Ж🚀"] {
            let (masked, map) = mask_display_text_with_map(s);
            assert_eq!(masked, mask_display_text(s));
            assert_eq!(masked.chars().count(), s.chars().count());
            assert!(masked.chars().all(|ch| ch == '•'));
            if !s.is_empty() {
                assert_ne!(masked, s);
            }

            // Every raw char boundary round-trips cleanly raw -> display -> raw.
            let mut raw_boundaries: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
            raw_boundaries.push(s.len());
            for &raw_off in &raw_boundaries {
                let disp = resolve_raw_offset_to_display(s, Some(&map), raw_off);
                assert!(
                    masked.is_char_boundary(disp),
                    "raw_off={raw_off} mapped to non-boundary disp={disp} in {s:?}"
                );
                let back = resolve_display_offset_to_raw(s, Some(&map), disp);
                assert_eq!(back, raw_off, "round-trip mismatch for {s:?} at raw_off={raw_off}");
            }

            // Every possible display byte offset (including interior bytes & out-of-bounds)
            // always maps to a valid UTF-8 char boundary in `s`.
            for disp_off in 0..=(masked.len() + 4) {
                let raw_off = resolve_display_offset_to_raw(s, Some(&map), disp_off);
                assert!(
                    raw_off <= s.len() && s.is_char_boundary(raw_off),
                    "disp_off={disp_off} produced invalid raw_off={raw_off} for {s:?}"
                );
            }
        }
    }

    #[test]
    fn masked_click_selection_and_edit_with_2byte_and_4byte_utf8_never_panics() {
        // 1-byte ('a','b'), 2-byte ('é'), 3-byte ('秘'), 4-byte ('🔑')
        let raw = "aé秘🔑b";
        let (masked, map) = mask_display_text_with_map(raw);
        assert_eq!(masked, "•••••");

        // Simulate clicking between every pair of masked bullets and inserting/deleting.
        let disp_boundaries: Vec<usize> = masked
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(masked.len()))
            .collect();
        assert_eq!(disp_boundaries, vec![0, 3, 6, 9, 12, 15]);

        let raw_clicks: Vec<usize> = disp_boundaries
            .iter()
            .map(|&d| resolve_display_offset_to_raw(raw, Some(&map), d))
            .collect();
        assert_eq!(raw_clicks, vec![0, 1, 3, 6, 10, 11]);

        // Select 'é' (click index 1 -> 2) and replace with 'X'.
        let (edited_2byte, caret) = apply_text_edit(raw, raw_clicks[1]..raw_clicks[2], "X");
        assert_eq!(edited_2byte, "aX秘🔑b");
        assert_eq!(caret, 2);

        // Select '🔑' (click index 3 -> 4) and delete (backspace/cut).
        let (edited_4byte, caret) = apply_text_edit(raw, raw_clicks[3]..raw_clicks[4], "");
        assert_eq!(edited_4byte, "aé秘b");
        assert_eq!(caret, 6);

        // Select across 2-byte and 4-byte chars ("é秘🔑") and paste a new key chunk.
        let (edited_span, caret) = apply_text_edit(raw, raw_clicks[1]..raw_clicks[4], "sk");
        assert_eq!(edited_span, "askb");
        assert_eq!(caret, 3);

        // Marked IME range mapping on masked input never underflows `masked.len() - m_end`.
        let m_start = resolve_raw_offset_to_display(raw, Some(&map), raw_clicks[1]);
        let m_end = resolve_raw_offset_to_display(raw, Some(&map), raw_clicks[4]);
        assert_eq!((m_start, m_end), (3, 12));
        assert!(m_start <= m_end && m_end <= masked.len());
        assert_eq!(m_start + (m_end - m_start) + (masked.len() - m_end), masked.len());

        // Defensive clamp: even intentionally corrupted mid-UTF-8 offsets inside 'é' (2) or
        // '🔑' (7..9) clamp cleanly instead of panicking in replace_text_in_range.
        let clamped = clamp_range(raw, 2..8);
        assert!(raw.is_char_boundary(clamped.start) && raw.is_char_boundary(clamped.end));
        let (safe_edit, _) = apply_text_edit(raw, 2..8, "!");
        assert_eq!(safe_edit, "a!🔑b");

        // Stale layout map after content shrinks still clamps safely against shorter content.
        let shorter = "aé";
        let safe_raw = resolve_display_offset_to_raw(shorter, Some(&map), 15);
        assert_eq!(safe_raw, shorter.len());
        assert!(shorter.is_char_boundary(safe_raw));
    }

    #[test]
    fn enter_shift_enter_ctrl_enter_respect_ime_completion_and_modes() {
        use super::{
            copy_action_decision, enter_action_decision, newline_action_decision,
            submit_action_decision, CopyDecision, EnterDecision, NewlineDecision, SubmitDecision,
        };

        // Active IME composition (`marked_range.is_some()`) ALWAYS propagates so Windows
        // TranslateMessage commits the composition and never prematurely submits.
        assert_eq!(enter_action_decision(true, false, true, true), EnterDecision::PropagateForIme);
        assert_eq!(enter_action_decision(true, true, true, true), EnterDecision::PropagateForIme);
        assert_eq!(enter_action_decision(true, false, false, false), EnterDecision::PropagateForIme);
        assert_eq!(newline_action_decision(true, true), NewlineDecision::PropagateForIme);
        assert_eq!(submit_action_decision(true), SubmitDecision::PropagateForIme);

        // Completion popup open (`capture_nav`) always accepts instead of submitting.
        assert_eq!(enter_action_decision(false, true, true, true), EnterDecision::AcceptCompletion);
        assert_eq!(enter_action_decision(false, true, true, false), EnterDecision::AcceptCompletion);

        // Chat composer (`multiline = true, enter_to_submit = true`): Enter submits, Shift+Enter inserts newline.
        assert_eq!(enter_action_decision(false, false, true, true), EnterDecision::Submit);
        assert_eq!(newline_action_decision(false, true), NewlineDecision::InsertNewline);
        assert_eq!(submit_action_decision(false), SubmitDecision::Submit);

        // Modal textarea (`multiline = true, enter_to_submit = false`, e.g. RoomForm custom_prompt): Enter inserts newline.
        assert_eq!(enter_action_decision(false, false, true, false), EnterDecision::InsertNewline);
        assert_eq!(newline_action_decision(false, true), NewlineDecision::InsertNewline);

        // Single-line inputs (`multiline = false`): Enter submits, Shift+Enter is ignored.
        assert_eq!(enter_action_decision(false, false, false, false), EnterDecision::Submit);
        assert_eq!(newline_action_decision(false, false), NewlineDecision::Ignore);

        // Copy: masked never leaks or propagates; unmasked empty propagates (for chat selection Ctrl+C);
        // unmasked non-empty copies local selection.
        assert_eq!(copy_action_decision(true, true), CopyDecision::IgnoreMasked);
        assert_eq!(copy_action_decision(true, false), CopyDecision::IgnoreMasked);
        assert_eq!(copy_action_decision(false, false), CopyDecision::PropagateEmpty);
        assert_eq!(copy_action_decision(false, true), CopyDecision::CopySelection);
    }

    #[test]
    fn clipboard_paste_classification_and_image_extensions() {
        use std::path::{Path, PathBuf};

        use gpui::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Image, ImageFormat};

        use super::{classify_clipboard_paste, is_supported_image_path, PastePayload};

        // Supported image extensions (case-insensitive).
        for ok in ["a.png", "B.JPG", "c.JPEG", "d.gif", "e.WebP", "f.bmp"] {
            assert!(is_supported_image_path(Path::new(ok)), "expected supported: {ok}");
        }
        for bad in ["a.txt", "b.rs", "c.svg", "d.pdf", "noext", "dir/"] {
            assert!(!is_supported_image_path(Path::new(bad)), "expected unsupported: {bad}");
        }

        let sample_img = Image::from_bytes(ImageFormat::Png, vec![1, 2, 3, 4]);

        // 1. Non-empty text + image (Excel/Word): text ALWAYS wins so tables paste as text.
        let text_and_img = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new("cell1\tcell2".into())),
                ClipboardEntry::Image(sample_img.clone()),
            ],
        };
        assert_eq!(
            classify_clipboard_paste(&text_and_img, true),
            PastePayload::Text("cell1\tcell2".into())
        );

        // 2. Empty, whitespace-only, or U+FFFC object-replacement string + image: image wins.
        for placeholder in ["", " ", "\n\t", "\u{FFFC}", " \u{FFFC}\n"] {
            let placeholder_and_img = ClipboardItem {
                entries: vec![
                    ClipboardEntry::String(ClipboardString::new(placeholder.into())),
                    ClipboardEntry::Image(sample_img.clone()),
                ],
            };
            assert!(
                matches!(
                    classify_clipboard_paste(&placeholder_and_img, true),
                    PastePayload::Image(ref img) if img.as_ref() == &sample_img
                ),
                "expected image to win over placeholder text {placeholder:?}"
            );
        }
        // Whitespace-only string WITHOUT an image still pastes as text via fallback.
        let whitespace_only = ClipboardItem {
            entries: vec![ClipboardEntry::String(ClipboardString::new("   ".into()))],
        };
        assert_eq!(
            classify_clipboard_paste(&whitespace_only, true),
            PastePayload::Text("   ".into())
        );
        let empty_text_and_img = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new(String::new())),
                ClipboardEntry::Image(sample_img.clone()),
            ],
        };

        // 3. ExternalPaths with mixed image + non-image files: picks only supported images.
        let mixed_paths = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                [
                    PathBuf::from("C:/tmp/notes.txt"),
                    PathBuf::from("C:/tmp/shot.PNG"),
                    PathBuf::from("C:/tmp/diagram.webp"),
                ]
                .into_iter()
                .collect(),
            ))],
        };
        assert_eq!(
            classify_clipboard_paste(&mixed_paths, true),
            PastePayload::ImagePaths(vec![
                PathBuf::from("C:/tmp/shot.PNG"),
                PathBuf::from("C:/tmp/diagram.webp"),
            ])
        );

        // 4. ExternalPaths with non-image files only: falls back to text.
        let txt_only = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                [PathBuf::from("C:/tmp/readme.md")].into_iter().collect(),
            ))],
        };
        assert_eq!(
            classify_clipboard_paste(&txt_only, true),
            PastePayload::Text("C:/tmp/readme.md".into())
        );

        // 5. accept_images = false (search/settings/title): never emits Image or ImagePaths.
        assert_eq!(classify_clipboard_paste(&empty_text_and_img, false), PastePayload::None);
        assert_eq!(
            classify_clipboard_paste(&mixed_paths, false),
            PastePayload::Text("C:/tmp/notes.txtC:/tmp/shot.PNGC:/tmp/diagram.webp".into())
        );
    }

    #[test]
    fn line_bounds_and_empty_home_end_propagation() {
        use super::{line_bounds, should_propagate_home_end};

        assert!(should_propagate_home_end(true, false));
        assert!(should_propagate_home_end(false, true));
        assert!(!should_propagate_home_end(false, false));

        let multi = "first line\n第二行测试\nthird";
        assert_eq!(&multi[line_bounds(multi, 0)], "first line");
        assert_eq!(&multi[line_bounds(multi, 5)], "first line");
        assert_eq!(&multi[line_bounds(multi, 10)], "first line");
        assert_eq!(&multi[line_bounds(multi, 11)], "第二行测试");
        assert_eq!(&multi[line_bounds(multi, 14)], "第二行测试");
        assert_eq!(&multi[line_bounds(multi, multi.len())], "third");
        assert_eq!(line_bounds("", 0), 0..0);
    }
}
