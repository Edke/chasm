//! The setup of a new worktree, in the headers its tab has anyway: the
//! step running and how far it is, or the one it stopped at, with what to do
//! about it, over a thin line along the header's bottom edge. Nothing is
//! laid out for it alone, so nothing moves when it starts or ends.
//!
//! One header of a tab says it: its session's, else the first. What the user
//! should know of how the worktree was made shows there too, until
//! dismissed. The steps and the running one's output open over the pane.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_model::{ActionId, SessionId};
use chasm_protocol::layout::Binding;
use chasm_protocol::{
    ActResult, Action, Rejection, SetupStage, WorktreeOpKind, WorktreeOpRow, WorktreeOpState,
    WorktreeRef, WorktreeStage,
};
use gpui::{
    AnyElement, App, Bounds, Context, Div, Element, ElementId, GlobalElementId, InspectorElementId,
    LayoutId, Pixels, Rgba, SharedString, Stateful, Style, Task, Window, div, linear_color_stop,
    linear_gradient, point, prelude::*, px, relative,
};

use super::Shell;
use super::split::At;
use crate::chat::launch::moves_to;
use crate::chat::ui::{self, Tone};
use crate::fmt::{capitalised, thousands};
use crate::hosts::HostRegistry;
use crate::icons::{Icon, icon, status_icon};
use crate::sidebar;
use crate::sidebar::model::still_to_move;
use crate::style;
use crate::style::Typed as _;
use crate::workspace::Selection;

/// Lines of output the panel shows.
const LINES: usize = 10;

/// A step that ends within this long shows no numbers (for moves and non-calm
/// operations).
const BRIEF_MS: i64 = 500;

/// How long a calm setup step runs before the header names it (and offers Skip
/// if the step can be skipped).
const SLOW_STEP_MS: i64 = 2_000;

/// Minimum time a revealed slow-step name stays before clearing on a step
/// transition, avoiding a brief flash when a step finishes right past 2 s.
const NAME_DWELL_MS: i64 = 700;

/// How long a remote may take to answer before that is said.
const SLOW_MS: i64 = 5_000;

/// Share of the continuous bar spanned by the planned steps; the rest is kept
/// for finalizing and the handover when the agent starts.
const STEPS_CAP: f32 = 0.94;

/// Target fill while finalizing (`stage == None`) before the agent starts.
const FINALIZE_TARGET: f32 = 0.97;

/// Critically damped spring natural frequencies (rad/s) for the running bar
/// and its finish glide to 100%.
const RUN_OMEGA: f32 = 6.2;
const FINISH_OMEGA: f32 = 11.0;

/// Finish glide cap, hold once the bar kisses the right edge, and fade-out.
const FINISH_MAX_GLIDE: Duration = Duration::from_millis(320);
const FINISH_HOLD: Duration = Duration::from_millis(80);
const FINISH_FADE: Duration = Duration::from_millis(260);
const FINISH_MAX_TOTAL: Duration = Duration::from_millis(660);

/// Monotonic spring progress state of a running calm setup's bar.
#[derive(Default)]
struct BarState {
    displayed: f32,
    velocity: f32,
    high_water: f32,
    last_step: Option<u32>,
    last_progress: Option<(u64, u64, Instant)>,
    progress_rate: f32,
    last_paint: Option<Instant>,
}

/// Live spring + fade state after a calm setup finishes and hands off to the
/// agent, preserving the running bar's velocity across the transition.
struct FinishState {
    displayed: f32,
    velocity: f32,
    last_paint: Option<Instant>,
    reached_end_at: Option<Instant>,
}

/// A calm setup's bar gliding to 100%, briefly holding, and fading out.
#[derive(Clone)]
struct FinishingBar {
    state: Rc<RefCell<FinishState>>,
    started: Instant,
}

impl FinishingBar {
    fn new(displayed: f32, velocity: f32, now: Instant) -> Self {
        Self {
            state: Rc::new(RefCell::new(FinishState {
                displayed: displayed.clamp(0.0, 1.0),
                velocity: velocity.max(0.0),
                last_paint: Some(now),
                reached_end_at: None,
            })),
            started: now,
        }
    }

    fn is_done(&self, now: Instant) -> bool {
        if now.saturating_duration_since(self.started) >= FINISH_MAX_TOTAL {
            return true;
        }
        self.state
            .borrow()
            .reached_end_at
            .is_some_and(|at| now.saturating_duration_since(at) >= FINISH_HOLD + FINISH_FADE)
    }
}

/// A slow step's name once revealed, held briefly to prevent flicker.
#[derive(Clone, Debug)]
struct ShownSlow {
    step: u32,
    text: String,
    shown_at_ms: i64,
}

/// What the window keeps of setups besides their rows.
#[derive(Default)]
pub(super) struct Setups {
    /// The worktree whose steps, or warning, are open.
    open: Option<WorktreeRef>,
    /// The pointer is on what opens them, whose press toggles them.
    toggle_hovered: bool,
    acted: Option<Acted>,
    /// What the user should know of worktrees, until dismissed.
    warnings: HashMap<WorktreeRef, SharedString>,
    /// Where the user was when they asked for a create, to go back to if
    /// they stop it.
    from: HashMap<ActionId, From>,
    /// Redraws once a running step has taken long enough to say more.
    wake: Option<(i64, Task<()>)>,
    /// Monotonic bar state per running calm setup.
    bars: HashMap<ActionId, Rc<RefCell<BarState>>>,
    /// Bars finishing (gliding to 100% and fading out) after a calm setup ends.
    finishing: HashMap<WorktreeRef, FinishingBar>,
    /// Drops expired finishing bars once their fade-out completes.
    finish_cleanup: Option<Task<()>>,
    /// Slow step names currently shown per running calm setup.
    shown_slow: HashMap<ActionId, ShownSlow>,
}

/// Where a create was asked for.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct From {
    pub worktree: Option<WorktreeRef>,
    pub shows: Option<Selection>,
}

/// The last action on a setup, and why chasmd refused it.
struct Acted {
    id: ActionId,
    /// The setup it acted on, and its state then.
    op: ActionId,
    state: WorktreeOpState,
    why: Option<String>,
}

/// A main area narrower than this has no room for a chat header's own
/// buttons beside those of a setup that stopped.
pub(super) const ROOMY: f32 = 460.;

/// What a header shows of a worktree's setup.
pub(super) struct Head {
    /// The step, with its glyph, which opens the panel.
    pub status: Option<AnyElement>,
    /// How far it is and what to do about it, at the header's end.
    pub end: Option<AnyElement>,
    /// Over the header, which is `relative`: the line along its bottom
    /// edge, and the open panel under it.
    pub over: Vec<AnyElement>,
    /// `end` holds the buttons of a setup that waits for the user, which
    /// take the room of those that open more panes.
    pub terse: bool,
}

impl Head {
    /// A bar of its own, over the top of a page without a header.
    pub fn bar(self) -> Div {
        let bar = div()
            .h(style::height::H32)
            .px(style::space::S12)
            .flex()
            .items_center()
            .justify_between()
            .gap(style::space::S10)
            .overflow_hidden()
            .whitespace_nowrap()
            .child(div().min_w_0().children(self.status))
            .children(self.end);
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .child(bar)
            .children(self.over)
    }
}

/// Whether `row` is a running worktree create/restore (not a session move, not
/// failed/stopped/interrupted), which uses the calm single-label header.
fn is_calm(row: &WorktreeOpRow) -> bool {
    row.state == WorktreeOpState::Running {}
        && matches!(row.kind, WorktreeOpKind::Create | WorktreeOpKind::Restore)
        && row.moves.is_none()
}

/// Whether `row` is a move to a worktree that is there which only just
/// began: most end before there is anything to say of them.
fn brief_move(row: &WorktreeOpRow) -> bool {
    still_to_move(row)
        && row.state == WorktreeOpState::Running {}
        && row.stage == Some(SetupStage::Move {})
        && sidebar::now_ms() - row.step_started_ms < BRIEF_MS
}

