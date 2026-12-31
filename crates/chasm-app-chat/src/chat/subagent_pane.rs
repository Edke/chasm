//! The agent pane: the open subagent's own transcript beside the lead's
//! conversation, read-only, within the chat. Beside it where the chat is
//! wide enough, over it where it isn't.
//!
//! Above its list: a tab per subagent of the session, then the open one's
//! header. A tab closes by its ×, a middle-click, its menu, or the close
//! key while the pane has the keys; that hides the tab, not the agent,
//! which works on. A closed tab stays closed for as long as the chat is
//! kept, and comes back as its agent is opened again; the last one
//! closes the pane. Its list: the lead's brief where a prompt would be, the
//! subagent's scope as the transcript draws a scope ([`ChatView::render_row_of`]),
//! and an end that says how it ended, with its report, the files it
//! changed and its launch details. The list has its own selection and
//! follows its tail while the agent works.
//!
//! Beside the conversation, the pane takes half the chat until its column
//! reaches the cap. Dragging the line between them sets its width
//! instead, [`PaneWidth`], which every chat shares and chasmd keeps under
//! the `subagent_pane_width` key of the `display` blob beside the text
//! size; a double-click on the line goes back to the half.

#[cfg(test)]
#[path = "subagent_pane_tests.rs"]
mod tests;

use std::cell::Cell;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use chasm_model::{ItemBody, ItemId, ScopeId, SpoolPos, SubagentPhase, TaskId};
use chasm_ui::bounce::leave_end;
use chasm_ui::fade::Hover;
use chasm_ui::menu::{MenuItem, anchored_menu, menu_panel};
use chasm_ui::reveal::Reveal;
use chasm_ui::selectable::{Scroller, TextSelection};
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, Context, Div, DragMoveEvent, ElementId, EmptyView, Entity, EntityId,
    Focusable as _, FollowMode, Global, ListAlignment, ListOffset, ListState, MouseButton,
    MouseDownEvent, MouseUpEvent, Pixels, Point, SharedString, Stateful, Window, canvas, div, list,
    prelude::*, px, relative,
};

use super::ChatView;
use super::model::{self, Row};
use super::output::{Output, whole_text};
use super::reveal::Shown;
use super::ui;
use crate::display_blob;
use crate::icons::{Icon, icon};
use crate::prefix::Cmd;
use crate::side_line::side_line;
use crate::style;
use crate::style::Typed as _;
use crate::subagents::{self, Subagent, TapeForm};
use crate::times::AsOf;

/// What the pane keeps between frames.
pub(super) struct State {
    /// The chat's width as last painted, which decides where the pane
    /// goes.
    width: Rc<Cell<Option<Pixels>>>,
    /// The width the header's tape had as last painted, which decides
    /// how many ticks it shows.
    tape_width: Rc<Cell<Option<Pixels>>>,
    /// The pane's width while its line is dragged, kept as the
    /// [`PaneWidth`] once let go.
    dragged: Option<Pixels>,
    /// Where the line was pressed, while the button is down.
    line_press: Option<LinePress>,
    /// The brief, then one item per row of `rows`, then the end.
    list: ListState,
    selection: Entity<TextSelection>,
    /// The open subagent's scope as the list shows it.
    rows: Vec<Row>,
    /// What the brief and the end were last measured showing.
    slots: (u64, u64),
    /// The scope or the rows' fold changed since `rows` was projected.
    dirty: bool,
    /// Another agent opened: the list starts over.
    fresh: bool,
    /// The list follows the agent's tail until it is known whether the
    /// agent still works.
    undecided: bool,
    /// The open agent has ended: a call of its still running was cut
    /// off.
    ended: bool,
    /// The last press in the chat landed in the pane.
    pressed: bool,
    /// The list's rows are being drawn, so their text is selected in
    /// the pane's selection.
    drawing: bool,
    brief_open: bool,
    launch_open: bool,
    /// Whether the rows show every step ([`super::steps`]).
    detailed: bool,
    pub(super) place: super::steps::Place,
    /// The tab strip, which scrolls sideways once its tabs outgrow it.
    tabs: Reveal,
    /// An agent was opened: its tab is scrolled into view.
    reveal_tab: bool,
    /// The agents whose tabs were closed: the strip leaves them out until
    /// they are opened again.
    closed: HashSet<TaskId>,
    /// The tab menu, while open: the tab it was asked for on, and where.
    menu: Option<(TaskId, Point<Pixels>)>,
}

impl State {
    pub(super) fn new(cx: &mut Context<ChatView>) -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(600.));
        list.set_follow_mode(FollowMode::Tail);
        let selection = cx.new(|cx| {
            let mut selection = TextSelection::new(cx);
            selection.set_scroller(Some(Scroller::List(list.clone())));
            selection
        });
        cx.observe(&selection, |_, _, cx| cx.notify()).detach();
        Self {
            width: Rc::default(),
            tape_width: Rc::default(),
            dragged: None,
            line_press: None,
            list,
            selection,
            rows: Vec::new(),
            slots: (0, 0),
            dirty: false,
            fresh: false,
            undecided: false,
            ended: false,
            pressed: false,
            drawing: false,
            brief_open: false,
            launch_open: false,
            detailed: false,
            place: Default::default(),
            tabs: Reveal::new(),
            reveal_tab: false,
            closed: HashSet::new(),
            menu: None,
        }
    }

    /// Readies the pane for another agent: its list starts over.
    pub(super) fn opened(&mut self) {
        self.fresh = true;
        self.dirty = true;
        self.reveal_tab = true;
        self.brief_open = false;
        self.launch_open = false;
    }

    /// Agent `task` was opened: its tab shows again.
    pub(super) fn reopened(&mut self, task: &TaskId) {
        self.closed.remove(task);
    }

    /// The open agent's scope changed.
    pub(super) fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// The rows the pane shows, for what the transcript keeps of them.
    pub(super) fn rows(&self) -> &[Row] {
        &self.rows
    }
}

/// What the tab menu does to the tabs.
#[derive(Clone, Copy)]
enum TabMenu {
    Close,
    CloseOthers,
    CloseFinished,
}

/// The chat's width from which the pane goes beside the conversation
/// rather than over it.
const BESIDE_FROM: Pixels = px(760.);
/// The share of the chat's width the pane takes beside the conversation
/// until its column reaches the cap. Halves let both columns reach the
/// cap from the same chat width, and the lead's keeps what the pane's
/// can't use.
const SHARE: f32 = 0.5;
/// The widest the pane gets beside the conversation: its column at the
/// cap, its gutters and its border.
pub(super) fn pane_max_width(rem: Pixels) -> Pixels {
    let gutters = style::column::GUTTER.to_pixels(rem) * 2.;
    style::column::MAX_WIDTH.to_pixels(rem) + gutters + style::border::HAIRLINE
}

/// The least either side of the line keeps once the pane's width is
/// chosen: what each has at the half where the pane first goes beside
/// the conversation.
const MIN_SIDE: gpui::Rems = style::r(380.);
/// The key of the `display` blob the chosen width is kept under.
const WIDTH_KEY: &str = "subagent_pane_width";

/// The pane's width beside the conversation as last dragged, in pixels
/// at the design's text size, so it scales with the text; `None` for the
/// half the pane takes until then. One for every chat.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PaneWidth(pub Option<u32>);

impl Global for PaneWidth {}

impl PaneWidth {
    /// The chosen width at `rem`.
    fn pixels(self, rem: Pixels) -> Option<Pixels> {
        self.0.map(|w| style::r(w as f32).to_pixels(rem))
    }

