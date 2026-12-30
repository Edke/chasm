//! Fades for what the pointer reveals. GPUI's `group_hover` swaps styles at
//! once, so a button that appears under the pointer pops in; here it eases
//! in over [`motion::FADE`] instead, and goes at once when the pointer
//! leaves.
//!
//! A hover group draws a [`Hover::probe`] among its children, which notes
//! when the pointer entered it, and its revealed elements take
//! [`Hover::revealed`]. The group's name is its identity here, so it must be
//! unique among the groups on screen, not only among nested ones. An element
//! that appears as the app adds it rather than as the pointer does takes
//! [`Hover::appearing`].
//!
//! Only the group under the pointer asks for frames, and only until its
//! fade is over. With reduced motion, which a frozen demo clock counts as,
//! elements are as revealed as GPUI makes them, at once.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    App, Bounds, Element, ElementId, GlobalElementId, HitboxBehavior, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, Pixels, Position, SharedString, Style, Styled,
    Window, canvas,
};

use crate::tokens::motion;

thread_local! {
    /// The groups the pointer is in, and since when. A group the pointer
    /// left, or never entered, has no entry.
    static ENTERED: RefCell<HashMap<SharedString, Instant>> = RefCell::new(HashMap::new());
    /// Whether motion is reduced, as the theme last set it.
    static REDUCED: Cell<bool> = const { Cell::new(false) };
    /// The frame being drawn moves its groups under the pointer, rather
    /// than the pointer to them.
    static SETTLED: Cell<bool> = const { Cell::new(false) };
}

/// Sets whether motion is reduced. The theme keeps it as GPUI's own flag.
pub(crate) fn set_reduced(reduced: bool) {
    REDUCED.set(reduced);
    if reduced {
        ENTERED.with_borrow_mut(HashMap::clear);
    }
}

/// Whether motion is reduced, as the theme last set it.
pub(crate) fn reduced() -> bool {
    REDUCED.get()
}

/// How far into its fade something that started at `since` is, from 0 to 1,
/// eased out.
pub(crate) fn eased(since: Instant, now: Instant) -> f32 {
    let t = now.saturating_duration_since(since).as_secs_f32() / motion::FADE.as_secs_f32();
    // As CSS's `ease-out` rises: fast at first, then settling.
    let rest = 1. - t.clamp(0., 1.);
    1. - rest * rest
}

/// Drops its group's entry with the element state that holds it, which
/// GPUI drops once a frame doesn't draw the element.
struct Appeared(SharedString, Instant);

impl Drop for Appeared {
    fn drop(&mut self) {
        let _ = ENTERED.try_with(|entered| {
            if let Ok(mut entered) = entered.try_borrow_mut() {
                entered.remove(&self.0);
            }
        });
    }
}

/// Notes when it was first drawn, as the element state of `id`.
struct Appearance {
    id: ElementId,
    key: SharedString,
}

