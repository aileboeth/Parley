//! Motion kit. Everything that moves in the UI goes through here, on springs, so it can be
//! interrupted half-way without a jump.
//!
//! GPUI moves, fades, clips and shadows any element, but scales and rotates only SVGs, and has no
//! perspective, radial or conic gradients. Hence: panels *grow* by drawing their own background
//! between two rectangles (`Morph`), buttons give way by shrinking their face (`Face`), cards lean
//! by sliding against their shadow (`Tilt`), and the comet ring is an SVG.
//!
//! `App::reduce_motion` (Windows' "animation effects", or the switch in Settings) jumps every one
//! of them to its end state. Loops run as timed SVG transforms, which the window replays without
//! rendering the view again.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    div, point, prelude::*, px, quad, size, svg, AnimationElement, Animation, AnimationExt, AnyElement, App, AvailableSpace, Bounds,
    BorderStyle, BoxShadow, ContentMask, Corners, Div, Edges, Element, ElementId, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, MouseButton, MouseMoveEvent, Pixels, Point, SharedString,
    SpringAnimation, SpringConfig, SpringState, Style, Styled, Svg, TimedTransformation, Transformation, Window,
};
use parley_core::Vendor;

use super::theme::{self, c};

/// Settles fast with a hair of overshoot: menus, panels, rows.
pub fn snappy() -> SpringConfig {
    SpringConfig::new(420., 33., 1.)
}

/// Crisp, near-critically-damped spring for open/close disclosures (folds & accordions):
/// fast response (~240ms) without awkward height overshoot past content.
pub fn disclosure() -> SpringConfig {
    SpringConfig::new(380., 36., 1.)
}

/// Calmer: whole columns gliding to a new place.
pub fn glide() -> SpringConfig {
    SpringConfig::new(260., 30., 1.)
}

/// Clearly bounces back: buttons and switches.
pub fn bouncy() -> SpringConfig {
    SpringConfig::new(700., 24., 1.)
}

/// How long after a change `glide()` can still be moving.
pub const GLIDE: Duration = Duration::from_millis(650);

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_px(a: Pixels, b: Pixels, t: f32) -> Pixels {
    a + (b - a) * t
}

fn lerp_bounds(a: Bounds<Pixels>, b: Bounds<Pixels>, t: f32) -> Bounds<Pixels> {
    Bounds {
        origin: point(lerp_px(a.origin.x, b.origin.x, t), lerp_px(a.origin.y, b.origin.y, t)),
        size: size(
            lerp_px(a.size.width, b.size.width, t).max(px(0.)),
            lerp_px(a.size.height, b.size.height, t).max(px(0.)),
        ),
    }
}

/// Value of a spring let go at 0 toward 1, `secs` ago.
fn spring_at(cfg: SpringConfig, secs: f32) -> f32 {
    cfg.step(SpringState { position: 0., velocity: 0. }, 1., secs).position
}

// --- entrances ---

/// Slide up into place and fade in. `order` staggers siblings, `dy` is how far they travel
/// (negative comes from above). Plays once, when the element first appears.
pub fn enter<E>(el: E, id: impl Into<ElementId>, order: usize, dy: f32) -> AnimationElement<E>
where
    E: Styled + IntoElement + 'static,
{
    enter_xy(el, id, order, 0., dy)
}

pub fn enter_xy<E>(el: E, id: impl Into<ElementId>, order: usize, dx: f32, dy: f32) -> AnimationElement<E>
where
    E: Styled + IntoElement + 'static,
{
    let delay = order.min(12) as f32 * 0.035;
    let total = delay + 0.6;
    el.with_animation(id, Animation::new(Duration::from_secs_f32(total)), move |el, t| {
        let secs = (t * total - delay).max(0.);
        let v = if t >= 1. { 1. } else { spring_at(snappy(), secs) };
        el.relative()
            .top(px((1. - v) * dy))
            .left(px((1. - v) * dx))
            .opacity((secs / 0.16).clamp(0., 1.))
    })
}

// --- growing panels ---

/// Where a `Morph` grows from.
#[derive(Clone, Copy, Debug)]
pub enum Source {
    /// A rectangle in the window, e.g. the card that was clicked.
    Rect(Bounds<Pixels>),
    /// The trigger under / above the panel's left corner.
    TopLeft,
    BottomLeft,
    /// Its own centre, slightly smaller (dialogs).
    Centre,
    /// The right edge (docked panels without a source).
    Right,
}

impl Source {
    fn resolve(self, full: Bounds<Pixels>) -> Bounds<Pixels> {
        let pill = size(full.size.width.min(px(96.)), full.size.height.min(px(26.)));
        match self {
            Source::Rect(b) => b,
            Source::TopLeft => Bounds { origin: full.origin, size: pill },
            Source::BottomLeft => Bounds {
                origin: point(full.origin.x, full.origin.y + full.size.height - pill.height),
                size: pill,
            },
            Source::Centre => {
                let (dx, dy) = (full.size.width * 0.05, full.size.height * 0.07);
                Bounds {
                    origin: point(full.origin.x + dx, full.origin.y + dy),
                    size: size(full.size.width - dx * 2., full.size.height - dy * 2.),
                }
            }
            Source::Right => Bounds {
                origin: point(full.origin.x + full.size.width * 0.35, full.origin.y),
                size: size(full.size.width * 0.65, full.size.height),
            },
        }
    }
}