    /// `width` at `rem` as kept.
    fn of(width: Pixels, rem: Pixels) -> Self {
        let design = f32::from(width) / f32::from(rem) * f32::from(chasm_ui::tokens::REM);
        Self(Some(design.round().max(0.) as u32))
    }

    /// The width kept in a `display` blob; none when it has none or isn't
    /// readable.
    pub fn parse(blob: Option<&str>) -> Self {
        let width = display_blob::number(blob, WIDTH_KEY);
        Self(width.and_then(|w| u32::try_from(w).ok()))
    }

    /// `blob` with this width in it, none for the default, and the rest
    /// kept; `None` if `blob` isn't a JSON object, which it would lose.
    pub fn patch(self, blob: Option<&str>) -> Option<String> {
        display_blob::with_number(blob, WIDTH_KEY, self.0.map(u64::from))
    }
}

/// `width` kept within a chat `chat` wide at `rem`: at least the least a
/// side keeps, at most what leaves the lead its least. A chat too narrow
/// for both splits in halves.
pub(super) fn clamp_width(width: Pixels, chat: Pixels, rem: Pixels) -> Pixels {
    let least = MIN_SIDE.to_pixels(rem);
    let most = chat - least;
    if most < least {
        return chat * SHARE;
    }
    width.clamp(least, most)
}

/// A drag of the line of the chat `0`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LineDrag(EntityId);

/// The line pressed at `x`, with the pane `width` wide in a chat `chat`
/// wide. GPUI starts a drag in the move that crosses its threshold and
/// reports moves only after it, so a drag let go in that first move is
/// measured from here.
#[derive(Clone, Copy, Debug)]
struct LinePress {
    x: Pixels,
    width: Pixels,
    chat: Pixels,
}

/// The ticks the wide tape shows before its width is known.
const COMPACT_FALLBACK: usize = subagents::COMPACT_TICKS;
/// The lines of the brief shown until it is opened.
const BRIEF_LINES: usize = 4;
/// The characters of the brief shown until it is opened.
const BRIEF_CHARS: usize = 320;

