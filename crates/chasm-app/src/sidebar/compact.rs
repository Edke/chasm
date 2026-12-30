//! With `sidebar.compact_worktrees`, a worktree with one agent and nothing
//! else is that agent's row, which stands for the worktree too: its hover
//! card and menu tell of both. Its second line is the worktree's: the
//! branch and how it stands. The headings of other worktrees start where these rows do, and their lines a step further in,
//! so that a heading never reads as part of the row above it.

use super::focus::Workers;
use super::*;

/// How far a line is indented under its worktree's heading, and its number
/// inside it, which so stands under the branch's name.
const LINE_INDENT: f32 = 20.;
const LINE_START: f32 = 5.;

/// The indent of a single-agent row, inside a card border's width.
const START: f32 = 2.;

/// The indent of a card's heading inside its left border.
const HEADING_START: f32 = 5.;

/// The gap between the parts of a row.
const ROW_GAP: f32 = 7.;

/// What the second line holds besides the branch, badge and stats, in
/// design px: the insets of the sidebar, the rail and the row, the glyph
/// and what it stands under, and every gap.
const UNDER_CHROME: f32 = 128.;

/// The room of the chevron that folds a lead's workers.
const CHEVRON: f32 = 16.;

/// Where the middle of a row's status glyph is, past its indent, number and
/// a gap. The guides of an agent's subagents and of its workers both stand
/// under it, so that they are one line.
const STATUS: f32 = START + 1. + 10. + ROW_GAP + 7.;

/// The guide of a row's subagents, inside the row's indent.
pub(super) const SUBAGENTS: f32 = STATUS - START - 1.;

/// How much less room a worker has under a compact lead.
pub(super) const WORKERS_LESS: f32 = 13.;

/// What an agent's row holds of its worktree.
pub(super) struct Parts {
    /// Its second line.
    pub under: Div,
    /// How far its first line is from its place, and how much of it shows.
    pub first: Option<(gpui::Rems, gpui::Rems, f32)>,
}

/// From a worktree's name in its heading to where it is in its compact row,
/// under the agent's title.
const NAME_RIGHT: f32 = 62. - (HEADING_START + 21.);
const NAME_DOWN: f32 = 15.;

/// From an agent's line under a heading to where it is in a compact row.
const LINE_LEFT: f32 = LINE_INDENT + LINE_START - START;
const LINE_UP: f32 = 29.;

/// How tall a card's heading is with what is over it in the card.
const HEADING: f32 = 27.;

/// How much of a line shows `done` of its way past another.
fn passing(done: f32) -> f32 {
    (2. * done - 1.).abs()
}

/// `cx` with everything at rest, for what is only measured.
fn at_rest<T>(cx: &Ctx, f: impl FnOnce(&Ctx) -> T) -> T {
    let props = Props {
        swap: None,
        motion: None,
        ..cx.props.clone()
    };
    f(&Ctx {
        props: &props,
        on_event: cx.on_event.clone(),
        now_ms: cx.now_ms,
    })
}

/// The card of `card`, which was the compact row `before`, `done` of its way
/// from that: its heading comes up from the row's second line and its rows
/// down from the first. It is left `alone` if it has no lines any more.
pub(super) fn opens(
    frame: impl FnOnce(AnyElement, Option<Div>) -> Div,
    heading: AnyElement,
    rows: Option<Div>,
    alone: bool,
    before: &Card,
    done: f32,
    cx: &Ctx,
) -> AnyElement {
    let left = 1. - done;
    let heading = (div().relative())
        .left(style::r(NAME_RIGHT * left))
        .top(style::r(NAME_DOWN * left))
        .opacity(passing(done))
        .child(heading)
        .into_any_element();
    let rows = rows.map(|d| match alone {
        // Its agent goes where it is, and takes no room under the heading.
        true => (d.absolute().w_full())
            .top(style::r(HEADING - LINE_UP))
            .left(style::r(-LINE_LEFT)),
        false => d.relative().top(style::r(-LINE_UP * left)),
    });
    let was = at_rest(cx, |cx| {
        (before.sole_agent()).map(|a| row(before, &before.lines[0], a, cx).into_any_element())
    });
    ease::grows(frame(heading, rows), div().children(was), done)
}

