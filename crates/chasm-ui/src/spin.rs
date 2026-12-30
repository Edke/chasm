//! Shared animation clock and composited ink layer for spinners, shimmers,
//! and pulsing carets.

use std::cell::Cell;
use std::collections::HashMap;
use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use chasm_config::SpinnerStyle;
use gpui::{
    AnyElement, App, Background, BorderStyle, Bounds, ContentMask, Corners, Div, Edges, ElementId,
    EntityId, Font, Global, GlobalElementId, Hsla, InspectorElementId, LayoutId, Length, Pixels,
    Position, Rgba, SharedString, Size, Style, Svg, TextAlign, TextRun, TransformationMatrix,
    Window, canvas, div, fill, point, prelude::*, px, quad, size, turns,
};

use crate::tokens::motion;

thread_local! {
    static SPINNER_STYLE: Cell<SpinnerStyle> = const { Cell::new(SpinnerStyle::Spinner) };
}

/// The `ui.spinner` style currently in force on this thread.
#[inline]
pub fn spinner_style() -> SpinnerStyle {
    SPINNER_STYLE.get()
}

pub(crate) fn set_spinner_style(style: SpinnerStyle) {
    SPINNER_STYLE.set(style);
}

/// Predicate that overrides `window.is_visible()` when deciding whether to
/// schedule animation frames (e.g. for offscreen controlled demos).
pub struct WindowShown(pub fn(&Window) -> bool);

impl Global for WindowShown {}

fn window_shown(window: &Window, cx: &App) -> bool {
    cx.try_global::<WindowShown>()
        .map_or_else(|| window.is_visible(), |shown| (shown.0)(window))
}

/// Wraps `svg` (with static asset `path` and `color`) so it animates in the
/// active `ui.spinner` style on the shared [`SpinClock`], or leaves its place
/// to a [`Spinners`] layer inside a [`spin_scope`].
pub fn spinner(path: &'static str, color: Rgba, svg: Svg) -> AnyElement {
    Spinner {
        path,
        color,
        style: None,
        svg: Some(svg),
    }
    .into_any_element()
}

/// Like [`spinner`], forced to a specific [`SpinnerStyle`] (for previews).
pub fn spinner_with_style(
    path: &'static str,
    style: SpinnerStyle,
    color: Rgba,
    svg: Svg,
) -> AnyElement {
    Spinner {
        path,
        color,
        style: Some(style),
        svg: Some(svg),
    }
    .into_any_element()
}

/// Animated spinner glyph on the app's [`SpinClock`].
///
/// Inside a [`spin_scope`], it leaves its place empty and a [`Spinners`]
/// draws it instead, so animating it doesn't draw the scope's view again.
struct Spinner {
    path: &'static str,
    color: Rgba,
    style: Option<SpinnerStyle>,
    svg: Option<Svg>,
}

/// The phase every spinner shares, the views it redraws, and where the
/// spinners of each scope are: each view that painted a visible spinner
/// gets one redraw a frame later, however many it painted, and none once
/// it paints none. Shimmering text and blinking carets go the same way.
struct SpinClock {
    epoch: Instant,
    /// The views booked to redraw, and when.
    pending: HashMap<EntityId, Booking>,
    /// The scope being painted.
    painting: Option<EntityId>,
    /// The [`ink_frame`] around what is being painted.
    frame: Frame,
    /// The visible spinners each scope last painted, kept while its view
    /// reuses that paint.
    slots: HashMap<EntityId, Vec<Slot>>,
    /// Nested scopes painted inside a parent scope, so a parent's
    /// [`Spinners`] layer draws them and [`forget_spin_scope`] drops them
    /// together even while the child is cached.
    children: HashMap<EntityId, Vec<EntityId>>,
    /// Where an [`ink_cover`] outside every scope is, for the next layer
    /// painted.
    covers: Vec<Bounds<Pixels>>,
}

struct Booking {
    /// When the outstanding timer will check whether to draw.
    wake: Instant,
    /// The latest paint may have moved the redraw past that timer.
    due: Instant,
}

/// A spinner, shimmer or caret a [`Spinners`] draws for its scope.
#[derive(Clone, Debug, PartialEq)]
struct Slot {
    ink: Ink,
    bounds: Bounds<Pixels>,
    /// Where it shows: inside its clip, but for what [`covers_ink`] over
    /// it hides.
    shown: Vec<Bounds<Pixels>>,
    frame: Frame,
}

impl Slot {
    /// Hides the part of the ink under `cover`.
    fn hide(&mut self, cover: Bounds<Pixels>) {
        if !cover.intersects(&self.bounds) {
            return;
        }
        self.shown = (self.shown.iter())
            .flat_map(|part| outside(*part, cover))
            .filter(|part| part.intersects(&self.bounds))
            .collect();
    }
}

