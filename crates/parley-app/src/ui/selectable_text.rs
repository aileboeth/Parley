//! Selectable, link-aware Markdown text for chat messages in GPUI 0.3.
//!
//! Architecture:
//! - `ChatSelectionHandle` (owned by `Workbench`) stores single-message cross-block selection
//!   state (`anchor`, `head`, `cached_text`, drag state, link tooltip state) plus the current
//!   frame's painted block registry.
//! - `SelectableText` wraps GPUI's `StyledText` directly (`request_layout` delegates 1:1 to
//!   `StyledText`, preserving exact Taffy 0.16 leaf sizing and `.whitespace_nowrap()` in fenced
//!   code blocks). It paints in 3 passes using `TextLayout::paint_background`, per-visual-subline
//!   selection quads, and `TextLayout::paint_foreground`.
//! - `ChatSelectionHost` wraps the virtualised `list(...)` in `render_timeline` and owns all
//!   mouse listeners centrally (4 listeners total per frame regardless of message/block count),
//!   providing smooth single-message cross-block drag selection, UAX #29 double-click word
//!   selection, triple-click block selection, 3px drag-vs-click link disambiguation, and 500ms
//!   hover link tooltips via `window.set_tooltip`.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    fill, point, px, size, AnyElement, AnyTooltip, AnyView, App, Bounds, ClipboardItem,
    CursorStyle, DispatchPhase, Element, ElementId, FocusHandle, GlobalElementId, Hitbox,
    HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, SharedString, StyledText, TextLayout,
    Window, WrapBoundary, WrappedLineLayout,
};
use unicode_segmentation::UnicodeSegmentation;

use super::components::tip;
use super::i18n::Lang;
use super::markdown::{LinkTarget, MarkdownCallbacks};
use super::theme::{self, c};

/// Minimum pointer travel (in logical pixels) before a press turns into a text drag
/// and suppresses link activation on release.
const DRAG_THRESHOLD_PX: f32 = 3.0;
const TOOLTIP_DELAY_MS: u64 = 500;

/// Deterministic, monotonically ordered key for every selectable text leaf in a room.
///
/// Messages are ordered by ascending `msg_id`, and leaves within a message are assigned
/// sequential `block_ix` values in visual document order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockKey {
    pub msg_id: i64,
    pub block_ix: usize,
}

/// `block_ix` where the text of a reply starts. The steps above it have the keys below, so that a
/// selection dragged from the steps into the reply runs in the order it is read.
pub const REPLY_BLOCKS: usize = 1_000_000_000;

/// First `block_ix` of a step in the process above a reply.
pub fn step_blocks(step_no: i64) -> usize {
    (step_no.max(0) as usize * 10_000).min(REPLY_BLOCKS - 10_000)
}

/// A UTF-8 byte position within a specific selectable block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub block: BlockKey,
    pub byte_offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DragMode {
    Char,
    Word {
        anchor_block: BlockKey,
        anchor_range: Range<usize>,
    },
    Block {
        anchor_block: BlockKey,
        anchor_len: usize,
    },
}

struct DragState {
    button_down_pos: Point<Pixels>,
    started_on_link: Option<(BlockKey, usize)>,
    exceeded_threshold: bool,
    mode: DragMode,
    msg_id: i64,
}

struct LinkTooltipState {
    seq: u64,
    target: (BlockKey, usize),
    view: Option<AnyView>,
    mouse_pos: Point<Pixels>,
}

struct PaintedBlock {
    key: BlockKey,
    text: SharedString,
    separator_before: &'static str,
    hitbox: Hitbox,
    bounds: Bounds<Pixels>,
    clip_bounds: Bounds<Pixels>,
    layout: TextLayout,
    links: Vec<(Range<usize>, LinkTarget)>,
    on_open_url: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    on_open_file: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    lang: Lang,
}

struct ChatSelection {
    workbench_focus: FocusHandle,
    anchor: Option<TextPoint>,
    head: Option<TextPoint>,
    drag: Option<DragState>,
    /// Cached selected plain text so `Ctrl+C` still works after scrolling the message offscreen.
    cached_text: Option<String>,
    hovered_link: Option<(BlockKey, usize)>,
    tooltip_seq: u64,
    tooltip: Option<LinkTooltipState>,
    painted_blocks: Vec<PaintedBlock>,
}

impl ChatSelection {
    fn new(workbench_focus: FocusHandle) -> Self {
        Self {
            workbench_focus,
            anchor: None,
            head: None,
            drag: None,
            cached_text: None,
            hovered_link: None,
            tooltip_seq: 0,
            tooltip: None,
            painted_blocks: Vec::new(),
        }
    }

    fn has_active_selection(&self) -> bool {
        matches!((self.anchor, self.head), (Some(a), Some(h)) if a != h)
            || self.cached_text.as_ref().is_some_and(|s| !s.is_empty())
    }

    fn clear_selection(&mut self) -> bool {
        let had = self.anchor.is_some()
            || self.head.is_some()
            || self.drag.is_some()
            || self.cached_text.is_some();
        self.anchor = None;
        self.head = None;
        self.drag = None;
        self.cached_text = None;
        had
    }

    fn clear_tooltip(&mut self) -> bool {
        let had_visible = self.tooltip.as_ref().is_some_and(|t| t.view.is_some());
        self.tooltip_seq = self.tooltip_seq.wrapping_add(1);
        self.tooltip = None;
        self.hovered_link = None;
        had_visible
    }

    fn is_link_hovered_at(
        &self,
        target: (BlockKey, usize),
        pos: Point<Pixels>,
        window: &Window,
    ) -> bool {
        if !window.is_window_hovered() {
            return false;
        }
        self.block_by_key(target.0).is_some_and(|b| {
            b.hitbox.is_hovered(window)
                && b.clip_bounds.contains(&pos)
                && strict_link_index_at(b, pos) == Some(target.1)
        })
    }

    fn selection_range_for(&self, key: BlockKey, text_len: usize) -> Option<Range<usize>> {
        let (Some(a), Some(h)) = (self.anchor, self.head) else {
            return None;
        };
        selection_range_for_block(a, h, key, text_len)
    }

    fn recompute_cached_text(&mut self) {
        let (Some(a), Some(h)) = (self.anchor, self.head) else {
            self.cached_text = None;
            return;
        };
        if a == h {
            self.cached_text = None;
            return;
        }
        let msg_id = a.block.msg_id;
        let blocks: Vec<(BlockKey, &str, &str)> = self
            .painted_blocks
            .iter()
            .filter(|b| b.key.msg_id == msg_id)
            .map(|b| (b.key, b.text.as_ref(), b.separator_before))
            .collect();
        if !blocks.is_empty() {
            self.cached_text = assemble_selected_text(a, h, &blocks);
        }
    }