/// A panel that flows out of `from`: position, size and corner radius run on one spring, the
/// content is clipped to the moving shape and fades in behind it. Draws the panel's own ground, so
/// the child must not have a background, border or shadow of its own.
pub struct Morph {
    id: ElementId,
    from: Source,
    child: Option<AnyElement>,
    radius: f32,
    from_radius: f32,
    border: Option<u32>,
    shadow: bool,
    fill: bool,
    record: Option<Rc<Cell<Option<Bounds<Pixels>>>>>,
}

impl Morph {
    pub fn new(id: impl Into<ElementId>, from: Source, child: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            from,
            child: Some(child.into_any_element()),
            radius: theme::p().R_CARD + 2.,
            from_radius: 13.,
            border: Some(theme::p().BORDER_CONTROL),
            shadow: true,
            fill: false,
            record: None,
        }
    }

    pub fn radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }

    /// A docked panel: square, borderless, as large as its parent. `record` learns where it is.
    pub fn docked(mut self, record: Rc<Cell<Option<Bounds<Pixels>>>>) -> Self {
        self.radius = 0.;
        self.border = None;
        self.shadow = false;
        self.fill = true;
        self.record = Some(record);
        self
    }
}

struct Clock {
    spring: SpringState,
    at: Instant,
}

impl Element for Morph {
    type RequestLayoutState = (AnyElement, f32);
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let still = cx.reduce_motion();
        let v = window.with_element_state(id.expect("morph has an id"), |state: Option<Clock>, window| {
            let now = Instant::now();
            let mut clock = state.unwrap_or(Clock { spring: SpringState { position: 0., velocity: 0. }, at: now });
            // A frame that took long must not make the panel leap.
            let dt = now.duration_since(clock.at).as_secs_f32().min(0.034);
            let cfg = snappy();
            clock.spring = cfg.step(clock.spring, 1., dt);
            clock.at = now;
            if still || cfg.is_settled(clock.spring, 1., 0.0015) {
                clock.spring = SpringState { position: 1., velocity: 0. };
            } else {
                window.request_animation_frame();
            }
            (clock.spring.position, clock)
        });
        let child = self.child.take().expect("laid out once");
        let mut content = div()
            .when(self.fill, |d| d.size_full())
            .when(v < 1., |d| d.opacity(((v - 0.25) / 0.6).clamp(0., 1.)))
            .child(child)
            .into_any_element();
        (content.request_layout(window, cx), (content, v))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (content, _): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(r) = &self.record {
            r.set(Some(bounds));
        }
        content.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (content, v): &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let shape = if *v == 1. { bounds } else { lerp_bounds(self.from.resolve(bounds), bounds, *v) };
        let radii = Corners::all(px(lerp(self.from_radius, self.radius, v.clamp(0., 1.))));
        // A docked panel is a sheet in the air only while it travels.
        let flying = self.record.is_some() && *v < 1.;
        if self.shadow {
            window.paint_drop_shadows(shape, radii, &lift(v.clamp(0., 1.)));
        } else if flying {
            window.paint_drop_shadows(shape, radii, &lift((1.6 - *v * 1.6).clamp(0., 1.)));
        }
        window.paint_quad(quad(
            shape,
            radii,
            c(theme::p().CARD_BG),
            Edges::all(px(if self.border.is_some() || flying { 1. } else { 0. })),
            c(self.border.unwrap_or(theme::p().BORDER)),
            BorderStyle::Solid,
        ));
        if *v == 1. {
            content.paint(window, cx);
        } else {
            window.with_content_mask(Some(ContentMask { bounds: shape }), |window| content.paint(window, cx));
        }
    }
}

fn lift(v: f32) -> Vec<BoxShadow> {
    let layer = |alpha: f32, y: f32, blur: f32| BoxShadow {
        color: theme::shade(alpha * v),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    };
    vec![layer(0.05, 1., 3.), layer(0.10, 10., 30.)]
}

/// The way back of a docked `Morph`: an empty sheet that shrinks from the panel to its card, which
/// is itself gliding to a new place, or to `to` when the card is not on screen.
pub fn ghost(seq: usize, from: Bounds<Pixels>, card: i64, to: Bounds<Pixels>) -> impl IntoElement {
    div().absolute().inset_0().with_animation(
        ("ghost", seq),
        Animation::new(Duration::from_millis(340)),
        move |el, t| {
            if t >= 1. {
                return el;
            }
            let v = spring_at(snappy(), t * 0.34).min(1.);
            let fade = 1. - ((t - 0.45) / 0.55).clamp(0., 1.);
            el.child(
                gpui::canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        let shape = lerp_bounds(from, card_bounds(card).unwrap_or(to), v);
                        let radii = Corners::all(px(lerp(0., 12., v)));
                        window.paint_drop_shadows(shape, radii, &lift(fade));
                        window.paint_quad(quad(
                            shape,
                            radii,
                            Hsla::from(c(theme::p().CARD_BG)).opacity(fade),
                            Edges::all(px(1.)),
                            Hsla::from(c(theme::p().BORDER_CONTROL)).opacity(fade),
                            BorderStyle::Solid,
                        ));
                    },
                )
                .size_full(),
            )
        },
    )
}

// --- bubbles that grow with their text ---

