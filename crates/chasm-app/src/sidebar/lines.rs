//! The sidebar's lines: an agent's, a terminal's and a stray process's,
//! with their markers, ports badge and row actions, and the card of a
//! removed worktree.

use super::*;
use chasm_ui::fade::{Hover, once_slow};

pub(super) fn line_frame(id: SharedString, selected: bool) -> Stateful<Div> {
    let selector = id.clone();
    line_box(selected)
        .id(id)
        .debug_selector(move || selector.to_string())
        .cursor_pointer()
        .when(!selected, |d| {
            d.hover(|s| s.bg(style::hover())).child(motion::trail())
        })
        .active(|s| s.bg(style::sel()))
}

/// [`line_frame`] of a line that shows `selection`: while it is `selected`,
/// the sidebar's highlight is under it.
pub(super) fn lit_frame(
    id: SharedString,
    selection: Selection,
    selected: bool,
    chosen: bool,
    cx: &Ctx,
) -> Stateful<Div> {
    let frame = line_frame(id, selected || chosen);
    match cx.props.motion {
        Some(motion) if selected && !chosen => {
            (frame.bg(gpui::transparent_black())).child(motion.lights(selection))
        }
        _ => frame,
    }
}

/// How a line looks at rest.
pub(super) fn line_box(selected: bool) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        // The indent under the worktree is padding, so the highlight is
        // inset by the margin alone.
        .mx(style::space::S4)
        .pl(style::r(10.))
        .pr(style::space::S4)
        .py(style::r(3.))
        .rounded(style::radius::R6)
        .when(selected, |d| d.bg(style::sel()))
}

/// The gap between a card's lines.
pub(super) const LINE_GAP: gpui::Pixels = px(2.);

/// A card's lines, two pixels apart so adjacent highlights stay distinct,
/// as a lead's worker rows are.
pub(super) fn line_stack() -> Div {
    div().flex().flex_col().gap(LINE_GAP)
}

/// A card's rows under its header, none when there are none: as far from
/// the header as from each other, and with the card's own padding, as far
/// from its bottom as from its sides. No row's place depends on the rows
/// after it, and a card without rows is its header alone.
pub(super) fn card_rows(rows: impl IntoIterator<Item = AnyElement>) -> Option<Div> {
    let rows: Vec<AnyElement> = rows.into_iter().collect();
    (!rows.is_empty()).then(|| line_stack().pt(px(2.)).pb(style::space::S2).children(rows))
}

pub(super) fn l1() -> Div {
    div()
        .relative()
        .flex()
        .items_center()
        .gap(style::r(8.))
        .h(style::r(20.))
}

/// A line's number, on the baseline of its title of role `base`.
pub(super) fn shortcut(n: Option<usize>, selected: bool, base: style::ty::Type) -> Div {
    div()
        .flex_none()
        .w(style::r(10.))
        .flex()
        .justify_end()
        .text_color(if selected {
            style::text2()
        } else {
            style::muted()
        })
        .children(n.map(|n| {
            div()
                .child(SharedString::from(n.to_string()))
                .beside(style::ty::CAPTION.mono(), base)
        }))
}

/// A time or a word in a time's place, on the baseline of the text of role
/// `base` it stands beside.
pub(super) fn time_label(text: String, color: Rgba, base: style::ty::Type) -> Div {
    div()
        .flex_none()
        .whitespace_nowrap()
        .text_color(color)
        .child(
            div()
                .child(SharedString::from(text))
                .beside(style::ty::CAPTION, base),
        )
}

/// A time right-aligned in a minimum width, so a ticking clock moves
/// neither its digits nor where the title beside it is cut.
fn slotted(label: Div) -> Div {
    label.min_w(style::r(25.)).flex().justify_end()
}

/// An agent line's time slot.
pub(super) fn time_slot(id: SharedString, slot: clock::Slot) -> Stateful<Div> {
    let label = slotted(time_label(slot.text, slot.color, style::ty::UI)).id(id);
    match slot.tip {
        Some(tip) => {
            let tip = SharedString::from(tip);
            label.tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        }
        None => label,
    }
}

/// What marks where the line being revealed is drawn, for a line that
/// shows what `shows` accepts: it fills the line and draws nothing.
pub(super) fn reveal_mark(
    shows: impl FnOnce(Selection) -> bool,
    cx: &Ctx,
) -> Option<gpui::Canvas<()>> {
    let reveal =
        (cx.props.reveal).filter(|r| matches!(r.target, RevealTarget::Selection(s) if shows(s)))?;
    Some(mark(reveal.placed.clone()))
}

/// What marks where the project heading being revealed is drawn, as the
/// target or as the heading shown with it.
pub(super) fn reveal_project_mark(id: &ProjectId, cx: &Ctx) -> Option<gpui::Canvas<()>> {
    let reveal = cx.props.reveal?;
    let placed = match (&reveal.target, &reveal.heading) {
        (RevealTarget::Project(p), _) if p == id => &reveal.placed,
        (_, Some((p, placed))) if p == id => placed,
        _ => return None,
    };
    Some(mark(placed.clone()))
}

