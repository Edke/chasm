//! A lead's workers under its line, a row each along a guide: for one in
//! its own worktree, its branch (with the tail that tells it from its
//! siblings bright), its diff and its time; for one in the lead's own
//! worktree, its title, as any other agent line of the card. A disclosure
//! beside the lead's line folds them, and while folded a badge counts
//! them, or says how many work, or names how many wait on the user and
//! goes to the most pressing: on the worktree's line when the card has
//! one lead, else on the lead's own line.

use super::*;
use chasm_ui::fade::Hover;
use focus::{Worker, Workers};

/// The gap between the parts of a worker's row.
const ROW_GAP: f32 = 7.;

/// What a worker's row holds besides its branch, its stats and its end, in
/// design px: the insets of the sidebar, the card and the row, the guide's
/// indent, the number, two glyphs and every gap.
const ROW_CHROME: f32 = 145.;

/// How many characters of its telling part a branch keeps before the mark
/// for uncommitted changes, or the buttons' room beside a merge's tag,
/// takes room.
const LEAST_KEPT: usize = 7;

/// A caption character's width in a time or a tag, on average.
pub(super) const END_CHAR: f32 = 6.5;

/// A lead's line with its workers under it while they show; folded, the
/// line has the badge that counts them.
pub(super) fn lead_group(l: &Line, w: &Workers, worktree: &WorktreeRef, cx: &Ctx) -> Div {
    line_stack()
        .child(lead_line(l, w, worktree, cx))
        .children(body(w, 10., false, cx))
}

/// The lead's line, behind the disclosure that folds its workers.
fn lead_line(l: &Line, w: &Workers, worktree: &WorktreeRef, cx: &Ctx) -> Div {
    let toggle = workers_disclosure(w, cx);
    let on_toggle = cx.on_event.clone();
    let lead = w.lead;
    let badge = w.folded.then(|| {
        let badge = div().flex_none().flex().child(folded_badge(w, cx));
        peek::quiets(badge, cx.props.peek).into_any_element()
    });
    let has_subagents = l.agent().is_some_and(|a| !a.subagents.is_empty());
    div()
        .flex()
        .child(
            div()
                .relative()
                .flex_none()
                .child(toggle.on_click(move |_: &ClickEvent, window, cx| {
                    on_toggle(SidebarEvent::ToggleWorkers(lead), window, cx)
                }))
                // Past the lead's subagents, down to the first worker's elbow.
                .when(!w.folded && has_subagents, |d| {
                    d.child(
                        div()
                            .absolute()
                            .left(style::r(10.))
                            .top(style::r(26.))
                            .bottom(style::r(3.))
                            .w(px(1.))
                            .bg(style::border()),
                    )
                }),
        )
        .child(line_with(l, badge, cx, |d| {
            tab_drag_source(
                d.flex_1().min_w_0().ml(px(0.)).pl(style::r(3.)),
                l,
                worktree,
                cx,
            )
        }))
}

/// The chevron that folds the workers `w`, or shows them.
pub(super) fn workers_disclosure(w: &Workers, cx: &Ctx) -> Stateful<Div> {
    let hides = w.folded && w.holds(cx.props.worktree, cx.props.selected);
    let tip = match w.folded {
        true => "Show workers",
        false => "Fold workers",
    };
    disclosure(
        SharedString::from(format!("workers-fold-{}", w.lead)),
        !w.folded,
        hides,
        tip,
    )
}

/// A chevron that folds or unfolds, filled while it hides the selection.
fn disclosure(id: SharedString, open: bool, hides: bool, tip: &'static str) -> Stateful<Div> {
    let group = SharedString::from(format!("{id}-hover"));
    let selector = id.clone();
    let target = id.clone();
    div()
        .id(id)
        .debug_selector(move || selector.to_string())
        .relative()
        .children(crate::dev_control::maybe_target(move || target.clone()))
        .group(group.clone())
        .flex_none()
        .w(style::r(20.))
        .h(style::r(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R5)
        .cursor_pointer()
        .when(hides, |d| d.bg(style::sel()))
        .when(!hides, |d| d.hover(|s| s.bg(style::hover())))
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip, cx))
        .child(ease::chevron("chevron", open, style::icon::I12, move |c| {
            c.text_color(if hides {
                style::accent()
            } else {
                style::faint()
            })
            .group_hover(group.clone(), |s| s.text_color(style::strong()))
        }))
}

