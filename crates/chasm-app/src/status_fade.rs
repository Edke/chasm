//! Easing an agent's status change in: its glyph crossfades into the next
//! over [`motion::GLYPH`], and the sidebar row of one that was working and
//! now is done, waits on the user or has failed takes a soft tint in that
//! status's colour, which decays over [`motion::TINT`]. So does the row of
//! one that moved to another worktree, for the eye to find it there.
//!
//! The shell notes a change when a model it already showed is replaced by
//! one that differs ([`note_changes`]); a row that is first drawn, or one
//! that comes back from a reconnect or a re-sort, has no change noted and
//! draws as it is. Drawing reads what was noted. Frames are asked for only
//! while a fade or tint is live, and with reduced motion nothing is noted.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use chasm_model::SessionId;
use gpui::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
    Pixels, Position, Rems, Rgba, Style, Task, Window, div, prelude::*,
};

use crate::hosts::HostId;
use crate::icons::{Icon, status_icon};
use crate::sidebar::motion as moves;
use crate::sidebar::{SidebarModel, agent_glyph_tone};
use crate::style::{self, GlyphTone, motion};

/// The share of the status colour a tint starts at.
const TINT_ALPHA: f32 = 0.2;

/// Update interval for row tint decay (20 Hz instead of uncapped display vsync).
const TINT_INTERVAL: Duration = Duration::from_millis(50);

/// Update interval for glyph/title crossfades (30 Hz instead of uncapped display vsync).
const FADE_INTERVAL: Duration = Duration::from_millis(33);

struct TickState {
    pending: Rc<Cell<bool>>,
    /// Dropping `TickState` when the element stops being drawn cancels the timer.
    wake: Rc<RefCell<Option<Task<()>>>>,
}

/// Schedules stepped refreshes at `interval` until `until`, instead of polling
/// every display vsync via `with_animation`.
struct SteppedTick {
    id: ElementId,
    until: Instant,
    interval: Duration,
}

fn stepped_tick(id: String, until: Instant, interval: Duration) -> SteppedTick {
    SteppedTick {
        id: ElementId::Name(id.into()),
        until,
        interval,
    }
}