/// The step `row` is at, or stopped at, in words, with its glyph.
fn status(row: &WorktreeOpRow) -> (Icon, Rgba, String, Rgba) {
    if is_calm(row) {
        let text = match row.kind {
            WorktreeOpKind::Restore => "Restoring worktree",
            _ => "Creating worktree",
        };
        return (
            Icon::StatusRunning,
            style::working(),
            text.into(),
            style::working_text(),
        );
    }
    let step = || {
        row.steps
            .get(row.step as usize)
            .cloned()
            .unwrap_or_default()
    };
    match &row.state {
        WorktreeOpState::Running {} => {
            let text = match &row.stage {
                Some(SetupStage::Fetch { remote }) if remote.is_empty() => "Fetching".into(),
                Some(SetupStage::Fetch { remote }) => format!("Fetching from {remote}"),
                Some(SetupStage::Checkout {}) => "Checking out files".into(),
                Some(SetupStage::Hook {}) => format!("Running {}", step()),
                Some(SetupStage::Move {}) => "Moving the session".into(),
                Some(SetupStage::Setup {}) => step(),
                None => "Setting up".into(),
            };
            let (glyph, tone) = (Icon::StatusRunning, style::working());
            (glyph, tone, text, style::working_text())
        }
        WorktreeOpState::Waiting {} => (
            Icon::StatusRunning,
            style::soft(),
            "Moves when this turn ends".into(),
            style::soft(),
        ),
        WorktreeOpState::Stopping {} => (
            Icon::StatusRunning,
            style::soft(),
            "Stopping…".into(),
            style::soft(),
        ),
        WorktreeOpState::Interrupted {} => (
            Icon::StatusStopped,
            style::wait(),
            if still_to_move(row) {
                "Move interrupted".into()
            } else {
                "Setup interrupted".into()
            },
            style::wait(),
        ),
        WorktreeOpState::Failed { failure } if failure.stage == WorktreeStage::Stopped => (
            Icon::StatusStopped,
            style::wait(),
            if still_to_move(row) {
                "Move stopped".into()
            } else {
                "Setup stopped".into()
            },
            style::wait(),
        ),
        WorktreeOpState::Failed { .. } if still_to_move(row) => {
            let verb = match row.kind {
                WorktreeOpKind::Move => "move to",
                _ => "create",
            };
            let text = format!("Couldn't {verb} {}", moves_to(row));
            (Icon::StatusFailed, style::fail(), text, style::fail())
        }
        WorktreeOpState::Failed { .. } => {
            let text = match &row.stage {
                Some(SetupStage::Fetch { remote }) if remote.is_empty() => "Couldn't fetch".into(),
                Some(SetupStage::Fetch { remote }) => format!("Couldn't fetch from {remote}"),
                Some(SetupStage::Checkout {}) => "Couldn't check out the files".into(),
                Some(_) => format!("{} failed", step()),
                None => "Setup failed".into(),
            };
            (Icon::StatusFailed, style::fail(), text, style::fail())
        }
    }
}

/// How far the step `row` is at is, in its own numbers, or why it failed.
fn detail(row: &WorktreeOpRow, now_ms: i64) -> String {
    match &row.state {
        WorktreeOpState::Running {} => {}
        WorktreeOpState::Failed { failure }
            if failure.stage == WorktreeStage::Create || still_to_move(row) =>
        {
            return failure.message.clone();
        }
        _ => return String::new(),
    }
    let took = now_ms - row.step_started_ms;
    if took < BRIEF_MS {
        return String::new();
    }
    match (&row.stage, &row.progress) {
        (Some(SetupStage::Fetch { .. }), Some(p)) => {
            let percent = format!("{}%", p.percent());
            match p.bytes {
                Some(bytes) => format!("{percent} · {}", crate::fmt::bytes(bytes)),
                None => percent,
            }
        }
        (Some(SetupStage::Fetch { remote }), None) if took >= SLOW_MS => {
            let remote = if remote.is_empty() {
                "The remote"
            } else {
                remote
            };
            format!("{remote} is slow to answer")
        }
        (Some(SetupStage::Fetch { .. }), None) => "connecting".into(),
        (Some(SetupStage::Checkout {}), Some(p)) => {
            format!("{} of {}", thousands(p.done), thousands(p.total))
        }
        (Some(SetupStage::Checkout {}), None) => String::new(),
        _ => row.log.last().cloned().unwrap_or_default(),
    }
}