    fn block_by_key(&self, key: BlockKey) -> Option<&PaintedBlock> {
        self.painted_blocks.iter().find(|b| b.key == key)
    }
}

/// Shared handle to chat message text selection state (owned by `Workbench`).
#[derive(Clone)]
pub struct ChatSelectionHandle(Rc<RefCell<ChatSelection>>);

impl ChatSelectionHandle {
    pub fn new(workbench_focus: FocusHandle) -> Self {
        Self(Rc::new(RefCell::new(ChatSelection::new(workbench_focus))))
    }

    /// True if any non-empty chat text is currently selected.
    #[allow(dead_code)]
    pub fn has_selection(&self) -> bool {
        self.0.borrow().has_active_selection()
    }

    /// Message ID owning the active selection, if any.
    #[allow(dead_code)]
    pub fn selected_msg_id(&self) -> Option<i64> {
        let st = self.0.borrow();
        if !st.has_active_selection() {
            return None;
        }
        st.anchor.map(|p| p.block.msg_id)
    }

    /// Currently selected plain text (cached so `Ctrl+C` survives scrolling offscreen).
    pub fn selected_text(&self) -> Option<String> {
        self.0
            .borrow()
            .cached_text
            .clone()
            .filter(|s| !s.is_empty())
    }

    /// Clear selection and any active drag. Returns `true` if anything was cleared.
    pub fn clear(&self) -> bool {
        let mut st = self.0.borrow_mut();
        let cleared_sel = st.clear_selection();
        let cleared_tip = st.clear_tooltip();
        cleared_sel || cleared_tip
    }

    /// Clear selection only if it belongs to `msg_id`.
    #[allow(dead_code)]
    pub fn clear_if_msg(&self, msg_id: i64) -> bool {
        let mut st = self.0.borrow_mut();
        let matches_anchor = st.anchor.is_some_and(|p| p.block.msg_id == msg_id);
        let matches_drag = st.drag.as_ref().is_some_and(|d| d.msg_id == msg_id);
        if matches_anchor || matches_drag {
            st.clear_selection()
        } else {
            false
        }
    }

    /// Clear selection only if it belongs to any ID in `msg_ids`.
    pub fn clear_if_msg_in(&self, msg_ids: &[i64]) -> bool {
        if msg_ids.is_empty() {
            return false;
        }
        let mut st = self.0.borrow_mut();
        let matches_anchor = st.anchor.is_some_and(|p| msg_ids.contains(&p.block.msg_id));
        let matches_drag = st.drag.as_ref().is_some_and(|d| msg_ids.contains(&d.msg_id));
        if matches_anchor || matches_drag {
            st.clear_selection()
        } else {
            false
        }
    }
}

/// Selectable text leaf wrapping GPUI's `StyledText` with zero extra layout wrappers.
pub struct SelectableText {
    key: BlockKey,
    text: StyledText,
    plain_text: SharedString,
    separator_before: &'static str,
    selection: ChatSelectionHandle,
    links: Vec<(Range<usize>, LinkTarget)>,
    on_open_url: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    on_open_file: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    lang: Lang,
}

impl SelectableText {
    pub fn new(
        key: BlockKey,
        text: StyledText,
        plain_text: SharedString,
        selection: ChatSelectionHandle,
    ) -> Self {
        Self {
            key,
            text,
            plain_text,
            separator_before: "\n\n",
            selection,
            links: Vec::new(),
            on_open_url: None,
            on_open_file: None,
            lang: Lang::Zh,
        }
    }

    /// Separator inserted before this block when joining multi-block copied text
    /// (e.g. `"\n\n"` for paragraphs/code, `"\n"` for list items/table rows, `"\t"` for table cells).
    pub fn with_separator_before(mut self, sep: &'static str) -> Self {
        self.separator_before = sep;
        self
    }

    /// Attach clickable URL / `file:line` ranges and callbacks (preserving 3px drag suppression).
    pub fn with_links(
        mut self,
        links: Vec<(Range<usize>, LinkTarget)>,
        callbacks: &MarkdownCallbacks,
        lang: Lang,
    ) -> Self {
        self.links = links;
        self.on_open_url = callbacks.on_open_url.clone();
        self.on_open_file = callbacks.on_open_file.clone();
        self.lang = lang;
        self
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.text.request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.text.prepaint(None, inspector_id, bounds, state, window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let text_layout = self.text.layout().clone();
        let clip_bounds = window.content_mask().bounds;
        let mouse_pos = window.mouse_position();

        // Register painted geometry and read current selection / drag state in one brief borrow.
        let (sel_range, over_link) = {
            let mut st = self.selection.0.borrow_mut();
            let sel_range = st.selection_range_for(self.key, self.plain_text.len());
            let over_link = st.drag.is_none()
                && !self.links.is_empty()
                && clip_bounds.contains(&mouse_pos)
                && strict_byte_index_for_position(&text_layout, &self.plain_text, mouse_pos)
                    .is_some_and(|ix| self.links.iter().any(|(r, _)| r.contains(&ix)));
            st.painted_blocks.push(PaintedBlock {
                key: self.key,
                text: self.plain_text.clone(),
                separator_before: self.separator_before,
                hitbox: hitbox.clone(),
                bounds,
                clip_bounds,
                layout: text_layout.clone(),
                links: std::mem::take(&mut self.links),
                on_open_url: self.on_open_url.take(),
                on_open_file: self.on_open_file.take(),
                lang: self.lang,
            });
            (sel_range, over_link)
        };

        window.set_cursor_style(
            if over_link {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            },
            hitbox,
        );

        // 3-layer paint: run backgrounds (inline code pills) -> selection quads -> glyphs/decorations.
        let _ = text_layout.paint_background(window, cx);
        if let Some(range) = sel_range {
            if !self.plain_text.is_empty() {
                let sel_color = Hsla::from(c(theme::p().BLUE)).opacity(0.22);
                paint_selection_rects(&text_layout, &self.plain_text, range, sel_color, window);
            }
        }
        let _ = text_layout.paint_foreground(window, cx);
    }
}

/// Timeline wrapper that owns centralized mouse/tooltip dispatch for all visible `SelectableText`
/// blocks inside a virtualised `list(...)`.
pub struct ChatSelectionHost {
    selection: ChatSelectionHandle,
    child: AnyElement,
    on_right_click_copy: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
}

impl ChatSelectionHost {
    pub fn new(selection: ChatSelectionHandle, child: impl IntoElement) -> Self {
        Self {
            selection,
            child: child.into_any_element(),
            on_right_click_copy: None,
        }
    }

    pub fn with_on_right_click_copy(
        mut self,
        cb: impl Fn(String, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_right_click_copy = Some(Rc::new(cb));
        self
    }
}

impl Element for ChatSelectionHost {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);