/// The indent of a line under its worktree's heading, which is `shown` of
/// the way in.
pub(super) fn indented(frame: Stateful<Div>, shown: f32, cx: &Ctx) -> Stateful<Div> {
    match cx.props.compact {
        true => (frame.ml(style::r(LINE_INDENT * shown)))
            .pl(style::r(START + (LINE_START - START) * shown)),
        false => frame,
    }
}

/// How far along `worktree` is from the card it had to what it is now, and
/// that card, while it was one row and has a heading now, or the other way
/// round.
pub(super) fn turned<'a>(
    worktree: &WorktreeRef,
    one: bool,
    cx: &'a Ctx,
) -> Option<(f32, &'a Card<'a>)> {
    let swap = (cx.props.swap).filter(|s| s.eases && cx.props.compact)?;
    let before = card_before(swap, worktree)?;
    (before.sole_agent().is_some() != one).then_some((swap.done, before))
}

/// Where a worktree's heading starts.
pub(super) fn heading_start(cx: &Ctx) -> gpui::Rems {
    style::r(if cx.props.compact { HEADING_START } else { 7. })
}

/// The gap under `part` of `project`'s body, which isn't its last.
pub(super) fn gap_after(project: &FocusProject, part: Part, cx: &Ctx) -> f32 {
    let one = |k: usize| {
        (project.cards.get(k)).is_some_and(|c| c.sole_agent().is_some() && c.workers.is_empty())
    };
    match part {
        _ if !cx.props.compact => 4.,
        Part::Card(k) if one(k) && one(k + 1) => 2.,
        _ => 3.,
    }
}