/// What a folded lead says of its workers after its title, clear of its
/// line's hover strip: how many need the user, in the glyph and colour of
/// the most pressing cause, and going to it; else how many work, behind
/// their rows' ring, or how many there are, unfolding them. The words are
/// in its tooltip.
pub(super) fn folded_badge(w: &Workers, cx: &Ctx) -> Stateful<Div> {
    let waiting = w.waiting();
    let working = w.working(|worktree| {
        (cx.props.ops.get(worktree))
            .and_then(|op| op.merge.as_ref())
            .is_some_and(|m| matches!(m.row.state, chasm_protocol::MergeState::Running { .. }))
    });
    // How many work isn't known of a machine that is away.
    let working = if cx.props.as_of.lost() { 0 } else { working };
    let on_event = cx.on_event.clone();
    let badge = div()
        .id(SharedString::from(format!("workers-badge-{}", w.lead)))
        .debug_selector(|| format!("workers-badge-{}", w.lead))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .gap(style::r(4.))
        .h(style::r(16.))
        .px(style::r(4.))
        .rounded(style::radius::R5)
        .ty(style::ty::CAPTION)
        .whitespace_nowrap()
        .cursor_pointer()
        // Before the line under it, which acts on the press.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    let Some(first) = waiting.first() else {
        let lead = w.lead;
        let all = crate::fmt::plural(w.rows.len(), "worker", "workers");
        let tip = match working {
            0 => SharedString::from(format!("{all}. Show workers")),
            _ => format!("{}. Show workers", working_of(working, w.rows.len())).into(),
        };
        let badge = match working {
            0 => badge.child(SharedString::from(w.rows.len().to_string())),
            _ => badge
                .child(status_icon(
                    Icon::StatusRunning,
                    style::icon::I12,
                    style::working(),
                ))
                .child(SharedString::from(working.to_string())),
        };
        return badge
            .bg(style::alpha(style::text(), 0.055))
            .text_color(style::text2())
            .hover(|s| s.bg(style::edge()))
            .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
            .on_click(move |_: &ClickEvent, window, cx| {
                cx.stop_propagation();
                on_event(SidebarEvent::ShowWorkers(lead), window, cx)
            });
    };
    let target = first.id;
    let (glyph, color) = agent_glyph(Some(first));
    let questions = waiting.iter().all(|a| {
        (a.effective.as_ref()).is_some_and(|e| {
            matches!(
                e.reason,
                AttentionReason::Secret {} | AttentionReason::Question {}
            )
        })
    });
    let (count, why) = match (questions, waiting.len()) {
        (true, _) => ("waiting", "waiting for your answer"),
        (false, 1) => ("needs you", "which needs you"),
        (false, _) => ("need you", "which needs you"),
    };
    let lead = w.lead;
    let tip = match waiting.len() > 1 {
        true => format!("{} {count}. Go to {}", waiting.len(), first.title),
        false => format!("Go to {}, {why}", first.title),
    };
    let tip = SharedString::from(match working {
        0 => tip,
        _ => format!("{tip}. {}", working_of(working, w.rows.len())),
    });
    badge
        .bg(style::alpha(color, 0.125))
        .text_color(color)
        .font_weight(FontWeight::MEDIUM)
        .hover(move |s| s.bg(style::alpha(color, 0.21)))
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        .on_click(move |_: &ClickEvent, window, cx| {
            cx.stop_propagation();
            // Unfolded first: the selection may not move, which is what
            // otherwise unfolds a worker's lead.
            on_event(SidebarEvent::ShowWorkers(lead), window, cx);
            on_event(SidebarEvent::Select(Selection::Agent(target)), window, cx)
        })
        .child(status_icon(glyph, style::icon::I12, color))
        .child(SharedString::from(waiting.len().to_string()))
}

/// How many of a lead's `all` workers work, for a tooltip.
fn working_of(working: usize, all: usize) -> String {
    let workers = if all == 1 { "worker" } else { "workers" };
    format!("{working} of {all} {workers} working")
}

/// What shows of `w` under its lead: its rows unless they are folded, on
/// their way in or out while that just changed or they are its first.
pub(super) fn body(w: &Workers, indent: f32, tight: bool, cx: &Ctx) -> Option<AnyElement> {
    let swap = cx.props.swap.filter(|s| s.eases);
    let before = swap.and_then(|s| workers_before(s, w.lead));
    let turned = swap.filter(|s| match before {
        Some(before) => before.folded != w.folded,
        // With its lead they come as a part of that.
        None => s.was.contains(&LineId::Agent(w.lead)),
    });
    match (turned, before) {
        (Some(s), _) if !w.folded => {
            let rows = ease::comes(rows(w, indent, tight, None, cx), s.done);
            Some(under_lead(rows, s.done))
        }
        (Some(s), Some(before)) => Some(leaves(before, indent, tight, s.done, cx)),
        _ => (!w.folded).then(|| rows(w, indent, tight, cx.props.swap, cx).into_any_element()),
    }
}

