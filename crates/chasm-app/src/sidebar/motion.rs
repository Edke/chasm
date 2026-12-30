//! The sidebar's transitions beyond rows coming, going and folding (see
//! [`super::ease`]): rows that change places glide there, the highlight
//! follows the selection, and a hover trails off. The attention counts move by
//! themselves (see [`super::search_row`]).
//!
//! All draw at rest under reduced motion, and ask for frames only while
//! something moves.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_protocol::WorktreeRef;
use gpui::{
    AnyElement, App, Bounds, ContentMask, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, Pixels, Position, Rgba, Style,
    Window, div, fill, point, prelude::*, px, size,
};

use super::{ItemKey, LineId};
use crate::style;
use crate::workspace::Selection;

/// Rows gliding to their new places.
pub const GLIDE: Duration = Duration::from_millis(240);
/// The highlight following the selection, or crossing over to it.
pub const SELECT: Duration = Duration::from_millis(140);
/// A hovered row's fill going as the pointer leaves it.
pub const TRAIL: Duration = Duration::from_millis(140);
/// A status glyph popping in, as that of a count does.
pub const POP: Duration = crate::style::motion::COUNT;
/// The ring that leaves the glyph of an agent that needs the user.
pub const RING: Duration = Duration::from_millis(600);
/// A title crossing into the next.
pub const TITLE: Duration = Duration::from_millis(220);
/// The other projects folding away around the one in focus, and back.
pub const FOCUS: Duration = Duration::from_millis(240);

/// The farthest the highlight travels; past it, it crosses over instead.
const NEAR: Pixels = px(180.);

/// How far along `time` what began at `since` is, from 0 to 1.
pub fn through(since: Instant, time: Duration) -> f32 {
    (since.elapsed().as_secs_f32() / time.as_secs_f32()).clamp(0., 1.)
}

/// `t` with a fast start that settles, as the counts' numbers roll.
pub fn settle(t: f32) -> f32 {
    super::search_row::ease_out(t)
}

/// The scale of a glyph `t` through its pop, as the counts' glyphs pop: from
/// half its size, past it, then back to it.
pub fn pop(t: f32) -> f32 {
    super::search_row::pop(super::search_row::spring(t))
}

fn mix(a: Pixels, b: Pixels, t: f32) -> Pixels {
    a + (b - a) * t
}

fn faded(color: Rgba, by: f32) -> Rgba {
    Rgba {
        a: color.a * by,
        ..color
    }
}

/// What moves among a sidebar's rows, kept with the list from frame to frame.
#[derive(Clone, Default)]
pub struct Motion(Rc<RefCell<State>>);

#[derive(Default)]
struct State {
    glide: Option<Glide>,
    /// Where lines were last drawn, from the top of their list row.
    lines: HashMap<LineId, Pixels>,
    /// The top of the list row being drawn.
    row: Pixels,
    lit: Lit,
    card: Option<WorktreeRef>,
    left: Option<(Option<WorktreeRef>, Instant)>,
}

/// The highlight under the selected row.
#[derive(Default)]
struct Lit {
    at: Option<(Selection, Bounds<Pixels>)>,
    /// The selected row was drawn in this frame.
    drawn: bool,
    /// The selected row is in the lifted row being laid out.
    inside: bool,
    from: Option<(Bounds<Pixels>, Instant, Way)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// Travels to the row.
    Glides,
    /// Fades out where it was as it fades in at the row.
    Crosses,
    /// Fades out where it was: the press already shows on the row.
    Leaves,
}

/// Rows on their way to other places.
struct Glide {
    at: Instant,
    rows: Vec<(ItemKey, Leg)>,
    lines: HashMap<LineId, Leg>,
}

/// One row's way.
#[derive(Clone, Copy)]
struct Leg {
    from: Pixels,
    /// Where it was laid out in the first frame after.
    to: Option<Pixels>,
    /// It moved among the others, rather than they around it, so it is
    /// drawn over them.
    lifted: bool,
}

impl Glide {
    fn left(&self) -> f32 {
        1. - settle(through(self.at, GLIDE))
    }
}

impl Leg {
    pub fn new(from: Pixels, lifted: bool) -> Self {
        Self {
            from,
            to: None,
            lifted,
        }
    }

    fn off(&self, left: f32) -> Pixels {
        self.to.map_or(px(0.), |to| (self.from - to) * left)
    }
}

/// What a [`Glider`] holds.
#[derive(Clone)]
pub enum Key {
    Row(ItemKey),
    Line(LineId),
}

impl Motion {
    /// Sets rows and lines gliding, from the tops given: a list row's in the
    /// window, a line's in its row. `true` for those drawn over the rest, as
    /// those that were on their way over it still are.
    pub fn glide(
        &self,
        mut rows: Vec<(ItemKey, Pixels, bool)>,
        mut lines: Vec<(LineId, Pixels, bool)>,
    ) {
        for (key, _, lifted) in &mut rows {
            *lifted |= self.lifted(&Key::Row(key.clone()));
        }
        for (line, _, lifted) in &mut lines {
            *lifted |= self.lifted(&Key::Line(*line));
        }
        self.0.borrow_mut().glide = Some(Glide {
            at: Instant::now(),
            rows: (rows.into_iter())
                .map(|(k, from, lifted)| (k, Leg::new(from, lifted)))
                .collect(),
            lines: (lines.into_iter())
                .map(|(k, from, lifted)| (k, Leg::new(from, lifted)))
                .collect(),
        });
    }