/// What marks where the header of the worktree card being revealed is drawn.
pub(super) fn reveal_worktree_mark(worktree: &WorktreeRef, cx: &Ctx) -> Option<gpui::Canvas<()>> {
    let reveal = (cx.props.reveal)
        .filter(|r| matches!(&r.target, RevealTarget::Worktree(w) if w == worktree))?;
    Some(mark(reveal.placed.clone()))
}

/// Fills its row, drawing nothing, and keeps where it is drawn in `placed`.
fn mark(placed: super::Placed) -> gpui::Canvas<()> {
    gpui::canvas(
        move |bounds, _, _| placed.set(Some(bounds)),
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

pub(super) fn line(line: &Line, cx: &Ctx) -> AnyElement {
    line_styled(line, cx, |frame| compact::indented(frame, 1., cx))
}

/// [`line`], its frame passed through `style` first.
pub(super) fn line_styled(
    line: &Line,
    cx: &Ctx,
    style: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
) -> AnyElement {
    line_with(line, None, cx, style)
}

/// [`line_styled`], with `beside` after an agent's title.
pub(super) fn line_with(
    line: &Line,
    beside: Option<AnyElement>,
    cx: &Ctx,
    style: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
) -> AnyElement {
    let selected = cx.props.selected.is_some_and(|s| line.shows(s));
    let selection = line.selection();
    let on_event = cx.on_event.clone();
    let click = move |event: &ClickEvent, window: &mut Window, cx: &mut App| {
        on_event(clicked(selection, event, cx), window, cx)
    };
    let frame = match &line.kind {
        LineKind::Agent(a) => {
            agent_line(a, cx.shortcut(line.shortcut), selected, beside, None, cx).on_click(click)
        }
        LineKind::Window(w) => {
            let close = (w.terminals.len() == 1).then_some(w.terminals[0]);
            let name = w.name.clone();
            let lifecycle = w.lifecycle().cloned();
            let mark = w
                .terminals
                .iter()
                .map(|t| (cx.props.mark)(*t))
                .max()
                .unwrap_or_default();
            let id = SharedString::from(format!("window-{}", w.id));
            terminal_line(
                id,
                selection,
                cx.shortcut(line.shortcut),
                selected,
                name,
                lifecycle,
                mark,
                w.terminals.len(),
                close,
                cx.props.chips.window(&w.terminals),
                &cx.props.ports.window(&w.terminals),
                cx,
            )
            .on_click(click)
        }
        LineKind::Shell(s) => {
            let id = SharedString::from(format!("shell-{}", s.id));
            let mark = (cx.props.mark)(s.id);
            terminal_line(
                id,
                selection,
                cx.shortcut(line.shortcut),
                selected,
                s.name().to_owned(),
                Some(s.lifecycle.clone()),
                mark,
                1,
                Some(s.id),
                cx.props.chips.window(&[s.id]),
                &cx.props.ports.window(&[s.id]),
                cx,
            )
            .on_click(click)
        }
    };
    (style(frame).children(reveal_mark(|s| line.shows(s), cx))).into_any_element()
}

/// An agent's line, with `beside` after its title, and `worktree`'s parts
/// when it stands for that too.
pub(super) fn agent_line(
    a: &AgentLine,
    n: Option<usize>,
    selected: bool,
    beside: Option<AnyElement>,
    worktree: Option<compact::Parts>,
    cx: &Ctx,
) -> Stateful<Div> {
    let row = a.row;
    let (glyph, color) = agent_glyph_as_of(row, cx.props.as_of);
    let cause = row.and_then(|r| r.effective.as_ref().filter(|_| r.needs_attention()));
    let title_text = model::agent_name(row);
    let group_name = SharedString::from(format!("ag-{}", a.id));
    let covered = |d: Div| covered(d, a, &group_name, cx);
    let time = row
        .and_then(|r| clock::slot_as_of(r, cx.props.as_of, cx.now_ms))
        .map(|slot| {
            let label = time_slot(SharedString::from(format!("time-{}", a.id)), slot);
            covered(or_archiving(
                div().flex_none().child(label),
                a,
                style::ty::UI,
                cx,
            ))
        });
    let draft = (row.is_some_and(|r| r.draft) && !cx.props.shown.contains(&a.id)).then(|| {
        marker(
            SharedString::from(format!("draft-{}", a.id)),
            icon(Icon::Pencil, style::icon::I11).text_color(style::wait()),
            || "Has an unsent draft".into(),
        )
        .debug_selector(|| format!("draft-{}", a.id))
    });
    let stop = row.and_then(|r| r.stop.as_ref()).map(|s| {
        let (label, color) = menu::stop_tag(s);
        let tag = covered(time_label(label.to_owned(), color, style::ty::UI)).id("stop");
        match &s.state {
            chasm_protocol::StopState::Failed { detail } => {
                let tip = SharedString::from(detail.clone());
                tag.tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
            }
            chasm_protocol::StopState::Stopping {} => tag,
        }
    });
    let highlighted = selected || cx.props.chosen.contains(&a.id);
    let actions = session_actions(a, &group_name, highlighted, true, cx);
    let no_window = a.detached.then(|| {
        marker(
            SharedString::from(format!("no-window-{}", a.id)),
            icon(Icon::WindowOff, style::icon::I12).text_color(style::faint()),
            || "In no window; select it to open one".into(),
        )
    });
    // One of the profile shown's, working in another profile's project.
    let elsewhere = row
        .and_then(|r| r.elsewhere.as_ref())
        .map(|(project, label)| {
            let tip = SharedString::from(format!("Works in {project}, a {label} project"));
            div()
                .id(SharedString::from(format!("elsewhere-{}", a.id)))
                .flex_none()
                .whitespace_nowrap()
                .text_color(style::faint())
                .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
                .child(SharedString::from(format!("· {label} project")))
                .beside(style::ty::CAPTION, style::ty::UI)
        });
    // The stop tag and time, which the hover strip covers: as wide as the
    // strip, so the markers before it stay in view under the pointer.
    let strip = style::r(strip_room(row));
    let tail = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .gap(style::r(8.))
        .min_w(strip)
        .debug_selector(|| format!("agent-end-{}", a.id))
        .children(stop)
        .children(time);
    let armed = armed::mark(a);
    let marked = draft.is_some() || armed.is_some() || no_window.is_some() || elsewhere.is_some();
    let markers = marked.then(|| {
        peek::quiets(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::r(8.))
                .children(elsewhere)
                .children(draft)
                .children(armed)
                .children(no_window),
            cx.props.peek,
        )
    });
    // Before the tail, which keeps it clear of the hover strip.
    let chip = (cx.props.chips.agent(a.id, &a.beside))
        .map(|c| runaway(format!("heat-{}", a.id), c, false, Some(a.id), cx));
    // A chip takes the ports' place: their job's menu still lists them.
    let ports = chip
        .is_none()
        .then(|| {
            ports_badge(
                &format!("ag-{}", a.id),
                &cx.props.ports.agent(a.id, &a.beside),
                Some(a.id),
                style::ty::UI,
                cx,
            )
        })
        .flatten();
    let frame = lit_frame(
        SharedString::from(format!("agent-{}", a.id)),
        Selection::Agent(a.id),
        selected,
        cx.props.chosen.contains(&a.id),
        cx,
    );
    let frame = match row {
        Some(_) => on_right_click(frame, a.id, cx),
        None => frame,
    };
    let frame = match worktree {
        Some(_) => peek::hook_worker(frame, a, cx.props),
        None => peek::hook(frame, a, selected, cx.props, cx.now_ms),
    };
    let title = crate::status_fade::title(&cx.props.host, a.id, title_text, |text| {
        agent_title(text, cause.is_some(), selected)
    });
    // A worktree's branch is brighter than its agents at rest, so one at
    // work is where the row stands for both.
    let works = matches!(glyph, Icon::StatusRunning | Icon::StatusBackground);
    let title = title.when(
        worktree.is_some() && works && cause.is_none() && !selected,
        |d| d.text_color(style::text2()),
    );
    let gap = style::r(if worktree.is_some() { 7. } else { 8. });
    let compact = worktree.is_some();
    let subagents = row.and_then(|r| {
        let guide = if compact { compact::SUBAGENTS } else { GUIDE };
        let rows = subagent_rows(r, guide, cx)?;
        // One line with the workers' guide, whose colour would be lost on
        // the row's own fills.
        Some(rows.when(compact && !selected, |d| {
            d.border_color(style::border())
                .group_hover(group_name.clone(), |s| s.border_color(style::stripe()))
        }))
    });
    let (under, first) = match worktree {
        Some(w) => (Some(w.under), w.first),
        None => (None, None),
    };
    frame
        .children(crate::dev_control::maybe_target(|| {
            format!("agent-line-{}", a.id)
        }))
        .group(group_name.clone())
        .child(Hover::probe(group_name.clone()))
        .children(crate::status_fade::tint_layer_for(&cx.props.host, a.id))
        .child(
            l1().gap(gap)
                .when_some(first, |d, (left, top, shows)| {
                    d.left(left).top(top).opacity(shows)
                })
                .child(shortcut(n, selected, style::ty::UI))
                .child(tic(crate::status_fade::status_glyph_for(
                    &cx.props.host,
                    a.id,
                    "sidebar",
                    glyph,
                    style::icon::I14,
                    color,
                )))
                .child(harness_mark(
                    row.map_or(Harness::Claude, |r| r.harness),
                    selected,
                ))
                .child(title)
                .children(beside)
                .children(markers)
                .children(chip)
                .children(ports)
                .child(tail)
                .children(actions),
        )
        .children(under)
        .children(subagents)
}

/// The hover strip of a session's line or row, shown while its `group` is
/// hovered: its menu, and Archive while that menu would offer it. `None`
/// while nothing can be done to the session. It `fades` in over text that
/// runs under it; one with room of its own mustn't, over what is beside it.
pub(super) fn session_actions(
    a: &AgentLine,
    group: &SharedString,
    highlighted: bool,
    fades: bool,
    cx: &Ctx,
) -> Option<Div> {
    let row = a.row.filter(|_| cx.props.lists_current)?;
    let id = a.id;
    let on_archive = cx.on_event.clone();
    // One on its way keeps its button, which does nothing more: the row
    // changes once, as it goes. One asked for as a chat loads waits.
    let ctx = menu::MenuCtx {
        can_act: true,
        pending: false,
        ..(cx.props.menu_ctx)(id)
    };
    let archive = menu::can_archive(row, ctx).then(|| {
        let button = SharedString::from(format!("archive-{id}"));
        let button = match ctx.archiving {
            // No tooltip that comes up only to go with the row.
            true => bare_button(button, Icon::Check).child(once_slow(
                SharedString::from(format!("archive-slow-{id}")),
                div(),
                (div().absolute().inset_0().flex().items_center())
                    .justify_center()
                    .bg(style::sel())
                    .child(status_icon(
                        Icon::StatusRunning,
                        style::icon::I12,
                        style::muted(),
                    )),
            )),
            false => row_button(button, Icon::Check, "Archive"),
        };
        button.on_click(move |_: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_archive(SidebarEvent::Act(id, FocusOp::Archive), window, cx)
        })
    });
    Some(peek::quiets(
        row_strip(group, highlighted, gpui::Rems::ZERO, fades)
            .child(menu_button(id, cx))
            .children(archive),
        cx.props.peek,
    ))
}