/// Hides the ink of the scope being painted (and any nested scopes inside it)
/// that `cover` is over, or outside every scope all that the next layer draws
/// there.
fn hide_ink(cover: Bounds<Pixels>, cx: &mut App) {
    fn hide_scope(
        scope: EntityId,
        cover: Bounds<Pixels>,
        slots: &mut HashMap<EntityId, Vec<Slot>>,
        children: &HashMap<EntityId, Vec<EntityId>>,
    ) {
        if let Some(list) = slots.get_mut(&scope) {
            list.iter_mut().for_each(|slot| slot.hide(cover));
            list.retain(|slot| !slot.shown.is_empty());
        }
        if let Some(kids) = children.get(&scope) {
            for &kid in kids {
                hide_scope(kid, cover, slots, children);
            }
        }
    }
    let clock = cx.default_global::<SpinClock>();
    let Some(scope) = clock.painting else {
        return clock.covers.push(cover);
    };
    let SpinClock {
        slots, children, ..
    } = clock;
    hide_scope(scope, cover, slots, children);
}

/// The parts of `area` outside `cover`: above it, below it and beside it.
fn outside(area: Bounds<Pixels>, cover: Bounds<Pixels>) -> impl Iterator<Item = Bounds<Pixels>> {
    let top = cover.top().clamp(area.top(), area.bottom());
    let bottom = cover.bottom().clamp(area.top(), area.bottom());
    let left = cover.left().clamp(area.left(), area.right());
    let right = cover.right().clamp(area.left(), area.right());
    [
        Bounds::from_corners(area.origin, point(area.right(), top)),
        Bounds::from_corners(point(area.left(), bottom), area.bottom_right()),
        Bounds::from_corners(point(area.left(), top), point(left, bottom)),
        Bounds::from_corners(point(right, top), point(area.right(), bottom)),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
}

/// What an [`ink_frame`] does to the ink in it: draws it at `opacity`,
/// and under `fade`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    opacity: f32,
    fade: Option<(Bounds<Pixels>, Background)>,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            opacity: 1.,
            fade: None,
        }
    }
}

/// What a [`Slot`] draws.
#[derive(Clone, Debug, PartialEq)]
enum Ink {
    /// Working indicator (`style`, or the active `ui.spinner` when `None`).
    Glyph {
        path: &'static str,
        color: Rgba,
        style: Option<SpinnerStyle>,
    },
    /// See [`shimmer`].
    Shimmer(ShimmerText),
    /// See [`caret`].
    Caret { color: Hsla, radius: Pixels },
    /// See [`pulse`].
    Pulse {
        color: Hsla,
        radius: Pixels,
        low: f32,
        period: Duration,
    },
}

impl Ink {
    /// How long one frame of the ink lasts.
    fn frame(&self) -> Duration {
        match self {
            Ink::Glyph { .. } | Ink::Shimmer(_) | Ink::Pulse { .. } => SPIN_FRAME,
            Ink::Caret { .. } => CARET_FRAME,
        }
    }

    /// Draws the ink in `bounds` at `opacity`, as far into its loop as
    /// the clock is, or at its start when `still`.
    fn paint(
        &self,
        bounds: Bounds<Pixels>,
        opacity: f32,
        still: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self {
            Ink::Glyph { path, color, style } => {
                let active = style.unwrap_or_else(spinner_style);
                paint_spinner_style(active, path, *color, bounds, opacity, still, window, cx);
            }
            Ink::Shimmer(text) => {
                let delta = if still {
                    0.
                } else {
                    SpinClock::phase(motion::SHIMMER, cx)
                };
                text.paint(bounds.origin, delta, opacity, window, cx);
            }
            Ink::Caret { color, radius } => {
                // Breathes from its full color down to CARET_DIM of it
                // and back; held at full when still.
                let delta = if still {
                    0.
                } else {
                    SpinClock::phase(motion::CARET_PULSE, cx)
                };
                let alpha = breath(CARET_DIM, delta);
                let color = color.opacity(color.a * alpha * opacity);
                window.paint_quad(fill(bounds, color).corner_radii(Corners::all(*radius)));
            }
            Ink::Pulse {
                color,
                radius,
                low,
                period,
            } => {
                let delta = if still {
                    0.
                } else {
                    SpinClock::phase(*period, cx)
                };
                let color = color.opacity(breath(*low, delta) * opacity);
                window.paint_quad(fill(bounds, color).corner_radii(Corners::all(*radius)));
            }
        }
    }
}