impl ChatView {
    /// `lead`, the lead's conversation with its dock and composer, with
    /// the open subagent's pane beside or over it; `lead` alone while no
    /// subagent is open.
    pub(super) fn with_subagent_pane(
        &mut self,
        lead: AnyElement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let width = self.agent_pane.width.clone();
        let view = cx.entity_id();
        // A new width can move the pane and refit its tape; the next frame
        // draws with it.
        let measure = measure_width(width, view);
        let beside = (self.agent_pane.width.get()).is_none_or(|w| w >= BESIDE_FROM);
        let rem = window.rem_size();
        let fit = (self.agent_pane.tape_width.get())
            .map_or(COMPACT_FALLBACK, |w| subagents::tape::wide_fit(w, rem));
        let Some(pane) = self.subagent_pane(fit, window, cx) else {
            return div()
                .size_full()
                .relative()
                .child(measure)
                .child(lead)
                .into_any_element();
        };
        let pressed = cx.listener(|this: &mut Self, _: &gpui::MouseDownEvent, _, _| {
            this.agent_pane.pressed = false;
        });
        if beside {
            let chosen = (self.agent_pane.dragged)
                .or_else(|| cx.try_global::<PaneWidth>().and_then(|w| w.pixels(rem)));
            let chat = self.agent_pane.width.get();
            let shown = chat.map(|chat| match chosen {
                Some(w) => (clamp_width(w, chat, rem), chat),
                None => ((chat * SHARE).min(pane_max_width(rem)), chat),
            });
            // A share of the chat, as the default is: a width in pixels
            // would widen what lays the chat out to fit it.
            let pane = match (chosen, shown) {
                (Some(_), Some((w, chat))) => pane.w(relative(w / chat)),
                _ => pane.w(relative(SHARE)).max_w(pane_max_width(rem)),
            };
            let dragging = self.agent_pane.dragged.is_some();
            let line = self.subagent_pane_line(dragging, shown, cx);
            div()
                .size_full()
                .relative()
                .capture_any_mouse_down(pressed)
                .flex()
                .on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<LineDrag>, window, cx| {
                        if event.drag(cx).0 != view {
                            return;
                        }
                        let rem = window.rem_size();
                        let bounds = event.bounds;
                        let width = bounds.right() - event.event.position.x;
                        let width = clamp_width(width, bounds.size.width, rem);
                        if this.agent_pane.dragged != Some(width) {
                            this.agent_pane.dragged = Some(width);
                            cx.notify();
                        }
                    },
                ))
                // The line is let go wherever the mouse is.
                .capture_any_mouse_up(cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    this.let_go_of_line(event.position, window, cx)
                }))
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseUpEvent, window, cx| {
                        this.let_go_of_line(event.position, window, cx)
                    }),
                )
                .child(measure)
                .child(div().flex_1().min_w_0().h_full().child(lead))
                .child(
                    pane.relative()
                        .flex_none()
                        .h_full()
                        // Room for the line, which draws over it: a border
                        // paints over its element's children.
                        .border_l_1()
                        .border_color(gpui::transparent_black())
                        .child(line),
                )
                .into_any_element()
        } else {
            // Too narrow to share: over the conversation, whole.
            div()
                .size_full()
                .relative()
                .capture_any_mouse_down(pressed)
                .child(measure)
                // Laid out but not painted: its spinners draw over what
                // covers them.
                .child(div().size_full().invisible().child(lead))
                .child(pane.absolute().inset_0())
                .into_any_element()
        }
    }

    /// The strip over the line between the conversation and the pane
    /// that drags it, as a split's divider: it lightens under the
    /// pointer, and a double-click puts the pane back at its half.
    /// `shown` is the pane's width and the chat's, once measured.
    fn subagent_pane_line(
        &self,
        dragging: bool,
        shown: Option<(Pixels, Pixels)>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let view = cx.entity_id();
        side_line("agent-pane-line", dragging)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.agent_pane.line_press = shown.map(|(width, chat)| LinePress {
                        x: event.position.x,
                        width,
                        chat,
                    });
                    if event.click_count == 2 {
                        this.agent_pane.dragged = None;
                        if cx.try_global::<PaneWidth>().is_some_and(|w| w.0.is_some()) {
                            cx.set_global(PaneWidth(None));
                        }
                        cx.notify();
                    }
                }),
            )
            .on_drag(LineDrag(view), |_, _, _, cx| cx.new(|_| EmptyView))
    }

    /// Keeps the width the line was dragged to, let go at `at`, for
    /// every chat.
    fn let_go_of_line(
        &mut self,
        at: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let press = self.agent_pane.line_press.take();
        let width = match (self.agent_pane.dragged.take(), press) {
            (Some(width), _) => width,
            // Started in the move it was let go in.
            (None, Some(p)) if cx.has_active_drag() => {
                clamp_width(p.width + (p.x - at.x), p.chat, window.rem_size())
            }
            _ => return,
        };
        let kept = PaneWidth::of(width, window.rem_size());
        if cx.try_global::<PaneWidth>() != Some(&kept) {
            cx.set_global(kept);
        }
        cx.notify();
    }

    /// The pane of the open subagent: its tabs and header, its tape `fit`
    /// ticks wide, then its list.
    fn subagent_pane(
        &mut self,
        fit: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let task = self.subagent_open()?.clone();
        let agent = self.open_agent(cx);
        let lead = self.lead_name(cx);
        self.measure_slots(agent.as_ref(), &lead, cx);
        let tabs = self.subagent_pane_tabs(&task, window, cx);
        let menu = self.subagent_tab_menu(cx);
        let header = self.subagent_pane_header(&task, agent.as_ref(), &lead, fit, cx);
        let count = self.agent_pane.rows.len() + 2;
        // The pane's width as last laid out, which its rows' tables fit.
        let room = Self::table_room(self.agent_pane.list.viewport_bounds().size.width, window);
        let body = list(
            self.agent_pane.list.clone(),
            cx.processor(move |this, ix: usize, window, cx| {
                this.set_table_room(room, window);
                this.agent_pane.drawing = true;
                let item = this.render_pane_item(ix, count, window, cx);
                this.agent_pane.drawing = false;
                super::steps::placed(&this.agent_pane.place, ix, item)
            }),
        )
        .size_full()
        .pb(style::space::S16);
        let scrolled = self.agent_pane.list.clone();
        Some(
            div()
                .id("agent-pane")
                .debug_selector(|| "agent-pane".to_owned())
                // Capture runs from the chat's root in, so a press here
                // lands after the root's has cleared it.
                .capture_any_mouse_down(cx.listener(|this, _, _, _| {
                    this.agent_pane.pressed = true;
                }))
                .bg(style::bg())
                .flex()
                .flex_col()
                .occlude()
                .child(tabs)
                .children(menu)
                .child(header)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .child(
                            chasm_ui::selectable::area(&self.agent_pane.selection, cx)
                                .size_full()
                                .on_scroll(move |event, window, _| {
                                    leave_end(&scrolled, event, window)
                                })
                                .child(body),
                        )
                        .child(chasm_ui::scroll_edges::scroll_edges(
                            "agent-pane-list-edges",
                            &self.agent_pane.list,
                        )),
                ),
        )
    }

    /// The lead's name as its subagents' brief and report name it.
    pub(super) fn lead_name(&self, cx: &App) -> String {
        (self.model_name(cx)).unwrap_or_else(|| self.harness().display_name().into())
    }

    /// Item `ix` of the pane's list of `count`: the brief, a row of the
    /// agent's scope, or the end.
    fn render_pane_item(
        &mut self,
        ix: usize,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if ix == 0 || ix + 1 == count {
            let agent = self.open_agent(cx);
            let lead = self.lead_name(cx);
            return match ix {
                0 => self.pane_brief(agent.as_ref(), &lead, cx),
                _ => self.pane_end(agent.as_ref(), &lead, ix, cx),
            };
        }
        match self.agent_pane.rows.get(ix - 1).cloned() {
            Some(row) => self.render_row_of(row, ix, window, cx),
            None => div().into_any_element(),
        }
    }

    /// Brings the pane's rows up to date with the open agent's scope:
    /// projected as the transcript projects a scope, its replies split
    /// into their parts, and the list patched to match.
    pub(super) fn sync_subagent_pane(&mut self, cx: &mut Context<Self>) {
        self.agent_pane.dirty = false;
        // The lead's calls are the transcript's to track; the pane's are
        // those of the scope it shows now.
        (self.model.streaming_calls).retain(|_, scope| *scope == ScopeId::Main {});
        let Some(task) = self.subagent_open().cloned() else {
            if !self.agent_pane.rows.is_empty() {
                self.agent_pane.rows.clear();
                self.agent_pane.list.reset(0);
            }
            return;
        };
        let scope = ScopeId::Agent { task: task.clone() };
        // Read before the hub is borrowed for the projection.
        let agent = self.open_agent(cx);
        let live = agent.as_ref().map(Subagent::is_live);
        // The report read whole decides which message it repeats.
        if let Some(a) = &agent {
            self.load_ended_report(a, cx);
        }
        // The message its report repeats shows as the report, after the
        // note saying it reached the lead.
        let reported = agent.as_ref().and_then(|a| self.reported_message(a, cx));
        let ended = live == Some(false);
        if self.agent_pane.ended != ended {
            self.agent_pane.ended = ended;
            self.agent_pane.list.remeasure();
        }
        let view = self.agent_scope(cx);
        let detailed = self.model.detailed();
        let mut rows = self.model.project_scope(&scope, view, live == Some(true));
        if let Some(id) = &reported {
            rows.retain(|r| !matches!(&r.key, model::RowKey::Item(_, item) if item == id));
        }
        // The pane's replies show whole as they come; the transcript's
        // reveal keeps to the lead's.
        let (markdown, outputs) = (&mut self.markdown, &self.outputs);
        let rows = model::split(rows, |_, _, id| {
            let Some(reply) = view
                .and_then(|v| v.get(id))
                .and_then(|r| super::Reply::new(r, outputs))
            else {
                return Vec::new();
            };
            let shown = Shown {
                text: reply.text,
                status: reply.status,
            };
            reply.versions(markdown, None, &shown)
        });
        let pane = &mut self.agent_pane;
        if std::mem::take(&mut pane.fresh) {
            pane.list.reset(rows.len() + 2);
            // The list holds these rows already: nothing to patch.
            pane.rows.clone_from(&rows);
            pane.selection.update(cx, |s, cx| s.reset(cx));
            pane.slots = (0, 0);
            pane.list.set_follow_mode(FollowMode::Tail);
            pane.undecided = true;
        }
        // A finished agent reads from its brief; one at work from what it
        // does now. Until the agent is known it follows, and a reader who
        // has scrolled since keeps their place.
        if let Some(live) = live
            && std::mem::take(&mut pane.undecided)
            && !live
            && pane.list.is_following_tail()
        {
            pane.list.set_follow_mode(FollowMode::Normal);
            pane.list.scroll_to(ListOffset::default());
        }
        // A reader at the "earlier messages" row keeps the row below it
        // where it is once the page arrives above it.
        let top = pane.list.logical_scroll_top();
        let below_older = match pane.rows.get(top.item_ix.wrapping_sub(1)) {
            Some(Row {
                key: model::RowKey::Older(_),
                ..
            }) if !pane.list.is_following_tail() => {
                pane.rows.get(top.item_ix).map(|r| r.key.clone())
            }
            _ => None,
        };
        let hold = (std::mem::replace(&mut pane.detailed, detailed) != detailed)
            .then(|| super::steps::hold(&pane.list, 1, &pane.rows, &rows, detailed))
            .flatten();
        let patch = model::diff(&pane.rows, &rows);
        let old_end = pane.rows.len() + 1;
        // Rows that go or move take their keys' text with them, and the
        // end moves with every splice.
        let moved =
            (patch.splices.iter()).any(|s| s.count < s.old.len() || s.old.end < pane.rows.len());
        if moved {
            pane.selection.update(cx, |s, cx| s.reset(cx));
        } else if !patch.splices.is_empty() {
            pane.selection
                .update(cx, |s, _| s.forget_body(old_end * 2..old_end * 2 + 2));
        }
        for splice in &patch.splices {
            pane.list
                .splice(splice.old.start + 1..splice.old.end + 1, splice.count);
        }
        for range in &patch.remeasure {
            let range = range.start + 1..range.end + 1;
            pane.selection
                .update(cx, |s, _| s.forget_body(range.start * 2..range.end * 2));
            pane.list.remeasure_items(range);
        }
        if let Some(key) = below_older
            && let Some(ix) = rows.iter().position(|r| r.key == key)
            && ix > 0
            && !matches!(rows[ix - 1].key, model::RowKey::Older(_))
        {
            pane.list.scroll_to(ListOffset {
                item_ix: ix + 1,
                offset_in_item: px(0.),
            });
        }
        pane.rows = rows;
        super::steps::keep(hold, &pane.list, 1, &pane.place);
    }

    /// Remeasures the brief and the end where what they show changed.
    fn measure_slots(&mut self, agent: Option<&Subagent>, lead: &str, cx: &mut App) {
        let brief = {
            let mut h = DefaultHasher::new();
            (agent.map(|a| (&a.prompt, a.started_ms)), lead).hash(&mut h);
            self.agent_pane.brief_open.hash(&mut h);
            h.finish()
        };
        let report = agent.and_then(|a| self.pane_shown_report(a, cx));
        let end = {
            let mut h = DefaultHasher::new();
            agent
                .map(|a| {
                    (
                        a.phase,
                        report,
                        a.stats
                            .files
                            .iter()
                            .map(|f| (&f.path, f.added, f.removed))
                            .collect::<Vec<_>>(),
                        a.stats.file_count(),
                        a.stats.more_files.map(|m| (m.files, m.added, m.removed)),
                        (a.started_ms, a.background, &a.task),
                        &a.agent_id,
                        &a.agent_type,
                        &a.model,
                        &a.output_file,
                        a.ended_ms,
                    )
                })
                .hash(&mut h);
            (lead, self.agent_pane.launch_open).hash(&mut h);
            self.dirs().hash(&mut h);
            h.finish()
        };
        let pane = &mut self.agent_pane;
        let end_ix = pane.rows.len() + 1;
        if pane.slots.0 != brief {
            pane.selection.update(cx, |s, _| s.forget_body(0..2));
            pane.list.remeasure_items(0..1);
        }
        if pane.slots.1 != end {
            pane.selection
                .update(cx, |s, _| s.forget_body(end_ix * 2..end_ix * 2 + 2));
            pane.list.remeasure_items(end_ix..end_ix + 1);
        }
        pane.slots = (brief, end);
    }

    /// The selection the rows being drawn register their text with.
    pub(super) fn row_selection(&self) -> &Entity<TextSelection> {
        if self.turn_fold.rendering_ghost {
            &self.turn_fold.ghost_selection
        } else if self.agent_pane.drawing {
            &self.agent_pane.selection
        } else if self.unsent_text.drawing {
            &self.unsent_text.selection
        } else {
            &self.selection
        }
    }

    /// The agent pane's rows are being drawn.
    pub(super) fn agent_pane_drawing(&self) -> bool {
        self.agent_pane.drawing
    }

    /// The open subagent if the last press in the chat landed in its pane.
    pub(super) fn clicked_subagent(&self) -> Option<TaskId> {
        self.agent_pane
            .pressed
            .then(|| self.subagent_open().cloned())
            .flatten()
    }

    /// The selection of the surface last pressed: the pane's, the unsent
    /// prompts' or the transcript's. A press drags only the selection it lands in.
    pub(super) fn pressed_selection(&self) -> &Entity<TextSelection> {
        if self.agent_pane.pressed && self.agent_open.is_some() {
            &self.agent_pane.selection
        } else if self.unsent_text.pressed {
            &self.unsent_text.selection
        } else {
            &self.selection
        }
    }

    /// The handle the pane's text takes the focus with.
    #[cfg(any(test, feature = "test-support"))]
    pub fn agent_pane_focus(&self, cx: &App) -> gpui::FocusHandle {
        self.agent_pane.selection.focus_handle(cx)
    }

    /// The pane's text holds the focus.
    pub fn agent_pane_focused(&self, window: &Window, cx: &App) -> bool {
        self.agent_open.is_some()
            && (self.agent_pane.selection.focus_handle(cx)).contains_focused(window, cx)
    }

    /// Loads the page before the open agent's first row once its "earlier
    /// messages" row is in view.
    pub(super) fn load_pane_older_in_view(&mut self, cx: &mut Context<Self>) {
        let Some(Row {
            key: model::RowKey::Older(scope),
            ..
        }) = self.agent_pane.rows.first()
        else {
            return;
        };
        let scope = scope.clone();
        let list = &self.agent_pane.list;
        let fits = list.max_offset_for_scrollbar().y <= px(0.);
        let in_view = list.item_is_above_viewport(1) == Some(false)
            && list.item_is_below_viewport(1) == Some(false);
        if fits || in_view {
            self.load_older(&scope, cx);
        }
    }

    /// Remeasures the pane's row of call `call`; whether it shows one.
    pub(super) fn agent_pane_remeasure(&self, call: &chasm_model::ItemId) -> bool {
        let shown = (self.agent_pane.rows.iter()).position(|row| match &row.key {
            model::RowKey::Item(_, id) => id == call,
            _ => row.members.contains(call),
        });
        if let Some(ix) = shown {
            self.agent_pane.list.remeasure_items(ix + 1..ix + 2);
        }
        shown.is_some()
    }

    /// The agents the tab strip shows, in its order: each subagent of the
    /// session that has a transcript to show and whose tab wasn't closed,
    /// and the open one, which has a tab even when nothing in view lists
    /// it.
    pub(super) fn pane_tab_agents(&self, cx: &App) -> Vec<Subagent> {
        let open = self.subagent_open();
        let mut agents = self.session_subagents(cx);
        agents.retain(|a| {
            a.openable
                && (a.task.as_ref())
                    .is_some_and(|t| Some(t) == open || !self.agent_pane.closed.contains(t))
        });
        if let Some(open) = open
            && !agents.iter().any(|a| a.task.as_ref() == Some(open))
            && let Some(agent) = self.open_agent(cx)
        {
            agents.push(agent);
        }
        agents
    }

    /// Closes the tabs of the agents `which` picks. An agent at work goes
    /// on working; its tab only leaves the strip, until it is opened
    /// again. Where the open agent's tab closes, the tab after it opens,
    /// else the one before it; with none left, the pane closes.
    pub(super) fn close_subagent_tabs(
        &mut self,
        which: impl Fn(&Subagent) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_pane.menu = None;
        let tabs = self.pane_tab_agents(cx);
        let closing: Vec<bool> = tabs.iter().map(&which).collect();
        let open = self.subagent_open().cloned();
        let at = (tabs.iter()).position(|a| a.task.is_some() && a.task == open);
        (self.agent_pane.closed).extend(
            (tabs.iter().zip(&closing))
                .filter(|(_, closing)| **closing)
                .filter_map(|(a, _)| a.task.clone()),
        );
        cx.notify();
        let Some(at) = at.filter(|&at| closing[at]) else {
            return;
        };
        let after = (at + 1..tabs.len()).find(|&ix| !closing[ix]);
        let next = after.or_else(|| (0..at).rev().find(|&ix| !closing[ix]));
        match next.and_then(|ix| tabs[ix].task.clone()) {
            Some(task) => self.open_subagent(task, cx),
            None => self.close_subagent(window, cx),
        }
    }

    /// Closes the open agent's tab ([`Self::close_subagent_tabs`]); an
    /// agent nothing tells of has none, and its pane closes.
    pub fn close_open_subagent_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.subagent_open().cloned() else {
            return;
        };
        let tabs = self.pane_tab_agents(cx);
        if !tabs.iter().any(|a| a.task.as_ref() == Some(&open)) {
            return self.close_subagent(window, cx);
        }
        self.close_subagent_tabs(|a| a.task.as_ref() == Some(&open), window, cx);
    }

    /// The menu of the tab it was asked for on, while open and while
    /// that tab shows.
    fn subagent_tab_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (task, at) = self.agent_pane.menu.clone()?;
        let tabs = self.pane_tab_agents(cx);
        if !tabs.iter().any(|a| a.task.as_ref() == Some(&task)) {
            return None;
        }
        let others = tabs.iter().any(|a| a.task.as_ref() != Some(&task));
        let finished = tabs.iter().any(|a| !a.is_live());
        let items = [
            // The rule for icons is at `marked`.
            crate::ui::marked(MenuItem::action("Close tab", TabMenu::Close), Icon::X),
            MenuItem::action("Close other tabs", TabMenu::CloseOthers).enabled(others),
            MenuItem::action("Close finished tabs", TabMenu::CloseFinished).enabled(finished),
        ];
        let pick = cx.entity().downgrade();
        let dismiss = pick.clone();
        Some(
            anchored_menu(menu_panel(
                &items,
                move |pick_: TabMenu, window, cx| {
                    let task = task.clone();
                    pick.update(cx, |this, cx| match pick_ {
                        TabMenu::Close => {
                            this.close_subagent_tabs(|a| a.task.as_ref() == Some(&task), window, cx)
                        }
                        TabMenu::CloseOthers => {
                            this.close_subagent_tabs(|a| a.task.as_ref() != Some(&task), window, cx)
                        }
                        TabMenu::CloseFinished => {
                            this.close_subagent_tabs(|a| !a.is_live(), window, cx)
                        }
                    })
                    .ok();
                },
                move |_, cx| {
                    dismiss
                        .update(cx, |this, cx| {
                            this.agent_pane.menu = None;
                            cx.notify();
                        })
                        .ok();
                },
            ))
            .id("agent-pane-tab-menu")
            .position(at)
            .priority(2)
            .into_any_element(),
        )
    }

    /// A tab per agent of [`Self::pane_tab_agents`], and the pane's close.
    fn subagent_pane_tabs(
        &mut self,
        open: &TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let agents = self.pane_tab_agents(cx);
        if let Some(ix) = agents.iter().position(|a| a.task.as_ref() == Some(open))
            && std::mem::take(&mut self.agent_pane.reveal_tab)
        {
            self.agent_pane.tabs.scroll_to_item(ix);
        }
        self.agent_pane.tabs.retry(window);
        let focus = self.agent_pane.selection.focus_handle(cx);
        let tabs = agents.into_iter().filter_map(|agent| {
            let task = agent.task.clone()?;
            let on = task == *open;
            let key = task.0.clone();
            let group = SharedString::from(format!("agent-pane-tab-group-{key}"));
            let close_group = SharedString::from(format!("agent-pane-tab-close-{key}"));
            let close = div()
                .id(close_group.clone())
                .debug_selector({
                    let key = key.clone();
                    move || format!("agent-pane-tab-close-{key}")
                })
                .group(close_group.clone())
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(style::r(16.))
                .rounded(style::radius::R3)
                .cursor_pointer()
                .hover(|s| s.bg(style::hover()))
                .when(!on, |d| Hover::revealed(d, &group))
                .tooltip_beside(move |_, cx| match on {
                    true => crate::tooltip::command("Close tab", Cmd::ClosePane, cx),
                    false => crate::tooltip::text("Close tab", cx),
                })
                // It isn't a press on the tab.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click({
                    let task = task.clone();
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let task = task.clone();
                        this.close_subagent_tabs(|a| a.task.as_ref() == Some(&task), window, cx);
                    })
                })
                .child(
                    icon(Icon::X, style::icon::I12)
                        .text_color(style::faint())
                        .group_hover(close_group, |s| s.text_color(style::text())),
                );
            Some(
                div()
                    .id(SharedString::from(format!("agent-pane-tab-{key}")))
                    .debug_selector({
                        let key = key.clone();
                        move || format!("agent-pane-tab-{key}")
                    })
                    .children(crate::control::maybe_target(|| {
                        format!("subagent-pane-tab-{key}")
                    }))
                    .group(group.clone())
                    // The window's tabs': a cell, the open one on the
                    // pane's ground under an accent edge. It keeps its
                    // width as the others give theirs up, down to a few
                    // words each; past that the strip scrolls.
                    .relative()
                    .flex()
                    .when(on, |d| d.flex_none().bg(style::bg()))
                    .when(!on, |d| d.flex_shrink(1.).min_w(style::r(104.)))
                    .max_w(style::r(168.))
                    .items_center()
                    .gap(style::r(7.))
                    .pl(style::r(12.))
                    .pr(style::r(6.))
                    .border_r_1()
                    .border_color(style::border())
                    .ty(style::ty::LABEL)
                    .whitespace_nowrap()
                    .text_color(if on { style::text() } else { style::muted() })
                    .cursor_pointer()
                    .hover(|s| s.text_color(style::text()))
                    .child(Hover::probe(group))
                    .children(on.then(|| {
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(style::r(2.))
                            .bg(style::accent())
                    }))
                    .tooltip({
                        let title = SharedString::from(agent.title.clone());
                        move |_, cx| crate::tooltip::text(title.clone(), cx)
                    })
                    .child(subagents::phase_glyph(agent.phase, self.as_of))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(super::rows::ellipsis(agent.title.clone())),
                    )
                    .child(close)
                    // A press opens the agent and gives the pane the
                    // keys, so the close key closes its tab.
                    .on_mouse_down(MouseButton::Left, {
                        let task = task.clone();
                        let focus = focus.clone();
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            window.prevent_default();
                            window.focus(&focus, cx);
                            this.open_subagent(task.clone(), cx);
                        })
                    })
                    .on_mouse_down(MouseButton::Middle, {
                        let task = task.clone();
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let task = task.clone();
                            this.close_subagent_tabs(
                                |a| a.task.as_ref() == Some(&task),
                                window,
                                cx,
                            );
                        })
                    })
                    .on_mouse_down(MouseButton::Right, {
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            window.prevent_default();
                            this.agent_pane.menu = Some((task.clone(), event.position));
                            cx.notify();
                        })
                    }),
            )
        });
        let close = div()
            .id("agent-pane-close")
            .debug_selector(|| "agent-pane-close".to_owned())
            .children(crate::control::maybe_target(|| "subagent-pane-close"))
            .group("agent-pane-close")
            .flex_none()
            .ml_auto()
            .flex()
            .items_center()
            .px(style::r(10.))
            .cursor_pointer()
            .tooltip(|_, cx| crate::tooltip::text("Close the agent's pane", cx))
            .child(
                icon(Icon::X, style::icon::I13)
                    .text_color(style::faint())
                    .group_hover("agent-pane-close", |s| s.text_color(style::text())),
            )
            .on_click(cx.listener(|this, _, window, cx| this.close_subagent(window, cx)));
        div()
            .flex_none()
            .flex()
            .items_stretch()
            .h(style::r(style::TABS_H))
            .bg(style::panel())
            .border_b_1()
            .border_color(style::border())
            // The tabs scroll sideways once they outgrow the strip; the
            // close stays in reach.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .flex()
                    .child(
                        div()
                            .id("agent-pane-tabs")
                            .flex()
                            .items_stretch()
                            .min_w_0()
                            .overflow_x_scroll()
                            .track_scroll(&self.agent_pane.tabs)
                            .children(tabs),
                    )
                    .child(
                        chasm_ui::scroll_edges::scroll_edges(
                            "agent-pane-tabs-edges",
                            &self.agent_pane.tabs,
                        )
                        .horizontal(),
                    ),
            )
            .child(close)
    }

    fn subagent_pane_header(
        &self,
        task: &TaskId,
        agent: Option<&Subagent>,
        lead: &str,
        fit: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let as_of = self.as_of;
        let title = agent.map(|a| a.title.clone()).unwrap_or_default();
        let stop = self.can_stop_subagent(task, cx).then(|| {
            let task = task.clone();
            crate::chat::ui::button(
                "agent-pane-stop",
                "",
                crate::chat::ui::Tone::Secondary,
                true,
            )
            .debug_selector(|| "agent-pane-stop".to_owned())
            .children(crate::control::maybe_target(|| "subagent-pane-stop"))
            .child(
                div()
                    .size(style::r(8.))
                    .rounded(style::r(1.5))
                    .bg(style::text()),
            )
            .child("Stop")
            .on_click(cx.listener(move |this, _, _, cx| this.stop_subagent(&task, cx)))
        });
        let state = agent.map(|agent| {
            // Its glyph says where it is; the words take the colour of
            // one at work or failed, and read quieter once it is done.
            let words = match agent.phase {
                SubagentPhase::Finished | SubagentPhase::Stopped => style::soft(),
                phase => subagents::phase_color(phase, as_of),
            };
            div()
                .debug_selector(|| "agent-pane-state".to_owned())
                .flex()
                .flex_none()
                .items_center()
                .gap(style::r(7.))
                .text_color(words)
                .child(subagents::phase_glyph(agent.phase, as_of))
                .child(match agent.started_ms.filter(|_| agent.is_live()) {
                    // It counts up while it works.
                    Some(_) => {
                        let agent = agent.clone();
                        ui::timed(
                            ElementId::Name(format!("agent-pane-clock-{}", task.0).into()),
                            as_of,
                            div(),
                            move |el, _| el.child(SharedString::from(state_text(&agent, as_of))),
                        )
                    }
                    None => SharedString::from(state_text(agent, as_of)).into_any_element(),
                })
        });
        let kind = agent.and_then(Subagent::kind);
        let model = agent.map(|a| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::space::S6)
                .child(crate::icons::beside_text(
                    crate::harness::mark(self.harness(), style::icon::I14, style::muted(), 1.),
                    style::ty::LABEL,
                    cx,
                ))
                .child(SharedString::from(a.name()))
                .children(a.effort.as_deref().map(|effort| {
                    super::settings::effort_mark(effort, &a.efforts, style::ty::LABEL, cx)
                        .debug_selector(|| "agent-pane-effort".to_owned())
                }))
                .children(kind.map(ui::kind_chip))
        });
        let crumbs = div()
            .flex()
            .items_center()
            .gap(style::space::S10)
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .whitespace_nowrap()
            .overflow_hidden()
            .children(
                state
                    .into_iter()
                    .chain(model)
                    .flat_map(|part| [part, ui::separator()]),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(style::faint())
                    .child(SharedString::from(format!("for {lead}"))),
            );
        // The tape takes what the counts leave, from the left, and is
        // fitted to the width it had last frame.
        let tape = agent.filter(|a| a.tape.total() > 0).map(|a| {
            let width = self.agent_pane.tape_width.clone();
            let view = cx.entity_id();
            let measure = measure_width(width, view);
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .flex()
                .child(measure)
                .child(subagents::step_tape(
                    "agent-pane-tape",
                    &a.tape,
                    TapeForm::Wide { fit },
                    as_of,
                    cx,
                ))
        });
        let counts = agent.map(counts).unwrap_or_default();
        let figures = (tape.is_some() || !counts.is_empty()).then(|| {
            div()
                .mt(style::r(3.))
                .flex()
                .items_center()
                .gap(style::space::S12)
                .children(tape)
                .child(
                    div()
                        .debug_selector(|| "agent-pane-counts".to_owned())
                        .ml_auto()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::space::S12)
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .children(counts),
                )
        });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(style::space::S5)
            .px(style::column::GUTTER)
            .pt(style::space::S10)
            .pb(style::r(11.))
            .border_b_1()
            .border_color(style::border())
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(style::space::S8)
                    .child(
                        // A long title wraps rather than hide what it says;
                        // Stop stays beside its first line.
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h(style::height::H26)
                            .flex()
                            .flex_col()
                            .justify_center()
                            .ty(style::ty::UI)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(style::strong())
                            .debug_selector(|| "agent-pane-title".to_owned())
                            .child(SharedString::from(title)),
                    )
                    .children(stop),
            )
            .child(crumbs)
            .children(figures)
    }

    /// The lead's brief, where a prompt would be: clipped until opened.
    fn pane_brief(
        &mut self,
        agent: Option<&Subagent>,
        lead: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((agent, brief)) = agent.and_then(|a| Some((a, a.prompt.as_deref()?.trim())))
        else {
            return div().h(style::space::S16).into_any_element();
        };
        if brief.is_empty() {
            return div().h(style::space::S16).into_any_element();
        }
        let now = crate::times::now_ms();
        let clipped = clip(brief);
        let open = self.agent_pane.brief_open;
        let shown = match (&clipped, open) {
            (Some(clipped), false) => clipped.as_str(),
            _ => brief,
        };
        let label = match agent.started_ms {
            Some(at) => format!("{lead}'s brief, {}", super::wakeups::clock(at, now)),
            None => format!("{lead}'s brief"),
        };
        let doc = self.prompt_docs.get(shown);
        let text = chasm_markup_view::render(
            &doc,
            &self.markup_prompt,
            ElementId::Name("agent-brief".into()),
            Some(self.select_body(0, 0)),
        );
        // Cut, it fades out into the bubble rather than stop mid-thought.
        let cut = clipped.is_some() && !open;
        let text = div().relative().child(text).when(cut, |d| {
            d.child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(style::r(30.))
                    .bg(gpui::linear_gradient(
                        180.,
                        gpui::linear_color_stop(style::alpha(style::panel2(), 0.), 0.),
                        gpui::linear_color_stop(style::panel2(), 1.),
                    )),
            )
        });
        let more = clipped.is_some().then(|| {
            div()
                .id("agent-pane-brief")
                .debug_selector(|| "agent-pane-brief".to_owned())
                .children(crate::control::maybe_target(|| "subagent-pane-brief"))
                .mt(style::r(3.))
                .ty(style::ty::LABEL)
                .text_color(style::accent())
                .cursor_pointer()
                .child(if open { "Show less" } else { "Show all" })
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.dragged(cx) {
                        this.agent_pane.brief_open ^= true;
                        cx.notify();
                    }
                }))
        });
        let column = super::rows::column()
            .pt(style::space::S16)
            .flex()
            .flex_col()
            .items_end()
            .debug_selector(|| "agent-pane-brief-text".to_owned())
            .gap(style::space::S4)
            .child(
                div()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(SharedString::from(label)),
            )
            .child(
                super::rows::prompt_bubble(super::rows::Bubble::User)
                    .max_w(relative(0.92))
                    .child(text)
                    .children(more),
            );
        super::rows::centered(column).into_any_element()
    }

    /// What follows its transcript: how it ended, its report, the files
    /// it changed, and its launch details.
    fn pane_end(
        &mut self,
        agent: Option<&Subagent>,
        lead: &str,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(agent) = agent else {
            return div().into_any_element();
        };
        let now = crate::times::now_ms();
        let note = end_note(agent, lead, now);
        self.load_ended_report(agent, cx);
        let key = agent.report.clone().or_else(|| agent.launch.clone());
        let report = self.pane_shown_report(agent, cx).map(|text| {
            let body = match &key {
                // The report reads as the lead's replies do.
                Some(id) => {
                    let styles = (self.markup.clone(), self.markup_plain.clone());
                    self.markdown_body(id, false, &text, ix, styles)
                        .into_any_element()
                }
                None => chasm_markup_view::render(
                    &self.prompt_docs.get(&text),
                    &self.markup,
                    ElementId::Name("agent-report".into()),
                    Some(self.select_body(ix, 0)),
                )
                .into_any_element(),
            };
            div()
                .debug_selector(|| "agent-pane-report".to_owned())
                .child(body)
        });
        let dirs = self.dirs();
        let files = (!agent.is_live())
            .then(|| changed_files(agent, &dirs))
            .flatten();
        let open = self.agent_pane.launch_open;
        let launch = div()
            .id("agent-pane-launch")
            .children(crate::control::maybe_target(|| "subagent-pane-launch"))
            .flex()
            .items_center()
            .gap(style::space::S6)
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .cursor_pointer()
            .hover(|s| s.text_color(style::text()))
            .child(crate::chat::ui::chevron(open, style::icon::I12))
            .child("Launch details")
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.dragged(cx) {
                    this.agent_pane.launch_open ^= true;
                    cx.notify();
                }
            }));
        let cwd = (self.facts.as_ref()).map(|f| crate::paths::shown_path(&f.cwd, &[]));
        let details = open.then(|| launch_details(agent, lead, cwd, now));
        let column = super::rows::column()
            .pt(style::space::S16)
            .flex()
            .flex_col()
            .gap(style::space::S12)
            .children(note.map(|(text, color)| divider(text, color)))
            .children(report)
            .children(files)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S6)
                    .child(launch)
                    .children(details),
            );
        super::rows::centered(column).into_any_element()
    }

    /// Asks for the whole report of `agent` once it has ended, unless it
    /// is loaded or on its way.
    fn load_ended_report(&mut self, agent: &Subagent, cx: &mut Context<Self>) {
        if !agent.is_live()
            && let Some((id, full)) = self.report_source(agent, cx)
            && self.outputs.get(&id, &full).is_none()
        {
            self.load_output(id, full, cx);
        }
    }

    /// Where the whole of `agent`'s report is read from when the lead's
    /// timeline holds only its start: its report item, or a foreground
    /// launch's result. `None` when the timeline holds it whole or doesn't
    /// hold the item loaded.
    fn report_source(&self, agent: &Subagent, cx: &App) -> Option<(ItemId, SpoolPos)> {
        let hub = self.hub.read(cx);
        let view = self.view(hub, &ScopeId::Main {})?;
        if let Some(row) = agent.report.as_ref().and_then(|id| view.get(id)) {
            return (row
                .text_total
                .map(|total| (row.item.id.clone(), whole_text(total))))
            .filter(|_| matches!(row.item.body, ItemBody::SubagentReport { .. }));
        }
        let row = view.get(agent.launch.as_ref()?)?;
        match &row.item.body {
            ItemBody::Subagent {
                result: Some(result),
                agent: info,
                ..
            } if !info.background => result.full.clone().map(|full| (row.item.id.clone(), full)),
            _ => None,
        }
    }

    /// `agent`'s report as far as it is read: the whole text once
    /// [`Self::report_source`] has been read, else what the timeline
    /// holds.
    fn pane_report(&self, agent: &Subagent, cx: &App) -> Option<String> {
        let whole = self.report_source(agent, cx).and_then(|(id, full)| {
            match self.outputs.get(&id, &full) {
                Some(Output::Loaded(text)) => Some(text.to_owned()),
                _ => None,
            }
        });
        whole.or_else(|| agent.report_text.clone())
    }

    /// The brief text as [`Self::pane_brief`] shows it.
    pub(super) fn pane_shown_brief(&self, agent: &Subagent) -> Option<String> {
        let brief = agent.prompt.as_deref()?.trim();
        if brief.is_empty() {
            return None;
        }
        Some(match (clip(brief), self.agent_pane.brief_open) {
            (Some(clipped), false) => clipped,
            _ => brief.to_owned(),
        })
    }

    /// The report the pane's end shows: none while the agent works.
    pub(super) fn pane_shown_report(&self, agent: &Subagent, cx: &App) -> Option<String> {
        if agent.is_live() {
            return None;
        }
        let text = self.pane_report(agent, cx)?.trim().to_owned();
        (!text.is_empty()).then_some(text)
    }

    /// The message that ends `agent`'s transcript, read whole, where it
    /// says what its report says: the pane shows it once, as the report.
    fn reported_message(&self, agent: &Subagent, cx: &App) -> Option<ItemId> {
        let report = self.pane_shown_report(agent, cx)?;
        self.pane_last_message(&report, cx)
    }

    /// The open agent has ended.
    pub(super) fn agent_ended(&self) -> bool {
        self.agent_pane.ended
    }

    /// Whether the calls drawn now still open will never finish: the
    /// pane draws them, and its agent has ended.
    pub(super) fn calls_cut(&self) -> bool {
        self.agent_pane.drawing && self.agent_pane.ended
    }

    /// How a call of the pane's agent shows: one still running when the
    /// agent has ended was cut off with it.
    pub(super) fn call_state(
        &self,
        status: chasm_model::ItemStatus,
        result: Option<&chasm_model::ToolResult>,
    ) -> super::rows::ToolState {
        use super::rows::ToolState;
        match super::rows::tool_state(status, result) {
            ToolState::Running if self.calls_cut() => ToolState::Interrupted,
            state => state,
        }
    }

    /// Remeasures every item, as when the type's metrics change.
    pub(super) fn remeasure_pane(&self) {
        self.agent_pane.list.remeasure();
    }

    /// The agent's last message, as loaded, where it is `report`, read
    /// whole.
    fn pane_last_message(&self, report: &str, cx: &App) -> Option<ItemId> {
        let scope = ScopeId::Agent {
            task: self.subagent_open()?.clone(),
        };
        let hub = self.hub.read(cx);
        let view = self.view(hub, &scope)?;
        let (id, (last, cut)) =
            (view.rows.values().rev()).find_map(|row| match &row.item.body {
                ItemBody::AssistantText { text, .. } if !text.trim().is_empty() => Some((
                    &row.item.id,
                    self.outputs.reply_text(&row.item.id, text, row.text_total),
                )),
                _ => None,
            })?;
        (cut.is_none() && last.trim() == report).then(|| id.clone())
    }
}