/// `end`, what a session's row says at its end, and "archiving" in its
/// place while an archive of it is slow to be answered.
pub(super) fn or_archiving(end: Div, a: &AgentLine, base: style::ty::Type, cx: &Ctx) -> Div {
    if !(cx.props.menu_ctx)(a.id).archiving {
        return end;
    }
    let id = SharedString::from(format!("archiving-{}", a.id));
    let label = time_label("archiving".into(), style::faint(), base)
        .debug_selector(|| format!("archiving-{}", a.id));
    div().flex_none().child(once_slow(id, end, label))
}

/// `d`, which the session's hover strip covers: it hides while the strip
/// shows, so nothing shows through the strip's fade.
pub(super) fn covered(d: Div, a: &AgentLine, group: &SharedString, cx: &Ctx) -> Div {
    d.when(cx.props.lists_current && a.row.is_some(), |d| {
        d.group_hover(group.clone(), |s| s.invisible())
    })
}

/// Where an agent line's subagent guide stands: under its status glyph,
/// past the number and the gap after it.
pub(super) const GUIDE: f32 = 26.;

/// The room a subagent row keeps after its time, inside its hover wash.
const SUBAGENT_PAD: f32 = 2.;

/// A session's subagents at work, a row each under its line along a
/// rail: glyph, title, and how long it has worked, or "approve" while it
/// waits on the user. A click shows the session with that subagent open,
/// or just the session where the subagent has no transcript to open.
/// The rail is `guide` in.
pub(super) fn subagent_rows(row: &AgentRow, guide: f32, cx: &Ctx) -> Option<Div> {
    if row.subagents.is_empty() {
        return None;
    }
    let session = row.id;
    let items = row.harness.caps().subagent_items;
    let rows = row.subagents.iter().map(|s| {
        let name = crate::subagents::display_name(s.model.as_deref());
        let title = match s.title.trim() {
            "" => name.clone(),
            title => title.to_owned(),
        };
        let (glyph, color, end) = match s.needs_approval {
            true => (
                Icon::StatusApproval,
                style::wait(),
                Some(time_label(
                    "approve".into(),
                    style::wait(),
                    style::ty::CAPTION,
                )),
            ),
            false if cx.props.as_of.lost() => (
                Icon::StatusIdle,
                style::muted(),
                s.started_ms.map(|ms| {
                    time_label(
                        clock::run_time(cx.props.as_of.ms() - ms),
                        style::faint(),
                        style::ty::CAPTION,
                    )
                }),
            ),
            false => (
                Icon::StatusRunning,
                style::working(),
                (s.started_ms).map(|ms| {
                    time_label(
                        clock::run_time(cx.now_ms - ms),
                        style::faint(),
                        style::ty::CAPTION,
                    )
                }),
            ),
        };
        let end = end.map(slotted);
        let tip = SharedString::from(match title == name {
            true => name.clone(),
            false => format!("{title}, {name}"),
        });
        let open = (items && s.item.is_some()).then(|| crate::subagents::OpenSubagent {
            session,
            task: s.task.clone(),
        });
        let on_event = cx.on_event.clone();
        let id = SharedString::from(format!("subagent-{session}-{}", s.task.0));
        let target = format!("subagent-side-row-{}", s.task.0);
        div()
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .relative()
            .children(crate::dev_control::maybe_target(|| target))
            .flex()
            .items_center()
            .gap(style::r(7.))
            .h(style::r(20.))
            .pl(style::r(2.))
            .pr(style::r(SUBAGENT_PAD))
            .rounded(style::radius::R4)
            .ty(style::ty::CAPTION)
            .text_color(style::muted())
            .cursor_pointer()
            // A wash, which shows on the session's hover and selection fills.
            .hover(|s| s.bg(style::wash()).text_color(style::text()))
            .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
            .on_click(move |_: &ClickEvent, window, cx| {
                cx.stop_propagation();
                let event = match &open {
                    Some(open) => SidebarEvent::OpenSubagent(open.clone()),
                    None => SidebarEvent::Select(Selection::Agent(session)),
                };
                on_event(event, window, cx)
            })
            .child(status_icon(glyph, style::icon::I12, color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(SharedString::from(title)),
            )
            .children(end)
    });
    // Their own hovers, not the session's hover card.
    Some(peek::quiets(
        div()
            .debug_selector(|| format!("subagents-{session}"))
            .flex()
            .flex_col()
            .mt(style::r(3.))
            .ml(style::r(guide))
            // Out over the line's padding by the rows' own, so a row's
            // time ends where its line's does.
            .mr(-style::r(SUBAGENT_PAD))
            .pl(style::r(9.))
            .border_l_1()
            .border_color(style::stripe())
            .children(rows),
        cx.props.peek,
    ))
}

/// A small glyph on a line that says what it means on hover, as `tip` puts
/// it then.
pub(super) fn marker(
    id: SharedString,
    glyph: gpui::Svg,
    tip: impl Fn() -> SharedString + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip(), cx))
        .child(glyph)
}