/// Paints `style` inside `bounds` (scaled from a 16×16 design grid) at
/// `opacity`, using the shared [`SpinClock`] or a representative static frame
/// when `still` is true.
#[allow(clippy::too_many_arguments)]
fn paint_spinner_style(
    style: SpinnerStyle,
    path: &'static str,
    color: Rgba,
    bounds: Bounds<Pixels>,
    opacity: f32,
    still: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let phase = |period: Duration, still_t: f32, cx: &mut App| -> f32 {
        if still {
            still_t
        } else {
            SpinClock::phase(period, cx)
        }
    };

    let base = Hsla::from(color);
    let side = bounds.size.width.min(bounds.size.height);
    let unit = f32::from(side) / 16.;
    let ox = f32::from(bounds.origin.x) + (f32::from(bounds.size.width) - f32::from(side)) * 0.5;
    let oy = f32::from(bounds.origin.y) + (f32::from(bounds.size.height) - f32::from(side)) * 0.5;

    let paint_rect = |window: &mut Window, x: f32, y: f32, w: f32, h: f32, rx: f32, alpha: f32| {
        let a = base.a * alpha * opacity;
        if a <= 0.005 || w <= 0. || h <= 0. {
            return;
        }
        let rect = Bounds::new(
            point(px(ox + x * unit), px(oy + y * unit)),
            size(px(w * unit), px(h * unit)),
        );
        window.paint_quad(fill(rect, base.opacity(a)).corner_radii(Corners::all(px(rx * unit))));
    };

    let paint_circle = |window: &mut Window, cx_u: f32, cy_u: f32, r: f32, alpha: f32| {
        paint_rect(window, cx_u - r, cy_u - r, r * 2., r * 2., r, alpha);
    };

    match style {
        SpinnerStyle::Spinner => {
            let turn = phase(motion::SPIN, 0., cx);
            // As `Svg` turns its glyph: about its center.
            let scale = window.scale_factor();
            let center = bounds.center();
            let matrix = TransformationMatrix::unit()
                .translate(center.scale(scale))
                .rotate(turns(turn))
                .translate(center.scale(-scale));
            let path = SharedString::new_static(path);
            let color = Hsla::from(color).opacity(opacity);
            let _ = window.paint_svg(bounds, path, None, matrix, color, cx);
        }
        SpinnerStyle::PulseBars => {
            let t = phase(Duration::from_millis(1100), 0.18, cx);
            const XS: [f32; 3] = [3.6, 8.0, 12.4];
            const PHASES: [f32; 3] = [0.0, 0.28, 0.56];
            for (x, ph) in XS.into_iter().zip(PHASES) {
                let v = 0.5 + 0.5 * (TAU * (t - ph)).sin();
                let h = 3.6 + 7.4 * v;
                let y = 8.0 - h * 0.5;
                let op = 0.44 + 0.56 * v;
                paint_rect(window, x - 1.15, y, 2.3, h, 1.15, op);
            }
        }
        SpinnerStyle::NeuralMatrix => {
            let t = phase(Duration::from_millis(1300), 0.22, cx);
            const COORDS: [f32; 3] = [3.4, 8.0, 12.6];
            for (r, cy) in COORDS.into_iter().enumerate() {
                for (c, cx_u) in COORDS.into_iter().enumerate() {
                    let diag = (r + c) as f32 / 4.0;
                    let w = 0.5 + 0.5 * (TAU * (t - diag * 0.65)).cos();
                    let op = 0.18 + 0.82 * w.powf(1.6);
                    let rad = 1.05 + 0.35 * w;
                    paint_circle(window, cx_u, cy, rad, op);
                }
            }
        }
        SpinnerStyle::QuadStepper => {
            let t = phase(Duration::from_millis(1100), 0.12, cx);
            const CELLS: [(f32, f32); 4] = [(3.0, 3.0), (8.8, 3.0), (8.8, 8.8), (3.0, 8.8)];
            let head = t * 4.0;
            for (idx, (x, y)) in CELLS.into_iter().enumerate() {
                let dist = (head - idx as f32).rem_euclid(4.0);
                let inten = if dist < 0.35 {
                    1.0
                } else {
                    (1.0 - (dist - 0.35) / 2.8).max(0.0).powf(1.7)
                };
                let op = 0.17 + 0.83 * inten;
                paint_rect(window, x, y, 4.2, 4.2, 1.15, op);
            }
        }
        SpinnerStyle::BrailleTrace => {
            let t = phase(Duration::from_millis(1000), 0.16, cx);
            const DOTS: [(f32, f32); 6] = [
                (5.4, 3.3),
                (10.6, 3.3),
                (10.6, 8.0),
                (10.6, 12.7),
                (5.4, 12.7),
                (5.4, 8.0),
            ];
            let head = t * 6.0;
            for (idx, (cx_u, cy_u)) in DOTS.into_iter().enumerate() {
                let dist = (head - idx as f32).rem_euclid(6.0);
                let inten = (1.0 - dist / 3.4).max(0.0).powf(1.4);
                let op = 0.20 + 0.80 * inten;
                let rad = 1.25 + 0.35 * inten;
                paint_circle(window, cx_u, cy_u, rad, op);
            }
        }
        SpinnerStyle::BreathingCore => {
            let t = phase(Duration::from_millis(1650), 0.50, cx);
            let b = 0.5 - 0.5 * (TAU * t).cos();
            let ring_op = 0.34 + 0.48 * b;
            let halo_r = 2.4 + 2.3 * b;
            let halo_op = 0.12 + 0.22 * b;
            let core_r = 1.8 + 0.8 * b;
            let core_op = 0.72 + 0.28 * b;

            // Snap the outer ring and both inner circles in device pixels with
            // matching diameter parity so GPUI's quad edge-snapping keeps all
            // three circles strictly concentric at every size and DPI scale.
            let scale = window.scale_factor();
            let (ring_left_dp, ring_top_dp, ring_d_dp) =
                snap_ring_dp(ox + 8.0 * unit, oy + 8.0 * unit, 13.5 * unit, scale);
            let ring_rect = dp_square(ring_left_dp, ring_top_dp, ring_d_dp, scale);
            window.paint_quad(quad(
                ring_rect,
                Corners::all(px(ring_d_dp * 0.5 / scale)),
                Hsla::transparent_black(),
                Edges::all(px(1.5 * unit)),
                base.opacity(base.a * ring_op * opacity),
                BorderStyle::Solid,
            ));

            let paint_concentric = |window: &mut Window, radius_u: f32, alpha: f32| {
                let a = base.a * alpha * opacity;
                if a <= 0.005 {
                    return;
                }
                let (left_dp, top_dp, d_dp) = concentric_circle_dp(
                    ring_left_dp,
                    ring_top_dp,
                    ring_d_dp,
                    2.0 * radius_u * unit * scale,
                );
                if d_dp <= 0.0 {
                    return;
                }
                let rect = dp_square(left_dp, top_dp, d_dp, scale);
                window.paint_quad(
                    fill(rect, base.opacity(a)).corner_radii(Corners::all(px(d_dp * 0.5 / scale))),
                );
            };
            paint_concentric(window, halo_r, halo_op);
            paint_concentric(window, core_r, core_op);
        }
        SpinnerStyle::LogTail => {
            let t = phase(Duration::from_millis(2100), 0.15, cx);
            const WIDTHS: [f32; 3] = [10.5, 6.0, 8.5];
            const YS: [f32; 3] = [3.4, 8.0, 12.6];
            const OPS: [f32; 3] = [0.35, 0.60, 1.0];
            let s = t * 3.0;
            let k = (s.floor() as usize) % 3;
            let f = s - s.floor();
            let q = ((f - 0.6) / 0.4).clamp(0.0, 1.0);
            let sc = q * q * (3.0 - 2.0 * q);
            for i in 0..3 {
                let full = WIDTHS[(k + i) % 3];
                let w = if i == 2 {
                    full * (f / 0.55).min(1.0)
                } else {
                    full
                };
                if w < 0.05 {
                    continue;
                }
                let y = YS[i] - 4.6 * sc;
                let next_op = if i > 0 { OPS[i - 1] } else { 0.0 };
                let op = OPS[i] + (next_op - OPS[i]) * sc;
                if y + 0.9 > 0.0 {
                    paint_rect(window, 2.2, y - 0.9, w, 1.8, 0.9, op);
                }
            }
        }
    }
}