/// A bubble whose size follows its content on a spring: it starts as a small pill and swells as
/// words arrive, instead of jumping by a line at a time. The content is laid out at its final
/// size, so text never re-wraps on the way; what does not fit yet is clipped.
pub struct Grow {
    key: i64,
    child: AnyElement,
    max_w: f32,
    ground: u32,
}

thread_local! {
    /// Last size of each growing bubble, by message id.
    static SWELLS: RefCell<HashMap<i64, (f32, f32)>> = RefCell::new(HashMap::new());
}

pub fn grow(msg_id: i64, max_w: f32, ground: u32, child: impl IntoElement) -> Grow {
    Grow { key: msg_id, child: child.into_any_element(), max_w, ground }
}

struct Swell {
    w: SpringState,
    h: SpringState,
    at: Instant,
}

impl Element for Grow {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(("swell", self.key as usize).into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let room = size(AvailableSpace::Definite(px(self.max_w)), AvailableSpace::MaxContent);
        let full = self.child.layout_as_root(room, window, cx);
        let (fw, fh) = (full.width / px(1.), full.height / px(1.));
        let still = cx.reduce_motion();
        let (w, h) = window.with_element_state(id.expect("grow has an id"), |s: Option<Swell>, window| {
            let rest = |position: f32| SpringState { position, velocity: 0. };
            let now = Instant::now();
            // A finished reply is another element than the running one; it goes on from that size.
            let (w0, h0) = SWELLS.with(|m| m.borrow().get(&self.key).copied()).unwrap_or((64., 42.));
            let mut s = s.unwrap_or(Swell { w: rest(fw.min(w0)), h: rest(fh.min(h0)), at: now });
            let dt = now.duration_since(s.at).as_secs_f32().min(0.034);
            let cfg = SpringConfig::new(230., 27., 1.);
            s.at = now;
            s.w = cfg.step(s.w, fw, dt);
            s.h = cfg.step(s.h, fh, dt);
            let settled = still || (cfg.is_settled(s.w, fw, 0.3) && cfg.is_settled(s.h, fh, 0.3));
            if settled {
                (s.w, s.h) = (rest(fw), rest(fh));
            } else {
                window.request_animation_frame();
            }
            SWELLS.with(|m| m.borrow_mut().insert(self.key, (s.w.position, s.h.position)));
            ((s.w.position, s.h.position), s)
        });
        let mut style = Style::default();
        style.size = size(px(w.max(1.)).into(), px(h.max(1.)).into());
        style.flex_shrink = 0.;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint_at(bounds.origin, window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut radii = Corners::all(px(18.).min(bounds.size.height / 2.));
        radii.top_left = px(5.);
        window.paint_quad(gpui::fill(bounds, c(self.ground)).corner_radii(radii));
        window.with_content_mask(Some(ContentMask { bounds }), |window| self.child.paint(window, cx));
    }
}

// --- spring-driven open/close disclosures ---

struct FoldClock {
    spring: SpringState,
    at: Instant,
    /// Shown open without a fold of its own so far (`fold_hand_over`).
    handed_over: bool,
}

impl FoldClock {
    /// Handed over, but the fold that was to close it never came on screen.
    fn is_stale(&self) -> bool {
        self.handed_over && self.at.elapsed() > Duration::from_millis(1_500)
    }
}

thread_local! {
    /// Active/open spring states for [`Fold`] disclosures, keyed by [`fold_key`].
    static FOLDS: RefCell<HashMap<u64, FoldClock>> = RefCell::new(HashMap::new());
}

/// Stable FNV-1a key identifying a disclosure across frames without allocating.
pub fn fold_key(tag: &'static str, a: i64, b: usize) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for byte in tag.as_bytes() {
        h ^= *byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for byte in a.to_le_bytes() {
        h ^= byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for byte in (b as u64).to_le_bytes() {
        h ^= byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Drop cached fold springs when leaving or reloading a room.
pub fn clear_folds() {
    FOLDS.with(|m| m.borrow_mut().clear());
}

/// Call while something is on screen in full that a closed [`Fold`] will replace, so that the fold
/// starts out open and closes instead of making it vanish.
pub fn fold_hand_over(key: u64) {
    let spring = SpringState { position: 1., velocity: 0. };
    FOLDS.with(|m| m.borrow_mut().insert(key, FoldClock { spring, at: Instant::now(), handed_over: true }));
}

/// Whether this fold is closing after [`fold_hand_over`], not after a click.
pub fn fold_handed_over(key: u64) -> bool {
    FOLDS.with(|m| m.borrow().get(&key).is_some_and(|c| c.handed_over))
}

/// Whether a [`Fold`] needs its child built on this frame (either open or still gliding closed).
pub fn fold_active(key: u64, open: bool) -> bool {
    if open {
        return true;
    }
    FOLDS.with(|m| {
        m.borrow()
            .get(&key)
            .is_some_and(|c| !c.is_stale() && (c.spring.position > 0.002 || c.spring.velocity.abs() > 0.01))
    })
}

/// A disclosure container that opens and closes smoothly on a spring: while transitioning, the
/// child is laid out at `max_w` (so text never re-wraps mid-flight), clipped with `ContentMask`
/// to the springing height, slid gently from its trigger (`-6px ↔ 0`), and faded cleanly.
/// Interruptible mid-flight; respects `cx.reduce_motion()`.
pub struct Fold {
    key: u64,
    id: ElementId,
    open: bool,
    start_open: bool,
    max_w: f32,
    child: Option<AnyElement>,
}

pub fn fold(
    key: u64,
    id: impl Into<ElementId>,
    open: bool,
    start_open: bool,
    max_w: f32,
    child: Option<AnyElement>,
) -> Fold {
    Fold {
        key,
        id: id.into(),
        open,
        start_open,
        max_w: max_w.max(1.),
        child,
    }
}

impl Element for Fold {
    type RequestLayoutState = Option<(AnyElement, f32, bool)>;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let target = if self.open { 1.0f32 } else { 0.0 };
        let still = cx.reduce_motion();
        let now = Instant::now();
        let cfg = disclosure();

        let (v, animating) = FOLDS.with(|map| {
            let mut map = map.borrow_mut();
            if still {
                if self.open {
                    map.insert(
                        self.key,
                        FoldClock {
                            spring: SpringState { position: 1., velocity: 0. },
                            at: now,
                            handed_over: false,
                        },
                    );
                } else {
                    map.remove(&self.key);
                }
                return (target, false);
            }
            if !self.open && map.get(&self.key).is_none_or(FoldClock::is_stale) {
                map.remove(&self.key);
                return (0.0, false);
            }
            let entry = map.entry(self.key).or_insert_with(|| FoldClock {
                spring: SpringState {
                    position: if self.start_open { 1.0 } else { 0.0 },
                    velocity: 0.0,
                },
                at: now,
                handed_over: false,
            });
            entry.handed_over &= !self.open;
            let dt = now.duration_since(entry.at).as_secs_f32().min(0.034);
            entry.at = now;
            // First frame after toggle has dt≈0; nudge by one nominal 60Hz frame so motion starts immediately.
            let step_dt = if dt < 0.0005 && (entry.spring.position - target).abs() > 0.002 {
                1.0 / 60.0
            } else {
                dt
            };
            entry.spring = cfg.step(entry.spring, target, step_dt);
            if cfg.is_settled(entry.spring, target, 0.002) {
                entry.spring = SpringState { position: target, velocity: 0.0 };
                if !self.open {
                    map.remove(&self.key);
                }
                (target, false)
            } else {
                (entry.spring.position, true)
            }
        });

        if animating {
            window.request_animation_frame();
        }

        let Some(child) = self.child.take() else {
            let mut style = Style::default();
            style.size = size(px(0.).into(), px(0.).into());
            return (window.request_layout(style, [], cx), None);
        };

        if !animating && !self.open {
            let mut style = Style::default();
            style.size = size(px(0.).into(), px(0.).into());
            return (window.request_layout(style, [], cx), None);
        }

        if !animating && self.open {
            let mut child = child;
            let layout_id = child.request_layout(window, cx);
            return (layout_id, Some((child, 1.0, false)));
        }

        let clamped = v.clamp(0., 1.);
        let alpha = ((clamped - 0.08) / 0.72).clamp(0., 1.);
        let mut wrapped = div()
            .w_full()
            .opacity(alpha)
            .child(child)
            .into_any_element();
        let room = size(AvailableSpace::Definite(px(self.max_w)), AvailableSpace::MaxContent);
        let full = wrapped.layout_as_root(room, window, cx);
        let vis_h = ((full.height / px(1.)) * clamped).max(0.);
        let mut style = Style::default();
        style.size = size(full.width.into(), px(vis_h).into());
        style.flex_shrink = 0.;
        (window.request_layout(style, [], cx), Some((wrapped, clamped, true)))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((child, v, animating)) = state.as_mut() else { return };
        if *animating {
            let dy = -(1. - *v) * 6.;
            child.prepaint_at(bounds.origin + point(px(0.), px(dy)), window, cx);
        } else {
            child.prepaint(window, cx);
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((child, _, animating)) = state.as_mut() else { return };
        if *animating {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                child.paint(window, cx);
            });
        } else {
            child.paint(window, cx);
        }
    }
}

/// Disclosure chevron rotating smoothly on `snappy()` between right (`0°`, closed) and down (`90°`, open).
pub fn chevron(id: impl Into<ElementId>, open: bool, size_px: f32, color: u32) -> impl IntoElement {
    svg()
        .path("icons/chevron-right.svg")
        .size(px(size_px))
        .flex_none()
        .text_color(c(color))
        .with_spring(
            id,
            SpringAnimation::new(snappy())
                .to(if open { 1.0f32 } else { 0.0 })
                .with_epsilon(0.005),
            |el, v| {
                el.with_transformation(Transformation::rotate(gpui::radians(
                    v * std::f32::consts::FRAC_PI_2,
                )))
            },
        )
}

// --- the chosen one of a row ---

struct Glide {
    x: SpringState,
    w: SpringState,
    at: Instant,
}

thread_local! {
    /// Where the row being laid out finds its chosen entry: `choice_ground` opens a slot, the
    /// `chosen` mark after it in the tree fills it in.
    static CHOSEN: RefCell<Rc<Cell<Option<Bounds<Pixels>>>>> = RefCell::default();
    static GLIDES: RefCell<HashMap<usize, Glide>> = RefCell::default();
}

/// Mark inside the chosen entry of a row that starts with a `choice_ground`.
pub fn chosen() -> impl IntoElement {
    gpui::canvas(|b, _, _| CHOSEN.with(|slot| slot.borrow().set(Some(b))), |_, _, _, _| ()).absolute().inset_0()
}

/// The ground of a row's chosen entry, first child of the row. It glides when another one is
/// chosen; `place` (the row's place in the source) tells the rows apart.
pub fn choice_ground(place: &'static core::panic::Location<'static>) -> impl IntoElement {
    let key = place as *const _ as usize;
    gpui::canvas(
        |_, _, _| {
            let slot = Rc::new(Cell::new(None));
            CHOSEN.with(|open| *open.borrow_mut() = slot.clone());
            slot
        },
        move |row, slot: Rc<Cell<Option<Bounds<Pixels>>>>, window, cx| {
            let Some(on) = slot.get() else { return };
            let (x, w) = ((on.origin.x - row.origin.x) / px(1.), on.size.width / px(1.));
            let rest = |position: f32| SpringState { position, velocity: 0. };
            let now = Instant::now();
            let still = cx.reduce_motion();
            let (x, w, moving) = GLIDES.with(|all| {
                let mut all = all.borrow_mut();
                let g = all.entry(key).or_insert(Glide { x: rest(x), w: rest(w), at: now });
                let cfg = snappy();
                let dt = now.duration_since(g.at).as_secs_f32().min(0.034);
                g.at = now;
                g.x = cfg.step(g.x, x, dt);
                g.w = cfg.step(g.w, w, dt);
                let moving = !still && !(cfg.is_settled(g.x, x, 0.3) && cfg.is_settled(g.w, w, 0.3));
                if !moving {
                    (g.x, g.w) = (rest(x), rest(w));
                }
                (g.x.position, g.w.position, moving)
            });
            let pill = Bounds { origin: point(row.origin.x + px(x), on.origin.y), size: size(px(w.max(0.)), on.size.height) };
            window.paint_quad(gpui::fill(pill, c(theme::p().PICKED)).corner_radii(Corners::all(on.size.height / 2.)));
            if moving {
                window.request_animation_frame();
            }
        },
    )
    .absolute()
    .inset_0()
}

// --- text ---

fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (gpui::Rgba::from(a), gpui::Rgba::from(b));
    Hsla::from(gpui::Rgba {
        r: lerp(a.r, b.r, t),
        g: lerp(a.g, b.g, t),
        b: lerp(a.b, b.b, t),
        a: lerp(a.a, b.a, t),
    })
}

/// How long new text takes to dry.
pub const DRYING: f32 = 0.75;

/// Freshly written text: every character appears in the writer's colour and dries to ink.
#[derive(Clone)]
pub struct Wet {
    /// Seconds since each character appeared, newest first; ends where the text is dry.
    pub ages: Rc<Vec<f32>>,
    /// Characters of the document after the piece being drawn.
    pub skip: usize,
    pub light: u32,
    /// What the text sits on. New characters grow out of it: GPUI lays a see-through text colour
    /// over the ink instead of the ground, so transparency would show them black.
    pub ground: u32,
}

impl Wet {
    pub fn after(&self, chars: usize) -> Option<Self> {
        let skip = self.skip + chars;
        (skip < self.ages.len()).then(|| Self { skip, ..self.clone() })
    }