/// A runaway's chip on a line or, `bare`, a folded heading: a click opens
/// the agent's menu, or the job's. `line` is the agent whose line it is on.
pub(super) fn runaway(
    id: String,
    chip: &crate::resources::Chip,
    bare: bool,
    line: Option<SessionId>,
    cx: &Ctx,
) -> Stateful<Div> {
    let on_open = cx.on_event.clone();
    let target = match chip.target {
        crate::resources::ChipTarget::Agent(session) => menu::MenuTarget::Session(session),
        crate::resources::ChipTarget::Job { pid, start_us } => menu::MenuTarget::Process {
            pid,
            start_us,
            line,
        },
    };
    let chip = crate::resources::view::chip(id, chip, bare).on_click(
        move |event: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_open(
                SidebarEvent::OpenMenu(target.clone(), chasm_ui::menu::press_position(event)),
                window,
                cx,
            )
        },
    );
    peek::quiets(chip, cx.props.peek)
}

/// A line's title, cut short with an ellipsis.
pub(super) fn title(text: String) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .ty(style::ty::UI)
        .child(SharedString::from(text))
}

/// An agent line's title. One that needs nothing from the user recedes.
pub(super) fn agent_title(text: String, needs_attention: bool, selected: bool) -> Div {
    title(text)
        .when(needs_attention, |d| d.font_weight(FontWeight::MEDIUM))
        .text_color(match () {
            _ if needs_attention => style::strong(),
            _ if selected => style::text(),
            _ => style::muted(),
        })
}