/// `card`'s row, which is its agent `a`'s, with the workers it leads.
pub(super) fn row(card: &Card, l: &Line, a: &AgentLine, cx: &Ctx) -> Div {
    let (worktree, group) = (&card.worktree, card.group);
    let selected = cx.props.selected.is_some_and(|s| l.shows(s));
    let quiets = |d: Div| peek::quiets(d, cx.props.peek);
    let op = cx.props.ops.get(worktree);
    let landed = (cx.props.landed.get(worktree))
        .filter(|_| op.is_none())
        .and_then(|count| merge_card::landed_tag(count, worktree, cx));
    let workers = card.workers_at(0);
    let stats = |room: f32| {
        let carded: stats::Carded = {
            let (carded, id) = (cx.props.peek.worker_carded.clone(), a.id);
            Rc::new(move |cx| carded(id, cx))
        };
        let room = room - stats_beside(op, cx).filter(|_| landed.is_none())?;
        let room = stats::Room {
            numbers: room,
            mark: room,
        };
        stats::view(group, worktree, room, carded, cx).map(IntoElement::into_any_element)
    };
    let device = device_mark(group, worktree, cx).map(quiets);

    // The badge is beside the chevron, so that the second line is the same
    // whether the workers show or not.
    let fold = workers.map(|w| {
        let badge = w.folded.then(|| folded_badge(w, cx));
        let fold = (div().flex_none().flex().items_center())
            .child(fold(w, cx))
            .children(badge);
        quiets(fold).into_any_element()
    });
    let under = {
        let badge = worktree_badge(group, worktree, cx);
        // The rows of a chasmd that isn't there say nothing of now.
        let now = op.is_none() && cx.props.lists_current && !cx.props.as_of.lost();
        let name = group.label.chars().count().min(stats::NAME_KEPT) as f32 * stats::CHAR;
        let taken = if badge.is_some() { stats::BADGE } else { 0. };
        let room = cx.props.width - UNDER_CHROME - name - taken;
        let behind = (now.then(|| upstream::tag(group, worktree, room, cx))).flatten();
        let room = room - behind.as_ref().map_or(0., |(_, takes)| *takes);
        let color = if selected {
            style::text2()
        } else {
            style::muted()
        };
        div()
            .debug_selector(|| format!("compact-branch-{}", group.path))
            .relative()
            .flex()
            .items_center()
            .gap(style::r(ROW_GAP))
            .h(style::r(16.))
            .mt(style::r(-1.))
            // Under the harness.
            .pl(style::r(38.))
            .child(tic(worktree_glyph(group, op, style::icon::I12, 1., cx)))
            .child(card_name(worktree_label(group), color))
            .children(badge.map(|b| quiets(div().flex_none().flex().child(b))))
            .children(stats(room))
            .children(landed.map(quiets))
            .children(behind.map(|(tag, _)| quiets(tag)))
            .children(device)
            .children(op.map(|op| {
                let tag = op_tag(op, worktree, cx);
                // The card tells of a merge; anything else has a tooltip.
                match op.merge {
                    Some(_) => tag.into_any_element(),
                    None => quiets(div().flex_none().flex().child(tag)).into_any_element(),
                }
            }))
    };

    let on_event = cx.on_event.clone();
    let selection = l.selection();
    let chosen = cx.props.chosen_worktrees.contains(worktree);
    let on = cx.props.worktree == Some(worktree);
    // From the card it was: the branch comes down from its heading, and the
    // agent's line up from under that, or if it is new shows over the branch
    // once that made way.
    let worktree_was = turned(worktree, true, cx);
    let had = worktree_was.is_some_and(|(_, before)| before.lines.iter().any(|b| b.id() == l.id()));
    let (under, first) = match worktree_was {
        Some((done, _)) => {
            let left = 1. - done;
            let under = under
                .left(style::r(-NAME_RIGHT * left))
                .top(style::r(-NAME_DOWN * left));
            match had {
                true => (
                    under.opacity(passing(done)),
                    Some((style::r(LINE_LEFT * left), style::r(LINE_UP * left), 1.)),
                ),
                false => {
                    let shows = ((done - 0.65) / 0.35).max(0.);
                    (under, Some((gpui::Rems::ZERO, gpui::Rems::ZERO, shows)))
                }
            }
        }
        None => (under, None),
    };
    let parts = Parts { under, first };
    let frame = agent_line(a, cx.shortcut(l.shortcut), selected, fold, Some(parts), cx)
        .mx(px(0.))
        .pl(style::r(START + 1.))
        .pr(style::r(9.))
        .pb(style::space::S4)
        .when(on && !selected, |d| d.bg(style::alpha(style::text(), 0.03)))
        .when(chosen || cx.props.chosen.contains(&a.id), |d| {
            d.bg(style::sel())
        })
        .on_click(move |event: &ClickEvent, window, cx| {
            on_event(clicked(selection, event, cx), window, cx)
        })
        .children(reveal_mark(|s| l.shows(s), cx))
        .children(reveal_worktree_mark(worktree, cx));
    let frame = match worktree_drag(card, cx) {
        Some(drag) => frame.on_drag(drag, |drag, _, _, cx| {
            cx.new(|_| DragChip(drag.name.clone()))
        }),
        None => frame,
    };
    let first = match worktree_was {
        Some((done, before)) => {
            let was = at_rest(cx, |cx| {
                let line = (before.lines.iter().find(|b| b.id() == l.id())).map(|l| line(l, cx));
                card_frame(0.)
                    .child(card_heading(before, cx))
                    .children(card_rows(line))
            });
            ease::grows(frame, was, done)
        }
        None => frame.into_any_element(),
    };
    let first = match cx.props.swap {
        Some(swap) => {
            let before = lines_before(swap, worktree);
            // The row makes its own room.
            let mut was = swap.was.clone();
            if worktree_was.is_some() {
                was.insert(LineId::of(l));
            }
            let swap = Swap { was: &was, ..*swap };
            swap.show_lines(before, &card.lines, vec![first], cx)
        }
        None => vec![first],
    };
    let card_id = format!("worktree-card-{}", group.path);
    line_stack()
        .debug_selector(move || card_id)
        .child(line_stack().children(first))
        .children(match workers {
            Some(w) => workers::body(w, STATUS, true, cx),
            None => workers::gone(a.id, STATUS, true, cx),
        })
}

/// The chevron after a lead's title that folds its workers.
fn fold(w: &Workers, cx: &Ctx) -> Stateful<Div> {
    let on_toggle = cx.on_event.clone();
    let lead = w.lead;
    workers_disclosure(w, cx)
        .w(style::r(CHEVRON))
        .h(style::r(20.))
        // The press is the chevron's, not the row's under it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_toggle(SidebarEvent::ToggleWorkers(lead), window, cx)
        })
}