/// How the header says where `agent` is: "Working 2m 14s", "Finished in
/// 3m 05s".
fn state_text(agent: &Subagent, as_of: AsOf) -> String {
    match (agent.phase, agent.elapsed_text(as_of.ms())) {
        (SubagentPhase::Finished, Some(e)) => format!("Finished in {e}"),
        (SubagentPhase::Failed, Some(e)) => format!("Failed after {e}"),
        (SubagentPhase::Stopped, Some(e)) => format!("Stopped after {e}"),
        (phase, Some(e)) if phase.is_live() => {
            format!("{} {e}", subagents::phase_word(phase, as_of))
        }
        (phase, _) => subagents::phase_word(phase, as_of).to_owned(),
    }
}

/// The note under `agent`'s transcript, and its colour: how it ended, or
/// what it waits on; none while it works.
fn end_note(agent: &Subagent, lead: &str, now: i64) -> Option<(String, gpui::Rgba)> {
    let at = agent.ended_ms.map(|ms| super::wakeups::clock(ms, now));
    let (word, color) = match agent.phase {
        SubagentPhase::Starting => return Some(("Starting up".to_owned(), style::faint())),
        SubagentPhase::NeedsApproval => {
            return Some(("Waiting for your approval".to_owned(), style::wait()));
        }
        SubagentPhase::Working => return None,
        // Its report reached the lead.
        SubagentPhase::Finished if agent.report.is_some() => {
            (format!("Reported to {lead}"), style::faint())
        }
        SubagentPhase::Finished => ("Finished".to_owned(), style::faint()),
        SubagentPhase::Failed => ("Failed".to_owned(), style::fail()),
        SubagentPhase::Stopped => ("Stopped".to_owned(), style::wait()),
    };
    Some(match at {
        Some(at) => (format!("{word} at {at}"), color),
        None => (word, color),
    })
}