    /// Colours for the end of `text`; `ink` tells what a byte offset dries to.
    pub fn colours(&self, text: &str, ink: impl Fn(usize) -> Hsla) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
        let (light, ground) = (Hsla::from(c(self.light)), Hsla::from(c(self.ground)));
        let mut out: Vec<_> = text
            .char_indices()
            .rev()
            .zip(self.ages.iter().skip(self.skip))
            .map(|((at, ch), age)| {
                let seen = (age / 0.18).clamp(0., 1.);
                let dry = (age / DRYING).clamp(0., 1.);
                let colour = mix(light, ink(at), dry * dry * (3. - 2. * dry));
                (
                    at..at + ch.len_utf8(),
                    gpui::HighlightStyle { color: Some(mix(ground, colour, seen)), ..Default::default() },
                )
            })
            .collect();
        out.reverse();
        out
    }
}

/// A light that keeps passing over `text`, for "thinking" and the step in progress.
pub fn shimmer(id: impl Into<ElementId>, text: SharedString, ink: u32, light: u32) -> impl IntoElement {
    div().with_animation(
        id,
        Animation::new(Duration::from_millis(1900)).repeat_synced().with_max_fps(30.),
        move |el, t| {
            let (dim, bright) = (Hsla::from(c(ink)), Hsla::from(c(light)));
            let n = text.chars().count().max(1) as f32;
            // The light enters and leaves outside the word.
            let head = -5. + t * (n + 14.);
            let runs: Vec<_> = text
                .char_indices()
                .enumerate()
                .map(|(i, (at, ch))| {
                    let near = (1. - ((i as f32 - head).abs() / 4.)).clamp(0., 1.);
                    let colour = mix(dim, bright, near * near * (3. - 2. * near));
                    (at..at + ch.len_utf8(), gpui::HighlightStyle { color: Some(colour), ..Default::default() })
                })
                .collect();
            el.child(gpui::StyledText::new(text.clone()).with_highlights(runs))
        },
    )
}