/// The session's harness mark, dimmed unless its line is selected.
pub(super) fn harness_mark(harness: Harness, selected: bool) -> AnyElement {
    crate::harness::mark(
        harness,
        style::icon::I14,
        if selected {
            style::text()
        } else {
            style::muted()
        },
        if selected { 1. } else { 0.6 },
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn terminal_line(
    id: SharedString,
    selection: Selection,
    n: Option<usize>,
    selected: bool,
    name: String,
    lifecycle: Option<TerminalLifecycle>,
    mark: Mark,
    panes: usize,
    close: Option<TerminalId>,
    chip: Option<&crate::resources::Chip>,
    ports: &[crate::resources::LinePort],
    cx: &Ctx,
) -> Stateful<Div> {
    let live = lifecycle.as_ref().is_none_or(|l| {
        matches!(
            l,
            TerminalLifecycle::Waiting {}
                | TerminalLifecycle::Starting {}
                | TerminalLifecycle::Running {}
                | TerminalLifecycle::Blocked { .. }
        )
    });
    let tag = lifecycle.as_ref().and_then(shell_tag);
    let flag = mark_flag(mark);
    let acts = cx.props.lists_current;
    let on_close = cx.on_event.clone();
    let group_name = SharedString::from(format!("ln-{id}"));
    // The room kept for the close button doesn't depend on `acts`, so the
    // name is cut at the same place whether or not the app can act.
    let reserves = close.is_some();
    let covers = acts && reserves;
    // The close button covers the line's end; what it covers hides.
    let covered = |d: Div| {
        d.when(covers, |d| {
            d.group_hover(group_name.clone(), |s| s.invisible())
        })
    };
    let close = close.filter(|_| acts).map(|terminal| {
        row_actions(&group_name, selected, gpui::Rems::ZERO).child(
            row_button(
                SharedString::from(format!("close-{terminal}")),
                Icon::X,
                "Close",
            )
            .on_click(move |_: &ClickEvent, window, cx| {
                cx.stop_propagation();
                on_close(SidebarEvent::CloseShell(terminal), window, cx)
            }),
        )
    });
    let chip = chip.map(|c| runaway(format!("heat-{id}"), c, false, None, cx));
    let ports = chip
        .is_none()
        .then(|| ports_badge(&id, ports, None, style::ty::CAPTION.mono(), cx))
        .flatten();
    // What the close button covers: as wide as it, so the chip before it
    // stays in view under the pointer.
    let tail = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .gap(style::r(8.))
        .when(reserves, |d| d.min_w(style::r(21. + 2.)))
        .children(flag.map(|f| covered(div().flex_none().child(f))))
        .children(
            tag.map(|(tag, color)| covered(time_label(tag, color, style::ty::CAPTION.mono()))),
        )
        .children((panes > 1).then(|| {
            time_label(
                format!("{panes} panes"),
                style::faint(),
                style::ty::CAPTION.mono(),
            )
        }));
    lit_frame(id, selection, selected, false, cx)
        .group(group_name.clone())
        .child(Hover::probe(group_name.clone()))
        .child(
            l1().child(shortcut(n, selected, style::ty::CAPTION.mono()))
                .child(tic(icon(Icon::Terminal, style::icon::I13).text_color(
                    if live { style::muted() } else { style::faint() },
                )))
                .child(div().flex_none().w(style::r(14.)))
                .child(
                    title(name)
                        .ty(style::ty::CAPTION.mono())
                        .text_color(match () {
                            _ if selected || mark == Mark::Bell => style::text(),
                            _ => style::muted(),
                        }),
                )
                .children(chip)
                .children(ports)
                .child(tail)
                .children(close),
        )
}

/// The narrowest sidebar, in design px, whose badges have room for two
/// port numbers beside a line's title.
const TWO_NUMBERS: f32 = 300.;

/// How a badge shows where the port it names is forwarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// It isn't, or it is a port of this machine: the number alone.
    Plain,
    /// An arrow before the number. This machine's number is the same, or
    /// the sidebar has no room for it and the tooltip tells it.
    Forwarded,
    /// Both numbers, this machine's after an arrow.
    Elsewhere(u16),
}

impl Reach {
    fn of(port: u16, server: Option<&crate::remote_ports::ServerPorts>, width: f32) -> Self {
        match server.and_then(|s| s.local(port)) {
            None => Self::Plain,
            Some(local) if local != port && width >= TWO_NUMBERS => Self::Elsewhere(local),
            Some(_) => Self::Forwarded,
        }
    }

    fn elsewhere(self) -> Option<u16> {
        match self {
            Self::Elsewhere(local) => Some(local),
            _ => None,
        }
    }
}

/// A line's ports: the first, a web page's in the accent, and how many
/// more, which its tooltip lists. A click opens a web page, beside the
/// chat of the agent `line` whose line it is, or with Shift in the system
/// browser; on any other port it, or a right-click on each, opens the menu
/// of the job listening, which offers to open or copy each of its ports. A
/// server's port forwarded to this machine has an arrow, as [`Reach`] says.
pub(super) fn ports_badge(
    id: &str,
    ports: &[crate::resources::LinePort],
    line: Option<SessionId>,
    base: style::ty::Type,
    cx: &Ctx,
) -> Option<Stateful<Div>> {
    let first = ports.first()?.clone();
    let mut jobs: Vec<(i32, u64)> = ports.iter().map(|p| p.job).collect();
    jobs.sort_unstable();
    jobs.dedup();
    let target = match jobs.as_slice() {
        [(pid, start_us)] => menu::MenuTarget::Process {
            pid: *pid,
            start_us: *start_us,
            line,
        },
        _ => menu::MenuTarget::Jobs(jobs, line),
    };
    let server = cx.props.server;
    let tip: Vec<String> = ports
        .iter()
        .map(|p| {
            let (page, host) = match server {
                Some(server) => {
                    let place = server.place(p.listener.port);
                    (place.clone(), place)
                }
                None => (p.external_url(), p.raw_host()),
            };
            match p.listener.web {
                Some(true) => format!("{page} · a web page"),
                Some(false) => format!("{host} · not a web page"),
                None => host,
            }
        })
        .collect();
    let listed = tip.join("\n");
    let hint = cx.props.port_hint.clone();
    let tip = {
        let first = first.clone();
        move |cx: &gpui::App| match first.is_web() {
            true => format!(
                "{listed}\n{}\nRight-click for more options",
                hint(&first, line, cx)
            ),
            false => format!("{listed}\nClick to open or copy"),
        }
    };
    let color = if first.is_web() {
        style::accent()
    } else {
        style::muted()
    };
    let (on_click, on_right) = (cx.on_event.clone(), cx.on_event.clone());
    let (click_target, right_target) = (target.clone(), target);
    let number = first.listener.port;
    let reach = Reach::of(number, server, cx.props.width);
    let more_forwarded = server.is_some_and(|s| {
        (ports.iter().skip(1))
            .any(|p| p.listener.port != number && s.local(p.listener.port).is_some())
    });
    let arrow = |glyph, color| icon(glyph, style::icon::I9).text_color(color);
    let label = |port: u16| {
        div()
            .text_color(color)
            .hover(|s| s.underline())
            .child(SharedString::from(format!(":{port}")))
            .beside(style::ty::CAPTION.mono(), base)
    };
    let badge = div()
        .id(SharedString::from(format!("ports-{id}")))
        .flex_none()
        .flex()
        .items_center()
        .gap(style::r(3.))
        .cursor_pointer()
        .tooltip_beside(move |_, cx| {
            let tip = tip(cx);
            crate::tooltip::text(tip, cx)
        })
        .on_click(move |event: &ClickEvent, window, cx| {
            cx.stop_propagation();
            if first.is_web() {
                let open = SidebarEvent::OpenPort {
                    port: Box::new(first.clone()),
                    line,
                    outside: event.modifiers().shift,
                };
                on_click(open, window, cx);
            } else {
                on_click(
                    SidebarEvent::OpenMenu(
                        click_target.clone(),
                        chasm_ui::menu::press_position(event),
                    ),
                    window,
                    cx,
                )
            }
        })
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                on_right(
                    SidebarEvent::OpenMenu(right_target.clone(), event.position),
                    window,
                    cx,
                )
            },
        )
        .when(reach == Reach::Forwarded, |d| {
            d.child(arrow(Icon::ArrowUpRight, color))
        })
        .child(label(number))
        .when_some(reach.elsewhere(), |d, local| {
            d.child(arrow(Icon::ArrowRight, style::faint()))
                .child(label(local))
        })
        .when(ports.len() > 1, |d| {
            d.when(more_forwarded, |d| {
                d.child(arrow(Icon::ArrowUpRight, style::faint()))
            })
            .child(
                div()
                    .text_color(style::faint())
                    .child(SharedString::from(format!("+{}", ports.len() - 1)))
                    .beside(style::ty::CAPTION.mono(), base),
            )
        });
    Some(peek::quiets(badge, cx.props.peek))
}