impl Element for SteppedTick {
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
        cx: &mut App,
    ) {
        let Some(id) = id else { return };
        let now = Instant::now();
        let remaining = self.until.saturating_duration_since(now);
        if remaining.is_zero() {
            return;
        }
        let schedule = window.with_element_state(id, |state: Option<TickState>, _| {
            let state = state.unwrap_or_else(|| TickState {
                pending: Rc::new(Cell::new(false)),
                wake: Rc::new(RefCell::new(None)),
            });
            let schedule = (!state.pending.get()).then(|| {
                state.pending.set(true);
                (state.pending.clone(), state.wake.clone())
            });
            (schedule, state)
        });
        if let Some((pending, wake)) = schedule {
            let wait = remaining.min(self.interval);
            let view = window.current_view();
            let task = window.spawn(cx, async move |cx| {
                cx.background_executor().timer(wait).await;
                pending.set(false);
                cx.update(|window, cx| {
                    cx.notify(view);
                    window.refresh();
                })
                .ok();
            });
            *wake.borrow_mut() = Some(task);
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

type Glyph = (Icon, GlyphTone);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Change {
    from: Glyph,
    to: Glyph,
    at: Instant,
    /// The tint, noted when a working agent reached a status worth a look
    /// or an agent moved to another worktree, and when.
    tint: Option<(GlyphTone, Instant)>,
}

/// The agents' titles that changed lately: what each was, and when it did.
type Titles = HashMap<(HostId, SessionId), (String, Instant)>;

thread_local! {
    static TITLES: RefCell<Titles> = RefCell::new(HashMap::new());
    static CHANGES: RefCell<HashMap<(HostId, SessionId), Change>> = RefCell::new(HashMap::new());
}

/// Whether going from `from` to `to` is a working agent arriving somewhere
/// that is worth a look.
fn tints(from: Glyph, to: Glyph) -> bool {
    from.0 == Icon::StatusRunning
        && from.1 == GlyphTone::Run
        && matches!(
            to.1,
            GlyphTone::Done | GlyphTone::Wait | GlyphTone::Ask | GlyphTone::Fail
        )
}

fn record(host: &HostId, id: SessionId, from: Glyph, to: Glyph, moved: bool, now: Instant) {
    let key = (host.clone(), id);
    CHANGES.with_borrow_mut(|changes| {
        changes.retain(|_, c| now.saturating_duration_since(c.at) < motion::TINT);
        let kept = changes
            .get(&key)
            .and_then(|c| c.tint)
            .filter(|(_, at)| now.saturating_duration_since(*at) < motion::TINT);
        let tint = (moved || tints(from, to)).then_some((to.1, now)).or(kept);
        changes.insert(
            key,
            Change {
                from,
                to,
                at: now,
                tint,
            },
        );
    });
}

/// Notes the agents of `host` whose glyph or worktree differs between
/// `old`, which the app showed, and `new`.
pub(crate) fn note_changes_for(host: &HostId, old: &SidebarModel, new: &SidebarModel) {
    let now = Instant::now();
    for row in new.agents() {
        let Some(was) = old.agent(row.id) else {
            continue;
        };
        if was.title != row.title && was.titled {
            TITLES.with_borrow_mut(|titles| {
                titles.retain(|_, (_, at)| moves::through(*at, moves::TITLE) < 1.);
                titles.insert((host.clone(), row.id), (was.title.clone(), now));
            });
        }
        let (from, to) = (agent_glyph_tone(Some(was)), agent_glyph_tone(Some(row)));
        let moved = was.worktree.is_some() && was.worktree != row.worktree;
        if from != to || moved {
            record(host, row.id, from, to, moved, now);
        }
    }
}

/// The title of `id` as `draw` draws it, crossing over from the one before
/// it while that change is recent.
pub(crate) fn title(
    host: &HostId,
    id: SessionId,
    text: String,
    draw: impl Fn(String) -> gpui::Div,
) -> gpui::Div {
    let live = TITLES.with_borrow(|titles| {
        let (was, at) = titles.get(&(host.clone(), id))?;
        let t = moves::through(*at, moves::TITLE);
        (t < 1. && *was != text).then(|| (was.clone(), *at, moves::settle(t)))
    });
    let Some((was, at, t)) = live else {
        return draw(text);
    };
    // The old one is gone by halfway, so the two are hardly read at once.
    let left = (1. - 2. * t).max(0.);
    let key = format!("title-{id}-{at:?}");
    div()
        .relative()
        .flex()
        .flex_1()
        .min_w_0()
        .child(draw(text).opacity(t))
        .child((div().absolute().inset_0().flex()).child(draw(was).opacity(left)))
        .child(stepped_tick(key, at + moves::TITLE, FADE_INTERVAL))
}

fn eased(since: Instant, now: Instant, span: std::time::Duration) -> f32 {
    let t = (now.saturating_duration_since(since).as_secs_f32() / span.as_secs_f32()).clamp(0., 1.);
    1. - (1. - t) * (1. - t)
}

/// The glyph `id` shows, crossing over from the one before it while that
/// change is recent.
pub(crate) fn status_glyph(
    id: SessionId,
    scope: &str,
    glyph: Icon,
    size: Rems,
    color: Rgba,
) -> AnyElement {
    status_glyph_for(&HostId::Local, id, scope, glyph, size, color)
}

pub(crate) fn status_glyph_for(
    host: &HostId,
    id: SessionId,
    scope: &str,
    glyph: Icon,
    size: Rems,
    color: Rgba,
) -> AnyElement {
    let now = Instant::now();
    let live = CHANGES.with_borrow(|c| {
        c.get(&(host.clone(), id))
            .copied()
            .filter(|c| c.to.0 == glyph && c.from != c.to)
            .filter(|c| now.saturating_duration_since(c.at) < lasts(c, scope))
    });
    let Some(change) = live else {
        return status_icon(glyph, size, color);
    };
    let t = eased(change.at, now, motion::GLYPH);
    // Spinners are drawn by a spinner layer, so they fade only through an
    // ink frame, not a div's opacity.
    let layer = |glyph: AnyElement, opacity: f32| {
        div().absolute().inset_0().child(crate::icons::ink_frame(
            opacity,
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(glyph),
        ))
    };
    let (from_icon, from_tone) = change.from;
    let slot = div().flex_none().relative().size(size);
    let key = format!("status-glyph-{scope}-{id}-{:?}", change.at);
    // The animation only asks for frames: each draws the fade as far along
    // as the clock is.
    slot.child(layer(
        status_icon(from_icon, size, from_tone.color()),
        1. - t,
    ))
    .child(layer(
        match pops(&change) {
            true => {
                let scale = moves::pop(moves::through(change.at, moves::POP));
                (crate::icons::icon(glyph, size).text_color(color))
                    .with_transformation(gpui::Transformation::scale(gpui::size(scale, scale)))
                    .into_any_element()
            }
            false => status_icon(glyph, size, color),
        },
        t,
    ))
    .children(rings(&change, scope).then(|| ring(change.at, size, color)))
    .child(stepped_tick(
        key,
        change.at + lasts(&change, scope),
        FADE_INTERVAL,
    ))
    .into_any_element()
}

/// How long the glyph takes to come to rest.
fn lasts(change: &Change, scope: &str) -> std::time::Duration {
    match (rings(change, scope), pops(change)) {
        (true, _) => moves::RING,
        (_, true) => moves::POP,
        _ => motion::GLYPH,
    }
}

/// Whether the glyph pops in: a working agent arrived somewhere that is
/// worth a look.
fn pops(change: &Change) -> bool {
    tints(change.from, change.to)
}

/// Whether a ring leaves the glyph: the agent needs the user now. Only in
/// the sidebar, once for each such change.
fn rings(change: &Change, scope: &str) -> bool {
    scope == "sidebar" && pops(change) && change.to.1 != GlyphTone::Done
}

/// A ring that widens around a glyph of `size` as it fades.
fn ring(at: Instant, size: Rems, color: Rgba) -> gpui::Div {
    let t = moves::through(at, moves::RING);
    let wide = 1.1 + 0.5 * moves::settle(t);
    let (side, out) = (size * wide, size * ((1. - wide) / 2.));
    div()
        .absolute()
        .top(out)
        .left(out)
        .size(side)
        .rounded_full()
        .border_1()
        .border_color(Rgba {
            a: 0.7 * (1. - t),
            ..color
        })
}

/// The colour a tint of `id`'s row is, and how much of it shows now, while
/// one is live.
pub(crate) fn tint_for(host: &HostId, id: SessionId) -> Option<(Rgba, f32, Instant)> {
    let now = Instant::now();
    CHANGES.with_borrow(|c| {
        let (tone, at) = c.get(&(host.clone(), id))?.tint?;
        (now.saturating_duration_since(at) < motion::TINT).then(|| {
            let left = 1. - eased(at, now, motion::TINT);
            (tone.color(), TINT_ALPHA * left, at)
        })
    })
}

/// A layer for a row's frame that tints it, if `id`'s row has a live tint,
/// asking for frames until it has decayed. Place it first among the
/// frame's children.
pub(crate) fn tint_layer_for(host: &HostId, id: SessionId) -> Option<AnyElement> {
    let (color, alpha, at) = tint_for(host, id)?;
    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .rounded(style::radius::R6)
            .bg(Rgba { a: alpha, ..color })
            .child(stepped_tick(
                format!("status-tint-{id}-{at:?}"),
                at + motion::TINT,
                TINT_INTERVAL,
            ))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use gpui::{Context, Render, Window};

    use super::*;

    struct TintHost {
        id: SessionId,
        renders: Rc<Cell<usize>>,
    }

    impl Render for TintHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div()
                .relative()
                .size_full()
                .children(tint_layer_for(&HostId::Local, self.id))
        }
    }

    #[gpui::test]
    fn status_tint_refreshes_at_stepped_rate_not_vsync(cx: &mut gpui::TestAppContext) {
        let id: SessionId = "00000000000000000000000077".parse().unwrap();
        let now = Instant::now();
        record(
            &HostId::Local,
            id,
            (Icon::StatusRunning, GlyphTone::Run),
            (Icon::StatusDone, GlyphTone::Done),
            false,
            now,
        );
        let renders = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view({
            let renders = renders.clone();
            move |_, _| TintHost { id, renders }
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let initial = renders.get();

        // Simulate 160 ms of 60 Hz display ticks (10 vsync intervals).
        // With TINT_INTERVAL = 50 ms (20 Hz), only 3 stepped ticks fire.
        for _ in 0..10 {
            cx.advance_clock(Duration::from_millis(16));
            cx.run_until_parked_with_frame();
        }
        let ticks = renders.get() - initial;
        assert!(
            (2..=4).contains(&ticks),
            "expected 2..=4 stepped tint ticks in 160 ms (20 Hz), got {ticks}"
        );
    }
}