// --- cards that follow the pointer ---

thread_local! {
    /// Where each tilting card was last painted, by message id: the start of the card → panel
    /// transition.
    static CARDS: RefCell<HashMap<i64, (Bounds<Pixels>, Instant)>> = RefCell::new(HashMap::new());
}

/// Bounds of a message's card if it was on screen in the last moments.
pub fn card_bounds(msg_id: i64) -> Option<Bounds<Pixels>> {
    CARDS.with(|m| {
        m.borrow()
            .get(&msg_id)
            .filter(|(_, at)| at.elapsed() < Duration::from_millis(400))
            .map(|(b, _)| *b)
    })
}

#[derive(Default)]
pub struct Lean {
    /// Pointer inside the card, -1..1 from its centre on both axes.
    aim: Option<(f32, f32)>,
    at: Point<Pixels>,
    x: Option<SpringState>,
    y: Option<SpringState>,
    glow: Option<SpringState>,
    tick: Option<Instant>,
}

/// Leans a card toward the pointer and lets a soft light follow it: the card slides a few pixels
/// against its shadow, and springs back when the pointer leaves.
pub struct Tilt {
    msg_id: i64,
    child: Option<AnyElement>,
    light: u32,
    radius: f32,
}

pub fn tilt(msg_id: i64, light: u32, radius: f32, child: impl IntoElement) -> Tilt {
    Tilt { msg_id, child: Some(child.into_any_element()), light, radius }
}