        let active_tip = {
            let st = self.selection.0.borrow();
            st.tooltip
                .as_ref()
                .and_then(|tt| tt.view.clone().map(|view| (tt.seq, tt.target, tt.mouse_pos, view)))
        };
        if let Some((seq, target, mouse_position, view)) = active_tip {
            let weak_sel = Rc::downgrade(&self.selection.0);
            window.set_tooltip(AnyTooltip {
                view,
                mouse_position,
                check_visible_and_update: Rc::new(move |_, window, _| {
                    let Some(sel_rc) = weak_sel.upgrade() else {
                        return false;
                    };
                    let mut st = sel_rc.borrow_mut();
                    let still_valid = st.drag.is_none()
                        && st.tooltip.as_ref().is_some_and(|t| t.seq == seq)
                        && st.is_link_hovered_at(target, window.mouse_position(), window);
                    if !still_valid && st.tooltip.as_ref().is_some_and(|t| t.seq == seq) {
                        st.clear_tooltip();
                    }
                    still_valid
                }),
            });
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        {
            self.selection.0.borrow_mut().painted_blocks.clear();
        }
        self.child.paint(window, cx);

        // Keep cached selection text synced with live streaming edits while the selected message
        // is on screen (preserving the cache only when scrolled offscreen), and clear any link
        // tooltip whose underlying block shifted away or disappeared.
        {
            let mouse_pos = window.mouse_position();
            let mut st = self.selection.0.borrow_mut();
            if st.drag.is_none() {
                if let (Some(a), Some(h)) = (st.anchor, st.head) {
                    if a != h {
                        let msg_id = a.block.msg_id;
                        if st.painted_blocks.iter().any(|b| b.key.msg_id == msg_id) {
                            st.recompute_cached_text();
                            if st.cached_text.is_none() {
                                st.anchor = None;
                                st.head = None;
                            }
                        }
                    }
                }
            }
            if let Some(target) = st.tooltip.as_ref().map(|t| t.target) {
                let still_under_mouse = window.is_window_hovered()
                    && st.block_by_key(target.0).is_some_and(|b| {
                        b.clip_bounds.contains(&mouse_pos)
                            && strict_link_index_at(b, mouse_pos) == Some(target.1)
                    });
                if !still_under_mouse {
                    st.clear_tooltip();
                }
            }
        }

        // 1. MouseDown: Capture clears tooltip on any button and clears selection on Left
        //    click-outside (never stopping propagation); Bubble initiates drag / Shift-extend /
        //    double-click word / triple-click block.
        let sel_down = self.selection.clone();
        let on_rc_copy = self.on_right_click_copy.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if event.button != MouseButton::Left {
                if phase == DispatchPhase::Capture {
                    let cleared_tip = sel_down.0.borrow_mut().clear_tooltip();
                    if cleared_tip {
                        window.refresh();
                    }
                } else if phase == DispatchPhase::Bubble && event.button == MouseButton::Right {
                    let copy_text = {
                        let st = sel_down.0.borrow();
                        let selected_msg = st.anchor.map(|p| p.block.msg_id);
                        let over_selected_msg = selected_msg.is_some_and(|mid| {
                            st.painted_blocks.iter().any(|b| {
                                b.key.msg_id == mid
                                    && b.hitbox.is_hovered(window)
                                    && b.clip_bounds.contains(&event.position)
                            })
                        });
                        if over_selected_msg {
                            st.cached_text.clone().filter(|s| !s.is_empty())
                        } else {
                            None
                        }
                    };
                    if let Some(text) = copy_text {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                        if let Some(cb) = &on_rc_copy {
                            cb(text, window, cx);
                        }
                        cx.stop_propagation();
                    }
                }
                return;
            }
            match phase {
                DispatchPhase::Capture => {
                    let should_refresh = {
                        let mut st = sel_down.0.borrow_mut();
                        let hovered_any = st
                            .painted_blocks
                            .iter()
                            .any(|b| b.hitbox.is_hovered(window) && b.clip_bounds.contains(&event.position));
                        if !hovered_any {
                            let cleared_sel = st.clear_selection();
                            let cleared_tip = st.clear_tooltip();
                            cleared_sel || cleared_tip
                        } else {
                            false
                        }
                    };
                    if should_refresh {
                        window.refresh();
                    }
                }
                DispatchPhase::Bubble => {
                    let outcome = {
                        let mut st = sel_down.0.borrow_mut();
                        let hit_idx = st.painted_blocks.iter().position(|b| {
                            b.hitbox.is_hovered(window) && b.clip_bounds.contains(&event.position)
                        });
                        let Some(idx) = hit_idx else {
                            return;
                        };

                        st.clear_tooltip();
                        let (key, text, clicked_offset, started_link) = {
                            let b = &st.painted_blocks[idx];
                            let off = closest_byte_index_for_position(&b.layout, &b.text, event.position);
                            let link = strict_link_index_at(b, event.position);
                            (b.key, b.text.clone(), off, link)
                        };
                        let focus_to_grab = if event.click_count >= 2 || event.modifiers.shift {
                            Some(st.workbench_focus.clone())
                        } else {
                            None
                        };

                        if event.click_count >= 3 {
                            let len = text.len();
                            st.anchor = Some(TextPoint { block: key, byte_offset: 0 });
                            st.head = Some(TextPoint { block: key, byte_offset: len });
                            st.drag = Some(DragState {
                                button_down_pos: event.position,
                                started_on_link: None,
                                exceeded_threshold: true,
                                mode: DragMode::Block { anchor_block: key, anchor_len: len },
                                msg_id: key.msg_id,
                            });
                            st.recompute_cached_text();
                            (focus_to_grab, true)
                        } else if event.click_count == 2 {
                            let range = word_range_at(&text, clicked_offset);
                            st.anchor = Some(TextPoint { block: key, byte_offset: range.start });
                            st.head = Some(TextPoint { block: key, byte_offset: range.end });
                            st.drag = Some(DragState {
                                button_down_pos: event.position,
                                started_on_link: None,
                                exceeded_threshold: true,
                                mode: DragMode::Word { anchor_block: key, anchor_range: range },
                                msg_id: key.msg_id,
                            });
                            st.recompute_cached_text();
                            (focus_to_grab, true)
                        } else if event.modifiers.shift
                            && st.anchor.is_some_and(|a| a.block.msg_id == key.msg_id)
                        {
                            let pt = TextPoint { block: key, byte_offset: clicked_offset };
                            st.head = Some(pt);
                            st.drag = Some(DragState {
                                button_down_pos: event.position,
                                started_on_link: None,
                                exceeded_threshold: true,
                                mode: DragMode::Char,
                                msg_id: key.msg_id,
                            });
                            st.recompute_cached_text();
                            (focus_to_grab, true)
                        } else {
                            let pt = TextPoint { block: key, byte_offset: clicked_offset };
                            let had_prev = st.has_active_selection();
                            st.anchor = Some(pt);
                            st.head = Some(pt);
                            st.cached_text = None;
                            st.drag = Some(DragState {
                                button_down_pos: event.position,
                                started_on_link: started_link.map(|ix| (key, ix)),
                                exceeded_threshold: false,
                                mode: DragMode::Char,
                                msg_id: key.msg_id,
                            });
                            (None, had_prev)
                        }
                    };

                    if let Some(fh) = outcome.0 {
                        window.focus(&fh, cx);
                    }
                    if outcome.1 {
                        window.refresh();
                    }
                }
            }
        });