    /// Whether rows or lines are on their way to other places.
    pub fn glides(&self) -> bool {
        let state = self.0.borrow();
        (state.glide.as_ref()).is_some_and(|g| through(g.at, GLIDE) < 1.)
    }

    fn lifted(&self, key: &Key) -> bool {
        let state = self.0.borrow();
        state.glide.as_ref().is_some_and(|g| match key {
            Key::Row(key) => g.rows.iter().any(|(k, leg)| k == key && leg.lifted),
            Key::Line(line) => g.lines.get(line).is_some_and(|leg| leg.lifted),
        })
    }

    /// How far from its place the row of `key` is drawn now.
    pub fn off(&self, key: &ItemKey) -> Pixels {
        let state = self.0.borrow();
        (state.glide.as_ref())
            .and_then(|g| {
                let (_, leg) = g.rows.iter().find(|(k, _)| k == key)?;
                Some(leg.off(g.left()))
            })
            .unwrap_or_default()
    }

    /// Where `line` was last drawn, from the top of its list row.
    pub fn line_at(&self, line: &LineId) -> Option<Pixels> {
        self.0.borrow().lines.get(line).copied()
    }

    /// The worktree whose card is in view, as of this frame.
    pub fn shows_card(&self, worktree: Option<&WorktreeRef>, still: bool) {
        let mut state = self.0.borrow_mut();
        if state.card.as_ref() == worktree {
            return;
        }
        let was = std::mem::replace(&mut state.card, worktree.cloned());
        state.left = (!still).then(|| (was, Instant::now()));
    }

    /// How much of the frame around `worktree`'s card shows.
    pub fn card(&self, worktree: &WorktreeRef) -> f32 {
        let state = self.0.borrow();
        let on = state.card.as_ref() == Some(worktree);
        match &state.left {
            Some((_, at)) if on => settle(through(*at, SELECT)),
            Some((Some(was), at)) if was == worktree => 1. - settle(through(*at, SELECT)),
            _ => f32::from(u8::from(on)),
        }
    }

    /// Drops what is over. Whether anything still moves.
    pub fn moves(&self) -> bool {
        let mut state = self.0.borrow_mut();
        state.glide = (state.glide.take()).filter(|g| through(g.at, GLIDE) < 1.);
        state.left = (state.left.take()).filter(|(_, at)| through(*at, SELECT) < 1.);
        let lit = &mut state.lit;
        lit.from = lit.from.filter(|(_, at, _)| through(*at, SELECT) < 1.);
        state.glide.is_some() || state.left.is_some() || state.lit.from.is_some()
    }

    /// `child`, the row or line of `key`, drawn on its way while it has one.
    pub fn place(&self, key: Key, child: impl IntoElement) -> AnyElement {
        let lifted = self.lifted(&key);
        let child = match lifted {
            true => {
                let (starts, ends, paints) = (self.clone(), self.clone(), self.clone());
                let selected = Rc::new(Cell::new(false));
                let found = selected.clone();
                // What it passes over mustn't show through it, the highlight
                // of another row neither.
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .bg(style::panel())
                    .child(
                        gpui::canvas(
                            move |_, _, _| starts.0.borrow_mut().lit.inside = false,
                            move |_, _, window, _| {
                                if selected.get() {
                                    paints.paint_lit(window);
                                }
                            },
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(child)
                    .child(
                        gpui::canvas(
                            move |_, _, _| found.set(ends.0.borrow().lit.inside),
                            |_, _, _, _| {},
                        )
                        .absolute(),
                    )
                    .into_any_element()
            }
            false => child.into_any_element(),
        };
        Glider {
            motion: self.clone(),
            key,
            lifted,
            child: Some(child),
        }
        .into_any_element()
    }

    /// Draws the highlight: place it before the list, so that it is under
    /// the rows.
    pub fn underlay(&self) -> impl IntoElement {
        let (before, after) = (self.clone(), self.clone());
        gpui::canvas(
            move |_, _, _| {
                let lit = &mut before.0.borrow_mut().lit;
                // Its row went out of view, or shows its own.
                if !std::mem::take(&mut lit.drawn) {
                    (lit.at, lit.from) = (None, None);
                }
            },
            move |bounds, _, window, _| {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    after.paint_lit(window)
                });
            },
        )
        .absolute()
        .inset_0()
    }