/// `brief` cut to what shows until it is opened, if it is longer. Its
/// last line fades out where it is shown cut.
fn clip(brief: &str) -> Option<String> {
    let mut end = brief.len();
    if let Some((at, _)) = brief.match_indices('\n').nth(BRIEF_LINES - 1) {
        end = at;
    }
    if let Some((at, _)) = brief.char_indices().nth(BRIEF_CHARS) {
        end = end.min(at);
    }
    (end < brief.len()).then(|| brief[..end].trim_end().to_owned())
}

/// "N steps", "N files +a −d", "N tokens", each where known.
fn counts(agent: &Subagent) -> Vec<AnyElement> {
    let figure = |n: String, what: &str| {
        div()
            .flex_none()
            .flex()
            .gap(style::space::S4)
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(style::text2())
                    .child(SharedString::from(n)),
            )
            .child(SharedString::from(what.to_owned()))
            .into_any_element()
    };
    let mut out = Vec::new();
    if let Some(n) = agent.step_count() {
        out.push(figure(n.to_string(), if n == 1 { "step" } else { "steps" }));
    }
    if let Some(n) = agent.stats.file_count() {
        out.push(figure(n.to_string(), if n == 1 { "file" } else { "files" }));
        if let Some(lines) = agent.stats.lines() {
            out.push(line_counts(lines).into_any_element());
        }
    }
    if let Some(n) = agent.tokens {
        out.push(figure(tokens(n), "tokens"));
    }
    out
}