/// The name (and count, if any) of a running calm setup's current step once it
/// has run for at least [`SLOW_STEP_MS`].
fn calm_step_name(row: &WorktreeOpRow, now_ms: i64) -> Option<String> {
    if !is_calm(row) {
        return None;
    }
    let took = now_ms - row.step_started_ms;
    if took < SLOW_STEP_MS {
        return None;
    }
    let step = || {
        row.steps
            .get(row.step as usize)
            .cloned()
            .unwrap_or_default()
    };
    let text = match (&row.stage, &row.progress) {
        (Some(SetupStage::Fetch { remote }), Some(p)) => {
            let base = if remote.is_empty() {
                "Fetching".to_owned()
            } else {
                format!("Fetching from {remote}")
            };
            let percent = format!("{}%", p.percent());
            match p.bytes {
                Some(bytes) => format!("{base} · {percent} · {}", crate::fmt::bytes(bytes)),
                None => format!("{base} · {percent}"),
            }
        }
        (Some(SetupStage::Fetch { remote }), None) if took >= SLOW_MS => {
            let remote = if remote.is_empty() {
                "The remote"
            } else {
                remote.as_str()
            };
            format!("{remote} is slow to answer")
        }
        (Some(SetupStage::Fetch { remote }), None) => {
            if remote.is_empty() {
                "Fetching".into()
            } else {
                format!("Fetching from {remote}")
            }
        }
        (Some(SetupStage::Checkout {}), Some(p)) => {
            format!(
                "Checking out files · {} of {}",
                thousands(p.done),
                thousands(p.total)
            )
        }
        (Some(SetupStage::Checkout {}), None) => "Checking out files".into(),
        (Some(SetupStage::Hook {}), _) => format!("Running {}", step()),
        (Some(SetupStage::Setup {}), _) => step(),
        (Some(SetupStage::Move {}), _) | (None, _) => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// Relative share of the continuous progress bar given to each planned step,
/// giving slower steps (checkout and hooks) more room than quick steps.
fn step_weight(label: &str) -> f32 {
    if label == "Name the branch" {
        0.5
    } else if label == "Copy and link files" {
        0.7
    } else if label.starts_with("Fetch ") {
        1.0
    } else if label == "Check out files" || label == "Restore files" {
        2.6
    } else {
        4.8
    }
}

/// Exact analytical step of a critically damped spring (`x'' + 2wx' + w^2(x - target) = 0`),
/// giving C1-continuous velocity with no overshoot across any frame interval `dt`.
fn step_spring(x: f32, v: f32, target: f32, omega: f32, dt: f32) -> (f32, f32) {
    let delta = x - target;
    let e = (-omega * dt).exp();
    let c = v + omega * delta;
    let next_x = target + (delta + c * dt) * e;
    let next_v = (v - omega * c * dt) * e;
    (next_x, next_v)
}

/// Slice `(start, end)` of the continuous bar spanned by `row.step`, or `None`
/// once every planned step has finished (`at >= steps.len()`).
fn calm_slice(row: &WorktreeOpRow) -> Option<(f32, f32)> {
    let at = row.step as usize;
    if row.steps.is_empty() || at >= row.steps.len() {
        return None;
    }
    let weights: Vec<f32> = row.steps.iter().map(|s| step_weight(s)).collect();
    let total: f32 = weights.iter().sum::<f32>().max(0.001);
    let before: f32 = weights[..at].iter().sum();
    let start = (before / total) * STEPS_CAP;
    let end = ((before + weights[at]) / total) * STEPS_CAP;
    Some((start, end))
}

/// Target fill fraction (`0.0..=FINALIZE_TARGET`) for a running calm setup.
/// `within_override` lets the painter supply an inter-tick extrapolated fraction
/// during counted steps so the bar doesn't stall between discrete git updates.
fn calm_target_with(
    row: &WorktreeOpRow,
    now_ms: i64,
    reduced: bool,
    within_override: Option<f32>,
) -> f32 {
    let at = row.step as usize;
    if row.steps.is_empty() {
        return if reduced {
            0.5
        } else {
            let elapsed = ((now_ms - row.step_started_ms).max(0) as f32) / 1000.0;
            ((1.0 - (-elapsed / 2.2).exp()) * STEPS_CAP).max(0.02)
        };
    }
    if at >= row.steps.len() {
        if reduced {
            return FINALIZE_TARGET;
        }
        let elapsed = ((now_ms - row.step_started_ms).max(0) as f32) / 1000.0;
        return FINALIZE_TARGET + (0.985 - FINALIZE_TARGET) * (1.0 - (-elapsed / 1.2).exp());
    }
    let Some((start, end)) = calm_slice(row) else {
        return FINALIZE_TARGET;
    };
    let within = match (within_override, &row.progress) {
        (Some(w), _) => w.clamp(0.0, 1.0),
        (None, Some(p)) => (p.done as f32 / p.total.max(1) as f32).clamp(0.0, 1.0),
        (None, None) if reduced => 0.15,
        (None, None) => {
            let elapsed = ((now_ms - row.step_started_ms).max(0) as f32) / 1000.0;
            let (tau, cap) = match &row.stage {
                Some(SetupStage::Hook {}) => (3.6, 0.92),
                Some(SetupStage::Checkout {}) => (1.0, 0.14),
                Some(SetupStage::Setup {}) => (0.60, 0.88),
                Some(SetupStage::Fetch { .. }) => (0.85, 0.88),
                _ => (1.2, 0.88),
            };
            (1.0 - (-elapsed / tau).exp()) * cap
        }
    };
    (start + (end - start) * within).clamp(0.02, FINALIZE_TARGET)
}

#[cfg(test)]
fn calm_target(row: &WorktreeOpRow, now_ms: i64, reduced: bool) -> f32 {
    calm_target_with(row, now_ms, reduced, None)
}

fn ease_out(t: f32) -> f32 {
    let rest = 1.0 - t.clamp(0.0, 1.0);
    1.0 - rest * rest
}

enum BarMode {
    Running {
        state: Rc<RefCell<BarState>>,
        row: Box<WorktreeOpRow>,
    },
    Finishing(FinishingBar),
}

/// One continuous 2 px progress bar along the header's bottom edge: strictly
/// monotonic while running, gliding to 100% and fading out when the agent
/// takes over.
struct CalmBar {
    id: ElementId,
    mode: BarMode,
}

impl CalmBar {
    fn running(row: &WorktreeOpRow, state: Rc<RefCell<BarState>>) -> AnyElement {
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(style::r(2.))
            .debug_selector(|| "setup-line".into())
            .child(Self {
                id: ElementId::Name(format!("setup-calm-bar-{}", row.id).into()),
                mode: BarMode::Running {
                    state,
                    row: Box::new(row.clone()),
                },
            })
            .into_any_element()
    }

    fn finishing(worktree: &WorktreeRef, bar: FinishingBar) -> AnyElement {
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(style::r(2.))
            .debug_selector(|| "setup-line-finishing".into())
            .child(Self {
                id: ElementId::Name(format!("setup-calm-bar-finishing-{}", worktree.path).into()),
                mode: BarMode::Finishing(bar),
            })
            .into_any_element()
    }
}

impl Element for CalmBar {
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
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if cx.reduce_motion() {
            return;
        }
        let active = match &self.mode {
            BarMode::Running { .. } => true,
            BarMode::Finishing(bar) => !bar.is_done(Instant::now()),
        };
        if active {
            window.request_animation_frame();
        }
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
        let reduced = cx.reduce_motion();
        let now = Instant::now();
        let (fill, opacity) = match &self.mode {
            BarMode::Running { state, row } => {
                let mut st = state.borrow_mut();
                if st.last_step != Some(row.step) {
                    st.last_step = Some(row.step);
                    st.last_progress = None;
                    st.progress_rate = 0.0;
                }
                let within_override = if !reduced
                    && let Some(p) = row.progress
                    && p.total > 0
                {
                    let frac = (p.done as f32 / p.total as f32).clamp(0.0, 1.0);
                    match st.last_progress {
                        Some((prev_done, prev_total, prev_at))
                            if p.done == prev_done && p.total == prev_total =>
                        {
                            let since = now
                                .saturating_duration_since(prev_at)
                                .as_secs_f32()
                                .min(0.45);
                            let extrap = (frac + st.progress_rate * since)
                                .min((frac + 0.14).min(0.98))
                                .max(frac);
                            Some(extrap)
                        }
                        Some((prev_done, prev_total, prev_at))
                            if p.total == prev_total && p.done > prev_done =>
                        {
                            let dt_p = now
                                .saturating_duration_since(prev_at)
                                .as_secs_f32()
                                .max(0.02);
                            let inst_rate = ((p.done - prev_done) as f32 / p.total as f32) / dt_p;
                            st.progress_rate = if st.progress_rate > 0.0 {
                                0.45 * st.progress_rate + 0.55 * inst_rate
                            } else {
                                inst_rate
                            }
                            .clamp(0.0, 1.2);
                            st.last_progress = Some((p.done, p.total, now));
                            Some(frac)
                        }
                        _ => {
                            st.last_progress = Some((p.done, p.total, now));
                            Some(frac)
                        }
                    }
                } else {
                    None
                };
                let raw = calm_target_with(row, sidebar::now_ms(), reduced, within_override);
                st.high_water = st.high_water.max(raw).clamp(0.0, 1.0);
                if reduced {
                    st.displayed = st.high_water;
                    st.velocity = 0.0;
                } else if let Some(prev) = st.last_paint {
                    let dt = now.saturating_duration_since(prev).as_secs_f32().min(0.08);
                    let (next_x, next_v) =
                        step_spring(st.displayed, st.velocity, st.high_water, RUN_OMEGA, dt);
                    st.displayed = next_x.clamp(st.displayed, 1.0);
                    st.velocity = next_v.max(0.0);
                } else {
                    st.displayed = st.high_water.max(0.02);
                    st.velocity = 0.0;
                }
                st.last_paint = Some(now);
                (st.displayed, 1.0)
            }
            BarMode::Finishing(bar) => {
                if reduced || bar.is_done(now) {
                    return;
                }
                let mut st = bar.state.borrow_mut();
                if st.reached_end_at.is_none() {
                    if let Some(prev) = st.last_paint {
                        let dt = now.saturating_duration_since(prev).as_secs_f32().min(0.08);
                        let (next_x, next_v) =
                            step_spring(st.displayed, st.velocity, 1.0, FINISH_OMEGA, dt);
                        st.displayed = next_x.clamp(st.displayed, 1.0);
                        st.velocity = next_v.max(0.0);
                    }
                    st.last_paint = Some(now);
                    if st.displayed >= 0.996
                        || now.saturating_duration_since(bar.started) >= FINISH_MAX_GLIDE
                    {
                        st.displayed = 1.0;
                        st.velocity = 0.0;
                        st.reached_end_at = Some(now);
                    }
                }
                let opacity = match st.reached_end_at {
                    None => 1.0,
                    Some(at) => {
                        let after = now.saturating_duration_since(at);
                        if after <= FINISH_HOLD {
                            1.0
                        } else {
                            let fade_t = ((after - FINISH_HOLD).as_secs_f32()
                                / FINISH_FADE.as_secs_f32())
                            .clamp(0.0, 1.0);
                            1.0 - ease_out(fade_t)
                        }
                    }
                };
                (st.displayed, opacity)
            }
        };
        if opacity <= 0.001 {
            return;
        }
        window.paint_quad(gpui::fill(bounds, style::alpha(style::edge(), opacity)));
        let fill_w = bounds.size.width * fill;
        let run = style::alpha(style::run(), opacity);
        // Taper the soft leading edge out as the bar reaches 100% so it lands
        // crisply against the right edge.
        let tip_scale = if reduced || fill >= 0.998 {
            0.0
        } else {
            ((1.0 - fill) / 0.04).clamp(0.0, 1.0)
        };
        let feather = (bounds.size.width * 0.025).min(px(20.)).min(fill_w * 0.45) * tip_scale;
        let body_w = (fill_w - feather).max(px(0.));
        if body_w > px(0.) {
            let body = Bounds {
                origin: bounds.origin,
                size: gpui::size(body_w, bounds.size.height),
            };
            window.paint_quad(gpui::fill(body, run));
        }
        if feather > px(0.5) {
            let tip = Bounds {
                origin: point(bounds.origin.x + body_w, bounds.origin.y),
                size: gpui::size(feather, bounds.size.height),
            };
            window.paint_quad(gpui::fill(
                tip,
                linear_gradient(
                    90.,
                    linear_color_stop(run, 0.),
                    linear_color_stop(style::alpha(style::run(), 0.), 1.),
                ),
            ));
        }
    }
}

/// A stretch for each step, those done filled, the one running as far as
/// it is, or breathing where nothing counts it. Red once it failed.
fn line(row: &WorktreeOpRow) -> AnyElement {
    let bar = div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(style::r(2.))
        .flex()
        .gap(style::r(3.));
    let stopped = match &row.state {
        WorktreeOpState::Failed { failure } if failure.stage != WorktreeStage::Stopped => {
            Some(style::fail())
        }
        WorktreeOpState::Failed { .. } | WorktreeOpState::Interrupted {} => Some(style::wait()),
        WorktreeOpState::Waiting {}
        | WorktreeOpState::Running {}
        | WorktreeOpState::Stopping {} => None,
    };
    if let Some(tone) = stopped {
        return bar
            .debug_selector(|| "setup-line-stopped".into())
            .child(div().flex_1().bg(style::alpha(tone, 0.6)))
            .into_any_element();
    }
    let at = row.step as usize;
    bar.debug_selector(|| "setup-line".into())
        .children((0..row.steps.len().max(1)).map(|k| {
            let part = div().flex_1().bg(style::edge());
            let filled = |w: f32| div().h_full().w(relative(w)).bg(style::run());
            match (k.cmp(&at), &row.progress) {
                (Ordering::Less, _) => part.child(filled(1.)),
                (Ordering::Equal, Some(p)) => {
                    part.child(filled((p.done as f32 / p.total.max(1) as f32).min(1.)))
                }
                (Ordering::Equal, None) => part.child(crate::icons::pulse_fill(
                    style::run().into(),
                    0.25,
                    Duration::from_millis(2200),
                )),
                (Ordering::Greater, _) => part,
            }
        }))
        .into_any_element()
}

impl Shell {
    /// Keeps saying `text` of `worktree` until dismissed, and on which
    /// machine if not this one.
    pub(super) fn warn_of_setup(
        &mut self,
        worktree: WorktreeRef,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let mut text = capitalised(text);
        let host = self.host.id();
        if let Some(hosts) = HostRegistry::try_global(cx).filter(|_| !host.is_local()) {
            let name = hosts.read(cx).host_display_name(host);
            text = format!("{text} (on {name})");
        }
        let text = SharedString::from(text);
        self.setups.warnings.insert(worktree, text);
        cx.notify();
    }

    /// The user asked for the create `id` from where they are.
    pub(super) fn note_create(&mut self, id: ActionId) {
        let from = From {
            worktree: self.worktree.clone(),
            shows: self.selected(),
        };
        self.setups.from.insert(id, from);
    }

    /// Takes in that the setups `before` are now the model's.
    pub(super) fn setups_changed(&mut self, before: &[WorktreeOpRow], cx: &mut Context<Self>) {
        let gone = |op: &ActionId| !self.model.setups.iter().any(|row| row.id == *op);
        let ended = |op: &ActionId| gone(op) && before.iter().any(|row| row.id == *op);
        let ended: Vec<_> = self.setups.from.keys().copied().filter(ended).collect();
        // One being stopped is gone before chasmd says so.
        let stopping = self.setups.acted.as_ref().map(|acted| acted.op);
        for op in ended.into_iter().filter(|op| Some(*op) != stopping) {
            self.setups.from.remove(&op);
        }
        for row in &self.model.setups {
            if is_calm(row) {
                self.setups.bars.entry(row.id).or_default();
                self.setups.finishing.remove(&row.worktree());
            } else {
                self.setups.bars.remove(&row.id);
                self.setups.shown_slow.remove(&row.id);
            }
        }
        let mut started_finish = false;
        for old in before {
            if !is_calm(old) || !gone(&old.id) {
                continue;
            }
            let bar = self.setups.bars.remove(&old.id);
            self.setups.shown_slow.remove(&old.id);
            if Some(old.id) == stopping || cx.reduce_motion() {
                continue;
            }
            let (from, velocity) = bar
                .map(|st| {
                    let st = st.borrow();
                    (st.displayed, st.velocity)
                })
                .filter(|(v, _)| *v > 0.0)
                .unwrap_or((FINALIZE_TARGET, 0.0));
            self.setups.finishing.insert(
                old.worktree(),
                FinishingBar::new(from, velocity, Instant::now()),
            );
            started_finish = true;
        }
        if started_finish {
            self.schedule_finish_cleanup(cx);
        }
        self.sync_slow_names();
        self.wake_for_setups(cx);
    }

    /// Removes expired finishing bars once their fade-out completes.
    fn schedule_finish_cleanup(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.setups.finishing.retain(|_, bar| !bar.is_done(now));
        let next = self
            .setups
            .finishing
            .values()
            .map(|bar| FINISH_MAX_TOTAL.saturating_sub(now.saturating_duration_since(bar.started)))
            .min();
        let Some(wait) = next else {
            self.setups.finish_cleanup = None;
            return;
        };
        let wait = wait + Duration::from_millis(30);
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.schedule_finish_cleanup(cx);
                cx.notify();
            });
        });
        self.setups.finish_cleanup = Some(task);
    }

    /// Keeps per-op revealed slow-step names in sync, holding a newly shown
    /// name for [`NAME_DWELL_MS`] so names never flicker.
    fn sync_slow_names(&mut self) {
        let now = sidebar::now_ms();
        self.setups
            .shown_slow
            .retain(|id, _| self.model.setups.iter().any(|r| r.id == *id && is_calm(r)));
        for row in &self.model.setups {
            if !is_calm(row) {
                continue;
            }
            if let Some(name) = calm_step_name(row, now) {
                match self.setups.shown_slow.get_mut(&row.id) {
                    Some(prev) if prev.step == row.step => prev.text = name,
                    Some(prev) if now - prev.shown_at_ms < NAME_DWELL_MS => {}
                    _ => {
                        self.setups.shown_slow.insert(
                            row.id,
                            ShownSlow {
                                step: row.step,
                                text: name,
                                shown_at_ms: now,
                            },
                        );
                    }
                }
            } else if let Some(prev) = self.setups.shown_slow.get(&row.id)
                && now - prev.shown_at_ms >= NAME_DWELL_MS
            {
                self.setups.shown_slow.remove(&row.id);
            }
        }
    }

    /// The slow step name currently displayed for a calm setup, if any.
    fn calm_shown_name(&self, row: &WorktreeOpRow, now_ms: i64) -> Option<String> {
        if !is_calm(row) {
            return None;
        }
        if let Some(prev) = self.setups.shown_slow.get(&row.id) {
            if prev.step == row.step {
                return calm_step_name(row, now_ms).or_else(|| Some(prev.text.clone()));
            }
            if now_ms - prev.shown_at_ms < NAME_DWELL_MS {
                return Some(prev.text.clone());
            }
        }
        calm_step_name(row, now_ms)
    }

    /// Redraws once a running step passes the next length of time that
    /// changes what is said of it.
    fn wake_for_setups(&mut self, cx: &mut Context<Self>) {
        let now = sidebar::now_ms();
        let step_wakes = (self.model.setups.iter())
            .filter(|row| row.state == WorktreeOpState::Running {})
            .flat_map(|row| {
                [BRIEF_MS, SLOW_STEP_MS, SLOW_MS].map(|after| row.step_started_ms + after)
            });
        let dwell_wakes = self.setups.shown_slow.iter().filter_map(|(id, shown)| {
            let row = self.model.setups.iter().find(|r| r.id == *id)?;
            (row.step != shown.step).then_some(shown.shown_at_ms + NAME_DWELL_MS)
        });
        let next = step_wakes.chain(dwell_wakes).filter(|at| *at > now).min();
        let Some(at) = next else {
            self.setups.wake = None;
            return;
        };
        if self.setups.wake.as_ref().is_some_and(|(t, _)| *t == at) {
            return;
        }
        let wait = Duration::from_millis((at - now).unsigned_abs());
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.setups.wake = None;
                this.sync_slow_names();
                this.wake_for_setups(cx);
                cx.notify();
            });
        });
        self.setups.wake = Some((at, task));
    }

    fn act_on_setup(
        &mut self,
        row: &WorktreeOpRow,
        action: Action,
        cx: &mut Context<Self>,
        reply: impl FnOnce(&mut Self, &ActResult, &mut Context<Self>) + 'static,
    ) {
        let worktree = row.worktree();
        let id = self.act_then(action, cx, move |this, id, result, cx| {
            this.setup_acked(&worktree, id, &result, cx);
            reply(this, &result, cx);
        });
        self.setups.acted = Some(Acted {
            id,
            op: row.id,
            state: row.state.clone(),
            why: None,
        });
        cx.notify();
    }

    /// Notes why chasmd refused the last action. A failed step shows its
    /// own failure, so a retry failing again adds none.
    fn setup_acked(
        &mut self,
        worktree: &WorktreeRef,
        id: ActionId,
        result: &ActResult,
        cx: &mut Context<Self>,
    ) {
        let Some(acted) = self.setups.acted.as_mut().filter(|acted| acted.id == id) else {
            return;
        };
        acted.why = match result {
            ActResult::Rejected {
                reason: Rejection::WorktreeFailed(_),
            }
            | ActResult::Done { .. } => None,
            ActResult::Rejected {
                reason: Rejection::AlreadyResolved {} | Rejection::NotFound {},
            } => Some("setup already ended".into()),
            ActResult::Rejected { reason } => Some(crate::actions::draft::describe(reason)),
        };
        // The panel is what says it.
        let op = acted.op;
        if acted.why.is_some() && self.model.setups.iter().any(|row| row.id == op) {
            self.setups.open = Some(worktree.clone());
        }
        cx.notify();
    }

    /// Why the last action on `row` was refused, while it is as it was
    /// then.
    fn setup_refused(&self, row: &WorktreeOpRow) -> Option<SharedString> {
        let acted = self.setups.acted.as_ref()?;
        let why = (acted.op == row.id && acted.state == row.state)
            .then_some(acted.why.as_ref())
            .flatten()?;
        Some(SharedString::from(crate::sheet::sentence_case(why)))
    }

    /// Stops the create `row` before its worktree has its files, or puts
    /// it away once it stopped short: the worktree goes, and the user goes
    /// back to where they asked for it.
    pub(super) fn undo_create(&mut self, row: &WorktreeOpRow, cx: &mut Context<Self>) {
        let (op, attempt) = (row.id, row.attempt);
        let action = match row.state {
            WorktreeOpState::Waiting {} | WorktreeOpState::Running {} => {
                Action::StopWorktreeOp { op, attempt }
            }
            WorktreeOpState::Stopping {} => return,
            _ => Action::DismissWorktreeOp { op, attempt },
        };
        // A session that hasn't moved is where the user is already.
        if still_to_move(row) {
            return self.act_on_setup(row, action, cx, |_, _, _| {});
        }
        let name = moves_to(row);
        // What was written for its agent stays in the archived session.
        let prompted = row.session.is_some_and(|id| {
            let kept = (self.model.agent(id)).is_some_and(|a| a.queued > 0 || a.draft);
            kept || (self.chat_of(id, cx)).is_some_and(|chat| chat.read(cx).written(cx))
        });
        let worktree = row.worktree();
        // The toast says how it ended; the create's own answer, that git was
        // stopped, isn't news.
        self.branches_opening.remove(&op);
        self.act_on_setup(row, action, cx, move |this, result, cx| {
            if !matches!(result, ActResult::Done { .. }) {
                return;
            }
            let from = this.setups.from.remove(&op);
            if this.worktree.as_ref() == Some(&worktree) {
                this.leave_undone(&worktree, from, cx);
            }
            let kept = if prompted {
                " Your prompt is in Archived."
            } else {
                ""
            };
            this.toast(format!("Stopped opening {name}.{kept}"), None, cx);
        });
    }

    /// Goes back to `from`, or to the project's main worktree, from the
    /// undone `worktree`.
    fn leave_undone(&mut self, worktree: &WorktreeRef, from: Option<From>, cx: &mut Context<Self>) {
        let from = from.unwrap_or(From {
            worktree: None,
            shows: None,
        });
        self.focus_selected = true;
        let there = from.shows.filter(|shows| match shows {
            Selection::Agent(id) => self.model.agent(*id).is_some_and(|a| !a.archived()),
            Selection::Terminal(id) => self.model.shell(*id).is_some(),
            Selection::Automation { id, .. } => self.model.automation(*id).is_some(),
        });
        if let Some(shows) = there {
            return self.show(shows, cx);
        }
        let back = (from.worktree)
            .filter(|w| w != worktree && self.model.worktree(w).is_some())
            .or_else(|| self.main_worktree(&worktree.project));
        if let Some(back) = back {
            self.select_worktree(back, cx);
        }
    }

    /// Whether the header of what `shows`, in the pane `at`, is the one of
    /// its tab that says how the worktree's setup is.
    fn says_setup(&self, shows: Selection, at: Option<&At>) -> Option<WorktreeRef> {
        let Some(at) = at else {
            let row = self.model.setup_of(shows.agent()?)?;
            return Some(row.worktree());
        };
        let worktree = at.tab.worktree.clone();
        let session = self.model.setup_in(&worktree).and_then(|row| row.session);
        let panes = at.tab.visible();
        let owner = panes.iter().find(
            |(_, binding)| matches!(binding, Binding::Agent { session: s } if Some(*s) == session),
        );
        let (pane, _) = owner.or(panes.first())?;
        (*pane == at.pane).then_some(worktree)
    }

    /// What the header of what `shows` says of the worktree's setup.
    pub(super) fn setup_head(
        &self,
        shows: Selection,
        at: Option<&At>,
        cx: &Context<Self>,
    ) -> Option<Head> {
        // A session still to move says so itself, in the worktree it is in.
        if let Some(row) = shows.agent().and_then(|id| self.model.move_of(id)) {
            let head = || self.head_of(&row.worktree(), Some(row), Some(shows), at, cx);
            return (!brief_move(row)).then(head).flatten();
        }
        let worktree = self.says_setup(shows, at)?;
        self.setup_head_of(&worktree, Some(shows), at, cx)
    }

    pub(super) fn setup_head_of(
        &self,
        worktree: &WorktreeRef,
        shows: Option<Selection>,
        at: Option<&At>,
        cx: &Context<Self>,
    ) -> Option<Head> {
        let row = self.model.setup_in(worktree);
        self.head_of(worktree, row, shows, at, cx)
    }

    fn head_of(
        &self,
        worktree: &WorktreeRef,
        row: Option<&WorktreeOpRow>,
        shows: Option<Selection>,
        at: Option<&At>,
        cx: &Context<Self>,
    ) -> Option<Head> {
        let warning = self.setups.warnings.get(worktree);
        let finishing = (row.is_none() && !cx.reduce_motion())
            .then(|| self.setups.finishing.get(worktree).cloned())
            .flatten()
            .filter(|bar| !bar.is_done(Instant::now()))
            .map(|bar| CalmBar::finishing(worktree, bar));
        if row.is_none() && warning.is_none() && finishing.is_none() {
            return None;
        }
        let terse = (self.main_narrow || at.is_some_and(|at| at.multi))
            && row.is_some_and(|row| row.stopped());
        // Without room for it all, its start is cut: how far it is, then the
        // output's button, which the status is too.
        let end = (row.is_some() || warning.is_some()).then(|| {
            div()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .justify_end()
                .items_center()
                .gap(style::space::S8)
                .children(warning.map(|text| self.setup_warning(worktree, text, row.is_none(), cx)))
                .children(row.map(|row| self.setup_buttons(row, terse, cx)))
                .into_any_element()
        });
        // Under the step, which a chat's header starts with and others end
        // with.
        let chat = shows.is_some_and(|shows| shows.agent().is_some());
        let panel = (self.setups.open.as_ref() == Some(worktree)).then(|| {
            div()
                .absolute()
                .top(relative(1.))
                .left(style::space::S16)
                .right(if chat {
                    style::space::S16
                } else {
                    style::space::S12
                })
                .pt(style::space::S6)
                .flex()
                .when(!chat, |d| d.justify_end())
                .child(self.setup_panel(worktree, row, warning, cx))
                .into_any_element()
        });
        // While a move waits the agent is at work, which the header goes on
        // to say; where it goes shows beside where it is.
        let row = row.filter(|row| row.state != WorktreeOpState::Waiting {});
        let bar = row
            .map(|row| {
                if is_calm(row) {
                    let state = self.setups.bars.get(&row.id).cloned().unwrap_or_default();
                    CalmBar::running(row, state)
                } else {
                    line(row)
                }
            })
            .or(finishing);
        Some(Head {
            status: row.map(|row| self.setup_status(worktree, row, cx)),
            end,
            over: bar.into_iter().chain(panel).collect(),
            terse,
        })
    }

    /// Esc closes the panel of steps before it means anything else, unless
    /// something over the window has the keys.
    pub(super) fn esc_closes_setup(
        &mut self,
        event: &gpui::KeyDownEvent,
        _: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if key.key != "escape"
            || key.modifiers.modified()
            || !self.setup_open_here()
            || self.holds_focus()
        {
            return;
        }
        self.setups.open = None;
        cx.stop_propagation();
        cx.notify();
    }

    /// Whether the panel of steps is open in the tab in view: its
    /// worktree's, or that of the selected session's move.
    fn setup_open_here(&self) -> bool {
        let Some(open) = &self.setups.open else {
            return false;
        };
        let moving = (self.chat_in_view())
            .and_then(|id| self.model.move_of(id))
            .is_some_and(|row| row.worktree() == *open);
        moving || self.worktree.as_ref() == Some(open)
    }

    /// An element that opens the panel of `worktree`, or closes it.
    fn toggles_setup(
        &self,
        what: Stateful<Div>,
        worktree: &WorktreeRef,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let worktree = worktree.clone();
        what.cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                this.setups.toggle_hovered = *hovered;
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                let open = this.setups.open.as_ref() == Some(&worktree);
                this.setups.open = (!open).then(|| worktree.clone());
                cx.notify();
            }))
    }

    fn setup_status(
        &self,
        worktree: &WorktreeRef,
        row: &WorktreeOpRow,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (glyph, tone, text, color) = status(row);
        let status = div()
            .id("setup-status")
            .debug_selector(|| "setup-status".into())
            .children(crate::dev_control::maybe_target(|| "setup-status"))
            .min_w_0()
            .max_w_full()
            .flex()
            .items_center()
            .gap(style::space::S7)
            .px(style::space::S4)
            .rounded(style::radius::R4)
            .ty(style::ty::LABEL)
            .text_color(color)
            .hover(|s| s.bg(style::hover()))
            .child(crate::icons::beside_text(
                status_icon(glyph, style::icon::I14, tone),
                style::ty::LABEL,
                cx,
            ))
            .child(div().min_w_0().truncate().child(SharedString::from(text)));
        self.toggles_setup(status, worktree, cx).into_any_element()
    }

    fn setup_warning(
        &self,
        worktree: &WorktreeRef,
        text: &SharedString,
        alone: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let tip = text.clone();
        let warning = div()
            .id("setup-warning")
            .debug_selector(|| "setup-warning".into())
            .flex()
            .items_center()
            .gap(style::space::S6)
            .px(style::space::S6)
            .py(style::space::S2)
            .rounded(style::radius::R5)
            .ty(style::ty::CAPTION)
            .text_color(style::wait())
            .hover(|s| s.bg(style::hover()))
            .child(icon(Icon::Warn, style::icon::I13).flex_none())
            // The step running beside it is the news.
            .when(alone, |d| {
                d.child(div().max_w(style::r(260.)).truncate().child(text.clone()))
            })
            .tooltip(move |_, cx| crate::tooltip::text(tip.clone(), cx));
        self.toggles_setup(warning, worktree, cx)
    }

    /// How far the step is, and what to do: for a calm create, Cancel stays
    /// pinned at the end for the whole setup, with a slow step's name and Skip
    /// (if skippable) appearing to its left once that step has run for 2 s.
    /// Moves, failed, stopped and interrupted setups keep their full controls.
    fn setup_buttons(&self, row: &WorktreeOpRow, terse: bool, cx: &Context<Self>) -> Div {
        let can_act = self.hub.read(cx).state().can_act();
        let (op, attempt) = (row.id, row.attempt);
        let act = |button: Stateful<Div>, id: &'static str, action: Action| {
            let row = row.clone();
            named(button, id).when(can_act, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| {
                    this.act_on_setup(&row, action.clone(), cx, |_, _, _| {})
                }))
            })
        };
        let undo = |id: &'static str, label: String| {
            let row = row.clone();
            named(ui::text_button(id, label, can_act), id).when(can_act, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| this.undo_create(&row, cx)))
            })
        };
        if is_calm(row) {
            let now = sidebar::now_ms();
            let slow_name = (!terse).then(|| self.calm_shown_name(row, now)).flatten();
            let can_skip = matches!(row.stage, Some(SetupStage::Hook {} | SetupStage::Setup {}))
                && now - row.step_started_ms >= SLOW_STEP_MS;
            let worktree = row.worktree();
            let detail = slow_name.map(|text| {
                let label = div()
                    .id("setup-detail")
                    .max_w(style::r(240.))
                    .truncate()
                    .debug_selector(|| "setup-detail".into())
                    .px(style::space::S4)
                    .rounded(style::radius::R4)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .hover(|s| s.bg(style::hover()).text_color(style::muted()))
                    .child(SharedString::from(text));
                self.toggles_setup(label, &worktree, cx)
            });
            let skip = can_skip.then(|| {
                act(
                    ui::text_button("setup-skip", "Skip", can_act),
                    "setup-skip",
                    Action::SkipWorktreeStep { op, attempt },
                )
            });
            let revealed = (detail.is_some() || skip.is_some()).then(|| {
                let key = SharedString::from(format!("setup-slow-{}-{}", row.id, row.step));
                chasm_ui::fade::Hover::appearing(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::space::S6)
                        .child(chasm_ui::fade::Hover::appearance(key.clone()))
                        .children(detail)
                        .children(skip),
                    &key,
                )
            });
            return div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::space::S6)
                .children(revealed)
                .child(undo("setup-cancel", "Cancel".into()));
        }
        let detail = Some(detail(row, sidebar::now_ms())).filter(|d| !terse && !d.is_empty());
        let detail = detail.map(|text| {
            div()
                .max_w(style::r(240.))
                .truncate()
                .debug_selector(|| "setup-detail".into())
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child(SharedString::from(text))
        });
        let buttons = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S6)
            .children(detail);
        let small = |id: &'static str, label: &'static str, tone| {
            ui::button(id, label, tone, can_act).h(style::r(24.))
        };
        match &row.state {
            WorktreeOpState::Waiting {} => buttons.child(undo("setup-cancel", "Cancel".into())),
            WorktreeOpState::Running {} if row.placed || still_to_move(row) => {
                buttons.child(undo("setup-cancel", "Cancel".into()))
            }
            WorktreeOpState::Running {}
                if matches!(row.stage, Some(SetupStage::Hook {} | SetupStage::Setup {})) =>
            {
                buttons.child(act(
                    ui::text_button("setup-skip", "Skip", can_act),
                    "setup-skip",
                    Action::SkipWorktreeStep { op, attempt },
                ))
            }
            // A snapshot's changes going back into files that are there
            // can be neither undone nor left out.
            WorktreeOpState::Running {} | WorktreeOpState::Stopping {} => buttons,
            _ if row.placed || still_to_move(row) => {
                let undo = match row.moves.as_ref().filter(|m| !m.moved) {
                    Some(moves) => undo("setup-stay", format!("Stay in {}", moves.from)),
                    None => undo("setup-remove", "Remove".into()),
                };
                buttons.child(undo).child(act(
                    small("setup-retry", "Try again", Tone::Primary),
                    "setup-retry",
                    Action::RetryWorktreeOp { op, attempt },
                ))
            }
            _ => {
                let worktree = row.worktree();
                let shown = self.setups.open.as_ref() == Some(&worktree);
                let label = if shown { "Hide output" } else { "Output" };
                let output = self.toggles_setup(
                    named(ui::text_button("setup-output", label, true), "setup-output"),
                    &worktree,
                    cx,
                );
                buttons
                    .child(output)
                    .when(row.can_continue, |d| {
                        d.child(act(
                            small("setup-continue", "Continue anyway", Tone::Secondary),
                            "setup-continue",
                            Action::ContinueWorktreeOp { op, attempt },
                        ))
                    })
                    .when(!row.can_continue && row.session.is_none(), |d| {
                        d.child(act(
                            small("setup-dismiss", "Dismiss", Tone::Secondary),
                            "setup-dismiss",
                            Action::DismissWorktreeOp { op, attempt },
                        ))
                    })
                    .child(act(
                        small("setup-retry", "Retry", Tone::Primary),
                        "setup-retry",
                        Action::RetryWorktreeOp { op, attempt },
                    ))
            }
        }
    }

    /// The steps, with the output of the one running or stopped at, and
    /// what the user should know of the worktree.
    fn setup_panel(
        &self,
        worktree: &WorktreeRef,
        row: Option<&WorktreeOpRow>,
        warning: Option<&SharedString>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut body: Vec<AnyElement> = Vec::new();
        if let Some(row) = row {
            body.extend(self.setup_steps(row, cx));
        }
        if let Some(text) = warning {
            let worktree = worktree.clone();
            body.push(
                div()
                    .flex_none()
                    .py(style::space::S4)
                    .flex()
                    .items_start()
                    .gap(style::space::S8)
                    .child(crate::icons::beside_text(
                        icon(Icon::Warn, style::icon::I12).text_color(style::wait()),
                        style::ty::LABEL,
                        cx,
                    ))
                    .child(div().flex_1().min_w_0().child(text.clone()))
                    .child(
                        ui::text_button("setup-warning-dismiss", "Dismiss", true).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.setups.warnings.remove(&worktree);
                                if this.model.setup_in(&worktree).is_none() {
                                    this.setups.open = None;
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .into_any_element(),
            );
        }
        let panel = chasm_ui::menu::panel()
            .id("setup-panel")
            .debug_selector(|| "setup-panel".into())
            .w(style::r(400.))
            .max_w_full()
            .whitespace_normal()
            .px(style::space::S12)
            .py(style::space::S6)
            // A press on what opens it toggles it instead.
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.setups.toggle_hovered {
                    this.setups.open = None;
                    cx.notify();
                }
            }))
            .child(chasm_ui::scroll_edges::shaded(
                div()
                    .id("setup-steps")
                    .max_h(style::r(320.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(style::r(2.))
                    .ty(style::ty::LABEL)
                    .children(body),
            ));
        gpui::deferred(panel).with_priority(1).into_any_element()
    }

    fn setup_steps(&self, row: &WorktreeOpRow, cx: &Context<Self>) -> Vec<AnyElement> {
        let failure = match &row.state {
            WorktreeOpState::Failed { failure } => Some(failure),
            _ => None,
        };
        let failed = failure.is_some_and(|f| f.stage != WorktreeStage::Stopped);
        let stopped = failure.is_some() || row.state == WorktreeOpState::Interrupted {};
        let at = row.step as usize;
        let skip = row.log.len().saturating_sub(LINES);
        let log = &row.log[skip..];
        let mut out: Vec<AnyElement> = Vec::new();
        for (k, label) in row.steps.iter().enumerate() {
            out.push(setup_step(label, k.cmp(&at), failed, stopped, cx));
            if k != at {
                continue;
            }
            if let Some(failure) = failure.filter(|_| failed) {
                out.push(
                    div()
                        .flex_none()
                        .pl(style::r(20.))
                        .text_color(style::text2())
                        .child(SharedString::from(failure.message.clone()))
                        .into_any_element(),
                );
            }
            if !log.is_empty() {
                let well = log_well(log, row.log_truncated || skip > 0);
                out.push(well.ml(style::r(20.)).into_any_element());
            }
        }
        out.extend(self.setup_refused(row).map(|why| {
            div()
                .flex_none()
                .py(style::space::S4)
                .text_color(style::fail())
                .debug_selector(|| "setup-refused".into())
                .child(why)
                .into_any_element()
        }));
        let can_act = self.hub.read(cx).state().can_act();
        if stopped && !row.placed && !still_to_move(row) {
            let worktree = row.worktree();
            // Where its session and its hooks run.
            let cwd = (row.session)
                .and_then(|id| Some(self.model.agent(id)?.cwd.clone()))
                .filter(|cwd| !cwd.is_empty());
            out.push(
                div()
                    .flex_none()
                    .pt(style::space::S4)
                    .flex()
                    .child(
                        ui::text_button("setup-terminal", "Open shell", can_act).when(
                            can_act,
                            |b| {
                                b.on_click(cx.listener(move |this, _, _, cx| {
                                    this.setups.open = None;
                                    this.new_shell_at(worktree.clone(), cwd.clone(), cx)
                                }))
                            },
                        ),
                    )
                    .into_any_element(),
            );
        }
        out
    }

    /// The chat of `session` in the tab on screen, if it is open.
    fn chat_of(&self, session: SessionId, cx: &App) -> Option<gpui::Entity<crate::chat::ChatView>> {
        let mut chats =
            (self.slots.values().filter_map(|slot| slot.chat.as_ref())).chain(&self.loose_chat);
        chats
            .find(|chat| chat.read(cx).session() == session)
            .cloned()
    }
}