/// A process Chasm didn't start, at the end of its worktree's card: its
/// command, faint, how many processes it started, and its ports or runaway
/// chip. A click opens its menu.
pub(super) fn stray_line(stray: &crate::resources::StrayLine, cx: &Ctx) -> Stateful<Div> {
    let id = format!("stray-{}-{}", stray.pid, stray.start_us);
    let target = menu::MenuTarget::Process {
        pid: stray.pid,
        start_us: stray.start_us,
        line: None,
    };
    let chip = (stray.chip.as_ref()).map(|c| runaway(format!("heat-{id}"), c, false, None, cx));
    let ports = chip
        .is_none()
        .then(|| ports_badge(&id, &stray.ports, None, style::ty::CAPTION.mono(), cx))
        .flatten();
    let (on_click, on_right) = (cx.on_event.clone(), cx.on_event.clone());
    let (click_target, right_target) = (target.clone(), target);
    compact::indented(line_frame(SharedString::from(id), false), 1., cx)
        .on_click(move |event: &ClickEvent, window, cx| {
            on_click(
                SidebarEvent::OpenMenu(click_target.clone(), chasm_ui::menu::press_position(event)),
                window,
                cx,
            )
        })
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                on_right(
                    SidebarEvent::OpenMenu(right_target.clone(), event.position),
                    window,
                    cx,
                )
            },
        )
        .child(
            l1().child(shortcut(None, false, style::ty::CAPTION.mono()))
                .child(tic(
                    icon(Icon::TerminalDashed, style::icon::I13).text_color(style::faint())
                ))
                .child(div().flex_none().w(style::r(14.)))
                .child(
                    title(stray.command.clone())
                        .ty(style::ty::CAPTION.mono())
                        .text_color(style::faint()),
                )
                .children((stray.more > 0).then(|| {
                    time_label(
                        format!("+{}", stray.more),
                        style::faint(),
                        style::ty::CAPTION.mono(),
                    )
                }))
                .children(chip)
                .children(ports)
                .child(time_label(
                    "outside Chasm".to_owned(),
                    style::faint(),
                    style::ty::CAPTION.mono(),
                )),
        )
}