        // 2. MouseMove: extend active drag within the same message OR track link hover & tooltip.
        let sel_move = self.selection.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            enum MoveAction {
                None,
                Refresh { focus: Option<FocusHandle> },
                ScheduleTooltip { seq: u64, target: (BlockKey, usize), label: String },
            }

            let action = {
                let mut st = sel_move.0.borrow_mut();
                if st.drag.is_some() {
                    if event.pressed_button != Some(MouseButton::Left) {
                        // Safety guard: release stuck drag if button was released outside window.
                        st.drag = None;
                        st.recompute_cached_text();
                        if st.cached_text.is_none() {
                            st.anchor = None;
                            st.head = None;
                        }
                        MoveAction::Refresh { focus: None }
                    } else {
                        let (msg_id, mode, just_exceeded, active_drag) = {
                            let d = st.drag.as_mut().expect("drag checked");
                            let dx = (event.position.x - d.button_down_pos.x).abs();
                            let dy = (event.position.y - d.button_down_pos.y).abs();
                            let crossed = !d.exceeded_threshold
                                && (dx > px(DRAG_THRESHOLD_PX) || dy > px(DRAG_THRESHOLD_PX));
                            if crossed {
                                d.exceeded_threshold = true;
                            }
                            let active = d.exceeded_threshold || d.mode != DragMode::Char;
                            (d.msg_id, d.mode.clone(), crossed, active)
                        };
                        if !active_drag {
                            MoveAction::None
                        } else {
                            let focus = just_exceeded.then(|| st.workbench_focus.clone());
                            if let Some((target_pt, target_text)) =
                                hit_test_in_message(&st.painted_blocks, msg_id, event.position)
                            {
                                let (next_anchor, next_head) = extend_drag_endpoints(
                                    st.anchor,
                                    &mode,
                                    target_pt,
                                    &target_text,
                                );
                                let changed = st.anchor != Some(next_anchor)
                                    || st.head != Some(next_head);
                                if changed || just_exceeded {
                                    st.anchor = Some(next_anchor);
                                    st.head = Some(next_head);
                                    st.recompute_cached_text();
                                    MoveAction::Refresh { focus }
                                } else {
                                    MoveAction::None
                                }
                            } else if focus.is_some() {
                                MoveAction::Refresh { focus }
                            } else {
                                MoveAction::None
                            }
                        }
                    }
                } else {
                    // Not dragging: detect link hover transitions for cursor + delayed tooltip.
                    let hovered = st.painted_blocks.iter().find_map(|b| {
                        if b.hitbox.is_hovered(window) && b.clip_bounds.contains(&event.position) {
                            strict_link_index_at(b, event.position).map(|ix| {
                                let label = link_tooltip_label(&b.links[ix].1, b.lang);
                                ((b.key, ix), label)
                            })
                        } else {
                            None
                        }
                    });
                    let next_key = hovered.as_ref().map(|(k, _)| *k);
                    if next_key == st.hovered_link {
                        MoveAction::None
                    } else {
                        let _ = st.clear_tooltip();
                        st.hovered_link = next_key;
                        if let Some((target, label)) = hovered {
                            st.tooltip_seq = st.tooltip_seq.wrapping_add(1);
                            let seq = st.tooltip_seq;
                            st.tooltip = Some(LinkTooltipState {
                                seq,
                                target,
                                view: None,
                                mouse_pos: event.position,
                            });
                            MoveAction::ScheduleTooltip { seq, target, label }
                        } else {
                            MoveAction::Refresh { focus: None }
                        }
                    }
                }
            };

            match action {
                MoveAction::None => {}
                MoveAction::Refresh { focus } => {
                    if let Some(fh) = focus {
                        window.focus(&fh, cx);
                    }
                    window.refresh();
                }
                MoveAction::ScheduleTooltip { seq, target, label } => {
                    window.refresh();
                    let weak_sel = Rc::downgrade(&sel_move.0);
                    window
                        .spawn(cx, async move |cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(TOOLTIP_DELAY_MS))
                                .await;
                            let _ = cx.update(|window, cx| {
                                let Some(sel_rc) = weak_sel.upgrade() else { return };
                                let current_pos = window.mouse_position();
                                let still_waiting = {
                                    let mut st = sel_rc.borrow_mut();
                                    let waiting = st.drag.is_none()
                                        && st.tooltip.as_ref().is_some_and(|t| t.seq == seq);
                                    if !waiting {
                                        false
                                    } else if st.is_link_hovered_at(target, current_pos, window) {
                                        true
                                    } else {
                                        st.clear_tooltip();
                                        false
                                    }
                                };
                                if !still_waiting {
                                    return;
                                }
                                let view = tip(label)(window, cx);
                                {
                                    let mut st = sel_rc.borrow_mut();
                                    if let Some(t) = st.tooltip.as_mut().filter(|t| t.seq == seq) {
                                        t.view = Some(view);
                                        t.mouse_pos = current_pos;
                                    }
                                }
                                window.refresh();
                            });
                        })
                        .detach();
                }
            }
        });

        // 3. MouseUp (Capture so drag ALWAYS finishes even if released outside the timeline):
        //    fires link callback only on simple clicks (`!exceeded_threshold`), never after drag.
        let sel_up = self.selection.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                return;
            }
            let (open_action, should_refresh) = {
                let mut st = sel_up.0.borrow_mut();
                let Some(drag) = st.drag.take() else {
                    return;
                };
                if !drag.exceeded_threshold && drag.mode == DragMode::Char {
                    st.anchor = None;
                    st.head = None;
                    st.cached_text = None;
                    let open = drag.started_on_link.and_then(|(link_key, link_ix)| {
                        let b = st.block_by_key(link_key)?;
                        if !b.hitbox.is_hovered(window) || !b.clip_bounds.contains(&event.position) {
                            return None;
                        }
                        if strict_link_index_at(b, event.position) != Some(link_ix) {
                            return None;
                        }
                        let target = b.links.get(link_ix)?.1.clone();
                        Some((target, b.on_open_url.clone(), b.on_open_file.clone()))
                    });
                    (open, true)
                } else {
                    st.recompute_cached_text();
                    if st.cached_text.is_none() {
                        st.anchor = None;
                        st.head = None;
                    }
                    (None, true)
                }
            };

            if let Some((target, on_open_url, on_open_file)) = open_action {
                match target {
                    LinkTarget::Url(url) => {
                        if let Some(cb) = on_open_url {
                            cb(url, window, cx);
                        }
                    }
                    LinkTarget::File(spec) => {
                        if let Some(cb) = on_open_file {
                            cb(spec, window, cx);
                        }
                    }
                }
            }
            if should_refresh {
                window.refresh();
            }
        });

        // 4. Scroll: dismiss link tooltip so it never floats stale over scrolled content.
        let sel_scroll = self.selection.clone();
        window.on_mouse_event(move |_: &ScrollEvent, phase, window, _| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let cleared = {
                let mut st = sel_scroll.0.borrow_mut();
                st.hovered_link = None;
                st.clear_tooltip()
            };
            if cleared {
                window.refresh();
            }
        });
    }
}