/// The rows of the workers `lead` had until now, on their way out: it has
/// none any more.
pub(super) fn gone(lead: SessionId, indent: f32, tight: bool, cx: &Ctx) -> Option<AnyElement> {
    let swap = cx.props.swap.filter(|s| s.eases)?;
    let before = workers_before(swap, lead).filter(|b| !b.folded)?;
    Some(leaves(before, indent, tight, swap.done, cx))
}

fn leaves(before: &Workers, indent: f32, tight: bool, done: f32, cx: &Ctx) -> AnyElement {
    let rows = ease::goes(rows(before, indent, tight, None, cx), done);
    under_lead(rows, 1. - done)
}

/// `rows` that are `shown` of the way in, with as much of the gap to their
/// lead.
fn under_lead(rows: AnyElement, shown: f32) -> AnyElement {
    (div().flex_none().w_full())
        .mt(LINE_GAP * (shown - 1.))
        .child(rows)
        .into_any_element()
}

/// The workers `lead` had before the swap.
fn workers_before<'a>(swap: &'a Swap, lead: SessionId) -> Option<&'a Workers<'a>> {
    (swap.before.projects.iter())
        .flat_map(|p| &p.cards)
        .flat_map(|c| &c.workers)
        .find(|b| b.lead == lead)
}

/// The rows of `w`, along a guide from the lead's line, `indent` px in.
/// They are `tight` to the guide under a compact lead.
fn rows(w: &Workers, indent: f32, tight: bool, swap: Option<&Swap>, cx: &Ctx) -> Div {
    let n = w.rows.len();
    div().flex().flex_col().ml(style::r(indent)).children({
        let rows = (w.rows.iter().enumerate())
            .map(|(k, r)| guided(r, k == 0, k + 1 == n, tight, cx).into_any_element());
        match swap {
            Some(swap) => {
                let before = workers_before(swap, w.lead)
                    .filter(|b| !b.folded)
                    .map_or(&[][..], |b| &b.rows);
                let line = |w: &Worker| LineId::of(&w.line);
                let was: Vec<_> = before.iter().map(line).collect();
                let is: Vec<_> = w.rows.iter().map(line).collect();
                let leaves =
                    |k: usize| guided(&before[k], false, false, tight, cx).into_any_element();
                swap.show(&was, &is, rows.collect(), leaves)
            }
            None => rows.collect(),
        }
    })
}

/// A worker's row with its piece of the guide: an elbow to it, and the
/// rail on to the next. Two pixels part adjacent rows, which the rail
/// spans.
fn guided(w: &Worker, first: bool, last: bool, tight: bool, cx: &Ctx) -> Div {
    // Up to the lead's own rail: a compact lead's ends higher.
    let up = match (first, tight) {
        (true, true) => 6.,
        (true, false) => 5.,
        (false, _) => 0.,
    };
    let elbow = div()
        .debug_selector(|| format!("worker-guide-{}", w.group.path))
        .absolute()
        .left_0()
        .top(style::r(-up))
        .h(style::r(13. + up))
        .w(style::r(7.))
        .border_l_1()
        .border_b_1()
        .border_color(style::border())
        .rounded_bl(style::radius::R5);
    // Filled: of a box as narrow as its one border, GPUI draws only half.
    let rail = (!last).then(|| {
        div()
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .w(px(1.))
            .bg(style::border())
    });
    div()
        .relative()
        .pl(style::r(8.))
        .when(!last, |d| d.pb(px(2.)))
        .children(rail)
        .child(elbow)
        .child(match w.own_worktree {
            true => compact_row(w, tight, cx),
            false => same_worktree_row(w, tight, cx),
        })
}

/// A worker in its lead's own worktree: its title, not the shared branch,
/// with the same frame and hover card as any other agent line of the card.
fn same_worktree_row(w: &Worker, tight: bool, cx: &Ctx) -> AnyElement {
    line_styled(&w.line, cx, |frame| {
        frame.pl(style::r(3.)).when(tight, |d| d.ml(px(0.)))
    })
}