impl Global for SpinClock {}

impl Default for SpinClock {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            pending: HashMap::new(),
            painting: None,
            frame: Frame::default(),
            slots: HashMap::new(),
            children: HashMap::new(),
            covers: Vec::new(),
        }
    }
}

/// An opacity breathing from 1 down to `low` and back, `delta` of the
/// way through one breath.
fn breath(low: f32, delta: f32) -> f32 {
    let wave = 0.5 + 0.5 * (delta * std::f32::consts::TAU).cos();
    low + (1. - low) * wave
}

/// How faint the streaming caret gets at the low of its breath, as a
/// share of its color's opacity (`caret-pulse`'s `opacity: .35`).
const CARET_DIM: f32 = 0.35;

/// The caret's slow breath looks smooth at 15 frames a second.
const CARET_FRAME: Duration = Duration::from_micros(1_000_000 / 15);

/// A 14 px ring looks smooth at 30 frames a second, and redraws the
/// window half as often as at the display's rate.
pub const SPIN_FRAME: Duration = Duration::from_micros(1_000_000 / 30);

impl SpinClock {
    /// How far into a loop of `period` the clock is, from 0 to 1. The
    /// elapsed time is reduced to one loop before it becomes a float, so
    /// the phase keeps its precision however long the app runs.
    fn phase(period: Duration, cx: &mut App) -> f32 {
        let elapsed = cx.default_global::<SpinClock>().epoch.elapsed().as_nanos();
        let period = period.as_nanos().max(1);
        (elapsed % period) as f32 / period as f32
    }

    /// A layer paints all its ink together. A frame drawn for any reason
    /// restarts its interval, so streaming text can keep the spinner moving
    /// without extra frames between deltas.
    fn layer_painted(next: Option<Duration>, window: &mut Window, cx: &mut App) {
        let view = window.current_view();
        let Some(delay) = next.filter(|_| window_shown(window, cx)) else {
            cx.default_global::<SpinClock>().pending.remove(&view);
            return;
        };
        let due = cx.background_executor().now() + delay;
        if let Some(booking) = cx.default_global::<SpinClock>().pending.get_mut(&view)
            && booking.wake <= due
        {
            booking.due = due;
            return;
        }
        Self::book(due, window, cx);
    }

    /// Keep the earliest request from inks drawn individually in a view.
    /// The timer runs on the app, so a closed window can't strand it.
    fn book(due: Instant, window: &mut Window, cx: &mut App) {
        let view = window.current_view();
        let handle = window.window_handle();
        let pending = &mut cx.default_global::<SpinClock>().pending;
        if pending
            .get(&view)
            .is_some_and(|booking| booking.wake <= due)
        {
            return;
        }
        pending.insert(view, Booking { wake: due, due });
        cx.spawn(async move |cx| {
            let mut wake = due;
            loop {
                let executor = cx.background_executor();
                executor
                    .timer(wake.saturating_duration_since(executor.now()))
                    .await;
                let next = cx.update(|cx| {
                    let now = cx.background_executor().now();
                    let pending = &mut cx.global_mut::<SpinClock>().pending;
                    let booking = pending.get_mut(&view)?;
                    if booking.wake != wake {
                        return None;
                    }
                    if booking.due > now {
                        booking.wake = booking.due;
                        return Some(booking.due);
                    }
                    pending.remove(&view);
                    let _ = handle.update(cx, |_, window, cx| {
                        if window_shown(window, cx) {
                            cx.notify(view);
                        }
                    });
                    None
                });
                let Some(next) = next else { break };
                wake = next;
            }
        })
        .detach();
    }
}