/// A token count as the header writes it: "860", "34.0k", "1.2M".
fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// An invisible layer over its parent that keeps its width in `slot` and
/// draws `view` again, a frame later, when that changes.
fn measure_width(slot: Rc<Cell<Option<Pixels>>>, view: EntityId) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            let w = bounds.size.width;
            if slot
                .replace(Some(w))
                .is_none_or(|was| (was - w).abs() >= px(1.))
            {
                window.on_next_frame(move |_, cx| cx.notify(view));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

/// "+a −d" in the run and fail colours.
fn line_counts(lines: (u32, u32)) -> Div {
    ui::change_counts(lines, style::space::S4, style::ty::LABEL)
}

/// A note across the column between two rules.
fn divider(text: String, color: gpui::Rgba) -> Div {
    let rule = || div().flex_1().h(px(1.)).bg(style::border());
    div()
        .debug_selector(|| "agent-pane-note".to_owned())
        .flex()
        .items_center()
        .gap(style::space::S12)
        .ty(style::ty::CAPTION)
        .text_color(color)
        .child(rule())
        .child(SharedString::from(text))
        .child(rule())
}

/// The files the agent changed, with their lines, where it said; their
/// directories as the transcript names paths under `dirs`.
fn changed_files(agent: &Subagent, dirs: &[String]) -> Option<Div> {
    let count = agent.stats.file_count()?;
    let head = div()
        .debug_selector(|| "agent-pane-files".to_owned())
        .flex()
        .items_center()
        .gap(style::space::S8)
        .h(style::height::H30)
        .px(style::space::S10)
        .bg(style::panel())
        .text_color(style::text2())
        .child(SharedString::from(crate::fmt::plural(
            count as usize,
            "file changed",
            "files changed",
        )))
        .child(div().flex_1())
        .children(agent.stats.lines().map(line_counts));
    let file = |path: &str, lines: (u32, u32)| {
        let path = crate::paths::shown_path(path, dirs);
        let (dir, base) = match path.rsplit_once('/') {
            Some((dir, base)) => (dir, base),
            None => ("", path.as_str()),
        };
        div()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .h(style::height::H28)
            .px(style::space::S10)
            .border_t_1()
            .border_color(style::border())
            .child(
                icon(Icon::File, style::icon::I12)
                    .flex_none()
                    .text_color(style::faint()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(style::text())
                    .child(SharedString::from(base.to_owned())),
            )
            .child(
                super::rows::ellipsis(dir.to_owned())
                    .flex_1()
                    .text_color(style::faint())
                    .beside(style::ty::CAPTION.mono(), style::ty::LABEL),
            )
            .child(line_counts(lines))
    };
    let more = agent.stats.more_files.map(|more| {
        div()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .h(style::height::H28)
            .px(style::space::S10)
            .border_t_1()
            .border_color(style::border())
            .text_color(style::muted())
            .child(SharedString::from(format!(
                "and {}",
                crate::fmt::plural(more.files as usize, "more file", "more files")
            )))
            .child(div().flex_1())
            .child(line_counts((more.added, more.removed)))
    });
    Some(
        div()
            .flex()
            .flex_col()
            .border_1()
            .border_color(style::border())
            .rounded(style::radius::R8)
            .overflow_hidden()
            .ty(style::ty::LABEL)
            .child(head)
            .children((agent.stats.files.iter()).map(|f| file(&f.path, (f.added, f.removed))))
            .children(more),
    )
}

/// What the agent was launched as: its ids, type, model, start, the
/// directory it works in (`cwd`, the lead's) and transcript file, each
/// where known.
fn launch_details(agent: &Subagent, lead: &str, cwd: Option<String>, now: i64) -> Div {
    let started = agent.started_ms.map(|ms| {
        let place = if agent.background {
            "in the background"
        } else {
            "in the foreground"
        };
        format!("{}, by {lead}, {place}", super::wakeups::clock(ms, now))
    });
    // A harness whose task is its agent names it once.
    let task = (agent.task.as_ref())
        .map(|t| t.0.clone())
        .filter(|t| agent.agent_id.as_ref() != Some(t));
    let rows = [
        ("Agent ID", agent.agent_id.clone(), true),
        ("Task", task, true),
        ("Type", agent.agent_type.clone(), true),
        ("Model", agent.model.clone(), true),
        ("Started", started, false),
        ("Works in", cwd, true),
        ("Transcript", agent.output_file.clone(), true),
    ];
    let rows = (rows.into_iter())
        .filter_map(|(k, v, mono)| Some((k, v.filter(|v| !v.is_empty())?, mono)))
        .enumerate()
        .map(|(ix, (k, v, mono))| {
            div()
                .flex()
                .gap(style::space::S10)
                .px(style::space::S10)
                .py(style::space::S5)
                .when(ix > 0, |d| d.border_t_1().border_color(style::border()))
                .child(
                    div()
                        .flex_none()
                        .w(style::r(76.))
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .child(k),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ty(if mono {
                            style::ty::CAPTION.mono()
                        } else {
                            style::ty::CAPTION
                        })
                        .text_color(style::text2())
                        .child(SharedString::from(v)),
                )
        });
    div()
        .flex()
        .flex_col()
        .border_1()
        .border_color(style::border())
        .rounded(style::radius::R8)
        .children(rows)
}