/// A former checkout's sessions and any processes still running there.
pub(super) fn former_card(card: &focus::FormerCard, cx: &Ctx) -> Div {
    let path = &card.worktree.path;
    let label = card
        .branch
        .as_deref()
        .unwrap_or_else(|| crate::paths::basename(path));
    let glyph = if card.branch.is_some() {
        Icon::Branch
    } else {
        Icon::Folder
    };
    let available = card.origin.is_some_and(|f| f.available);
    let state = if available {
        "unlisted"
    } else if card.origin.map_or(card.removed.is_some(), |f| f.removed) {
        "removed"
    } else {
        "missing"
    };
    let tip = SharedString::from(format!("{} · {}", label, tilde(path)));
    let selected = cx
        .props
        .selected
        .is_some_and(|s| card.lines.iter().any(|l| l.shows(s)));
    card_frame(f32::from(u8::from(selected)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(style::r(7.))
                .h(style::r(24.))
                .pl(compact::heading_start(cx))
                .pr(style::r(8.))
                .child(
                    icon(glyph, style::icon::I13)
                        .flex_none()
                        .text_color(style::alpha(style::faint(), 0.7)),
                )
                .child(
                    div()
                        .flex_initial()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(style::muted())
                        .when(!available && !card.unread, |d| d.line_through())
                        .child(SharedString::from(label.to_owned()))
                        .ty(style::ty::CAPTION.mono()),
                )
                .children((!card.unread).then(|| {
                    time_label(state.to_owned(), style::faint(), style::ty::CAPTION.mono())
                        .ml_auto()
                }))
                .id(SharedString::from(format!(
                    "former-{}-{path}",
                    card.worktree.project.0
                )))
                .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx)),
        )
        .children(card_rows(
            (card.lines.iter().map(|l| line(l, cx))).chain(
                card.removed
                    .iter()
                    .flat_map(|gone| cx.props.strays.of_removed(gone))
                    .map(|s| stray_line(s, cx).into_any_element()),
            ),
        ))
}