/// The colour of a worker's branch after its common part: `attention`'s
/// when it needs the user, bright when it is a tail its siblings share a
/// part before, else an agent title's.
fn branch_color(tail: bool, attention: Option<Rgba>, selected: bool) -> Rgba {
    match attention {
        Some(color) => color,
        None if tail => style::strong(),
        None if selected => style::text(),
        None => style::muted(),
    }
}

/// Where the part of `w`'s branch that stays longest starts, in bytes: the
/// tail that tells it from its siblings, else its last word.
fn kept_from(w: &Worker) -> usize {
    let label = &w.group.label;
    match w.tail {
        0 => (label.rfind(['-', '_', '/', '.']))
            .map(|i| i + 1)
            .filter(|i| *i < label.len())
            .unwrap_or(0),
        tail => tail.min(label.len()),
    }
}

/// How many characters of `w`'s branch its row keeps before numbers take
/// room, and before the mark for them does: its telling tail, with a hint
/// of what comes before.
fn name_kept(w: &Worker) -> (usize, usize) {
    let from = kept_from(w);
    let tail = w.group.label[from..].chars().count();
    let telling = match from {
        0 => tail,
        _ => tail + 2,
    };
    (telling.min(stats::NAME_KEPT), tail.min(LEAST_KEPT))
}

/// The room `w`'s row has for its stats in a sidebar `width` px wide, with
/// an end `end` px wide.
fn stats_room(w: &Worker, width: f32, end: f32) -> stats::Room {
    let (numbers, mark) = name_kept(w);
    let room = width - ROW_CHROME - end;
    stats::Room {
        numbers: room - numbers as f32 * stats::CHAR,
        mark: room - mark as f32 * stats::CHAR,
    }
}