/// `child`, whose spinners a [`Spinners`] given `scope` draws. `scope`
/// is the entity of the view that renders it, which a frame can reuse
/// without painting the spinners: they keep turning in the layer, at the
/// layer's opacity rather than theirs.
pub fn spin_scope(scope: EntityId, child: impl IntoElement) -> impl IntoElement {
    SpinScope {
        scope,
        child: Some(child.into_any_element()),
    }
}

struct SpinScope {
    scope: EntityId,
    child: Option<AnyElement>,
}

impl Element for SpinScope {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let mut child = self.child.take().expect("a spin scope is laid out once");
        (child.request_layout(window, cx), child)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut AnyElement,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let clock = cx.default_global::<SpinClock>();
        clock.slots.insert(self.scope, Vec::new());
        let outer = clock.painting.replace(self.scope);
        if let Some(parent) = outer {
            let kids = clock.children.entry(parent).or_default();
            if !kids.contains(&self.scope) {
                kids.push(self.scope);
            }
        }
        child.paint(window, cx);
        cx.global_mut::<SpinClock>().painting = outer;
    }
}

/// `child` drawn at `opacity`, with its spinners, shimmers and carets,
/// which a [`Spinners`] draws, drawn so too. It fills what holds it, and
/// `child` should fill it.
pub fn ink_frame(opacity: f32, child: impl IntoElement) -> InkFrame {
    InkFrame {
        opacity,
        fade: None,
        child: Some(child.into_any_element()),
    }
}

/// See [`ink_frame`].
pub struct InkFrame {
    opacity: f32,
    fade: Option<(Pixels, Background)>,
    child: Option<AnyElement>,
}

impl InkFrame {
    /// Covers the spinners, shimmers and carets in the frame's bottom
    /// `height` with `background`, as what the frame's holder draws over
    /// its child there covers the rest.
    pub fn fade_bottom(mut self, height: Pixels, background: Background) -> Self {
        self.fade = Some((height, background));
        self
    }
}

impl IntoElement for InkFrame {
    type Element = Div;

    fn into_element(self) -> Div {
        div()
            .size_full()
            .opacity(self.opacity)
            .child(FrameInk(self))
    }
}

/// The part of an [`InkFrame`] inside its opacity.
struct FrameInk(InkFrame);

impl Element for FrameInk {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let mut child = self.0.child.take().expect("an ink frame is laid out once");
        (child.request_layout(window, cx), child)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut AnyElement,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let clock = cx.default_global::<SpinClock>();
        let outer = clock.frame;
        let fade = self.0.fade.map(|(height, background)| {
            let mut band = bounds;
            band.origin.y = bounds.bottom() - height;
            band.size.height = height;
            (band, background)
        });
        clock.frame = Frame {
            opacity: outer.opacity * self.0.opacity,
            fade: fade.or(outer.fade),
        };
        child.paint(window, cx);
        cx.global_mut::<SpinClock>().frame = outer;
    }
}

/// `child`, which hides the spinners, shimmers and carets painted before it
/// in its [`spin_scope`] where it is over them, as its background hides the
/// rest. Without it, the [`Spinners`] layer draws them over it. For what is
/// drawn over a scope's content in the scope itself, such as a row held at a
/// list's end; a deferred element is painted after the layer anyway.
pub fn covers_ink(child: impl IntoElement) -> impl IntoElement {
    CoversInk(Some(child.into_any_element()))
}

struct CoversInk(Option<AnyElement>);

impl Element for CoversInk {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let mut child = self.0.take().expect("what covers ink is laid out once");
        (child.request_layout(window, cx), child)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut AnyElement,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // Its edges are drawn on device pixels, and a mask between two
        // would let through the whole of one.
        let cover = Bounds::from_corners(
            window.pixel_snap_point(bounds.origin),
            window.pixel_snap_point(bounds.bottom_right()),
        )
        .intersect(&window.content_mask().bounds);
        hide_ink(cover, cx);
        child.paint(window, cx);
    }
}

/// As [`covers_ink`], as the first child of an opaque box, which it fills
/// up to the box's hairline border. It works outside every scope as well,
/// for a box over whole views before the [`Spinners`] that draw their ink.
pub fn ink_cover() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |bounds, _, window, cx| {
            let bounds = bounds
                .dilate(px(1.))
                .intersect(&window.content_mask().bounds);
            hide_ink(bounds, cx);
        },
    )
    .absolute()
    .inset_0()
}

/// How many spinners the layers turn: those visible when their scopes
/// last painted.
pub fn visible_spinners(cx: &mut App) -> usize {
    let clock = cx.default_global::<SpinClock>();
    (clock.slots.values().flatten())
        .filter(|slot| matches!(slot.ink, Ink::Glyph { .. }))
        .count()
}