/// `button`, for tests and demos to find as `id`.
fn named(button: Stateful<Div>, id: &'static str) -> Stateful<Div> {
    button
        .debug_selector(move || id.into())
        .children(crate::dev_control::maybe_target(|| id))
}

/// The latest lines of a step's output in a monospace well, the newest at
/// the bottom, under "…" if there were earlier ones. The well is as tall
/// as the lines it is given.
fn log_well(log: &[String], cut: bool) -> Div {
    div()
        .flex_none()
        .mt(style::r(2.))
        .mb(style::space::S4)
        .px(style::space::S10)
        .py(style::space::S6)
        .flex()
        .flex_col()
        .justify_end()
        .overflow_hidden()
        .rounded(style::radius::R6)
        .bg(style::well())
        .border_1()
        .border_color(style::border())
        .ty(style::ty::CAPTION.mono())
        .text_color(style::muted())
        .when(cut, |d| d.child("…"))
        .child(div().flex_none().whitespace_nowrap().child(
            chasm_ui::selectable::SelectableText::new("setup-log", log.join("\n")),
        ))
}

/// One step's row, marked by where it stands against the step at `at`:
/// done before it, failed, stopped or running at it, waiting after it.
fn setup_step(
    label: &str,
    against: std::cmp::Ordering,
    failed: bool,
    stopped: bool,
    cx: &gpui::App,
) -> AnyElement {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let (mark, tone): (AnyElement, _) = match against {
        Less => (
            icon(Icon::Check, style::icon::I12)
                .text_color(style::run())
                .into_any_element(),
            style::text2(),
        ),
        Equal if failed => (
            icon(Icon::X, style::icon::I12)
                .text_color(style::fail())
                .into_any_element(),
            style::strong(),
        ),
        Equal if stopped => (
            icon(Icon::Warn, style::icon::I12)
                .text_color(style::wait())
                .into_any_element(),
            style::strong(),
        ),
        Equal => (
            ui::spinner(style::icon::I11, style::working()),
            style::strong(),
        ),
        Greater => (
            icon(Icon::Circle, style::icon::I12)
                .text_color(style::faint())
                .into_any_element(),
            style::faint(),
        ),
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S8)
        .h(style::r(24.))
        .text_color(tone)
        .child(crate::icons::beside_text(mark, style::ty::LABEL, cx).w(style::r(12.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(SharedString::from(label.to_owned())),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use chasm_protocol::layout::{LayoutRev, WorkspaceSelection};
    use chasm_protocol::{
        Key, Op, ProjectId, Row, ServerMsg, StepProgress, Topic, TopicSnapshot, WorktreeFailure,
    };
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::super::Shell;
    use super::super::sidebar_view::tests::{index_events, mount};
    use super::super::tests::{ack, index_delta as deliver, last_acted, workspace_events};
    use super::*;
    use crate::fixtures::{project, setup_row, worktree};
    use crate::sync::SyncHub;

    fn op_id() -> ActionId {
        "01JEB6Q8Z3M4N5P6Q7R8S9T0VX".parse().unwrap()
    }

    fn setup(state: WorktreeOpState) -> WorktreeOpRow {
        WorktreeOpRow {
            steps: vec!["Create worktree".into(), "npm install".into()],
            step: 1,
            step_started_ms: sidebar::now_ms(),
            can_continue: true,
            log: vec!["added 3 packages".into()],
            ..setup_row(op_id(), "/new", state)
        }
    }

    fn failed() -> WorktreeOpState {
        WorktreeOpState::Failed {
            failure: WorktreeFailure {
                stage: WorktreeStage::Hook,
                message: "npm install failed".into(),
                exit_code: Some(1),
                output: String::new(),
                truncated: false,
            },
        }
    }

    fn row(op: WorktreeOpRow) -> Vec<Op> {
        vec![Op::Upsert(Box::new(Row::WorktreeOp(Box::new(op))))]
    }

    /// A window on the worktree `/new`, which has no tab, and on `/repo`
    /// beside it, as `new`'s setup is at `state`.
    fn shown(
        cx: &mut TestAppContext,
        state: WorktreeOpState,
    ) -> (Entity<Shell>, VisualTestContext) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let selected = Row::WorkspaceSelection(WorkspaceSelection {
            rev: LayoutRev(1),
            worktree: Some(new()),
        });
        let mut workspace = workspace_events(cx, 0, vec![selected]);
        for event in &mut workspace {
            if let chasm_client::Event::Topic {
                msg:
                    ServerMsg::Snapshot {
                        body:
                            TopicSnapshot::Workspace {
                                sidebar_projects, ..
                            },
                        ..
                    },
                ..
            } = event
            {
                sidebar_projects.push(ProjectId("p".into()));
            }
        }
        hub.update(cx, |hub, cx| {
            let index = hub.handle(&Topic::Index {}).unwrap();
            let rows = vec![
                project("p", "Repo", "/repo"),
                worktree("p", "/repo", Some("main"), true),
                worktree("p", "/new", Some("new"), false),
                Row::WorktreeOp(Box::new(setup(state))),
            ];
            hub.apply_events(index_events(index, true, 0, rows), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        (shell, window_cx)
    }

    fn new() -> WorktreeRef {
        WorktreeRef {
            project: ProjectId("p".into()),
            path: "/new".into(),
        }
    }

    fn drawn(cx: &mut VisualTestContext, selector: &'static str) -> bool {
        cx.run_until_parked_with_frame();
        cx.debug_bounds(selector).is_some()
    }

    /// The setup at step `stage`, running since `ago` ms.
    fn at(stage: SetupStage, step: u32, ago: i64, progress: Option<StepProgress>) -> WorktreeOpRow {
        WorktreeOpRow {
            steps: ["Fetch origin/new", "Check out files", "npm install"]
                .map(str::to_owned)
                .to_vec(),
            step,
            stage: Some(stage),
            progress,
            step_started_ms: sidebar::now_ms() - ago,
            ..setup(WorktreeOpState::Running {})
        }
    }

    fn origin() -> SetupStage {
        SetupStage::Fetch {
            remote: "origin".into(),
        }
    }

    #[gpui::test]
    fn what_can_be_done_goes_with_how_far_it_is(cx: &mut TestAppContext) {
        let (_, mut cx) = shown(cx, WorktreeOpState::Running {});
        let cx = &mut cx;
        let buttons = |cx: &mut VisualTestContext| {
            [
                "setup-cancel",
                "setup-skip",
                "setup-remove",
                "setup-output",
                "setup-continue",
                "setup-retry",
            ]
            .into_iter()
            .filter(|b| cx.debug_bounds(b).is_some())
            .collect::<Vec<_>>()
        };
        // A running create shows Cancel throughout; Skip appears only once a
        // skippable step has run for 2 s.
        deliver(cx, 1, row(at(SetupStage::Hook {}, 2, 0, None)));
        assert_eq!(buttons(cx), ["setup-cancel"]);
        let cancel_before = cx.debug_bounds("setup-cancel").unwrap();
        assert!(cx.debug_bounds("setup-detail").is_none());
        deliver(
            cx,
            2,
            row(at(SetupStage::Hook {}, 2, SLOW_STEP_MS + 100, None)),
        );
        assert_eq!(buttons(cx), ["setup-cancel", "setup-skip"]);
        assert!(cx.debug_bounds("setup-detail").is_some());
        let cancel_after = cx.debug_bounds("setup-cancel").unwrap();
        let skip_bounds = cx.debug_bounds("setup-skip").unwrap();
        assert!(skip_bounds.right() <= cancel_after.left());
        assert_eq!(cancel_before.left(), cancel_after.left());
        assert_eq!(cancel_before.right(), cancel_after.right());
        // Checkout still keeps Cancel pinned without Skip.
        deliver(cx, 3, row(at(SetupStage::Checkout {}, 1, 0, None)));
        assert_eq!(buttons(cx), ["setup-cancel"]);
        let placed = |state| WorktreeOpRow {
            placed: true,
            state,
            can_continue: false,
            ..at(origin(), 0, 0, None)
        };
        deliver(cx, 4, row(placed(WorktreeOpState::Running {})));
        assert_eq!(buttons(cx), ["setup-cancel"]);
        deliver(cx, 5, row(placed(failed())));
        assert_eq!(buttons(cx), ["setup-remove", "setup-retry"]);
        deliver(cx, 6, row(setup(failed())));
        assert_eq!(
            buttons(cx),
            ["setup-output", "setup-continue", "setup-retry"]
        );
        deliver(cx, 7, row(setup(WorktreeOpState::Stopping {})));
        assert!(buttons(cx).is_empty());
    }

    #[test]
    fn calm_bar_gives_slow_steps_more_room_and_stays_below_full_until_done() {
        let now = 10_000;
        let steps = vec![
            "Fetch origin/main".to_owned(),
            "Check out files".to_owned(),
            "Copy and link files".to_owned(),
            "bun install".to_owned(),
        ];
        let mk = |step: u32, stage: Option<SetupStage>, ago: i64, progress| WorktreeOpRow {
            steps: steps.clone(),
            step,
            stage,
            progress,
            step_started_ms: now - ago,
            ..setup(WorktreeOpState::Running {})
        };
        let fetch_start = calm_target(&mk(0, Some(origin()), 0, None), now, false);
        let checkout_start = calm_target(
            &mk(
                1,
                Some(SetupStage::Checkout {}),
                0,
                Some(StepProgress {
                    done: 0,
                    total: 100,
                    bytes: None,
                }),
            ),
            now,
            false,
        );
        let files_start = calm_target(&mk(2, Some(SetupStage::Setup {}), 0, None), now, false);
        let hook_start = calm_target(&mk(3, Some(SetupStage::Hook {}), 0, None), now, false);
        let hook_mid = calm_target(&mk(3, Some(SetupStage::Hook {}), 4_000, None), now, false);
        let finalize = calm_target(&mk(4, None, 0, None), now, false);

        assert!(fetch_start < checkout_start);
        assert!(checkout_start < files_start);
        assert!(files_start < hook_start);
        assert!(hook_start < hook_mid);
        assert!(hook_mid < finalize);
        // Hook gets more bar space than copying files, and finalizing stays
        // short of 100% until the agent starts.
        let files_span = hook_start - files_start;
        let hook_span = STEPS_CAP - hook_start;
        assert!(hook_span > files_span * 3.0);
        assert!(finalize < 1.0);
    }

    #[test]
    fn calm_spring_is_monotonic_and_never_overshoots() {
        let (mut x, mut v) = (0.02_f32, 0.0_f32);
        let dt = 1.0 / 60.0;
        for step in 0..90 {
            let target = if step < 30 {
                0.30
            } else if step < 60 {
                0.80
            } else {
                1.0
            };
            let omega = if step < 60 { RUN_OMEGA } else { FINISH_OMEGA };
            let prev = x;
            (x, v) = step_spring(x, v, target, omega, dt);
            assert!(x >= prev - 1e-6, "moved backward: {prev} -> {x}");
            assert!(x <= target + 1e-5, "overshot {target}: {x}");
            assert!(v >= -1e-5, "negative velocity: {v}");
        }
        assert!(x > 0.99);
    }

    #[gpui::test]
    fn cancelling_goes_back_and_says_so(cx: &mut TestAppContext) {
        let (shell, mut cx) = shown(cx, WorktreeOpState::Running {});
        let cx = &mut cx;
        let placed = WorktreeOpRow {
            placed: true,
            ..at(origin(), 0, 0, None)
        };
        deliver(cx, 1, row(placed.clone()));
        click(cx, "setup-cancel");
        let (id, _) = last_acted(cx, |a| matches!(a, Action::StopWorktreeOp { .. })).unwrap();
        ack(
            cx,
            id,
            ActResult::Done {
                created: None,
                draft_rev: None,
            },
        );
        shell.read_with(cx, |s, _| {
            let said: Vec<_> = s.toasts.toasts.iter().map(|t| t.text.clone()).collect();
            assert_eq!(said, ["Stopped opening new."]);
        });
        let went = last_acted(cx, |a| {
            matches!(a, Action::Layout(chasm_protocol::layout::LayoutAction::SelectWorktree { worktree, .. })
                if worktree.path == "/repo")
        });
        let (went, _) = went.expect("went back");
        // chasmd keeps the selection there, for a second try.
        let reason = Rejection::NotFound {};
        ack(cx, went, ActResult::Rejected { reason });
        // Refused, as when the files came first, nothing is said to have
        // stopped.
        click(cx, "setup-cancel");
        let (id, _) = last_acted(cx, |a| matches!(a, Action::StopWorktreeOp { .. })).unwrap();
        let reason = Rejection::AlreadyResolved {};
        ack(cx, id, ActResult::Rejected { reason });
        shell.read_with(cx, |s, _| assert_eq!(s.toasts.toasts.iter().count(), 1));
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        cx.run_until_parked_with_frame();
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(at, gpui::Modifiers::default());
        cx.run_until_parked_with_frame();
    }

    #[gpui::test]
    fn a_warning_outlasts_the_setup_until_dismissed(cx: &mut TestAppContext) {
        let (shell, mut cx) = shown(cx, WorktreeOpState::Running {});
        let cx = &mut cx;
        let warned = WorktreeOpRow {
            warning: Some("may be out of date".into()),
            ..setup(WorktreeOpState::Running {})
        };
        deliver(cx, 1, row(warned));
        assert!(drawn(cx, "setup-warning"));
        deliver(cx, 2, vec![Op::Remove(Key::WorktreeOp { id: op_id() })]);
        assert!(!drawn(cx, "setup-status"));
        click(cx, "setup-warning");
        assert!(drawn(cx, "setup-panel"));
        // The same press closes it again.
        click(cx, "setup-warning");
        assert!(!drawn(cx, "setup-panel"));
        shell.update(cx, |s, cx| {
            s.setups.warnings.remove(&new());
            cx.notify();
        });
        assert!(!drawn(cx, "setup-warning"));
    }
}