type SharedLean = Rc<RefCell<Lean>>;

impl Element for Tilt {
    type RequestLayoutState = (AnyElement, SharedLean, (f32, f32, f32));
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(("tilt", self.msg_id as usize).into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let still = cx.reduce_motion();
        let lean: SharedLean = window.with_element_state(id.expect("tilt has an id"), |s: Option<SharedLean>, _| {
            let s = s.unwrap_or_default();
            (s.clone(), s)
        });
        let pose = {
            let mut l = lean.borrow_mut();
            let now = Instant::now();
            let dt = l.tick.map(|t| now.duration_since(t).as_secs_f32().min(0.034)).unwrap_or(0.);
            l.tick = Some(now);
            let goal = l.aim.unwrap_or((0., 0.));
            let lit = if l.aim.is_some() { 1. } else { 0. };
            // Leaving is under-damped, so the card swings back past flat once.
            let cfg = if l.aim.is_some() { snappy() } else { SpringConfig::new(260., 15., 1.) };
            let mut moving = false;
            let mut run = |s: &mut Option<SpringState>, to: f32| {
                let mut v = s.unwrap_or(SpringState { position: 0., velocity: 0. });
                v = cfg.step(v, to, dt);
                if still || cfg.is_settled(v, to, 0.004) {
                    v = SpringState { position: if still { 0. } else { to }, velocity: 0. };
                } else {
                    moving = true;
                }
                *s = Some(v);
                v.position
            };
            let pose = (run(&mut l.x, goal.0), run(&mut l.y, goal.1), run(&mut l.glow, lit));
            if moving {
                window.request_animation_frame();
            }
            pose
        };
        let mut child = self.child.take().expect("laid out once");
        (child.request_layout(window, cx), (child, lean, pose))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (child, _, (x, y, _)): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        CARDS.with(|m| m.borrow_mut().insert(self.msg_id, (bounds, Instant::now())));
        window.with_element_offset(point(px(*x * 2.5), px(*y * 2.)), |window| child.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (child, lean, (x, y, glow)): &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let lit = glow.clamp(0., 1.);
        let radii = Corners::all(px(self.radius));
        if lit > 0. {
            window.paint_drop_shadows(
                bounds,
                radii,
                &[BoxShadow {
                    color: theme::shade(0.13 * lit),
                    offset: point(px(-*x * 7.), px(5. - *y * 6.)),
                    blur_radius: px(18.),
                    spread_radius: px(-3.),
                    inset: false,
                }],
            );
        }
        child.paint(window, cx);
        if lit > 0. {
            let face = bounds + point(px(*x * 2.5), px(*y * 2.));
            let at = lean.borrow().at + bounds.origin;
            // No radial gradient here: a small, heavily blurred spot gives the same falloff.
            let spot = Bounds { origin: at - point(px(26.), px(16.)), size: size(px(52.), px(32.)) };
            window.with_content_mask(Some(ContentMask { bounds: face.dilate(px(-1.)) }), |window| {
                window.paint_drop_shadows(
                    spot,
                    Corners::all(px(16.)),
                    &[BoxShadow {
                        color: Hsla::from(c(self.light)).opacity(0.34 * lit),
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(34.),
                        spread_radius: px(10.),
                        inset: false,
                    }],
                )
            });
        }
        let lean = lean.clone();
        let view = window.current_view();
        // What is not scrolled out of sight; the mask is only known while painting.
        let seen = window.content_mask().bounds.intersect(&bounds);
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
            if !phase.bubble() || cx.reduce_motion() {
                return;
            }
            let inside = seen.contains(&ev.position);
            let mut l = lean.borrow_mut();
            if inside {
                let rel = ev.position - bounds.origin;
                l.at = rel;
                l.aim = Some((
                    (rel.x / bounds.size.width * 2. - 1.).clamp(-1., 1.),
                    (rel.y / bounds.size.height * 2. - 1.).clamp(-1., 1.),
                ));
                cx.notify(view);
            } else if l.aim.take().is_some() {
                cx.notify(view);
            }
        });
    }
}

// --- buttons ---

/// Ground of a button, drawn behind its label. Gives way by about 4% while pressed, with an inner
/// shadow on solid ones, and bounces past its size on release. The button itself needs
/// `.relative()` and no background, hover style, border or shadow.
#[derive(IntoElement)]
pub struct Face {
    bg: Option<u32>,
    hover: u32,
    border: Option<u32>,
    radius: f32,
    give: f32,
    solid: bool,
}