impl Element for Appearance {
    type RequestLayoutState = ();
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
    ) -> (LayoutId, ()) {
        let style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) {
        if REDUCED.get() {
            return;
        }
        let Some(id) = id else { return };
        let now = Instant::now();
        let key = self.key.clone();
        let since = window.with_element_state(id, |state: Option<Appeared>, _| {
            let state = state.unwrap_or_else(|| Appeared(key, now));
            (state.1, state)
        });
        ENTERED.with_borrow_mut(|entered| entered.insert(self.key.clone(), since));
        if now.saturating_duration_since(since) < motion::FADE {
            window.request_animation_frame();
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}

/// How visible something shown at `since` is now, from 0 to 1, asking for
/// the frames until it is fully so. For a view that fades in as it opens,
/// as a tooltip does: call it from its `render`.
pub fn fade_in(since: Instant, window: &mut Window) -> f32 {
    if REDUCED.get() {
        return 1.;
    }
    let shown = eased(since, Instant::now());
    if shown < 1. {
        window.request_animation_frame();
    }
    shown
}

/// Whether what fills a slot was there when the slot was first drawn, or
/// when it came.
#[derive(Clone, Copy, PartialEq)]
enum Filled {
    Empty,
    Since(Instant),
    Whole,
}

/// How visible what fills slot `id` is, from 0 to 1: it fades in over
/// [`motion::FADE`] if the slot was drawn empty before it was `ready`, and
/// shows whole if it never was. It asks for the frames of the fade. Call it
/// from the `render` of the view the slot is in.
pub fn filling(id: impl Into<ElementId>, ready: bool, window: &mut Window, cx: &mut App) -> f32 {
    let state = window.use_keyed_state(id, cx, |_, _| match ready {
        true => Filled::Whole,
        false => Filled::Empty,
    });
    let filled = match (*state.read(cx), ready) {
        (_, false) => Filled::Empty,
        (Filled::Empty, true) => Filled::Since(Instant::now()),
        (filled, true) => filled,
    };
    state.update(cx, |state, _| *state = filled);
    match filled {
        Filled::Empty => 0.,
        Filled::Since(since) => fade_in(since, window),
        Filled::Whole => 1.,
    }
}

/// `line`, a loading line, drawn only once it has been on screen for
/// [`motion::LOADING_DELAY`]; until then it takes no room and asks for the
/// frames up to that moment. It restarts whenever a frame doesn't draw it,
/// so give each wait the same `id` only while it is the one waiting. With
/// reduced motion it shows at once.
pub fn after_loading_delay(id: impl Into<ElementId>, line: impl IntoElement) -> impl IntoElement {
    LoadingLine {
        id: id.into(),
        line: Some(line.into_any_element()),
        before: None,
        delay: motion::LOADING_DELAY,
        always: REDUCED.get(),
    }
}

/// `before`, and `slow` in its place once it has been asked for longer than
/// [`motion::SLOW_ANSWER`]: for what waits for an answer that mostly comes
/// sooner. As [`after_loading_delay`], but with reduced motion too it waits.
pub fn once_slow(
    id: impl Into<ElementId>,
    before: impl IntoElement,
    slow: impl IntoElement,
) -> impl IntoElement {
    LoadingLine {
        id: id.into(),
        line: Some(slow.into_any_element()),
        before: Some(before.into_any_element()),
        delay: motion::SLOW_ANSWER,
        always: false,
    }
}

/// See [`after_loading_delay`].
struct LoadingLine {
    id: ElementId,
    line: Option<gpui::AnyElement>,
    /// Drawn until the line is.
    before: Option<gpui::AnyElement>,
    delay: Duration,
    /// The line is drawn from the first frame.
    always: bool,
}

/// When a [`LoadingLine`] was first drawn, whether its delay has elapsed,
/// and the single one-shot timer scheduled to refresh when it expires.
struct Waiting {
    since: Instant,
    due: Rc<Cell<bool>>,
    /// Dropping `Waiting` when the element stops being drawn cancels the timer.
    wake: Rc<RefCell<Option<gpui::Task<()>>>>,
}

impl Element for LoadingLine {
    /// Whether the line is drawn.
    type RequestLayoutState = bool;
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
    ) -> (LayoutId, bool) {
        let now = Instant::now();
        let due = match id {
            Some(id) => {
                let (due, schedule) = window.with_element_state(id, |state: Option<Waiting>, _| {
                    let state = state.unwrap_or_else(|| Waiting {
                        since: now,
                        due: Rc::new(Cell::new(self.always || self.delay.is_zero())),
                        wake: Rc::new(RefCell::new(None)),
                    });
                    let due = self.always
                        || state.due.get()
                        || now.saturating_duration_since(state.since) >= self.delay;
                    let schedule = (!due && state.wake.borrow().is_none()).then(|| {
                        let remaining = self
                            .delay
                            .saturating_sub(now.saturating_duration_since(state.since));
                        (remaining, state.due.clone(), state.wake.clone())
                    });
                    ((due, schedule), state)
                });
                if let Some((remaining, due_flag, wake)) = schedule {
                    let view = window.current_view();
                    let task = window.spawn(cx, async move |cx| {
                        cx.background_executor().timer(remaining).await;
                        due_flag.set(true);
                        cx.update(|window, cx| {
                            cx.notify(view);
                            window.refresh();
                        })
                        .ok();
                    });
                    *wake.borrow_mut() = Some(task);
                }
                due
            }
            None => true,
        };
        if !due {
            // The one drawn, whichever it is, is `line` from here on.
            self.line = self.before.take();
        }
        match self.line.as_mut() {
            Some(line) => (line.request_layout(window, cx), true),
            None => (window.request_layout(Style::default(), [], cx), false),
        }
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        shown: &mut bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let (true, Some(line)) = (*shown, self.line.as_mut()) {
            line.prepaint(window, cx);
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        shown: &mut bool,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let (true, Some(line)) = (*shown, self.line.as_mut()) {
            line.paint(window, cx);
        }
    }
}

/// Revealing by hover; see the module.
pub struct Hover;

impl Hover {
    /// Tells that the frame being drawn moves its rows, so a group that
    /// comes under a resting pointer in it shows what hover reveals whole
    /// and at once: the pointer was there already. Call it as the rows
    /// change, before they are built.
    pub fn settle(window: &Window) {
        SETTLED.set(true);
        window.on_next_frame(|_, _| SETTLED.set(false));
    }

    /// Notes whether the pointer is on its parent, which is `group`: place
    /// it among the group's children. It covers the parent, and catches
    /// nothing.
    pub fn probe(group: impl Into<SharedString>) -> impl IntoElement {
        let group: SharedString = group.into();
        canvas(
            |bounds: Bounds<Pixels>, window: &mut Window, _: &mut App| {
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |_, hitbox, window, _| {
                let now = Instant::now();
                // As the group's own hover styles read it.
                let inside = hitbox.is_hovered(window) && !REDUCED.get();
                ENTERED.with_borrow_mut(|entered| {
                    if !inside {
                        entered.remove(&group);
                        return;
                    }
                    let since = *entered.entry(group.clone()).or_insert_with(|| {
                        let whole = now.checked_sub(motion::FADE).filter(|_| SETTLED.get());
                        whole.unwrap_or(now)
                    });
                    if now.saturating_duration_since(since) < motion::FADE {
                        window.request_animation_frame();
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    /// Place among the children of an element that `key` fades in as
    /// [`Hover::appearing`], for as long as it is drawn.
    pub fn appearance(key: impl Into<SharedString>) -> impl IntoElement {
        let key: SharedString = key.into();
        Appearance {
            id: ElementId::Name(key.clone()),
            key,
        }
    }

    /// `element`, fading in from its first frame with an
    /// [`Hover::appearance`] of `key` in it.
    pub fn appearing<E: Styled>(element: E, key: &SharedString) -> E {
        if REDUCED.get() {
            return element;
        }
        element.opacity(Self::shown(key))
    }

    fn shown(group: &SharedString) -> f32 {
        ENTERED.with_borrow(|entered| {
            match entered.get(group) {
                Some(since) => eased(*since, Instant::now()),
                // Only the group under the pointer is visible at all.
                None if SETTLED.get() => 1.,
                None => 0.,
            }
        })
    }

    /// `element`, shown while the pointer is on `group` and fading in as it
    /// arrives. It takes up its room throughout.
    pub fn revealed<E>(element: E, group: &SharedString) -> E
    where
        E: Styled + InteractiveElement,
    {
        let element = element
            .invisible()
            .group_hover(group.clone(), |style| style.visible());
        if REDUCED.get() {
            return element;
        }
        // Hidden before the first frame, and until the pointer has been
        // seen to enter.
        element.opacity(Self::shown(group))
    }
}

/// How far a swap that began at `since` has gone, from 0 to 1, eased out,
/// over [`motion::GLYPH`]. Reduced motion is at the end at once.
fn glyph_progress(since: Option<Instant>) -> f32 {
    let Some(since) = since.filter(|_| !REDUCED.get()) else {
        return 1.;
    };
    let t = since.elapsed().as_secs_f32() / motion::GLYPH.as_secs_f32();
    let rest = 1. - t.clamp(0., 1.);
    1. - rest * rest
}

/// A glyph slot of `size` that shows `idle`, or `done` while `shown`,
/// crossfading over [`motion::GLYPH`] from `since`, when `shown` last
/// changed. It asks for frames only while the fade runs.
pub fn crossfade(
    id: impl Into<SharedString>,
    size: impl Into<gpui::Length> + Copy,
    idle: impl IntoElement,
    done: impl IntoElement,
    shown: bool,
    since: Option<Instant>,
) -> gpui::AnyElement {
    use gpui::{ParentElement as _, div};

    let t = glyph_progress(since);
    let (idle_opacity, done_opacity) = if shown { (1. - t, t) } else { (t, 1. - t) };
    let layer = |glyph: gpui::AnyElement, opacity: f32| {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .opacity(opacity)
            .child(glyph)
    };
    let slot = div().flex_none().relative().size(size);
    if t >= 1. {
        let glyph = if shown {
            done.into_any_element()
        } else {
            idle.into_any_element()
        };
        return slot.child(layer(glyph, 1.)).into_any_element();
    }
    let id: SharedString = format!("{}-{shown}", id.into()).into();
    gpui::AnimationExt::with_animation(
        slot.child(layer(idle.into_any_element(), idle_opacity))
            .child(layer(done.into_any_element(), done_opacity)),
        ElementId::Name(id),
        gpui::Animation::new(motion::GLYPH),
        |el, _| el,
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::{Context, Render, div, prelude::*};

    use super::*;

    struct DelayedHost {
        active: bool,
        renders: Rc<Cell<usize>>,
    }

    impl Render for DelayedHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div().size_full().when(self.active, |d| {
                d.child(after_loading_delay(
                    "test-loading",
                    div()
                        .debug_selector(|| "loading-shown".to_owned())
                        .child("Loading…"),
                ))
            })
        }
    }

    #[gpui::test]
    fn loading_line_waits_on_one_timer_without_polling_frames(cx: &mut gpui::TestAppContext) {
        set_reduced(false);
        let renders = Rc::new(Cell::new(0));
        let (view, mut cx) = cx.add_window_view({
            let renders = renders.clone();
            |_, _| DelayedHost {
                active: true,
                renders,
            }
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("loading-shown").is_none());
        let initial = renders.get();

        // Advancing in 16 ms frames up to just before LOADING_DELAY (150 ms)
        // must not trigger vsync polling frames.
        for _ in 0..8 {
            cx.advance_clock(Duration::from_millis(16));
            cx.run_until_parked_with_frame();
        }
        assert_eq!(
            renders.get(),
            initial,
            "LoadingLine burned frames while invisible during delay"
        );
        assert!(cx.debug_bounds("loading-shown").is_none());

        // Once the delay elapses, a single timer fires and reveals the line.
        cx.advance_clock(motion::LOADING_DELAY);
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("loading-shown").is_some());
        assert_eq!(renders.get(), initial + 1);

        // Unmounting before expiry cancels the timer so no stale refresh fires.
        view.update(cx, |host, cx| {
            host.active = false;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        view.update(cx, |host, cx| {
            host.active = true;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        view.update(cx, |host, cx| {
            host.active = false;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let after_unmount = renders.get();
        cx.advance_clock(motion::LOADING_DELAY * 2);
        cx.run_until_parked_with_frame();
        assert_eq!(renders.get(), after_unmount);
    }
}
