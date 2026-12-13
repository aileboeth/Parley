//! Single-line and soft-wrapping multi-line text input for GPUI 0.3, with IME support
//! (Chinese input methods), selection, clipboard and keyboard navigation.

use std::ops::Range;

use gpui::{
    actions, div, fill, point, prelude::*, px, relative, size, App, Bounds, ClipboardItem,
    ContentMask, Context, CursorStyle, ElementId, ElementInputHandler, Entity, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollEvent,
    SharedString, Style, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, WrappedLine,
};
use unicode_segmentation::UnicodeSegmentation;

use super::theme::{self, c};

actions!(
    parley_input,
    [
        Backspace, Delete, Left, Right, Up, Down, SelectLeft, SelectRight, SelectUp, SelectDown,
        SelectAll, Home, End, Paste, Cut, Copy, Newline, Submit, Cancel, Tab
    ]
);

const CONTEXT: &str = "TextInput";

pub fn bind_keys(cx: &mut App) {
    let ctx = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-up", SelectUp, ctx),
        KeyBinding::new("shift-down", SelectDown, ctx),
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("shift-insert", Paste, ctx),
        KeyBinding::new("ctrl-x", Cut, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("enter", Newline, ctx),
        KeyBinding::new("ctrl-enter", Submit, ctx),
        KeyBinding::new("escape", Cancel, ctx),
        KeyBinding::new("tab", Tab, ctx),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Changed,
    /// Enter in a single-line input, Ctrl+Enter in a multi-line one.
    Submit,
    Cancel,
    /// While a completion list is open (`set_capture_nav(true)`): Up / Down move in it,
    /// Enter or Tab accepts the highlighted entry.
    NavUp,
    NavDown,
    Accept,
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
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: String,
    placeholder: SharedString,
    multiline: bool,
    rows: usize,
    /// Grow with the content up to this many rows (multi-line only; `rows` is the minimum).
    max_rows: usize,
    /// Rows the content occupied at the last paint (wrapped lines included).
    visual_rows: usize,
    capture_nav: bool,
    font_px: f32,
    line_px: f32,
    mono: bool,
    bare: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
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
            rows,
            max_rows: rows,
            visual_rows: 1,
            capture_nav: false,
            font_px: theme::p().TEXT_MD,
            line_px: 20.,
            mono: false,
            bare: false,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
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

    /// Replace a byte range (e.g. a half-typed `@co`) and put the caret after the new text.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let start = clamp_char_boundary(&self.content, range.start);
        let end = clamp_char_boundary(&self.content, range.end).max(start);
        self.content = format!("{}{}{}", &self.content[..start], text, &self.content[end..]);
        let caret = start + text.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    /// Route Up / Down / Enter / Tab to the owner's completion list instead of the text.
    pub fn set_capture_nav(&mut self, on: bool) {
        self.capture_nav = on;
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.content = text.into();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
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
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if self.capture_nav {
            cx.emit(InputEvent::NavUp);
            return;
        }
        let target = self.vertical_target(-1.0);
        self.move_to(target, cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if self.capture_nav {
            cx.emit(InputEvent::NavDown);
            return;
        }
        let target = self.vertical_target(1.0);
        self.move_to(target, cx);
    }

    fn tab(&mut self, _: &Tab, _: &mut Window, cx: &mut Context<Self>) {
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
        cx.notify();
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        let cur = self.cursor_offset();
        let line_start = self.content[..cur].rfind('\n').map(|i| i + 1).unwrap_or(0);
        self.move_to(line_start, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        let cur = self.cursor_offset();
        let line_end = self.content[cur..]
            .find('\n')
            .map(|i| cur + i)
            .unwrap_or(self.content.len());
        self.move_to(line_end, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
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
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if next == self.cursor_offset() {
                return;
            }
            self.select_to(next, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.capture_nav {
            cx.emit(InputEvent::Accept);
        } else if self.multiline {
            self.replace_text_in_range(None, "\n", window, cx);
        } else {
            cx.emit(InputEvent::Submit);
        }
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Submit);
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Cancel);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace("\r\n", "\n");
            let text = if self.multiline { text } else { text.replace('\n', " ") };
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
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
        } else if event.click_count >= 2 {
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
        self.scroll.y = (self.scroll.y - delta.y).clamp(px(0.), max);
        cx.notify();
    }

    // --- offsets ---

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        if self.capture_nav {
            cx.emit(InputEvent::Changed);
        }
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn select_word_at(&mut self, offset: usize, cx: &mut Context<Self>) {
        let mut start = 0;
        for (idx, word) in self.content.split_word_bound_indices() {
            if idx <= offset && offset <= idx + word.len() {
                start = idx;
                self.selected_range = start..idx + word.len();
                self.selection_reversed = false;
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
        let laid = layout
            .lines
            .iter()
            .find(|l| offset >= l.start && offset <= l.end)
            .or(layout.lines.last())?;
        let local = offset.saturating_sub(laid.start).min(laid.end - laid.start);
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
        (laid.start + ix).min(laid.end)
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
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content = format!("{}{}{}", &self.content[..range.start], new_text, &self.content[range.end..]);
        let caret = range.start + new_text.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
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
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content = format!("{}{}{}", &self.content[..range.start], new_text, &self.content[range.end..]);
        self.marked_range = if new_text.is_empty() {
            None
        } else {
            Some(range.start..range.start + new_text.len())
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
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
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
        let (text, color): (SharedString, gpui::Hsla) = if placeholder {
            (input.placeholder.clone(), c(theme::p().PLACEHOLDER).into())
        } else {
            (input.content.clone().into(), style.color)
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
            Some(m) => vec![
                TextRun { len: m.start, ..base.clone() },
                TextRun {
                    len: m.end - m.start,
                    underline: Some(UnderlineStyle { color: Some(color), thickness: px(1.), wavy: false }),
                    ..base.clone()
                },
                TextRun { len: text.len() - m.end, ..base },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect(),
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

        // Cursor / selection geometry (relative to the text origin).
        let point_for = |offset: usize| -> Point<Pixels> {
            if placeholder {
                return point(px(0.), px(0.));
            }
            let laid = lines
                .iter()
                .find(|l| offset >= l.start && offset <= l.end)
                .or(lines.last());
            match laid {
                Some(l) => {
                    let local = offset.saturating_sub(l.start).min(l.end - l.start);
                    let p = l.line.position_for_index(local, line_height).unwrap_or_default();
                    point(p.x, p.y + l.y)
                }
                None => point(px(0.), px(0.)),
            }
        };
        let cursor_pt = point_for(input.cursor_offset());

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
            let (s, e) = (input.selected_range.start, input.selected_range.end);
            for l in &lines {
                if e < l.start || s > l.end {
                    continue;
                }
                let ls = s.max(l.start);
                let le = e.min(l.end);
                let p1 = point_for(ls);
                let p2 = point_for(le);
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

        InputPrepaint { lines, line_height, placeholder, scroll, selection, cursor }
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
        let scroll = prepaint.scroll;
        let content_h = lines.last().map(|l| l.y + l.height).unwrap_or(line_height);
        let rows = if placeholder { 1 } else { ((content_h / line_height).ceil() as usize).max(1) };
        let grew = self.input.update(cx, |input, _| {
            input.scroll = scroll;
            input.layout = Some(InputLayout { lines, bounds, line_height, placeholder });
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
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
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

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::clamp_char_boundary;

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
}
