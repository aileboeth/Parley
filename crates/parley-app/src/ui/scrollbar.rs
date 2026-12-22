//! Draggable scrollbars laid over a scrolling box (GPUI 0.3 draws none of its own).
//!
//! Put them in a `relative()` parent next to the box they belong to:
//! `div().relative().child(box.track_scroll(&h)).children(scrollbars("diff", &h))`.

use std::cell::Cell;

use gpui::{
    canvas, fill, point, prelude::*, px, size, Bounds, Corners, DispatchPhase, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollHandle, Window,
};

use super::theme;

/// Width of the strip that takes the mouse; the thumb inside is thinner.
const STRIP: f32 = 14.;
const THUMB: f32 = 7.;
/// Inside a message, until the mouse is on it.
const THUMB_SLIM: f32 = 4.;
const MIN_THUMB: f32 = 32.;

#[derive(Clone, Copy, PartialEq)]
enum Axis {
    Vertical,
    Horizontal,
}

type Key = (&'static str, i64, bool);

thread_local! {
    /// The thumb being dragged and where on it the mouse took hold.
    static DRAG: Cell<Option<(Key, f32)>> = const { Cell::new(None) };
    static HOVERED: Cell<Option<Key>> = const { Cell::new(None) };
}

/// Thumb length and its distance from the start, for a view of `view` px that can scroll `max` px.
fn thumb(view: f32, max: f32, scrolled: f32) -> Option<(f32, f32)> {
    if max <= 0.5 || view <= MIN_THUMB {
        return None;
    }
    let len = (view * view / (view + max)).max(MIN_THUMB);
    let at = (scrolled / max).clamp(0., 1.) * (view - len);
    Some((len, at))
}

/// Scroll distance that puts the thumb's start at `at`.
fn scrolled_for(view: f32, max: f32, len: f32, at: f32) -> f32 {
    (at / (view - len).max(1.)).clamp(0., 1.) * max
}

/// Vertical and horizontal bar; each shows only when there is something to scroll.
pub fn scrollbars(name: &'static str, handle: &ScrollHandle) -> [gpui::AnyElement; 2] {
    scrollbars_for(name, 0, handle)
}

/// [`scrollbars`] for one of several boxes with the same name.
pub fn scrollbars_for(name: &'static str, id: i64, handle: &ScrollHandle) -> [gpui::AnyElement; 2] {
    let bar = |axis: Axis| {
        let handle = handle.clone();
        let el = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| paint((name, id, axis == Axis::Vertical), axis, bounds, &handle, window),
        )
        .absolute();
        match axis {
            Axis::Vertical => el.top_0().bottom_0().right_0().w(px(STRIP)).into_any_element(),
            // Leaves the corner to the vertical bar.
            Axis::Horizontal => el.left_0().right(px(STRIP)).bottom_0().h(px(STRIP)).into_any_element(),
        }
    };
    [bar(Axis::Vertical), bar(Axis::Horizontal)]
}

fn paint(key: Key, axis: Axis, strip: Bounds<Pixels>, handle: &ScrollHandle, window: &mut Window) {
    let vertical = axis == Axis::Vertical;
    let along = move |p: gpui::Point<Pixels>| {
        f32::from(if vertical { p.y - strip.origin.y } else { p.x - strip.origin.x })
    };
    let view = f32::from(if vertical { strip.size.height } else { strip.size.width });
    let (max, offset) = (handle.max_offset(), handle.offset());
    let (max, scrolled) = if vertical {
        (f32::from(max.y), -f32::from(offset.y))
    } else {
        (f32::from(max.x), -f32::from(offset.x))
    };
    let Some((len, at)) = thumb(view, max, scrolled) else {
        if DRAG.get().is_some_and(|(k, _)| k == key) {
            DRAG.set(None);
        }
        return;
    };

    let dragging = DRAG.get().is_some_and(|(k, _)| k == key);
    let hovered = dragging || HOVERED.get() == Some(key);
    let width = if key.1 != 0 && !hovered { THUMB_SLIM } else { THUMB };
    let side = (STRIP - width) / 2.;
    let thumb_box = if vertical {
        Bounds::new(strip.origin + point(px(side), px(at)), size(px(width), px(len)))
    } else {
        Bounds::new(strip.origin + point(px(at), px(side)), size(px(len), px(width)))
    };
    let ink = theme::shade(if dragging { 0.5 } else if hovered { 0.38 } else { 0.22 });
    window.paint_quad(fill(thumb_box, ink).corner_radii(Corners::all(px(width / 2.))));

    let scroll_to = {
        let handle = handle.clone();
        move |start: f32, window: &mut Window| {
            let to = px(-scrolled_for(view, max, len, start));
            let mut offset = handle.offset();
            if vertical {
                offset.y = to;
            } else {
                offset.x = to;
            }
            handle.set_offset(offset);
            window.refresh();
        }
    };

    let jump = scroll_to.clone();
    window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
        // Before the text underneath can start a selection.
        if phase != DispatchPhase::Capture || e.button != MouseButton::Left || !strip.contains(&e.position) {
            return;
        }
        let y = along(e.position);
        let grab = if (at..at + len).contains(&y) { y - at } else { len / 2. };
        DRAG.set(Some((key, grab)));
        jump(y - grab, window);
        cx.stop_propagation();
    });
    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture {
            return;
        }
        if let Some((k, grab)) = DRAG.get() {
            if k != key {
                return;
            }
            if e.pressed_button == Some(MouseButton::Left) {
                scroll_to(along(e.position) - grab, window);
                cx.stop_propagation();
            } else {
                // Released outside the window.
                DRAG.set(None);
                window.refresh();
            }
            return;
        }
        let over = strip.contains(&e.position);
        if over != (HOVERED.get() == Some(key)) {
            HOVERED.set(over.then_some(key));
            window.refresh();
        }
    });
    window.on_mouse_event(move |_: &MouseUpEvent, phase, window, _| {
        if phase == DispatchPhase::Capture && DRAG.get().is_some_and(|(k, _)| k == key) {
            DRAG.set(None);
            window.refresh();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_follows_the_scroll_and_back() {
        assert_eq!(thumb(400., 0., 0.), None, "nothing to scroll");
        let (len, at) = thumb(400., 400., 200.).unwrap();
        assert_eq!((len, at), (200., 100.));
        assert_eq!(scrolled_for(400., 400., len, at), 200.);
        // Very long content keeps a thumb that can be grabbed, and still reaches both ends.
        let (len, at) = thumb(400., 100_000., 100_000.).unwrap();
        assert_eq!(len, MIN_THUMB);
        assert_eq!(at + len, 400.);
        assert_eq!(scrolled_for(400., 100_000., len, 9_999.), 100_000.);
        assert_eq!(scrolled_for(400., 100_000., len, -5.), 0.);
    }
}