/// A worker's row, which stands for an agent and its worktree: its number
/// and status, its branch with the tail that tells it from its siblings
/// bright, its diff, and its time at the end. Its title shows in its hover
/// card. Hovered, a session line's buttons cover the end, which always has
/// their room, so nothing before it moves. What a merge or a setup says
/// there can be clicked, so the buttons' room is before that.
fn compact_row(w: &Worker, tight: bool, cx: &Ctx) -> AnyElement {
    let width = cx.props.width - if tight { compact::WORKERS_LESS } else { 0. };
    let l = &w.line;
    let LineKind::Agent(a) = &l.kind else {
        return line(l, cx);
    };
    let row = a.row;
    let selected = cx.props.selected.is_some_and(|s| l.shows(s));
    let (glyph, color) = agent_glyph_as_of(row, cx.props.as_of);
    let needs = row.is_some_and(|r| r.needs_attention() && r.needs_you);
    let shrinks = |mut d: Div, by: f32| {
        d.style().flex_shrink = Some(by);
        d
    };
    let label = &w.group.label;
    let (start, tail) = label.split_at(kept_from(w));
    let tail_color = branch_color(w.tail > 0, needs.then_some(color), selected);
    // A name told apart whole is one colour.
    let start_color = match w.tail {
        0 => tail_color,
        _ => style::text2(),
    };
    let branch = div()
        .debug_selector(|| format!("worker-branch-{}", a.id))
        .flex()
        .ty(style::ty::CAPTION.mono())
        // The start gives way first, then the tail.
        .child(shrinks(
            div()
                .min_w_0()
                .truncate()
                .text_color(start_color)
                .child(SharedString::from(start.to_owned())),
            1000.,
        ))
        .child(
            div()
                .flex_initial()
                .min_w_0()
                .truncate()
                .text_color(tail_color)
                .child(SharedString::from(tail.to_owned())),
        );
    // What the agent asks of the user goes before how its merge ended.
    let op = (cx.props.ops.get(&w.worktree))
        .filter(|op| !needs || (op.merge.as_ref()).is_none_or(|m| m.row.active()));
    let merge = op.and_then(|op| op.merge.as_ref());
    // Its glyph moves only while the merge does.
    let lead = (merge.filter(|_| !needs))
        .and_then(|m| m.glyph(style::icon::I14, cx.props.as_of))
        .unwrap_or_else(|| status_icon(glyph, style::icon::I14, color));
    // The branch takes the title's place, so spell out an open question,
    // unless there are stats to make room for: the card has its words.
    let changed = stats::tooltip(w.group).is_some();
    let asks = glyph == Icon::StatusAsk && needs && !changed;
    let time = row.filter(|_| op.is_none()).and_then(|r| match asks {
        true => {
            let label = match r.status {
                SessionStatus::Working {} => "Question",
                _ => "Waiting",
            };
            Some((label.to_owned(), color))
        }
        // No tooltip: the card says it in full.
        false => {
            clock::slot_as_of(r, cx.props.as_of, cx.now_ms).map(|slot| (slot.text, slot.color))
        }
    });
    let group = SharedString::from(format!("ag-{}", a.id));
    let highlighted = selected || cx.props.chosen.contains(&a.id);
    let strip = strip_room(row);
    let actions = |fades| session_actions(a, &group, highlighted, fades, cx);
    let end = |d: Div| d.debug_selector(|| format!("worker-end-{}", a.id));
    let armed = armed::mark(a).map(|mark| peek::quiets(mark, cx.props.peek));
    let armed_room = armed.as_ref().map_or(0., |_| armed::MARK + ROW_GAP);
    let l1 = l1()
        .gap(style::r(ROW_GAP))
        .child(shortcut(
            cx.shortcut(l.shortcut),
            selected,
            style::ty::CAPTION.mono(),
        ))
        .child(tic(lead))
        .child(tic(match &w.group.pr {
            Some(pr) => icon(Icon::Pr, style::icon::I13).text_color(cx.props.tone.of(pr_color(pr))),
            None => icon(Icon::Branch, style::icon::I13).text_color(style::muted()),
        }));
    let carded: stats::Carded = {
        let (carded, id) = (cx.props.peek.worker_carded.clone(), a.id);
        Rc::new(move |cx| carded(id, cx))
    };
    let l1 = match op {
        Some(op) => {
            let tag = op_tag(op, &w.worktree, cx);
            // The card tells of a merge; anything else has a tooltip.
            let tag = match merge {
                Some(_) => tag,
                None => peek::quiets(tag, cx.props.peek),
            };
            // The buttons have room of their own, as far as the name has
            // some left; where it hasn't, they cover its end.
            let text = op_width(op, cx);
            let left = width - ROW_CHROME - armed_room - text;
            let room = (left - name_kept(w).1 as f32 * stats::CHAR).clamp(0., strip);
            // Not in the room of the buttons.
            let stats = stats_beside(Some(op), cx).and_then(|taken| {
                let room = stats_room(w, width - armed_room, taken + strip);
                stats::view(w.group, &w.worktree, room, carded, cx)
            });
            l1.child(branch.flex_initial().min_w_0())
                .children(stats)
                .children(armed)
                .child(
                    div()
                        .flex_none()
                        .relative()
                        .ml_auto()
                        .h_full()
                        .w(style::r(room))
                        .children(actions(room < strip)),
                )
                .child(end(div().flex_none().flex().child(tag)))
        }
        None => {
            let text = (time.as_ref()).map_or(0., |(t, _)| t.chars().count() as f32 * END_CHAR);
            let room = stats_room(w, width - armed_room, strip.max(text));
            let time = time.map(|(text, color)| {
                let base = style::ty::CAPTION.mono();
                or_archiving(time_label(text, color, base), a, base, cx)
            });
            l1.child(branch.flex_initial().min_w_0())
                .children(stats::view(w.group, &w.worktree, room, carded, cx))
                .children(armed)
                .child(covered(
                    end(div()
                        .flex_none()
                        .ml_auto()
                        .flex()
                        .justify_end()
                        .min_w(style::r(strip))
                        .children(time)),
                    a,
                    &group,
                    cx,
                ))
                .children(actions(false))
        }
    };
    let selection = l.selection();
    let on_event = cx.on_event.clone();
    let chosen = cx.props.chosen.contains(&a.id);
    let id = SharedString::from(format!("agent-{}", a.id));
    let frame = super::lines::lit_frame(id, selection, selected, chosen, cx)
        .pl(style::r(3.))
        .when(tight, |d| d.ml(px(0.)))
        .on_click(move |event: &ClickEvent, window, cx| {
            on_event(clicked(selection, event, cx), window, cx)
        });
    let frame = match row {
        Some(_) => on_right_click(frame, a.id, cx),
        None => frame,
    };
    peek::hook_worker(frame, a, cx.props)
        .group(group.clone())
        .child(Hover::probe(group))
        .child(l1)
        // Its glyph sits a gap narrower than an agent line's.
        .children(row.and_then(|r| subagent_rows(r, GUIDE - 1., cx)))
        .children(reveal_mark(|s| l.shows(s), cx))
        .into_any_element()
}