pub fn face(radius: f32) -> Face {
    Face { bg: None, hover: theme::p().HOVER, border: None, radius, give: 1.2, solid: false }
}

impl Face {
    pub fn solid(mut self, bg: u32, hover: u32) -> Self {
        self.bg = Some(bg);
        self.hover = hover;
        self.solid = true;
        self
    }

    pub fn outlined(mut self) -> Self {
        self.bg = Some(theme::p().BG);
        self.border = Some(theme::p().BORDER_CONTROL);
        self
    }

    /// No ground until hovered, then this colour.
    pub fn tinted(mut self, hover: u32) -> Self {
        self.hover = hover;
        self
    }

    /// Pixels each side gives way; larger buttons need more to read as 4%.
    pub fn give(mut self, give: f32) -> Self {
        self.give = give;
        self
    }
}

impl RenderOnce for Face {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let down = window.use_keyed_state("press", cx, |_, _| false);
        let on = *down.read(cx);
        let set = |to: bool| {
            let down = down.clone();
            move |_: &mut Window, cx: &mut App| {
                if *down.read(cx) != to {
                    down.update(cx, |d, cx| {
                        *d = to;
                        cx.notify();
                    });
                }
            }
        };
        let (press, lift, away) = (set(true), set(false), set(false));
        let Face { bg, hover, border, radius, give, solid } = self;
        div()
            .id("face")
            .absolute()
            .rounded(px(radius))
            .when_some(bg, |d, bg| d.bg(c(bg)))
            .when_some(border, |d, b| d.border_1().border_color(c(b)))
            .hover(move |s| s.bg(c(hover)))
            .on_mouse_down(MouseButton::Left, move |_, w, cx| press(w, cx))
            .on_mouse_up(MouseButton::Left, move |_, w, cx| lift(w, cx))
            .on_mouse_up_out(MouseButton::Left, move |_, w, cx| away(w, cx))
            .with_spring(
                "face-spring",
                SpringAnimation::new(bouncy()).to(if on { 1.0f32 } else { 0.0 }).with_epsilon(0.01),
                move |el, v| {
                    let el = el.inset(px(v * give));
                    if solid && v > 0.02 {
                        el.shadow(vec![BoxShadow {
                            color: gpui::hsla(0., 0., 0., 0.45 * v.min(1.)),
                            offset: point(px(0.), px(1.5)),
                            blur_radius: px(4.),
                            spread_radius: px(0.),
                            inset: true,
                        }])
                    } else {
                        el
                    }
                },
            )
    }
}

// --- numbers ---

/// Mechanical counter: every digit is a strip of 0–9 that rolls to its place.
pub fn odometer(id: &'static str, text: &str, height: f32) -> Div {
    let n = text.chars().count();
    let mut row = div().flex().flex_none().h(px(height)).line_height(px(height));
    for (ix, ch) in text.chars().enumerate() {
        // Count places from the right, so 98 → 102 keeps units rolling as units.
        let place = n - ix;
        row = match ch.to_digit(10) {
            Some(d) => row.child(
                div().h(px(height)).overflow_hidden().child(
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .children((0..10).map(|k| div().h(px(height)).flex_none().child(SharedString::from(k.to_string()))))
                        .with_spring(
                            (id, place),
                            SpringAnimation::new(SpringConfig::new(120., 19., 1.)).to(d as f32).from(0.).with_epsilon(0.004),
                            move |el, v| el.top(px(-v * height)),
                        ),
                ),
            ),
            None => row.child(SharedString::from(ch.to_string())),
        };
    }
    row
}

/// Clock-like ticker: a digit that changes slides in from below. For values that tick each second.
pub fn ticker(id: &'static str, text: &str, height: f32) -> Div {
    let n = text.chars().count();
    let mut row = div().flex().flex_none().h(px(height)).line_height(px(height));
    for (ix, ch) in text.chars().enumerate() {
        let glyph = SharedString::from(ch.to_string());
        row = match ch.to_digit(10) {
            Some(d) => row.child(div().h(px(height)).overflow_hidden().child(
                div().relative().child(glyph).with_animation(
                    (id, (n - ix) * 10 + d as usize),
                    Animation::new(Duration::from_millis(320)),
                    move |el, t| {
                        let v = if t >= 1. { 1. } else { spring_at(snappy(), t * 0.32) };
                        el.top(px((1. - v) * height * 0.8)).opacity(t.sqrt())
                    },
                ),
            )),
            None => row.child(glyph),
        };
    }
    row
}

// --- loops ---

fn loop_svg(name: &'static str, box_: f32, color: u32, t: TimedTransformation) -> Svg {
    svg()
        .absolute()
        .path(SharedString::from(format!("motion/{name}.svg")))
        .size(px(box_))
        .text_color(c(color))
        .with_timed_transformation(t)
}

/// Brand colour used for light and rings.
pub fn vendor_light(v: Vendor) -> u32 {
    match v {
        Vendor::Claude => 0xD97757,
        Vendor::Codex => 0x5B7CF5,
        // Sky blue, the base of its mark; Codex is the violet one.
        Vendor::Agy => 0x1F9BEA,
    }
}