/// The strip of buttons over the end of a line's first row, shown while
/// its `group` is hovered, on the line's own background with a fade
/// before it, so a long title runs under it. Its end sits `right` in
/// from the row's edge.
///
/// Hidden by visibility, never by display: GPUI hit-tests again between
/// prepaint and paint, so when the rows move under the pointer an
/// element can have no display in one and some in the other, and one
/// painted without being prepainted panics.
pub(super) fn row_actions(group: &SharedString, selected: bool, right: gpui::Rems) -> Div {
    row_strip(group, selected, right, true)
}

/// [`row_actions`], with the fade before it if it `fades`.
fn row_strip(group: &SharedString, selected: bool, right: gpui::Rems, fades: bool) -> Div {
    let bg = if selected {
        style::sel()
    } else {
        style::hover()
    };
    Hover::revealed(
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .right(right)
            .flex()
            .items_center()
            .gap(px(1.))
            .pl(style::r(4.))
            .bg(bg),
        group,
    )
    .when(fades, |d| {
        d.child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(style::r(-14.))
                .w(style::r(14.))
                .bg(linear_gradient(
                    90.,
                    linear_color_stop(style::alpha(bg, 0.), 0.),
                    linear_color_stop(bg, 1.),
                )),
        )
    })
}

/// A button of a hover strip: `glyph`, muted until hovered, and `tip`.
pub(super) fn row_button(id: SharedString, glyph: Icon, tip: &'static str) -> Stateful<Div> {
    bare_button(id, glyph).tooltip_beside(move |_, cx| crate::tooltip::text(tip, cx))
}

/// [`row_button`] without a tooltip.
pub(super) fn bare_button(id: SharedString, glyph: Icon) -> Stateful<Div> {
    let group = SharedString::from(format!("{id}-button"));
    let selector = id.clone();
    div()
        .id(id)
        .debug_selector(move || selector.to_string())
        .group(group.clone())
        // The press is the button's, not the row's under it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .relative()
        .flex_none()
        .w(style::r(20.))
        .h(style::r(18.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R4)
        .border_1()
        .border_color(gpui::transparent_black())
        .cursor_pointer()
        .hover(|s| s.bg(style::sel()).border_color(style::edge()))
        .active(|s| s.bg(style::press()).border_color(style::edge()))
        .child(
            icon(glyph, style::icon::I12)
                .text_color(style::muted())
                .group_hover(group, |s| s.text_color(style::text())),
        )
}

/// How many buttons the hover strip of a session's line can ever show: the
/// menu, and Archive where the row allows it. Only the row decides, not
/// the connection or a pending action, so the room kept for the strip, and
/// with it where the title is cut, doesn't change when those do.
fn strip_buttons(row: Option<&AgentRow>) -> usize {
    row.map_or(0, |row| {
        let idle = menu::MenuCtx {
            can_act: true,
            ..Default::default()
        };
        1 + usize::from(menu::can_archive(row, idle))
    })
}

/// The room that strip takes, in design px.
pub(super) fn strip_room(row: Option<&AgentRow>) -> f32 {
    match strip_buttons(row) {
        0 => 0.,
        n => 21. * n as f32 + 2.,
    }
}