/// Forgets the spinners `scope` painted, and any nested scopes inside it,
/// once its view is gone.
pub fn forget_spin_scope(scope: EntityId, cx: &mut App) {
    fn forget(scope: EntityId, clock: &mut SpinClock) {
        clock.slots.remove(&scope);
        if let Some(kids) = clock.children.remove(&scope) {
            for kid in kids {
                forget(kid, clock);
            }
        }
    }
    let clock = cx.default_global::<SpinClock>();
    forget(scope, clock);
}

/// Draws the spinners of its scopes where they last painted, over them,
/// and keeps them turning. Draw it after the scopes and before what covers
/// them. A view of its own, a tick draws it without notifying the view
/// that holds it.
pub struct Spinners {
    scopes: Vec<EntityId>,
}

impl Spinners {
    pub fn new(scopes: Vec<EntityId>) -> Self {
        Self { scopes }
    }

    /// The scopes whose ink this draws.
    pub fn scopes(&self) -> &[EntityId] {
        &self.scopes
    }

    /// Draws these scopes' ink from the next frame on, in this order.
    pub fn set_scopes(&mut self, scopes: Vec<EntityId>) {
        self.scopes = scopes;
    }
}

impl Render for Spinners {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        SpinLayer(self.scopes.clone())
    }
}

struct SpinLayer(Vec<EntityId>);

impl Element for SpinLayer {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // Taken out while painting, which can't paint more of them.
        let mut covers = Vec::new();
        let slots: Vec<(EntityId, Vec<Slot>)> = {
            fn collect(
                scope: EntityId,
                children: &HashMap<EntityId, Vec<EntityId>>,
                out: &mut Vec<EntityId>,
            ) {
                if !out.contains(&scope) {
                    out.push(scope);
                    if let Some(kids) = children.get(&scope) {
                        for &kid in kids {
                            collect(kid, children, out);
                        }
                    }
                }
            }
            let clock = cx.default_global::<SpinClock>();
            covers.append(&mut clock.covers);
            let mut scopes = Vec::with_capacity(self.0.len());
            for &scope in &self.0 {
                collect(scope, &clock.children, &mut scopes);
            }
            scopes
                .into_iter()
                .filter_map(|scope| Some((scope, clock.slots.remove(&scope)?)))
                .collect()
        };
        // The slots stay whole: a cached view doesn't paint them anew once
        // what is over it goes.
        let mut shown: Vec<Slot> = slots.iter().flat_map(|(_, s)| s).cloned().collect();
        for cover in covers {
            shown.iter_mut().for_each(|slot| slot.hide(cover));
        }
        shown.retain(|slot| !slot.shown.is_empty());
        if shown.is_empty() {
            cx.default_global::<SpinClock>().slots.extend(slots);
            SpinClock::layer_painted(None, window, cx);
            return;
        }
        LAYER_PAINTS.with(|n| n.set(n.get() + 1));
        let still = cx.reduce_motion();
        let mut next = None::<Duration>;
        for slot in &shown {
            for &bounds in &slot.shown {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    slot.ink
                        .paint(slot.bounds, slot.frame.opacity, still, window, cx);
                    // Where the frame's holder fades what it holds, over the
                    // ink's own place, which has nothing else in it.
                    if let Some((band, background)) = slot.frame.fade {
                        let over = band.intersect(&slot.bounds);
                        if !over.is_empty() {
                            window
                                .with_content_mask(Some(ContentMask { bounds: over }), |window| {
                                    window.paint_quad(fill(band, background))
                                });
                        }
                    }
                });
            }
            let frame = slot.ink.frame();
            next = Some(next.map_or(frame, |next| next.min(frame)));
        }
        cx.default_global::<SpinClock>().slots.extend(slots);
        SpinClock::layer_painted(next.filter(|_| !still), window, cx);
    }
}

impl Element for Spinner {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let svg = self.svg.take().expect("a spinner is laid out once");
        let mut element = svg.into_any_element();
        (element.request_layout(window, cx), element)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        element: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        element.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _element: &mut AnyElement,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let ink = Ink::Glyph {
            path: self.path,
            color: self.color,
            style: self.style,
        };
        if !hand_over(ink.clone(), bounds, window, cx) {
            ink.paint(bounds, 1., cx.reduce_motion(), window, cx);
        }
    }
}

/// How far into a loop of `period` a view is that moves what it draws by
/// itself, from 0 to 1, in step with every other; 0 while the user asks
/// for reduced motion. It draws a [`ticks`] to move on.
pub fn turn(period: Duration, cx: &mut App) -> f32 {
    if cx.reduce_motion() {
        0.
    } else {
        SpinClock::phase(period, cx)
    }
}

/// An opacity breathing down to `low` and back once per `period`, for a
/// view as [`turn`] is.
pub fn breathe(low: f32, period: Duration, cx: &mut App) -> f32 {
    breath(low, turn(period, cx))
}