/// Thin comet ring turning around a round avatar; put it in the avatar's (relative) box.
pub fn work_ring(v: Vendor, avatar: f32) -> Svg {
    let box_ = avatar + 5.;
    loop_svg(
        "ring",
        box_,
        vendor_light(v),
        TimedTransformation::rotation(Duration::from_millis(1300), Transformation::default()),
    )
    .left(px(-2.5))
    .top(px(-2.5))
}

/// Ripple of a live dot.
pub fn ping(dot: f32, color: u32) -> Svg {
    let pose = |s: f32, a: f32| Transformation::scale(size(s, s)).with_alpha(a);
    let box_ = dot * 2.6;
    loop_svg(
        "disc",
        box_,
        color,
        TimedTransformation::new(Duration::from_millis(1600))
            .from(pose(0.38, 0.55))
            .to(pose(1., 0.))
            .with_scale_easing(gpui::Easing::EaseOutQuint)
            .with_max_fps(40.),
    )
    .left(px((dot - box_) / 2.))
    .top(px((dot - box_) / 2.))
}

// --- system setting ---

/// Windows: Settings → Accessibility → Visual effects → Animation effects.
pub fn system_allows_motion() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        };
        let mut on = windows::core::BOOL(1);
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to the pointer.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some(&mut on as *mut _ as *mut _),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        ok.is_err() || on.as_bool()
    }
    #[cfg(not(windows))]
    true
}

// --- bottom sheet ---

/// Height of a dragged sheet: follows the pointer up to `max`, then gives with growing resistance.
pub fn rubber(raw: f32, max: f32) -> f32 {
    if raw <= max {
        return raw.max(0.);
    }
    let over = raw - max;
    max + 90. * (1. - 1. / (over * 0.55 / 90. + 1.))
}

/// Where a sheet let go at `h` with `velocity` (px/s, up is positive) comes to rest.
pub fn sheet_anchor(h: f32, velocity: f32, anchors: &[f32]) -> f32 {
    let thrown = h + velocity * 0.18;
    anchors
        .iter()
        .copied()
        .min_by(|a, b| (a - thrown).abs().total_cmp(&(b - thrown).abs()))
        .unwrap_or(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sheet_resists_beyond_its_top_and_lands_where_it_is_thrown() {
        assert_eq!(rubber(300., 600.), 300.);
        assert_eq!(rubber(-20., 600.), 0.);
        let (a, b) = (rubber(650., 600.), rubber(900., 600.));
        assert!(a > 600. && a < 650. && b > a && b < 690.);

        let stops = [0., 320., 620.];
        assert_eq!(sheet_anchor(330., 0., &stops), 320.);
        assert_eq!(sheet_anchor(330., 1500., &stops), 620.);
        assert_eq!(sheet_anchor(300., -1500., &stops), 0.);
    }

    #[test]
    fn morph_starts_at_its_source_and_ends_on_the_panel() {
        let b = |x: f32, y: f32, w: f32, h: f32| Bounds { origin: point(px(x), px(y)), size: size(px(w), px(h)) };
        let (card, panel) = (b(100., 400., 500., 80.), b(700., 50., 600., 800.));
        assert_eq!(lerp_bounds(card, panel, 0.), card);
        assert_eq!(lerp_bounds(card, panel, 1.), panel);
        assert_eq!(Source::Rect(card).resolve(panel), card);
        // Overshoot must never produce a negative size.
        assert!(lerp_bounds(panel, b(0., 0., 1., 1.), 1.2).size.width >= px(0.));
    }

    #[test]
    fn entrance_spring_reaches_its_place() {
        assert_eq!(spring_at(snappy(), 0.), 0.);
        assert!((spring_at(snappy(), 0.6) - 1.).abs() < 0.002);
        assert!((spring_at(disclosure(), 0.45) - 1.).abs() < 0.005);
        let k1 = fold_key("proc", 45, 0);
        let k2 = fold_key("group", 45, 0);
        let k3 = fold_key("group", 45, 1);
        assert_ne!(k1, k2);
        assert_ne!(k2, k3);
        clear_folds();
        assert!(!fold_active(k1, false));
        assert!(fold_active(k1, true));
        // What was on screen in full closes on a spring, unless it left the screen meanwhile.
        fold_hand_over(k1);
        assert!(fold_active(k1, false) && fold_handed_over(k1));
        FOLDS.with(|m| m.borrow_mut().get_mut(&k1).unwrap().at -= Duration::from_secs(2));
        assert!(!fold_active(k1, false));
        clear_folds();
    }

    #[test]
    fn new_text_appears_in_colour_and_dries_from_the_oldest() {
        let wet = Wet { ages: Rc::new(vec![0., 0.3, 5.]), skip: 0, light: 0xD97757, ground: 0xF4F3F0 };
        let ink = Hsla::from(c(0x1B1B1A));
        let runs = wet.colours("说你好", |_| ink);
        let colour = |ix: usize| runs[ix].1.color.unwrap();
        assert_eq!(runs.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), vec![0..3, 3..6, 6..9]);
        assert!((colour(2).l - Hsla::from(c(0xF4F3F0)).l).abs() < 0.01, "starts as the ground");
        assert!((0..3).all(|ix| colour(ix).a == 1.));
        assert!((colour(0).l - ink.l).abs() < 0.01, "dry");
        assert!(colour(1).l > colour(0).l, "still coloured");
        // Text that comes after pushes older pieces out of the wet part.
        assert_eq!(wet.after(2).unwrap().colours("说", |_| ink).len(), 1);
        assert!(wet.after(3).is_none());
    }
}