fn link_tooltip_label(target: &LinkTarget, lang: Lang) -> String {
    match target {
        LinkTarget::Url(u) => u.clone(),
        LinkTarget::File(f) => match lang {
            Lang::Zh => format!("预览文件：{f}"),
            Lang::En => format!("Preview file: {f}"),
        },
    }
}

/// Safe UTF-8 character boundary clamp (never panics on out-of-bounds or interior bytes).
pub(crate) fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Word range around `byte_offset` using Unicode UAX #29 word boundaries (supports ASCII,
/// underscored identifiers, numbers, and CJK).
pub(crate) fn word_range_at(text: &str, byte_offset: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let off = clamp_char_boundary(text, byte_offset);
    let mut last: Option<Range<usize>> = None;
    for (idx, word) in text.split_word_bound_indices() {
        let end = idx + word.len();
        if off >= idx && off < end {
            return idx..end;
        }
        last = Some(idx..end);
    }
    last.unwrap_or(0..text.len())
}

/// Compute the byte range selected inside `key` (whose text length is `text_len`) given
/// ordered or reversed `(anchor, head)` endpoints.
pub(crate) fn selection_range_for_block(
    anchor: TextPoint,
    head: TextPoint,
    key: BlockKey,
    text_len: usize,
) -> Option<Range<usize>> {
    if anchor == head {
        return None;
    }
    let (start, end) = if anchor <= head { (anchor, head) } else { (head, anchor) };
    if start.block.msg_id != key.msg_id || end.block.msg_id != key.msg_id {
        return None;
    }
    if key < start.block || key > end.block {
        return None;
    }
    let s = if key == start.block {
        start.byte_offset.min(text_len)
    } else {
        0
    };
    let e = if key == end.block {
        end.byte_offset.min(text_len)
    } else {
        text_len
    };
    (s < e).then_some(s..e)
}