/// Fills its parent, which places it, and draws nothing: the view drawing
/// it draws again after `frame`, unless it is out of sight, the window is
/// hidden or the user asks for reduced motion.
pub fn ticks(frame: Duration) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let visible = window.content_mask().bounds.intersects(&bounds);
            if visible && !cx.reduce_motion() && window_shown(window, cx) {
                SpinClock::book(cx.background_executor().now() + frame, window, cx);
            }
        },
    )
    .absolute()
    .inset_0()
}

/// Inside a [`spin_scope`], leaves `ink` for the scope's [`Spinners`] to
/// draw and returns `true`. Outside one, books the drawing view's redraw
/// and returns `false`, for the caller to draw it. Ink scrolled or
/// clipped out of sight does neither, so it doesn't keep a view
/// redrawing.
fn hand_over(ink: Ink, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) -> bool {
    let mask = window.content_mask();
    let visible = mask.bounds.intersects(&bounds);
    let clock = cx.default_global::<SpinClock>();
    if let Some(scope) = clock.painting {
        if visible {
            let frame = clock.frame;
            let slot = Slot {
                ink,
                bounds,
                shown: vec![mask.bounds],
                frame,
            };
            clock.slots.entry(scope).or_default().push(slot);
        }
        return true;
    }
    if !cx.reduce_motion() && visible && window_shown(window, cx) {
        SpinClock::book(cx.background_executor().now() + ink.frame(), window, cx);
    }
    false
}

/// `text` with a highlight sweeping across it (`.shimmer`): a repeating
/// `low` to `high` to `low` gradient twice the text's width, whose peak
/// moves from the text's left edge to twice its width once per
/// [`motion::SHIMMER`], sampled per character. In the surrounding font,
/// one line tall.
pub fn shimmer(text: impl Into<SharedString>, low: Rgba, high: Rgba) -> AnyElement {
    Live::Shimmer {
        text: text.into(),
        low,
        high,
    }
    .into_any_element()
}

/// A box `size` large at the design's text size, scaled with the
/// window's rem, with corners of `radius`, breathing once per
/// [`motion::CARET_PULSE`].
pub fn caret(size: Size<Pixels>, radius: Pixels, color: Hsla) -> AnyElement {
    Live::Caret {
        size,
        radius,
        color,
    }
    .into_any_element()
}

/// A box `size` large at the design's text size, scaled with the
/// window's rem as are its corners of `radius`, in `color` breathing from
/// full opacity down to `low` of it and back once per `period`. It draws
/// on the [`SpinClock`] at a spinner's frame rate, so beside a spinner it
/// adds no frames.
pub fn pulse(
    size: Size<Pixels>,
    radius: Pixels,
    color: Hsla,
    low: f32,
    period: Duration,
) -> AnyElement {
    Live::Pulse {
        size: Some(size),
        radius,
        color,
        low,
        period,
    }
    .into_any_element()
}

/// A [`pulse`] that fills the element it is in.
pub fn pulse_fill(color: Hsla, low: f32, period: Duration) -> AnyElement {
    Live::Pulse {
        size: None,
        radius: Pixels::ZERO,
        color,
        low,
        period,
    }
    .into_any_element()
}

/// Paints a [`caret`] at `bounds`, for a drawing that places it itself,
/// such as text with the caret after its last word.
pub fn paint_caret(
    bounds: Bounds<Pixels>,
    radius: Pixels,
    color: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    let ink = Ink::Caret { color, radius };
    if !hand_over(ink.clone(), bounds, window, cx) {
        ink.paint(bounds, 1., cx.reduce_motion(), window, cx);
    }
}

/// Text a [`shimmer`] shaped, and its colors.
#[derive(Clone, Debug, PartialEq)]
struct ShimmerText {
    text: SharedString,
    font: Font,
    font_size: Pixels,
    line_height: Pixels,
    low: Rgba,
    high: Rgba,
}

impl ShimmerText {
    /// Paints the text with the gradient's peak `delta` of the way
    /// through its loop.
    fn paint(
        &self,
        origin: gpui::Point<Pixels>,
        delta: f32,
        opacity: f32,
        window: &mut Window,
        cx: &mut App,
    ) {
        let n = self.text.chars().count().max(1) as f32;
        // The gradient tiles every two widths, so the distance to the
        // nearest peak wraps and the loop has no seam.
        let peak = 2. * delta;
        let runs: Vec<TextRun> = (self.text.chars().enumerate())
            .map(|(i, c)| {
                let x = (i as f32 + 0.5) / n;
                let d = (x - peak).rem_euclid(2.);
                let t = (1. - d.min(2. - d)).clamp(0., 1.);
                TextRun {
                    len: c.len_utf8(),
                    font: self.font.clone(),
                    color: Hsla::from(crate::tokens::color::mix(self.high, t, self.low))
                        .opacity(opacity),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }
            })
            .collect();
        let line = window
            .text_system()
            .shape_line(self.text.clone(), self.font_size, &runs, None);
        let _ = line.paint(origin, self.line_height, TextAlign::Left, None, window, cx);
    }
}

/// A [`shimmer`], [`caret`] or [`pulse`].
enum Live {
    Shimmer {
        text: SharedString,
        low: Rgba,
        high: Rgba,
    },
    Caret {
        size: Size<Pixels>,
        radius: Pixels,
        color: Hsla,
    },
    Pulse {
        /// `None` to fill its parent.
        size: Option<Size<Pixels>>,
        radius: Pixels,
        color: Hsla,
        low: f32,
        period: Duration,
    },
}