    /// Marks its parent as the row that shows `selection`, for the highlight.
    pub fn lights(&self, selection: Selection) -> impl IntoElement + use<> {
        let motion = self.clone();
        gpui::canvas(
            move |bounds, window, cx| motion.light(selection, bounds, window, cx),
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    fn light(
        &self,
        selection: Selection,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let lit = &mut self.0.borrow_mut().lit;
        if let Some((was, at)) = lit.at
            && was != selection
        {
            let from = lit.drawn_at(at);
            let pressed =
                bounds.contains(&window.mouse_position()) && !window.last_input_was_keyboard();
            let way = match () {
                _ if pressed => Way::Leaves,
                _ if (from.top() - bounds.top()).abs() <= NEAR => Way::Glides,
                _ => Way::Crosses,
            };
            let eases = !cx.reduce_motion();
            lit.from = eases.then(|| (from, Instant::now(), way));
        }
        lit.at = Some((selection, bounds));
        (lit.drawn, lit.inside) = (true, true);
        if lit.from.is_some() {
            window.request_animation_frame();
        }
    }

    fn paint_lit(&self, window: &mut Window) {
        let state = self.0.borrow();
        let lit = &state.lit;
        let Some((_, at)) = lit.at.filter(|_| lit.drawn) else {
            return;
        };
        let mut paint = |bounds: Bounds<Pixels>, share: f32| {
            let color = faded(style::sel(), share);
            window.paint_quad(fill(bounds, color).corner_radii(style::radius::R6));
        };
        match lit.from {
            Some((from, since, way)) => {
                let t = settle(through(since, SELECT));
                match way {
                    Way::Glides => paint(lit.drawn_at(at), 1.),
                    Way::Crosses => {
                        paint(from, 1. - t);
                        paint(at, t);
                    }
                    Way::Leaves => {
                        paint(from, 1. - t);
                        paint(at, 1.);
                    }
                }
            }
            None => paint(at, 1.),
        }
    }
}

impl Lit {
    /// Where it is drawn for a row that is `at`.
    fn drawn_at(&self, at: Bounds<Pixels>) -> Bounds<Pixels> {
        let Some((from, since, Way::Glides)) = self.from else {
            return at;
        };
        let t = settle(through(since, SELECT));
        Bounds::from_corners(
            point(mix(from.left(), at.left(), t), mix(from.top(), at.top(), t)),
            point(
                mix(from.right(), at.right(), t),
                mix(from.bottom(), at.bottom(), t),
            ),
        )
    }
}

/// See [`Motion::place`].
struct Glider {
    motion: Motion,
    key: Key,
    lifted: bool,
    child: Option<AnyElement>,
}

impl Glider {
    /// How far from `top`, where it is laid out, it is drawn; and notes it.
    fn off(&self, top: Pixels) -> Pixels {
        let state = &mut *self.motion.0.borrow_mut();
        let row = state.row;
        let mut off = px(0.);
        if let Some(glide) = &mut state.glide {
            let left = glide.left();
            let leg = match &self.key {
                Key::Row(key) => {
                    (glide.rows.iter_mut()).find_map(|(k, leg)| (k == key).then_some((leg, top)))
                }
                Key::Line(line) => glide.lines.get_mut(line).map(|leg| (leg, top - row)),
            };
            if let Some((leg, at)) = leg {
                leg.to.get_or_insert(at);
                off = leg.off(left).round();
            }
        }
        match &self.key {
            Key::Row(_) => state.row = top + off,
            Key::Line(line) => {
                state.lines.insert(*line, top + off - row);
            }
        }
        off
    }
}

impl Element for Glider {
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
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let child = self.child.as_mut().expect("laid out once");
        (child.request_layout(window, cx), ())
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
        let off = point(px(0.), self.off(bounds.top()));
        if self.lifted
            && let Some(child) = self.child.take()
        {
            let mask = window.content_mask();
            window.defer_draw(child, window.element_offset() + off, 0, Some(mask));
            return;
        }
        if let Some(child) = &mut self.child {
            window.with_element_offset(off, |window| child.prepaint(window, cx));
        }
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
        if let Some(child) = &mut self.child {
            child.paint(window, cx);
        }
    }
}

/// The fill of a row the pointer just left, on its way out. Place it first
/// among the children of the row, which has the hover fill itself.
pub fn trail() -> impl IntoElement {
    Trail
}

struct Trail;

#[derive(Clone, Copy, Default)]
struct Trailing {
    inside: bool,
    left: Option<Instant>,
}

impl Element for Trail {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some("trail".into())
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
    ) -> (LayoutId, ()) {
        let mut style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        style.inset.top = px(0.).into();
        style.inset.left = px(0.).into();
        style.size = size(gpui::relative(1.).into(), gpui::relative(1.).into());
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> Hitbox {
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(id) = id else { return };
        let eases = !cx.reduce_motion();
        let inside = hitbox.is_hovered(window);
        let left = window.with_element_state(id, |was: Option<Trailing>, _| {
            let was = was.unwrap_or_default();
            let left = match () {
                _ if inside || !eases => None,
                _ if was.inside => Some(Instant::now()),
                _ => was.left.filter(|at| through(*at, TRAIL) < 1.),
            };
            (left, Trailing { inside, left })
        });
        if let Some(at) = left {
            let color = faded(style::hover(), 1. - settle(through(at, TRAIL)));
            window.paint_quad(fill(bounds, color).corner_radii(style::radius::R6));
            window.request_animation_frame();
        }
    }
}