/// Join selected slices across ordered `(key, text, separator_before)` blocks of one message.
pub(crate) fn assemble_selected_text(
    anchor: TextPoint,
    head: TextPoint,
    blocks: &[(BlockKey, &str, &str)],
) -> Option<String> {
    if anchor == head || blocks.is_empty() {
        return None;
    }
    let (start, end) = if anchor <= head { (anchor, head) } else { (head, anchor) };
    if start.block.msg_id != end.block.msg_id {
        return None;
    }
    let mut ordered: Vec<(BlockKey, &str, &str)> = blocks.to_vec();
    ordered.sort_by_key(|(k, _, _)| *k);

    let mut out = String::new();
    // Buffered separators from empty interior blocks (e.g. empty Markdown table cells) so row
    // `\n` and column `\t` structure is preserved between non-empty slices without trailing tabs.
    let mut pending_seps = String::new();
    for (key, text, sep) in ordered {
        if key.msg_id != start.block.msg_id || key < start.block || key > end.block {
            continue;
        }
        if text.is_empty() {
            if !out.is_empty() && key > start.block && key <= end.block {
                match sep {
                    "\n\n" => {
                        pending_seps.clear();
                        pending_seps.push_str("\n\n");
                    }
                    "\n" => {
                        while pending_seps.ends_with('\t') {
                            pending_seps.pop();
                        }
                        pending_seps.push('\n');
                    }
                    "\t" => pending_seps.push('\t'),
                    _ => {}
                }
            }
            continue;
        }
        if let Some(raw) = selection_range_for_block(anchor, head, key, text.len()) {
            let s = clamp_char_boundary(text, raw.start);
            let e = clamp_char_boundary(text, raw.end).max(s);
            if s < e {
                if !out.is_empty() {
                    match sep {
                        "\n\n" => {
                            pending_seps.clear();
                            out.push_str("\n\n");
                        }
                        "\n" => {
                            while pending_seps.ends_with('\t') {
                                pending_seps.pop();
                            }
                            out.push_str(&pending_seps);
                            pending_seps.clear();
                            out.push('\n');
                        }
                        _ => {
                            out.push_str(&pending_seps);
                            pending_seps.clear();
                            out.push_str(sep);
                        }
                    }
                } else {
                    pending_seps.clear();
                }
                out.push_str(&text[s..e]);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Compute updated `(anchor, head)` endpoints while dragging in character, word, or block mode.
fn extend_drag_endpoints(
    existing_anchor: Option<TextPoint>,
    mode: &DragMode,
    target: TextPoint,
    target_text: &str,
) -> (TextPoint, TextPoint) {
    match mode {
        DragMode::Char => (existing_anchor.unwrap_or(target), target),
        DragMode::Word { anchor_block, anchor_range } => {
            let w = word_range_at(target_text, target.byte_offset);
            if target.block < *anchor_block
                || (target.block == *anchor_block && target.byte_offset < anchor_range.start)
            {
                (
                    TextPoint { block: *anchor_block, byte_offset: anchor_range.end },
                    TextPoint { block: target.block, byte_offset: w.start },
                )
            } else if target.block > *anchor_block
                || (target.block == *anchor_block && target.byte_offset > anchor_range.end)
            {
                (
                    TextPoint { block: *anchor_block, byte_offset: anchor_range.start },
                    TextPoint { block: target.block, byte_offset: w.end },
                )
            } else {
                (
                    TextPoint { block: *anchor_block, byte_offset: anchor_range.start },
                    TextPoint { block: *anchor_block, byte_offset: anchor_range.end },
                )
            }
        }
        DragMode::Block { anchor_block, anchor_len } => {
            if target.block < *anchor_block {
                (
                    TextPoint { block: *anchor_block, byte_offset: *anchor_len },
                    TextPoint { block: target.block, byte_offset: 0 },
                )
            } else if target.block > *anchor_block {
                (
                    TextPoint { block: *anchor_block, byte_offset: 0 },
                    TextPoint { block: target.block, byte_offset: target_text.len() },
                )
            } else {
                (
                    TextPoint { block: *anchor_block, byte_offset: 0 },
                    TextPoint { block: *anchor_block, byte_offset: *anchor_len },
                )
            }
        }
    }
}

/// Closest UTF-8 byte boundary for selection dragging.
///
/// Uses `WrappedLineLayout::closest_index_for_position` directly and clamps `local_y` strictly
/// inside `[0, line_h - 0.5px]` to avoid GPUI 0.3's `line_layout.rs:578` bottom-edge wrap bug
/// that otherwise returns `Err(0)` when `position.y == line_bottom`.
fn closest_byte_index_for_position(
    layout: &TextLayout,
    text: &str,
    position: Point<Pixels>,
) -> usize {
    if text.is_empty() {
        return 0;
    }
    let line_height = layout.line_height();
    if line_height <= px(0.) {
        return 0;
    }
    let bounds = layout.bounds();
    if position.y < bounds.top() {
        return 0;
    }
    let mut line_origin = bounds.origin;
    let mut line_start_ix = 0usize;
    for line in layout.line_layouts() {
        let h = line.size(line_height).height.max(line_height);
        let line_bottom = line_origin.y + h;
        if position.y < line_bottom {
            let local_y = (position.y - line_origin.y).clamp(px(0.), (h - px(0.5)).max(px(0.)));
            let local_x = position.x - line_origin.x;
            let local_ix = match line.closest_index_for_position(point(local_x, local_y), line_height)
            {
                Ok(ix) | Err(ix) => ix,
            };
            return clamp_char_boundary(text, (line_start_ix + local_ix).min(text.len()));
        }
        line_origin.y = line_bottom;
        line_start_ix = line_start_ix.saturating_add(line.len() + 1);
    }
    text.len()
}

/// Strict glyph hit-test for clickable links and tooltips (`Some(ix)` only when `position`
/// actually falls on a character glyph inside `bounds`).
fn strict_byte_index_for_position(
    layout: &TextLayout,
    text: &str,
    position: Point<Pixels>,
) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let bounds = layout.bounds();
    if !bounds.contains(&position) {
        return None;
    }
    let line_height = layout.line_height();
    if line_height <= px(0.) {
        return None;
    }
    let mut line_origin = bounds.origin;
    let mut line_start_ix = 0usize;
    for line in layout.line_layouts() {
        let h = line.size(line_height).height;
        let line_bottom = line_origin.y + h;
        if position.y >= line_origin.y && position.y < line_bottom {
            let local = position - line_origin;
            return line
                .index_for_position(local, line_height)
                .ok()
                .map(|ix| clamp_char_boundary(text, (line_start_ix + ix).min(text.len())));
        }
        line_origin.y = line_bottom;
        line_start_ix = line_start_ix.saturating_add(line.len() + 1);
    }
    None
}

fn strict_link_index_at(block: &PaintedBlock, position: Point<Pixels>) -> Option<usize> {
    if block.links.is_empty() {
        return None;
    }
    let ix = strict_byte_index_for_position(&block.layout, &block.text, position)?;
    block.links.iter().position(|(r, _)| r.contains(&ix))
}

/// Resolve any window coordinate to the nearest `TextPoint` within `msg_id`, supporting
/// direct hits, horizontal table rows, vertical gaps between blocks, and clamping above/below.
fn hit_test_in_message(
    painted_blocks: &[PaintedBlock],
    msg_id: i64,
    pos: Point<Pixels>,
) -> Option<(TextPoint, SharedString)> {
    let mut msg_blocks: Vec<&PaintedBlock> = painted_blocks
        .iter()
        .filter(|b| b.key.msg_id == msg_id)
        .collect();
    if msg_blocks.is_empty() {
        return None;
    }
    msg_blocks.sort_by_key(|b| b.key);

    // 1. Direct hit inside a block's visible (clipped) bounds.
    if let Some(b) = msg_blocks
        .iter()
        .find(|b| b.bounds.contains(&pos) && b.clip_bounds.contains(&pos))
    {
        let off = closest_byte_index_for_position(&b.layout, &b.text, pos);
        return Some((TextPoint { block: b.key, byte_offset: off }, b.text.clone()));
    }

    // 2. Same horizontal band (short paragraphs, list items, or side-by-side table cells),
    //    restricted to each block's visible (clipped) region so drags never select scrolled-off
    //    code/table columns or text hidden behind the topbar/composer.
    let mut best_row: Option<(&PaintedBlock, Pixels, Point<Pixels>)> = None;
    for b in &msg_blocks {
        let vis = b.bounds.intersect(&b.clip_bounds);
        if vis.is_empty() {
            continue;
        }
        if pos.y >= vis.top() && pos.y <= vis.bottom() {
            let dx = if pos.x < vis.left() {
                vis.left() - pos.x
            } else if pos.x > vis.right() {
                pos.x - vis.right()
            } else {
                px(0.)
            };
            if best_row.map(|(_, best_dx, _)| dx < best_dx).unwrap_or(true) {
                let clamped_pos = point(
                    pos.x.clamp(vis.left(), vis.right()),
                    pos.y.clamp(vis.top(), vis.bottom()),
                );
                best_row = Some((*b, dx, clamped_pos));
            }
        }
    }
    if let Some((b, _, clamped_pos)) = best_row {
        let off = closest_byte_index_for_position(&b.layout, &b.text, clamped_pos);
        return Some((TextPoint { block: b.key, byte_offset: off }, b.text.clone()));
    }

    // 3. Vertical gap or above/below the message (preferring visible blocks so drags into the
    //    topbar or composer snap cleanly to visible bounds instead of clipped off-screen blocks).
    let visible_blocks: Vec<(&PaintedBlock, Bounds<Pixels>)> = msg_blocks
        .iter()
        .filter_map(|b| {
            let vis = b.bounds.intersect(&b.clip_bounds);
            (!vis.is_empty()).then_some((*b, vis))
        })
        .collect();
    let mut last_above: Option<(&PaintedBlock, Bounds<Pixels>)> = None;
    let mut first_below: Option<(&PaintedBlock, Bounds<Pixels>)> = None;
    if !visible_blocks.is_empty() {
        for &(b, vis) in &visible_blocks {
            if vis.bottom() < pos.y {
                last_above = Some((b, vis));
            } else if vis.top() > pos.y && first_below.is_none() {
                first_below = Some((b, vis));
            }
        }
    } else {
        for b in &msg_blocks {
            if b.bounds.bottom() < pos.y {
                last_above = Some((*b, b.bounds));
            } else if b.bounds.top() > pos.y && first_below.is_none() {
                first_below = Some((*b, b.bounds));
            }
        }
    }
    match (last_above, first_below) {
        (None, Some((first, _))) => Some((
            TextPoint { block: first.key, byte_offset: 0 },
            first.text.clone(),
        )),
        (Some((last, _)), None) => Some((
            TextPoint { block: last.key, byte_offset: last.text.len() },
            last.text.clone(),
        )),
        (Some((above, above_vis)), Some((below, below_vis))) => {
            if (pos.y - above_vis.bottom()) <= (below_vis.top() - pos.y) {
                Some((
                    TextPoint { block: above.key, byte_offset: above.text.len() },
                    above.text.clone(),
                ))
            } else {
                Some((
                    TextPoint { block: below.key, byte_offset: 0 },
                    below.text.clone(),
                ))
            }
        }
        (None, None) => None,
    }
}

fn wrap_boundary_index_and_x(
    line: &WrappedLineLayout,
    wb: WrapBoundary,
) -> Option<(usize, Pixels)> {
    let run = line.unwrapped_layout.runs.get(wb.run_ix)?;
    let glyph = run.glyphs.get(wb.glyph_ix)?;
    Some((glyph.index, glyph.position.x))
}

/// Paint per-visual-subline highlight quads between `paint_background` and `paint_foreground`.
fn paint_selection_rects(
    layout: &TextLayout,
    text: &str,
    sel: Range<usize>,
    color: Hsla,
    window: &mut Window,
) {
    let s = clamp_char_boundary(text, sel.start);
    let e = clamp_char_boundary(text, sel.end).max(s);
    if s >= e {
        return;
    }
    let line_height = layout.line_height();
    if line_height <= px(0.) {
        return;
    }
    let bounds = layout.bounds();
    let mut line_y = bounds.origin.y;
    let mut hard_start = 0usize;

    for line in layout.line_layouts() {
        let hard_len = line.len();
        let hard_end = hard_start + hard_len;
        let wraps = line.wrap_boundaries();
        let num_sub = wraps.len() + 1;

        if hard_len == 0 {
            if s <= hard_start && e > hard_start {
                window.paint_quad(fill(
                    Bounds::new(point(bounds.origin.x, line_y), size(px(6.), line_height)),
                    color,
                ));
            }
            line_y += line_height;
            hard_start = hard_end + 1;
            continue;
        }

        if e <= hard_start || s > hard_end {
            line_y += line_height * num_sub as f32;
            hard_start = hard_end + 1;
            continue;
        }

        for k in 0..num_sub {
            let (sub_start, sub_start_x) = if k == 0 {
                (0, px(0.))
            } else {
                wrap_boundary_index_and_x(&line, wraps[k - 1]).unwrap_or((0, px(0.)))
            };
            let (sub_end, sub_end_x) = if k < wraps.len() {
                wrap_boundary_index_and_x(&line, wraps[k])
                    .unwrap_or((hard_len, line.unwrapped_layout.width))
            } else {
                (hard_len, line.unwrapped_layout.width)
            };

            let g_start = hard_start + sub_start;
            let g_end = hard_start + sub_end;
            let sub_y = line_y + line_height * k as f32;

            if s < g_end && e > g_start {
                let local_s = s.saturating_sub(hard_start).clamp(sub_start, sub_end);
                let local_e = e.saturating_sub(hard_start).clamp(sub_start, sub_end);
                let x0 = (line.unwrapped_layout.x_for_index(local_s) - sub_start_x).max(px(0.));
                let mut x1 = if local_e == sub_end {
                    (sub_end_x - sub_start_x).max(px(0.))
                } else {
                    (line.unwrapped_layout.x_for_index(local_e) - sub_start_x).max(px(0.))
                };
                if k + 1 == num_sub && e > hard_end {
                    x1 += px(4.);
                }
                let x1 = x1.max(x0 + px(2.));
                window.paint_quad(fill(
                    Bounds::from_corners(
                        point(bounds.origin.x + x0, sub_y),
                        point(bounds.origin.x + x1, sub_y + line_height),
                    ),
                    color,
                ));
            }
        }

        line_y += line_height * num_sub as f32;
        hard_start = hard_end + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_from_the_steps_into_the_reply_reads_top_down() {
        let key = |block_ix| BlockKey { msg_id: 7, block_ix };
        let blocks = [
            (key(step_blocks(1) + 1), "first note", "\n\n"),
            (key(step_blocks(2)), "a thought", "\n\n"),
            (key(step_blocks(3) + 1), "second note", "\n\n"),
            (key(REPLY_BLOCKS + 1), "the answer", "\n\n"),
        ];
        let from = TextPoint { block: blocks[0].0, byte_offset: 6 };
        let to = TextPoint { block: blocks[3].0, byte_offset: 3 };
        assert_eq!(
            assemble_selected_text(from, to, &blocks).as_deref(),
            Some("note\n\na thought\n\nsecond note\n\nthe")
        );
        assert!(step_blocks(i64::MAX / 100_000) < REPLY_BLOCKS);
    }

    fn pt(msg_id: i64, block_ix: usize, byte_offset: usize) -> TextPoint {
        TextPoint { block: BlockKey { msg_id, block_ix }, byte_offset }
    }

    #[test]
    fn clamp_char_boundary_handles_multibyte_and_oob() {
        let s = "你好🚀a";
        assert_eq!(clamp_char_boundary(s, 0), 0);
        assert_eq!(clamp_char_boundary(s, 1), 0);
        assert_eq!(clamp_char_boundary(s, 2), 0);
        assert_eq!(clamp_char_boundary(s, 3), 3);
        assert_eq!(clamp_char_boundary(s, 7), 6); // inside 4-byte emoji
        assert_eq!(clamp_char_boundary(s, 10), 10);
        assert_eq!(clamp_char_boundary(s, 999), s.len());
    }

    #[test]
    fn word_range_at_handles_ascii_identifiers_cjk_and_end_of_text() {
        let s = "hello foo_bar 世界!";
        assert_eq!(&s[word_range_at(s, 1)], "hello");
        assert_eq!(&s[word_range_at(s, 5)], " ");
        assert_eq!(&s[word_range_at(s, 6)], "foo_bar");
        let cjk_pos = s.find('世').unwrap();
        assert_eq!(&s[word_range_at(s, cjk_pos)], "世");
        // Clicking at exact end selects the last token safely without panicking.
        assert_eq!(&s[word_range_at(s, s.len())], "!");
        assert_eq!(word_range_at("", 0), 0..0);
    }

    #[test]
    fn selection_range_and_cross_block_text_assembly_forward_and_backward() {
        let blocks = vec![
            (BlockKey { msg_id: 42, block_ix: 0 }, "第一段内容", "\n\n"),
            (BlockKey { msg_id: 42, block_ix: 1 }, "Item 1", "\n"),
            (BlockKey { msg_id: 42, block_ix: 2 }, "Item 2", "\n"),
            (BlockKey { msg_id: 42, block_ix: 3 }, "fn main() {}", "\n\n"),
        ];

        // Forward drag from middle of paragraph 0 into middle of fenced code block 3.
        let start_off = "第一".len();
        let end_off = "fn main".len();
        let a = pt(42, 0, start_off);
        let h = pt(42, 3, end_off);
        assert_eq!(
            assemble_selected_text(a, h, &blocks).as_deref(),
            Some("段内容\nItem 1\nItem 2\n\nfn main")
        );

        // Reversed (upward) drag produces the exact same text.
        assert_eq!(
            assemble_selected_text(h, a, &blocks).as_deref(),
            Some("段内容\nItem 1\nItem 2\n\nfn main")
        );

        // Collapsed selection returns None.
        assert_eq!(assemble_selected_text(a, a, &blocks), None);

        // Different message blocks are never selected.
        assert_eq!(
            selection_range_for_block(a, h, BlockKey { msg_id: 99, block_ix: 1 }, 10),
            None
        );
    }

    #[test]
    fn table_cells_join_with_tabs_and_rows_with_newlines() {
        let blocks = vec![
            (BlockKey { msg_id: 7, block_ix: 0 }, "File", "\n\n"),
            (BlockKey { msg_id: 7, block_ix: 1 }, "Lines", "\t"),
            (BlockKey { msg_id: 7, block_ix: 2 }, "main.rs", "\n"),
            (BlockKey { msg_id: 7, block_ix: 3 }, "+42", "\t"),
        ];
        let text = assemble_selected_text(pt(7, 0, 0), pt(7, 3, 3), &blocks);
        assert_eq!(text.as_deref(), Some("File\tLines\nmain.rs\t+42"));
    }

    #[test]
    fn empty_table_cells_preserve_row_and_column_separators() {
        // Empty first cell in body row preserves `\n` + `\t`.
        let leading_empty = vec![
            (BlockKey { msg_id: 8, block_ix: 0 }, "File", "\n\n"),
            (BlockKey { msg_id: 8, block_ix: 1 }, "Lines", "\t"),
            (BlockKey { msg_id: 8, block_ix: 2 }, "", "\n"),
            (BlockKey { msg_id: 8, block_ix: 3 }, "+42", "\t"),
        ];
        assert_eq!(
            assemble_selected_text(pt(8, 0, 0), pt(8, 3, 3), &leading_empty).as_deref(),
            Some("File\tLines\n\t+42")
        );

        // Empty middle cell preserves `\t\t`.
        let middle_empty = vec![
            (BlockKey { msg_id: 8, block_ix: 0 }, "A", "\n\n"),
            (BlockKey { msg_id: 8, block_ix: 1 }, "B", "\t"),
            (BlockKey { msg_id: 8, block_ix: 2 }, "C", "\t"),
            (BlockKey { msg_id: 8, block_ix: 3 }, "1", "\n"),
            (BlockKey { msg_id: 8, block_ix: 4 }, "", "\t"),
            (BlockKey { msg_id: 8, block_ix: 5 }, "3", "\t"),
        ];
        assert_eq!(
            assemble_selected_text(pt(8, 0, 0), pt(8, 5, 1), &middle_empty).as_deref(),
            Some("A\tB\tC\n1\t\t3")
        );

        // Trailing empty cell before a paragraph does not emit a stray trailing tab.
        let trailing_empty_before_para = vec![
            (BlockKey { msg_id: 8, block_ix: 0 }, "A", "\n\n"),
            (BlockKey { msg_id: 8, block_ix: 1 }, "B", "\t"),
            (BlockKey { msg_id: 8, block_ix: 2 }, "1", "\n"),
            (BlockKey { msg_id: 8, block_ix: 3 }, "", "\t"),
            (BlockKey { msg_id: 8, block_ix: 4 }, "After", "\n\n"),
        ];
        assert_eq!(
            assemble_selected_text(pt(8, 0, 0), pt(8, 4, 5), &trailing_empty_before_para).as_deref(),
            Some("A\tB\n1\n\nAfter")
        );

        // Fully empty middle row preserves blank row newline without stray tabs.
        let empty_row = vec![
            (BlockKey { msg_id: 8, block_ix: 0 }, "A", "\n\n"),
            (BlockKey { msg_id: 8, block_ix: 1 }, "B", "\t"),
            (BlockKey { msg_id: 8, block_ix: 2 }, "", "\n"),
            (BlockKey { msg_id: 8, block_ix: 3 }, "", "\t"),
            (BlockKey { msg_id: 8, block_ix: 4 }, "2", "\n"),
            (BlockKey { msg_id: 8, block_ix: 5 }, "3", "\t"),
        ];
        assert_eq!(
            assemble_selected_text(pt(8, 0, 0), pt(8, 5, 1), &empty_row).as_deref(),
            Some("A\tB\n\n2\t3")
        );
    }

    #[test]
    fn drag_extension_word_and_block_modes_keep_anchor_included() {
        let b0 = BlockKey { msg_id: 1, block_ix: 0 };
        let b1 = BlockKey { msg_id: 1, block_ix: 1 };

        // Word mode: double-clicked "bar" (4..7) in "foo bar baz", then dragged left onto "foo" (1).
        let mode = DragMode::Word { anchor_block: b0, anchor_range: 4..7 };
        let (a, h) = extend_drag_endpoints(None, &mode, pt(1, 0, 1), "foo bar baz");
        assert_eq!((a, h), (pt(1, 0, 7), pt(1, 0, 0)));

        // Dragged right onto "baz" (9).
        let (a2, h2) = extend_drag_endpoints(None, &mode, pt(1, 0, 9), "foo bar baz");
        assert_eq!((a2, h2), (pt(1, 0, 4), pt(1, 0, 11)));

        // Block mode: triple-clicked block 0 (len 5), dragged down into block 1 (len 9).
        let bmode = DragMode::Block { anchor_block: b0, anchor_len: 5 };
        let (ba, bh) = extend_drag_endpoints(None, &bmode, pt(1, 1, 2), "second ln");
        assert_eq!((ba, bh), (pt(1, 0, 0), pt(1, 1, 9)));

        // Triple-clicked block 1 (len 9), dragged up into block 0.
        let bmode2 = DragMode::Block { anchor_block: b1, anchor_len: 9 };
        let (ba2, bh2) = extend_drag_endpoints(None, &bmode2, pt(1, 0, 2), "first");
        assert_eq!((ba2, bh2), (pt(1, 1, 9), pt(1, 0, 0)));
    }

    #[test]
    fn stale_streaming_offsets_clamp_safely_without_panic() {
        let blocks = vec![(BlockKey { msg_id: 5, block_ix: 0 }, "中文", "\n\n")];
        // Intentionally corrupted mid-char start (1) and past-end end (999).
        let text = assemble_selected_text(pt(5, 0, 1), pt(5, 0, 999), &blocks);
        assert_eq!(text.as_deref(), Some("中文"));
    }
}