impl Element for Live {
    type RequestLayoutState = Ink;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Ink) {
        let (extent, ink) = match self {
            Live::Shimmer { text, low, high } => {
                // As `StyledText` lays out text.
                let style = window.text_style();
                let rem = window.rem_size();
                let font_size = style.font_size.to_pixels(rem);
                let line_height =
                    window.pixel_snap(style.line_height.to_pixels(font_size.into(), rem));
                let text = ShimmerText {
                    text: text.clone(),
                    font: style.font(),
                    font_size,
                    line_height,
                    low: *low,
                    high: *high,
                };
                let run = TextRun {
                    len: text.text.len(),
                    font: text.font.clone(),
                    color: Hsla::default(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let width = window
                    .text_system()
                    .shape_line(text.text.clone(), font_size, &[run], None)
                    .width;
                (
                    size(width.ceil(), line_height).map(Length::from),
                    Ink::Shimmer(text),
                )
            }
            Live::Caret {
                size,
                radius,
                color,
            } => (
                size.map(|d| (d * (window.rem_size() / crate::tokens::REM)).into()),
                Ink::Caret {
                    color: *color,
                    radius: *radius,
                },
            ),
            Live::Pulse {
                size,
                radius,
                color,
                low,
                period,
            } => {
                let scale = window.rem_size() / crate::tokens::REM;
                (
                    match size {
                        Some(size) => size.map(|d| (d * scale).into()),
                        None => Size::full(),
                    },
                    Ink::Pulse {
                        color: *color,
                        radius: *radius * scale,
                        low: *low,
                        period: *period,
                    },
                )
            }
        };
        let style = Style {
            flex_shrink: 0.,
            size: extent,
            ..Style::default()
        };
        (window.request_layout(style, None, cx), ink)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Ink,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        ink: &mut Ink,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if !hand_over(ink.clone(), bounds, window, cx) {
            // The window's opacity for the element applies to it here.
            ink.paint(bounds, 1., cx.reduce_motion(), window, cx);
        }
    }
}

thread_local! {
    static LAYER_PAINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many frames a spin layer drew spinners in, on this thread (for tests).
pub fn layer_paints() -> usize {
    LAYER_PAINTS.with(std::cell::Cell::get)
}

/// The `(opacity, has_fade)` of every active slot across all scopes (for tests).
pub fn slot_frames(cx: &mut App) -> Vec<(f32, bool)> {
    let clock = cx.default_global::<SpinClock>();
    clock
        .slots
        .values()
        .flatten()
        .map(|slot| (slot.frame.opacity, slot.frame.fade.is_some()))
        .collect()
}

/// The place of every active slot across all scopes, and the parts of it that
/// show (for tests).
pub fn slot_places(cx: &mut App) -> Vec<(Bounds<Pixels>, Vec<Bounds<Pixels>>)> {
    let clock = cx.default_global::<SpinClock>();
    (clock.slots.values().flatten())
        .map(|slot| {
            let shown = slot.shown.iter().map(|part| part.intersect(&slot.bounds));
            (slot.bounds, shown.collect())
        })
        .collect()
}

/// The shimmers the layers draw for `scopes`, as of their last paint (for tests).
pub fn shimmers(scopes: &[EntityId], cx: &mut App) -> usize {
    let clock = cx.default_global::<SpinClock>();
    (scopes.iter().filter_map(|scope| clock.slots.get(scope)))
        .flatten()
        .filter(|slot| matches!(slot.ink, Ink::Shimmer(_)))
        .count()
}

/// Snaps a centered ring's top-left origin and diameter to integer device
/// pixels.
fn snap_ring_dp(center_x: f32, center_y: f32, diameter: f32, scale: f32) -> (f32, f32, f32) {
    let d_dp = (diameter * scale).round().max(4.0);
    let left_dp = (center_x * scale - d_dp * 0.5).round();
    let top_dp = (center_y * scale - d_dp * 0.5).round();
    (left_dp, top_dp, d_dp)
}

/// Snaps a concentric inner circle's diameter to the nearest integer device
/// pixel count with the same parity as `outer_d_dp`, so the margin around it is
/// an exact integer on all four sides.
fn concentric_circle_dp(
    outer_left_dp: f32,
    outer_top_dp: f32,
    outer_d_dp: f32,
    target_d_dp: f32,
) -> (f32, f32, f32) {
    let parity = ((outer_d_dp as i32) & 1) as f32;
    let k = ((target_d_dp - parity) * 0.5).round().max(0.0);
    let d_dp = (2.0 * k + parity).min(outer_d_dp);
    let inset_dp = (outer_d_dp - d_dp) * 0.5;
    (outer_left_dp + inset_dp, outer_top_dp + inset_dp, d_dp)
}

fn dp_square(left_dp: f32, top_dp: f32, d_dp: f32, scale: f32) -> Bounds<Pixels> {
    Bounds::new(
        point(px(left_dp / scale), px(top_dp / scale)),
        size(px(d_dp / scale), px(d_dp / scale)),
    )
}
