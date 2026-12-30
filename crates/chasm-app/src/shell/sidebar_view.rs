//! The sidebar as a view of its own, so a frame that changes nothing in it
//! reuses its last layout and paint instead of building every row again,
//! and a frame that scrolls it builds only the rows in view.
//!
//! GPUI redraws a cached view only when it is notified. Its own hover and
//! scroll notify it; what it shows of the [`Shell`] is compared as
//! [`SidebarInputs`] whenever the shell is notified, and the shell draws
//! it uncached in a frame whose render changed those inputs.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use chasm_client::{View, WorkspaceView};
use chasm_config::SidebarSort;
use chasm_editor::Editor;
use chasm_model::{ActionId, SessionId, TerminalId};
use chasm_protocol::{ProjectId, WorktreeRef};
use chasm_ui::bounce::{Bounce, ListBounce};
use gpui::{
    AnyElement, App, Context, Entity, EntityId, IntoElement, ListAlignment, ListState, Render,
    StyleRefinement, Subscription, Task, WeakEntity, Window, div, list, prelude::*, px, relative,
};

use super::Shell;
use crate::actions::Actions;
use crate::actions::focus::UndoOffer;
use crate::hosts::HostId;
use crate::icons::{Spinners, forget_spin_scope, spin_scope};
use crate::sidebar::focus::{FocusModel, Gone, Held, Places, Presentation, Sorting};
use crate::sidebar::folds::Folds;
use crate::sidebar::menu::MenuCtx;
use crate::sidebar::peek::{self, HoverPeek};
use crate::sidebar::worktree_hover::WorktreeHover;
use crate::sidebar::{self, Item, ItemKey, Mark, SidebarModel};
use crate::text_size::TextSize;
use crate::workspace::Selection;

/// The longest the sidebar goes without a redraw while nothing else
/// changes it, so its other minute-grained times ("wakes in 2h") stay current.
pub(super) const CLOCK: Duration = Duration::from_secs(30);

/// What the sidebar shows of the shell besides its own hover and scroll.
/// Equal inputs draw the same sidebar.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SidebarInputs {
    /// Counts the `Index` and `Workspace` views the shell took in.
    pub rev: u64,
    pub folds: Folds,
    pub loaded: bool,
    pub selected: Option<Selection>,
    /// The sessions whose chat is drawn in the main area.
    pub shown: Vec<SessionId>,
    /// The automations whose editors hold unsaved changes.
    pub unsaved: Vec<crate::workspace::AutomationKey>,
    /// The sessions whose lines are chosen together.
    pub chosen: Vec<SessionId>,
    /// The worktrees whose branch rows are chosen together.
    pub chosen_worktrees: Vec<WorktreeRef>,
    pub worktree: Option<WorktreeRef>,
    pub can_act: bool,
    /// When what the rows show is from.
    pub as_of: crate::times::AsOf,
    /// chasmd takes actions, whatever is still loading.
    pub connected: bool,
    /// The buttons of rows and headings show: chasmd takes actions and what
    /// the sidebar lists is current, whatever chat still loads.
    pub lists_current: bool,
    /// The shells' marks other than none.
    pub marks: Vec<(TerminalId, Mark)>,
    pub actions: SidebarActions,
    /// The session whose hover card shows.
    pub peek: Option<SessionId>,
    /// Whether an overlay covers the window, which takes the pointer's
    /// hover from the sidebar's rows.
    pub covered: bool,
    pub controls: crate::titlebar::Controls,
    /// The text size, which changes every row's height.
    pub text_size: TextSize,
    /// The sidebar's width, in design px.
    pub width: f32,
    /// The runaways it shows.
    pub chips: crate::resources::Chips,
    /// The ports its lines show.
    pub ports: crate::resources::Ports,
    /// The server they are on, and where they are forwarded to.
    pub server: Option<crate::remote_ports::ServerPorts>,
    /// The lines of processes Chasm didn't start it shows.
    pub strays: crate::resources::Strays,
    /// What the agent whose hover card shows uses, while it runs.
    pub peek_memory: Option<String>,
    /// The profile button, with two profiles or more.
    pub profile: Option<crate::switcher::ButtonState>,
    /// Where the project being dragged would land, once seen over a
    /// row: `None` in it where it can't or would stay.
    pub drop: Option<Option<crate::sidebar::folds::DropAt>>,
    /// Where the worktree being dragged would land, the same way.
    pub worktree_drop: Option<Option<crate::sidebar::folds::WorktreeDropAt>>,
    /// Where the tab whose line is dragged would land, the same way.
    pub tab_drop: Option<Option<crate::sidebar::folds::TabDropAt>>,
    /// The merges and removals on worktrees' lines.
    pub ops: HashMap<WorktreeRef, sidebar::WorktreeOp>,
    /// The merges that landed lately, by the worktree of the branch they
    /// landed on.
    pub landed: HashMap<WorktreeRef, sidebar::merge::LandedCount>,
    /// The devices that run or are about to, by worktree.
    pub devices: HashMap<WorktreeRef, (super::DeviceMark, gpui::SharedString)>,
    /// Motion is reduced.
    pub still: bool,
    pub order: SidebarOrder,
    /// The projects' icons, unless they are off.
    pub icons: Option<sidebar::project_icon::Icons>,
    pub hide_chevrons: bool,
    /// A worktree with one agent is one row.
    pub compact: bool,
    /// The project being renamed inline in its sidebar heading, if any.
    pub renaming: Option<(ProjectId, Entity<Editor>)>,
    /// The project whose GitHub popover is open.
    pub github_open: Option<ProjectId>,
    /// The rows are the last run's, until the live ones are in.
    pub ghost: bool,
}

/// The subset of [`SidebarInputs`] that can change the list's row heights.
/// Paint-only changes (`selected`, `shown`, `peek`, `marks`, `drop`, `chips`,
/// `ports`, etc.) skip full list remeasurement.
#[derive(Clone, Debug, PartialEq)]
struct SidebarLayoutInputs {
    rev: u64,
    folds: Folds,
    loaded: bool,
    worktree: Option<WorktreeRef>,
    text_size: TextSize,
    width: f32,
    strays: crate::resources::Strays,
    ops: HashMap<WorktreeRef, sidebar::WorktreeOp>,
    landed: HashMap<WorktreeRef, sidebar::merge::LandedCount>,
    devices: HashMap<WorktreeRef, (super::DeviceMark, gpui::SharedString)>,
    order: SidebarOrder,
    compact: bool,
    renaming: Option<(ProjectId, Entity<Editor>)>,
    ghost: bool,
}

impl SidebarInputs {
    fn layout_inputs(&self) -> SidebarLayoutInputs {
        SidebarLayoutInputs {
            rev: self.rev,
            folds: self.folds.clone(),
            loaded: self.loaded,
            worktree: self.worktree.clone(),
            text_size: self.text_size,
            width: self.width,
            strays: self.strays.clone(),
            ops: self.ops.clone(),
            landed: self.landed.clone(),
            devices: self.devices.clone(),
            order: self.order.clone(),
            compact: self.compact,
            renaming: self.renaming.clone(),
            ghost: self.ghost,
        }
    }
}

/// How the sidebar is ordered: see [`Sorting`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SidebarOrder {
    pub sort: SidebarSort,
    pub held: Option<Rc<Held>>,
}

impl SidebarOrder {
    pub(super) fn sorting(&self) -> Sorting<'_> {
        match self.sort {
            SidebarSort::Manual => Sorting::Manual,
            SidebarSort::Activity => Sorting::Activity(self.held.as_deref()),
        }
    }
}

/// What the sidebar shows of [`Actions`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SidebarActions {
    /// Sorted.
    pending: Vec<SessionId>,
    /// Sorted.
    sending: Vec<SessionId>,
    /// The sessions being archived, sorted, each with its group.
    archiving: Vec<(SessionId, Option<ActionId>)>,
    /// The blank sessions others were started from, sorted.
    retiring: Vec<SessionId>,
    pub undo: Option<UndoOffer>,
}

impl SidebarActions {
    pub fn retiring(&self) -> &[SessionId] {
        &self.retiring
    }

    pub fn archiving(&self) -> &[(SessionId, Option<ActionId>)] {
        &self.archiving
    }

    pub fn is_pending(&self, session: SessionId) -> bool {
        self.pending.binary_search(&session).is_ok()
    }

    /// What besides its row decides what `session`'s menu offers.
    pub fn menu_ctx(&self, session: SessionId, can_act: bool) -> MenuCtx {
        MenuCtx {
            can_act,
            pending: self.is_pending(session),
            sending: self.sending.binary_search(&session).is_ok(),
            archiving: (self.archiving.binary_search_by_key(&session, |(s, _)| *s)).is_ok(),
        }
    }
}

/// What the shell shows of [`Actions`]: the drafts' text, which changes
/// with every key typed, isn't part of it. The shell draws from it rather
/// than from [`Actions`], so a change to nothing it shows, such as a draft
/// saved in the background, draws no frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ActionsShown {
    pub sidebar: SidebarActions,
    pub notice: Option<String>,
    pub close_held: Option<String>,
}

impl ActionsShown {
    pub fn of(actions: &Actions) -> Self {
        let focus = actions.focus();
        let mut pending: Vec<_> = focus.pending().collect();
        let mut sending: Vec<_> = actions.sending().collect();
        pending.sort_unstable();
        sending.sort_unstable();
        let mut archiving: Vec<_> = focus.archiving().collect();
        archiving.sort_unstable();
        let mut retiring: Vec<_> = actions.retiring().collect();
        retiring.sort_unstable();
        Self {
            sidebar: SidebarActions {
                pending,
                sending,
                archiving,
                retiring,
                undo: focus.undo_offer().cloned(),
            },
            notice: focus.notice().map(str::to_owned),
            close_held: actions.close_held().map(str::to_owned),
        }
    }
}

/// The sessions whose lines the sidebar lists and could show a hover card
/// for, kept until what the sidebar lists changes.
#[derive(Default)]
pub(super) struct Peekable {
    key: Option<ListKey>,
    sessions: HashSet<SessionId>,
    /// Those of them whose row stands for their worktree too: a worker
    /// nested under its lead, or the one agent of a compact worktree.
    nested: HashSet<SessionId>,
}

/// What the sidebar lists is found from these.
pub(super) struct Sources {
    pub model: Rc<SidebarModel>,
    pub view: Option<WorkspaceView>,
    pub folds: Folds,
    pub worktree: Option<WorktreeRef>,
    pub automation: Option<ProjectId>,
    pub strays: crate::resources::StrayShape,
    pub order: SidebarOrder,
    pub snoozed_showing: Option<SessionId>,
    pub(super) busy: Busy,
    pub places: Rc<Places>,
    pub gone: Gone,
}

/// The [`Places`] of each machine's cards, the same in every window and
/// kept as a window goes from one machine to another.
#[derive(Default)]
struct PlacesByHost(HashMap<HostId, Rc<Places>>);

impl gpui::Global for PlacesByHost {}

impl PlacesByHost {
    fn of(host: &HostId, cx: &App) -> Rc<Places> {
        (cx.try_global::<Self>())
            .and_then(|p| p.0.get(host).cloned())
            .unwrap_or_default()
    }
}

self_cell::self_cell!(
    /// The sidebar's lines as found from their [`Sources`], kept with them
    /// for the list's rows, which draw after the sidebar renders.
    pub(super) struct Listing {
        owner: Sources,
        #[covariant]
        dependent: FocusModel,
    }
);

impl Listing {
    /// Whether the Automations section is folded.
    fn folded(&self) -> bool {
        self.borrow_owner().folds.automations_folded
    }
}

/// The `Index` and `Workspace` revision, folds, worktree in view,
/// worktrees with processes Chasm didn't start, order, snoozed session in
/// view, worktrees being set up, merged or removed, and whether a worktree
/// with one agent is one row, that what the sidebar lists is found from.
pub(super) type ListKey = (
    u64,
    Folds,
    Option<WorktreeRef>,
    crate::resources::StrayShape,
    SidebarOrder,
    Option<SessionId>,
    Busy,
    bool,
    Option<ProjectId>,
);

/// The worktrees being set up, merged or removed, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Busy {
    all: Vec<WorktreeRef>,
    /// Those that merged or are being removed.
    ending: Vec<WorktreeRef>,
}

/// What the sidebar lists, and the list's rows for it.
pub(super) struct Listed {
    pub key: ListKey,
    pub listing: Rc<Listing>,
    pub keys: Rc<Vec<ItemKey>>,
    pub items: Rc<Vec<Item>>,
    pub ghost: bool,
    /// The `Index` snapshot they are from.
    snapshot: u64,
}

impl Listed {
    /// Whether what `now` lists differently came or went before the user's
    /// eyes, so it eases in and out: not with a load, another connection,
    /// profile or way to list the same.
    fn carries_on(&self, now: &Listed) -> bool {
        let of = |l: &Listed| {
            let s = l.listing.borrow_owner();
            (
                l.ghost,
                l.snapshot,
                s.view.is_some(),
                s.model.scope.clone(),
                l.key.7,
            )
        };
        of(self) == of(now)
    }

    /// Whether `now` lists other rows or lines, or in another order.
    fn lists_other(&self, now: &Listed) -> bool {
        let lines = |l: &Listed| sidebar::LineId::all(l.listing.borrow_dependent(), l.model());
        self.keys != now.keys || lines(self) != lines(now)
    }
}

/// Rows taking over from the ones before them: see [`sidebar::Swap`].
struct Handover {
    /// They are the first live ones, over the afterimage's.
    launch: bool,
    /// Focus mode came or went with them.
    refocus: bool,
    /// A row moved far among them: it goes where it was and comes where it
    /// is.
    far: bool,
    at: std::time::Instant,
    before: Rc<Listing>,
    was: HashSet<sidebar::LineId>,
    is: HashSet<sidebar::LineId>,
    /// The rows there was none of before, by their place.
    new: HashSet<usize>,
    /// The rows there are none of any more and how tall they were, by the
    /// place of the row they stood before.
    gone: Vec<(usize, Item, gpui::Pixels)>,
}

impl Handover {
    /// How long rows take to come and go.
    fn over(&self) -> Duration {
        match self.launch {
            true => super::dimmed::BRIGHTEN,
            false if self.refocus => sidebar::motion::FOCUS,
            false if self.far => sidebar::motion::GLIDE,
            false => crate::style::motion::ROWS,
        }
    }

    /// How far along it is, from 0 to 1.
    fn done(&self) -> f32 {
        super::dimmed::since(self.at, self.over())
    }
}

/// The most rows that make their room as they come. While they have none
/// the list draws all of them, and those further down are out of view.
const EASED: usize = 16;

/// The most rows that one glides past. Farther, it would only be a blur over
/// all of them, so it goes from one place and comes in the other.
const GLIDES_PAST: usize = 3;

/// Whether rows ease in and out, as far as the build goes. Tests see rows
/// where they end up, but for those of the easing.
fn eases() -> bool {
    #[cfg(test)]
    return tests::EASES.get();
    #[cfg(not(test))]
    true
}

/// Builds a [`Listed`] section snapshot from one [`Shell`]'s host-local
/// state, or from its afterimage until that is in.
pub(super) fn build_listed(key: ListKey, shell: &Shell, cx: &App) -> Listed {
    let ghost = shell.ghost();
    let view = match (ghost, shell.hub.read(cx).view(&shell.workspace)) {
        (Some(ghost), _) => Some(ghost.view.clone()),
        (None, Some((View::Workspace(view), _))) => Some(view.clone()),
        _ => None,
    };
    let model = match ghost {
        Some(ghost) => ghost.model.clone(),
        None if shell.rows_wait() => Default::default(),
        None => shell.model.clone(),
    };
    let sources = Sources {
        model,
        view,
        folds: key.1.clone(),
        worktree: key.2.clone(),
        automation: key.8.clone(),
        strays: key.3.clone(),
        order: key.4.clone(),
        snoozed_showing: key.5,
        busy: key.6.clone(),
        places: PlacesByHost::of(shell.host.id(), cx),
        gone: shell.gone.clone(),
    };
    let listing = Listing::new(sources, |s| {
        let shown = Presentation {
            folds: Some(&s.folds),
            selected: s.worktree.as_ref(),
            automation: s.automation.as_ref(),
            showing: s.snoozed_showing.map(Selection::Agent),
            strays: &s.strays.0,
            busy: &s.busy.all,
            ending: &s.busy.ending,
            removed: &s.strays.1,
            order: s.view.as_ref().map_or(&[], |v| &v.sidebar_projects),
            worktrees: None,
            sorting: s.order.sorting(),
            places: Some(&s.places),
            gone: Some(&s.gone),
        };
        FocusModel::build(&s.model, s.view.as_ref(), shown)
    });
    let (keys, items): (Vec<_>, Vec<_>) = sidebar::items(listing.borrow_dependent())
        .into_iter()
        .unzip();
    Listed {
        key,
        listing: Rc::new(listing),
        keys: Rc::new(keys),
        items: Rc::new(items),
        ghost: ghost.is_some(),
        snapshot: shell.index_seen.1,
    }
}

impl Listed {
    /// The automations of the model it lists.
    pub fn model(&self) -> &SidebarModel {
        &self.listing.borrow_owner().model
    }

    /// With the Automations section first, if there are any.
    fn under_automations(mut self) -> Self {
        if !self.model().automations.is_empty() {
            Rc::make_mut(&mut self.keys).insert(0, ItemKey::Automations);
            Rc::make_mut(&mut self.items).insert(0, Item::Automations);
        }
        self
    }
}

/// How far past its ends the list lays rows out, so they are measured
/// before they scroll into view.
pub(super) const OVERDRAW: f32 = 200.;

/// How near the list's top or bottom a dragged project scrolls it, and
/// how far each move of the pointer there does.
pub(super) const DRAG_EDGE: f32 = 28.;
pub(super) const DRAG_STEP: f32 = 14.;

/// The height a row not yet laid out counts for, so the list scrolls as
/// far as its rows are likely to reach before they are measured.
pub(super) const ROW_HINT: f32 = 60.;

pub(super) struct SidebarView {
    shell: WeakEntity<Shell>,
    scope: EntityId,
    /// The inputs it was last notified or drawn for.
    inputs: Option<Rc<SidebarInputs>>,
    /// Whether `inputs` was just handed in for the current frame by
    /// `changed` and can be reused directly in `render`.
    inputs_fresh: bool,
    /// The layout-affecting inputs its rows were last measured for.
    measured: Option<SidebarLayoutInputs>,
    /// The uniform item height hint last applied to `list`.
    row_hint: Option<gpui::Pixels>,
    /// The theme colour revision it was last drawn for.
    color_revision: crate::style::ColorRevision,
    list: ListState,
    /// The list's rubber band at its ends.
    bounce: Rc<RefCell<Bounce>>,
    /// Ends the hover cards, as the list scrolls.
    dismiss_cards: Rc<dyn Fn(&mut App)>,
    listed: Option<Listed>,
    handover: Option<Rc<Handover>>,
    /// What else moves among its rows.
    motion: sidebar::motion::Motion,
    /// The row under the pointer, as rows come above it.
    still: sidebar::still::Still,
    /// The redraw due when a time it shows next reads differently, and
    /// when that is. One for the whole sidebar, however many clocks tick.
    wake: Option<(i64, Task<()>)>,
    /// The line or project heading to scroll into view once drawn.
    reveal: Option<Revealing>,
    /// The last press of the pointer was on a button that takes its row
    /// away.
    took_row: Rc<Cell<bool>>,
    _observe: [Subscription; 4],
}

struct Revealing {
    line: sidebar::Reveal,
    /// The list row that holds it.
    item: usize,
    /// The list row that holds the heading shown with it.
    heading_item: Option<usize>,
    /// How many times the list scrolled to the row as the line wasn't
    /// drawn: rows not yet measured are where their height is guessed,
    /// so the row can be elsewhere once they are.
    tries: u8,
    /// Until when it waits for the list to show its target, as the
    /// selection that lists it may still be on its way; without, a
    /// target not listed ends it.
    waits: Option<std::time::Instant>,
}

/// How long a reveal waits for its target to be listed.
const REVEAL_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How many times a reveal scrolls to a row before giving up on it.
const REVEAL_TRIES: u8 = 4;

/// Where a list that showed `old` from `top` shows `now` from, for what is
/// under the eye to stay there: the row at its top, else the nearest one,
/// under it first. Not one that moved among the others, as the card of a
/// session that wakes does: it would take the list along.
pub(super) fn carried<K: PartialEq>(
    old: &[K],
    now: &[K],
    top: gpui::ListOffset,
) -> Option<gpui::ListOffset> {
    let stayed = stayed(old, now);
    let under = stayed.partition_point(|(was, _)| *was < top.item_ix);
    let &(was, item_ix) = (stayed.get(under)).or_else(|| stayed[..under].last())?;
    let offset_in_item = match was == top.item_ix {
        true => top.offset_in_item,
        false => px(0.),
    };
    Some(gpui::ListOffset {
        item_ix,
        offset_in_item,
    })
}

/// The most rows of `old` that are in `now` in the same order, by their
/// places in both: those besides moved, came or went.
fn stayed<K: PartialEq>(old: &[K], now: &[K]) -> Vec<(usize, usize)> {
    let kept: Vec<(usize, usize)> = (old.iter().enumerate())
        .filter_map(|(was, key)| Some((was, now.iter().position(|k| k == key)?)))
        .collect();
    // The longest run of rising places: `ends[n]` ends the one of `n + 1`
    // rows that ends the earliest, and `before` leads back through it.
    let mut ends: Vec<usize> = Vec::new();
    let mut before = Vec::with_capacity(kept.len());
    for (k, (_, is)) in kept.iter().enumerate() {
        let n = ends.partition_point(|&e| kept[e].1 < *is);
        before.push(n.checked_sub(1).map(|n| ends[n]));
        match ends.get_mut(n) {
            Some(end) => *end = k,
            None => ends.push(k),
        }
    }
    let mut run: Vec<_> = std::iter::successors(ends.last().copied(), |&k| before[k])
        .map(|k| kept[k])
        .collect();
    run.reverse();
    run
}

impl SidebarView {
    pub fn new(
        shell: &Entity<Shell>,
        peek: &Entity<HoverPeek>,
        worktree: WeakEntity<WorktreeHover>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = [
            cx.observe(shell, |this: &mut Self, shell, cx| {
                let inputs = Rc::new(shell.read(cx).sidebar_inputs(cx));
                if this.inputs.as_ref() != Some(&inputs) {
                    this.inputs = Some(inputs);
                    this.inputs_fresh = false;
                    cx.notify();
                }
            }),
            cx.observe(peek, |this: &mut Self, _, cx| {
                this.inputs_fresh = false;
                cx.notify();
            }),
            // Its times went stale while the clock skipped it.
            cx.observe_window_visibility(window, |_, _, window, cx| {
                if crate::dev_control::shown(window) {
                    cx.notify();
                }
            }),
            cx.observe_global::<chasm_ui::theme::Theme>(|this: &mut Self, cx| {
                if this.color_revision.changed(cx) {
                    cx.notify();
                }
            }),
        ];
        cx.on_release(|this: &mut Self, cx| forget_spin_scope(this.scope, cx))
            .detach();
        let list = ListState::new(0, ListAlignment::Top, px(OVERDRAW));
        let hover = peek.downgrade();
        let still = sidebar::still::Still::default();
        // Its cards go as the list scrolls, which then stays there.
        let scrolled = still.clone();
        let dismiss_cards: Rc<dyn Fn(&mut App)> = Rc::new(move |cx| {
            scrolled.scrolled();
            let _ = hover.update(cx, |peek, cx| peek.dismiss(false, cx));
            let _ = worktree.update(cx, |h, cx| h.dismiss(false, cx));
        });
        let dismiss = dismiss_cards.clone();
        list.set_scroll_handler(move |_, _, cx| dismiss(cx));
        Self {
            shell: shell.downgrade(),
            scope: cx.entity_id(),
            inputs: None,
            inputs_fresh: false,
            measured: None,
            row_hint: None,
            color_revision: crate::style::ColorRevision::current(cx),
            list,
            bounce: Rc::default(),
            dismiss_cards,
            listed: None,
            handover: None,
            motion: Default::default(),
            still,
            wake: None,
            reveal: None,
            took_row: Rc::default(),
            _observe: observe,
        }
    }

    /// Scrolls, once drawn again, just far enough to show the line that
    /// shows `selection`. Only this moves the list for a selection: what
    /// else changes keeps the row at its top.
    pub fn reveal(&mut self, selection: Selection, cx: &mut Context<Self>) {
        self.reveal = Some(Revealing {
            line: sidebar::Reveal::new(selection),
            item: 0,
            heading_item: None,
            tries: 0,
            waits: None,
        });
        cx.notify();
    }

    /// Scrolls, once drawn again, just far enough to show `project`'s heading.
    pub fn reveal_project(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        self.reveal = Some(Revealing {
            line: sidebar::Reveal::project(project),
            item: 0,
            heading_item: None,
            tries: 0,
            waits: None,
        });
        cx.notify();
    }

    /// Scrolls, once drawn again, just far enough to show `line`, with its
    /// project's heading when both fit; waits a moment for the list to
    /// show it, as when what was just selected is yet to be listed.
    pub fn reveal_awaited(&mut self, line: sidebar::Reveal, cx: &mut Context<Self>) {
        self.reveal = Some(Revealing {
            line,
            item: 0,
            heading_item: None,
            tries: 0,
            waits: Some(std::time::Instant::now() + REVEAL_WAIT),
        });
        cx.notify();
    }

    /// Whether rows are on their way in or out.
    #[cfg(test)]
    pub fn moving(&self) -> bool {
        self.handover.is_some()
    }

    /// Whether `self.reveal` is already targeting `project`.
    pub fn revealing_project(&self, project: &ProjectId) -> bool {
        self.reveal.as_ref().is_some_and(
            |r| matches!(&r.line.target, sidebar::RevealTarget::Project(p) if p == project),
        )
    }

    /// Scrolls to the line or heading being revealed, as drawn: by as little
    /// as shows it; or, when the list didn't draw it, to its row first, and
    /// to the line once that is drawn.
    ///
    /// For a project heading reveal, confirms the heading's painted bounds sit
    /// inside the viewport before notifying the shell so an inline rename
    /// editor is never focused while the heading is still offscreen or in
    /// measurement-only overdraw.
    fn scroll_to_revealed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reveal) = self.reveal.take() else {
            return;
        };
        self.still.scrolled();
        // While rows make room it moves with them, so it is followed, and
        // is settled once they are done.
        if self.handover.as_ref().is_some_and(|h| !h.launch) {
            let view = self.list.viewport_bounds();
            match reveal.line.span(view.size.height) {
                Some(line) => {
                    self.list.scroll_by(sidebar::reveal_distance(line, view));
                }
                None => self.list.scroll_to_reveal_item(reveal.item),
            }
            self.reveal = Some(reveal);
            return;
        }
        let target_project = match &reveal.line.target {
            sidebar::RevealTarget::Project(id) => Some(id.clone()),
            _ => None,
        };
        // Scrolled to, it is drawn again to show the heading too, which
        // may only now be drawn.
        let settles = target_project.is_some() || reveal.line.heading.is_some();
        let view = self.list.viewport_bounds();
        let heading_drawn = (reveal.line.heading.as_ref()).is_none_or(|(_, p)| p.get().is_some());
        match reveal.line.span(view.size.height) {
            // Its heading, above it, isn't drawn to measure: to it first.
            Some(_) if !heading_drawn && reveal.tries < REVEAL_TRIES => {
                if let Some(item) = reveal.heading_item {
                    self.list.scroll_to_reveal_item(item);
                }
                self.reveal = Some(Revealing {
                    tries: reveal.tries + 1,
                    ..reveal
                });
                cx.defer_in(window, |_, _, cx| cx.notify());
            }
            Some(line) => {
                let distance = sidebar::reveal_distance(line, view);
                if distance != px(0.) {
                    self.list.scroll_by(distance);
                    if settles && reveal.tries < REVEAL_TRIES {
                        self.reveal = Some(Revealing {
                            tries: reveal.tries + 1,
                            ..reveal
                        });
                        cx.defer_in(window, |_, _, cx| cx.notify());
                    } else if let Some(project) = target_project {
                        let shell = self.shell.clone();
                        cx.defer_in(window, move |_, _, cx| {
                            let _ = shell.update(cx, |shell, _| {
                                shell.project_rename_reveal_failed(&project)
                            });
                        });
                    } else {
                        cx.on_next_frame(window, |_, _, cx| cx.notify());
                    }
                } else if let Some(project) = target_project {
                    let shell = self.shell.clone();
                    cx.defer_in(window, move |_, _, cx| {
                        let _ = shell
                            .update(cx, |shell, cx| shell.project_rename_revealed(project, cx));
                    });
                }
            }
            None if reveal.tries < REVEAL_TRIES => {
                self.list.scroll_to_reveal_item(reveal.item);
                let defer = settles;
                self.reveal = Some(Revealing {
                    tries: reveal.tries + 1,
                    ..reveal
                });
                if defer {
                    cx.defer_in(window, |_, _, cx| cx.notify());
                } else {
                    cx.on_next_frame(window, |_, _, cx| cx.notify());
                }
            }
            None => {
                if let Some(project) = target_project {
                    let shell = self.shell.clone();
                    cx.defer_in(window, move |_, _, cx| {
                        let _ = shell
                            .update(cx, |shell, _| shell.project_rename_reveal_failed(&project));
                    });
                }
            }
        }
    }

    /// Takes `inputs` as drawn, and answers whether they or the active colour
    /// scheme differ from what it was last notified or drawn for. A sidebar
    /// not drawn yet has no cached drawing for them to differ from.
    pub fn changed(&mut self, inputs: Rc<SidebarInputs>, cx: &App) -> bool {
        let colors_changed = self.color_revision.changed(cx);
        let inputs_changed = self.inputs.as_ref().is_some_and(|last| *last != inputs);
        self.inputs = Some(inputs);
        self.inputs_fresh = true;
        colors_changed || inputs_changed
    }

    /// How a cached sidebar is laid out: it isn't measured from its rows.
    pub fn style(width: f32) -> StyleRefinement {
        let mut frame = div().w(crate::style::r(width)).h(relative(1.)).flex_none();
        frame.style().clone()
    }

    /// Whether what `key` lists waits for the rows still on their way to
    /// other places, so that none turns around midway. What the user does
    /// shows at once.
    fn waits(&self, key: &ListKey) -> bool {
        let of = |k: &ListKey| {
            let (_, folds, worktree, _, order, snoozed, _, compact, automation) = k.clone();
            (folds, worktree, order, snoozed, compact, automation)
        };
        self.reveal.is_none()
            && self.motion.glides()
            && (self.listed.as_ref()).is_some_and(|l| of(&l.key) == of(key))
    }

    /// Finds what the sidebar lists for `key` again, and tells the list
    /// which of its rows changed: those kept keep their place under a
    /// still scroll, and are measured again.
    fn relist(&mut self, key: ListKey, shell: &Shell, window: &Window, cx: &App) {
        #[cfg(test)]
        tests::LISTINGS.with(|n| n.set(n.get() + 1));
        let now = build_listed(key, shell, cx).under_automations();
        let (key, keys) = (&now.key, &*now.keys);
        let old = self.listed.as_ref().map_or(&[][..], |l| &l.keys[..]);
        let head = old.iter().zip(keys).take_while(|(a, b)| a == b).count();
        let (old_rest, new_rest) = (&old[head..], &keys[head..]);
        let tail = (old_rest.iter().rev())
            .zip(new_rest.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let far = self.far(&now, cx);
        self.handover = (self.listed.as_ref())
            .filter(|_| !cx.reduce_motion())
            .and_then(|l| {
                let launch = l.ghost && !now.ghost;
                let was = sidebar::LineId::all(l.listing.borrow_dependent(), l.model());
                let is = sidebar::LineId::all(now.listing.borrow_dependent(), now.model());
                let kept = l.keys == now.keys;
                let same = kept && was == is && l.key.1 == now.key.1;
                let refocus = l.key.1.focused != now.key.1.focused;
                if !launch && (same || !eases() || !l.carries_on(&now)) {
                    // What is still under way carries on, by the places
                    // of its rows.
                    return self.handover.clone().filter(|_| kept && !now.ghost);
                }
                let below = self.list.viewport_bounds().bottom();
                Some(Rc::new(Handover {
                    launch,
                    refocus,
                    far: !far.is_empty(),
                    at: std::time::Instant::now(),
                    before: l.listing.clone(),
                    was,
                    is,
                    new: (keys.iter().enumerate())
                        .filter(|(_, key)| !l.keys.contains(key))
                        .map(|(ix, _)| ix)
                        .take(if launch { usize::MAX } else { EASED })
                        .chain(
                            (keys.iter().enumerate())
                                .filter(|(_, key)| far.contains(key))
                                .map(|(ix, _)| ix)
                                .take(EASED),
                        )
                        .collect(),
                    gone: (l.keys.iter().zip(l.items.iter()).enumerate())
                        .filter(|(_, (key, _))| !keys.contains(key) || far.contains(key))
                        .filter_map(|(ix, (_, item))| {
                            let bounds = self.list.bounds_for_item(ix)?;
                            if !launch && bounds.top() >= below {
                                return None;
                            }
                            let height = bounds.size.height;
                            // Before the first row that stayed after it.
                            let next = (l.keys[ix + 1..].iter())
                                .filter(|key| !far.contains(key))
                                .find_map(|key| keys.iter().position(|k| k == key))
                                .unwrap_or(keys.len());
                            Some((next, *item, height))
                        })
                        .collect(),
                }))
            });
        // The row at the top stays there, unless the list is at its top
        // or focus mode came or went, which starts it at its top.
        let refocused = (self.listed.as_ref()).is_some_and(|l| l.key.1.focused != key.1.focused);
        if eases() && !cx.reduce_motion() {
            match refocused {
                true => self.glide_to_focus(&now, window),
                false => self.glide(&now, &far, window),
            }
        }
        let top = self.list.logical_scroll_top();
        let at_top = top.item_ix == 0 && top.offset_in_item <= px(0.);
        let held = |key: &ListKey| key.4.held.is_some();
        let left = self.listed.as_ref().is_some_and(|l| held(&l.key)) && !held(key);
        let eased = eases() && !cx.reduce_motion();
        let back = left && self.still.release(&self.list, eased);
        if refocused {
            self.still.scrolled();
        } else if held(key) && (self.listed.as_ref()).is_some_and(|l| l.lists_other(&now)) {
            match self.under_pointer((keys, &now.items), window) {
                Some((ix, y)) => self.still.hold(ix, y, at_top),
                None => self.still.drop_row(),
            }
        }
        let restart = refocused || at_top || (back && !eased);
        let kept = (!restart).then(|| carried(old, keys, top)).flatten();
        self.list
            .splice(head..old.len() - tail, keys.len() - head - tail);
        if let Some(kept) = kept {
            self.list.scroll_to(kept);
        } else if restart {
            self.list.scroll_to(gpui::ListOffset::default());
        }
        let hint = px(ROW_HINT) * chasm_ui::theme::zoom(cx);
        if self.row_hint != Some(hint) {
            self.list = self.list.clone().with_uniform_item_height(hint);
            self.row_hint = Some(hint);
        }
        self.measured = None;
        self.listed = Some(now);
    }

    /// Where the top of row `ix` is in the window, if the list drew it: its
    /// own word leaves out the padding over the rows.
    fn top_of(&self, ix: usize, window: &Window) -> Option<gpui::Pixels> {
        let padding = sidebar::LIST_TOP.to_pixels(window.rem_size());
        Some(self.list.bounds_for_item(ix)?.top() + padding)
    }

    /// The place in `keys` of the row under the pointer, and how far its top
    /// is to be from the list's for what it shows to stay where it is.
    fn under_pointer(
        &self,
        (keys, items): (&[ItemKey], &[Item]),
        window: &Window,
    ) -> Option<(usize, gpui::Pixels)> {
        let (at, view) = (window.mouse_position(), self.list.viewport_bounds());
        let listed = self.listed.as_ref()?;
        let old = &listed.keys;
        let (was, key, bounds) = (old.iter().enumerate())
            .skip(self.list.logical_scroll_top().item_ix)
            .map_while(|(ix, key)| Some((ix, key, self.list.bounds_for_item(ix)?)))
            .find(|(.., bounds)| bounds.top() <= at.y && at.y < bounds.bottom())
            .filter(|_| view.contains(&at))?;
        let ix = keys.iter().position(|k| k == key)?;
        let margin = first_margin(&listed.items, old, key) - first_margin(items, keys, key);
        let margin = crate::style::r(margin).to_pixels(window.rem_size());
        // One kept already stays there, whatever still leaves over it.
        let top = self.still.top_of(was);
        let top = top.unwrap_or_else(|| bounds.top() - view.top());
        Some((ix, top + margin))
    }

    /// The rows in view that move past more than [`GLIDES_PAST`] others in
    /// `now`.
    fn far(&self, now: &Listed, cx: &App) -> HashSet<ItemKey> {
        let Some(old) = (self.listed.as_ref()).filter(|l| {
            let refocused = l.key.1.focused != now.key.1.focused;
            eases() && !cx.reduce_motion() && !refocused
        }) else {
            return HashSet::new();
        };
        if old.keys == now.keys || !old.carries_on(now) {
            return HashSet::new();
        }
        let kept = stayed(&old.keys, &now.keys);
        (now.keys.iter().enumerate())
            .filter_map(|(is, key)| Some((old.keys.iter().position(|k| k == key)?, is, key)))
            .filter(|(was, is, _)| was.abs_diff(*is) > GLIDES_PAST && !kept.contains(&(*was, *is)))
            .filter(|(was, ..)| self.list.bounds_for_item(*was).is_some())
            .map(|(.., key)| key.clone())
            .collect()
    }

    /// Sets the rows that focus mode keeps gliding from where they are drawn,
    /// when the rows that fold around them don't take them all the way: the
    /// list starts at its top again, and only so many rows make their room.
    fn glide_to_focus(&self, now: &Listed, window: &Window) {
        let Some(old) = &self.listed else { return };
        if !old.carries_on(now) {
            return;
        }
        let top = self.list.logical_scroll_top();
        let first = now.keys.iter().position(|k| old.keys.contains(k));
        let folds_there = top.item_ix == 0 && top.offset_in_item <= px(0.);
        if folds_there && first.is_none_or(|first| first <= EASED) {
            return;
        }
        let rows = (old.keys.iter().enumerate())
            .filter(|(_, key)| now.keys.contains(key))
            .filter_map(|(was, key)| {
                let at = self.top_of(was, window)? + self.motion.off(key);
                Some((key.clone(), at, true))
            })
            .collect();
        self.motion.glide(rows, Vec::new());
    }

    /// Sets the rows and lines that change places in `now` gliding there
    /// from where they are drawn.
    fn glide(&self, now: &Listed, far: &HashSet<ItemKey>, window: &Window) {
        let Some(old) = &self.listed else { return };
        if !old.carries_on(now) {
            return;
        }
        let view = self.list.viewport_bounds();
        let first = self.list.logical_scroll_top().item_ix;
        let both = now.keys.iter().filter(|k| old.keys.contains(k)).count();
        let kept = stayed(&old.keys, &now.keys);
        let mut rows = Vec::new();
        if kept.len() < both {
            for (is, key) in now.keys.iter().enumerate() {
                let Some(was) = old.keys.iter().position(|k| k == key) else {
                    continue;
                };
                if far.contains(key) {
                    continue;
                }
                // One that wasn't laid out comes from past the edge it was
                // beyond.
                let from = match self.top_of(was, window) {
                    // What it shows is under another margin now.
                    Some(top) => {
                        let margin = first_margin(&old.items, &old.keys, key)
                            - first_margin(&now.items, &now.keys, key);
                        let margin = crate::style::r(margin).to_pixels(window.rem_size());
                        top + margin + self.motion.off(key)
                    }
                    None if was < first => view.top() - px(ROW_HINT),
                    None => view.bottom(),
                };
                let lifted = !kept.contains(&(was, is));
                rows.push((key.clone(), from, lifted));
            }
        }
        let cards = |l: &Listed| -> Vec<(WorktreeRef, Vec<sidebar::LineId>)> {
            (l.listing.borrow_dependent().projects.iter())
                .flat_map(|p| &p.cards)
                .map(|c| {
                    let lines = c.lines.iter().map(sidebar::LineId::of).collect();
                    (c.worktree.clone(), lines)
                })
                .collect()
        };
        let before: HashMap<_, _> = cards(old).into_iter().collect();
        let mut lines = Vec::new();
        for (worktree, is) in cards(now) {
            let Some(was) = before.get(&worktree) else {
                continue;
            };
            let both = is.iter().filter(|l| was.contains(l)).count();
            let kept = stayed(was, &is);
            if kept.len() == both {
                continue;
            }
            lines.extend(is.iter().enumerate().filter_map(|(at, line)| {
                let lifted = !kept.iter().any(|(_, k)| *k == at);
                Some((*line, self.motion.line_at(line)?, lifted))
            }));
        }
        if !rows.is_empty() || !lines.is_empty() {
            self.motion.glide(rows, lines);
        }
    }
}

/// The margin over the row of `key` in `items`, which are those of `keys`.
fn first_margin(items: &[Item], keys: &[ItemKey], key: &ItemKey) -> f32 {
    let item = keys
        .iter()
        .position(|k| k == key)
        .and_then(|ix| items.get(ix));
    match item {
        Some(Item::Body { edge, .. }) if edge.first => sidebar::FIRST_MARGIN,
        _ => 0.,
    }
}

impl Shell {
    /// Scrolls the sidebar just far enough to show the line of
    /// `selection`, as a keyboard step to it does.
    pub(super) fn reveal_line(&self, selection: Selection, cx: &mut Context<Self>) {
        if let Some((sidebar, _)) = &self.sidebar {
            sidebar.update(cx, |sidebar, cx| sidebar.reveal(selection, cx));
        }
    }

    /// Scrolls the sidebar just far enough to show `project`'s heading.
    pub(super) fn reveal_project(&self, project: ProjectId, cx: &mut Context<Self>) {
        if let Some((sidebar, _)) = &self.sidebar {
            sidebar.update(cx, |sidebar, cx| sidebar.reveal_project(project, cx));
        }
    }

    /// Scrolls the sidebar just far enough to show `line` with its
    /// project's heading, once listed. A hidden sidebar isn't scrolled: it
    /// shows wherever it was.
    pub(super) fn reveal_in_project(&self, line: sidebar::Reveal, cx: &mut Context<Self>) {
        if let Some((sidebar, _)) = &self.sidebar
            && !self.sidebar_hidden
        {
            sidebar.update(cx, |sidebar, cx| sidebar.reveal_awaited(line, cx));
        }
    }

    /// Starts revealing `project`'s heading if the sidebar isn't already doing so.
    pub(super) fn ensure_reveal_project(&self, project: ProjectId, cx: &mut Context<Self>) {
        if let Some((sidebar, _)) = &self.sidebar
            && !sidebar.read(cx).revealing_project(&project)
        {
            sidebar.update(cx, |sidebar, cx| sidebar.reveal_project(project, cx));
        }
    }

    /// The sidebar's projects, cards and lines as the window shows them.
    pub(super) fn focus_model<'a>(&'a self, cx: &'a App) -> FocusModel<'a> {
        let busy = self.busy_worktrees(cx);
        let view = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => Some(self.ops.picked_view(view)),
            _ => None,
        };
        let view = view.as_deref();
        let places = PlacesByHost::of(self.host.id(), cx);
        let shown = Presentation {
            folds: Some(&self.folds),
            selected: self.shown_worktree(),
            automation: self.automation_project(),
            showing: self.selected(),
            strays: &self.stray_shape.0,
            busy: &busy.all,
            ending: &busy.ending,
            removed: &self.stray_shape.1,
            order: view.map_or(&[], |v| &v.sidebar_projects),
            worktrees: None,
            sorting: match self.sidebar_order().sort {
                SidebarSort::Manual => Sorting::Manual,
                SidebarSort::Activity => Sorting::Activity(self.sort_held.as_deref()),
            },
            places: Some(&places),
            gone: Some(&self.gone),
        };
        FocusModel::build(&self.model, view, shown)
    }

    /// Takes in how active the sidebar's cards are now, by which they keep
    /// their places as lines leave them.
    pub(super) fn note_places(&mut self, cx: &mut Context<Self>) {
        if !self.loaded {
            return;
        }
        if let Some(held) = &self.sort_held {
            let mut noted = Held::clone(held);
            if noted.note(&self.focus_model(cx)) {
                self.sort_held = Some(Rc::new(noted));
            }
        }
        let host = self.host.id();
        let before = PlacesByHost::of(host, cx);
        let busy = self.busy_worktrees(cx);
        let mut places = Places::clone(&before);
        let view = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => Some(view),
            _ => None,
        };
        places.note(&FocusModel::build(
            &self.model,
            view,
            Presentation {
                strays: &self.stray_shape.0,
                busy: &busy.all,
                ending: &busy.ending,
                order: view.map_or(&[], |v| &v.sidebar_projects),
                places: Some(&before),
                gone: Some(&self.gone),
                ..Presentation::default()
            },
        ));
        if places != *before {
            let all = cx.default_global::<PlacesByHost>();
            all.0.insert(host.clone(), Rc::new(places));
        }
    }

    /// How the sidebar is ordered now.
    pub(super) fn sidebar_order(&self) -> SidebarOrder {
        let sort = sidebar::SortChoice::effective(self.sort_choice, self.sidebar_sort_config);
        SidebarOrder {
            sort,
            held: self
                .sort_held
                .clone()
                .filter(|_| sort == SidebarSort::Activity),
        }
    }

    /// Orders the sidebar `sort`, as its sort button chose: over the
    /// config until that changes, or as the config says.
    pub(super) fn set_sidebar_sort(&mut self, sort: SidebarSort, cx: &mut Context<Self>) {
        let over = self.sidebar_sort_config;
        self.sort_choice = (sort != over).then_some(sidebar::SortChoice { sort, over });
        self.sort_held = None;
        self.display_dirty = true;
        self.save_display_state(cx);
        cx.notify();
    }

    /// Holds the sidebar's order while the pointer is over its rows, so
    /// they don't move under it, or lets it go.
    pub(super) fn hold_sidebar_order(&mut self, hold: bool, cx: &mut Context<Self>) {
        if hold == self.sort_held.is_some() {
            return;
        }
        self.sort_held = match hold {
            true if self.sidebar_order().sort == SidebarSort::Activity => {
                Some(Rc::new(self.focus_model(cx).held()))
            }
            _ => None,
        };
        cx.notify();
    }

    /// The sidebar's projects as they would be listed out of focus mode
    /// and unfolded: every live or kept one, for what acts on a project
    /// whatever the sidebar shows.
    pub(super) fn all_projects<'a>(&'a self, cx: &'a App) -> FocusModel<'a> {
        let view = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => Some(view),
            _ => None,
        };
        let shown = Presentation {
            strays: &self.stray_shape.0,
            removed: &self.stray_shape.1,
            order: view.map_or(&[], |v| &v.sidebar_projects),
            worktrees: Some(&self.folds.worktrees),
            ..Presentation::default()
        };
        FocusModel::build(&self.model, view, shown)
    }

    /// The worktree whose cards show as selected.
    pub(super) fn shown_worktree(&self) -> Option<&WorktreeRef> {
        self.worktree.as_ref().filter(|_| self.loose.is_none())
    }

    /// The project in view: the shown worktree's, or that of the automation
    /// whose page shows.
    pub(super) fn project_in_view(&self) -> Option<&ProjectId> {
        (self.shown_worktree().map(|w| &w.project)).or_else(|| self.automation_project())
    }

    /// The project of the automation whose page is in view.
    pub(super) fn automation_project(&self) -> Option<&ProjectId> {
        let page = self
            .loose
            .filter(|s| matches!(s, Selection::Automation { .. }))?;
        self.model.project_of(page)
    }

    /// [`Self::shown_worktree`], or the afterimage's until it has one.
    fn drawn_worktree(&self) -> Option<&WorktreeRef> {
        match self.ghost() {
            Some(ghost) => ghost.worktree.as_ref(),
            None => self.staged_worktree().or(self.shown_worktree()),
        }
    }

    /// Whether the sidebar lists `session` with a line that can show a
    /// hover card. What it lists is found again only when it changes, not
    /// on each frame a pointer rests on a line.
    pub(super) fn peekable(&mut self, session: SessionId, cx: &App) -> bool {
        let key = self.list_key(cx);
        if self.peekable.key.as_ref() != Some(&key) {
            let focus = self.focus_model(cx);
            let sessions = peek::listed(&focus)
                .filter(|(_, row)| peek::eligible(Some(row), false))
                .map(|(id, _)| id)
                .collect();
            let nested = (focus.projects.iter())
                .flat_map(|p| &p.cards)
                .flat_map(|c| &c.workers)
                .flat_map(|w| &w.rows)
                .filter(|r| r.own_worktree)
                .filter_map(|r| r.line.agent().map(|a| a.id))
                .chain(
                    (focus.projects.iter())
                        .flat_map(|p| &p.cards)
                        .filter(|_| self.compact_worktrees)
                        .filter_map(|c| c.sole_agent().map(|a| a.id)),
                )
                .collect();
            self.peekable = Peekable {
                key: Some(key),
                sessions,
                nested,
            };
        }
        self.peekable.sessions.contains(&session)
    }

    /// Whether the sidebar's row of `session` stands for its worktree too,
    /// as a nested worker's and a compact worktree's do, as of the last [`Self::peekable`].
    pub(super) fn nested(&self, session: SessionId) -> bool {
        self.peekable.nested.contains(&session)
    }

    /// The worktrees whose lines tell of a setup, merge or removal, in
    /// order.
    fn busy_worktrees(&self, cx: &App) -> Busy {
        let sorted = |mut of: Vec<WorktreeRef>| {
            of.sort_unstable_by(|a, b| (&a.project, &a.path).cmp(&(&b.project, &b.path)));
            of
        };
        let ops = self.worktree_ops(cx);
        let ending = ops.iter().filter(|(_, op)| op.ends());
        Busy {
            ending: sorted(ending.map(|(w, _)| w.clone()).collect()),
            all: sorted(ops.into_keys().collect()),
        }
    }

    /// What the sidebar's listing is found from, as it is now.
    pub(super) fn list_key(&self, cx: &App) -> ListKey {
        (
            self.sidebar_rev,
            self.ghost().map_or(&self.folds, |g| &g.folds).clone(),
            self.drawn_worktree().cloned(),
            self.stray_shape.clone(),
            self.sidebar_order(),
            self.snoozed_showing(),
            self.busy_worktrees(cx),
            self.compact_worktrees,
            self.automation_project().cloned(),
        )
    }

    /// The session in view if it is snoozed, which the sidebar shows
    /// under the Snoozed group's heading even while the group is closed.
    fn snoozed_showing(&self) -> Option<SessionId> {
        match self.selected()? {
            Selection::Agent(id) => self.model.agent(id).filter(|a| a.snoozed()).map(|a| a.id),
            Selection::Terminal(_) | Selection::Automation { .. } => None,
        }
    }

    /// The shells' marks other than none, in order.
    pub(super) fn marks(&self) -> Vec<(TerminalId, Mark)> {
        let mut marks: Vec<_> = (self.seen.iter())
            .map(|(&id, seen)| (id, seen.mark))
            .filter(|&(_, mark)| mark != Mark::None)
            .collect();
        marks.sort_unstable();
        marks
    }

    pub(super) fn sidebar_inputs(&self, cx: &App) -> SidebarInputs {
        #[cfg(test)]
        tests::INPUT_BUILDS.with(|n| n.set(n.get() + 1));
        let marks = self.marks();
        let peek = self.peek.read(cx).shown().map(|(session, _)| session);
        // The shell draws a nested worker's card, numbers and all.
        let peek_memory = peek.filter(|s| !self.nested(*s)).and_then(|session| {
            let jobs = crate::resources::Latest::get_for(self.host.id(), cx)?;
            let total = crate::resources::of_agent(&jobs, session)
                .map(|job| job.footprint)
                .reduce(|a, b| a + b)?;
            Some(crate::fmt::bytes(total))
        });
        SidebarInputs {
            rev: self.sidebar_rev,
            folds: self.ghost().map_or(&self.folds, |g| &g.folds).clone(),
            loaded: (self.loaded && !self.rows_wait()) || self.ghost().is_some(),
            selected: self
                .ghost()
                .map_or_else(|| self.drawn_selection(), |g| g.selected),
            shown: self.drawn_chats(),
            unsaved: self.unsaved_keys(cx),
            chosen: self.chosen.ids().to_vec(),
            chosen_worktrees: self.chosen_worktrees.ids().to_vec(),
            worktree: self.drawn_worktree().cloned(),
            can_act: self.hub.read(cx).state().can_act(),
            as_of: self.hub.read(cx).as_of(),
            connected: self.hub.read(cx).state().connected(),
            lists_current: self.lists_current(cx),
            marks,
            actions: self.actions_shown.sidebar.clone(),
            peek,
            covered: self.sidebar_covered(),
            controls: self.controls,
            text_size: self.text_size,
            width: self.sidebar_width,
            chips: self.chips.clone(),
            ports: self.ports.clone(),
            server: self.server_ports(cx),
            strays: self.strays.clone(),
            peek_memory,
            profile: self.profile_button(),
            drop: self.project_drop.clone(),
            worktree_drop: self.worktree_drop.clone(),
            tab_drop: self.tab_drop.clone(),
            ops: self.worktree_ops(cx),
            landed: sidebar::merge::landed(&self.model, self.host.id()),
            devices: self.device_marks(cx),
            still: cx.reduce_motion(),
            order: self.sidebar_order(),
            icons: self.project_icons.shown(),
            hide_chevrons: self.hide_project_chevrons,
            compact: self.compact_worktrees,
            renaming: self
                .renaming
                .as_ref()
                .and_then(|r| r.project().map(|id| (id.clone(), r.editor.clone()))),
            github_open: self.github.as_ref().map(|o| o.project().clone()),
            ghost: self.ghost().is_some(),
        }
    }

    /// The sidebar as a child of the window, drawn again only when it was
    /// notified or this render changed what it shows; and the layer that
    /// turns its spinners, to paint over it, with the scope it paints them
    /// in.
    pub(super) fn sidebar_child(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Entity<Spinners>, gpui::EntityId) {
        let (sidebar, spinners) = match &self.sidebar {
            Some(both) => both.clone(),
            None => {
                let (shell, peek) = (cx.entity(), self.peek.clone());
                let worktree = self.worktree_hover.downgrade();
                let sidebar = cx.new(|cx| SidebarView::new(&shell, &peek, worktree, window, cx));
                // The pane's spinners turn in the same layer.
                let scopes = vec![sidebar.entity_id(), cx.entity_id()];
                let spinners = cx.new(|_| Spinners::new(scopes));
                self.sidebar = Some((sidebar.clone(), spinners.clone()));
                (sidebar, spinners)
            }
        };
        let scope = sidebar.entity_id();
        // A drag let go anywhere takes its indicator with it.
        if !cx.has_active_drag() {
            self.project_drop = None;
            self.worktree_drop = None;
            self.tab_drop = None;
        }
        let inputs = Rc::new(self.sidebar_inputs(cx));
        let width = inputs.width;
        // Its own hover card must be laid out for a page that comes under
        // it to keep clear of it: see `chasm_ui::float`.
        let floats = inputs.peek.is_some() && self.browser_shown_for(cx).is_some();
        let changed = sidebar.update(cx, |sidebar, cx| sidebar.changed(inputs, cx));
        let element = if changed || floats {
            sidebar.into_any_element()
        } else {
            chasm_ui::float::cached(sidebar, SidebarView::style(width), window, cx)
        };
        (element, spinners, scope)
    }
}

impl Render for SidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell) = self.shell.upgrade() else {
            return div().into_any_element();
        };
        let shell = shell.read(cx);
        let inputs = if self.inputs_fresh {
            self.inputs_fresh = false;
            self.inputs
                .clone()
                .unwrap_or_else(|| Rc::new(shell.sidebar_inputs(cx)))
        } else {
            let inputs = Rc::new(shell.sidebar_inputs(cx));
            self.inputs = Some(inputs.clone());
            inputs
        };
        let key = shell.list_key(cx);
        let relists = self.listed.as_ref().is_none_or(|l| l.key != key);
        let waits = relists && self.waits(&key);
        if relists && !waits {
            // A snoozed session coming into view shows its row under the
            // closed group's heading, at the list's end: scroll to it. One
            // snoozed while in view leaves the list where the user has it.
            let was = self.listed.as_ref().and_then(|l| l.key.5);
            let snoozed_now = |id: SessionId| {
                (self.listed.as_ref())
                    .and_then(|l| l.model().agent(id))
                    .is_some_and(|a| !a.snoozed())
            };
            if let Some(id) = key.5.filter(|id| was != Some(*id) && !key.1.snoozed_open)
                && !snoozed_now(id)
                && self.reveal.is_none()
            {
                self.reveal = Some(Revealing {
                    line: sidebar::Reveal::new(Selection::Agent(id)),
                    item: 0,
                    heading_item: None,
                    tries: 0,
                    waits: None,
                });
            }
            self.relist(key, shell, window, cx);
            // The row under the pointer may be another now.
            chasm_ui::fade::Hover::settle(window);
        }
        let Some(listed) = &self.listed else {
            return div().into_any_element();
        };
        // Rows shrink away and others make their room.
        self.handover = (self.handover.take()).filter(|h| h.at.elapsed() < h.over());
        if self.handover.is_some() {
            self.measured = None;
        }
        self.motion
            .shows_card(inputs.worktree.as_ref(), inputs.still || inputs.ghost);
        let returns = self.still.moves();
        if returns
            || waits
            || self.motion.moves()
            || self.handover.is_some()
            || (shell.sidebar_rest(cx)).fades()
        {
            window.request_animation_frame();
        }
        // Only layout-affecting changes can alter row heights; paint-only
        // updates (selection, hover card, marks, drag indicators, chips,
        // ports) skip full-list remeasurement.
        let layout_inputs = inputs.layout_inputs();
        if self.measured.as_ref() != Some(&layout_inputs) {
            #[cfg(test)]
            tests::REMEASURES.with(|n| n.set(n.get() + 1));
            self.list.remeasure_items(0..listed.keys.len());
            self.measured = Some(layout_inputs);
        }
        let focus = listed.listing.borrow_dependent();
        let mut reveal_failed = None;
        let mut awaiting = false;
        if let Some(reveal) = &mut self.reveal {
            reveal.line.placed.set(None);
            if let Some((_, heading)) = &reveal.line.heading {
                heading.set(None);
            }
            let heading = (reveal.line.heading.as_ref()).and_then(|(p, _)| {
                let target = sidebar::RevealTarget::Project(p.clone());
                Some((
                    sidebar::item_showing(focus, &listed.items, &target)?,
                    p.clone(),
                ))
            });
            let item = sidebar::item_showing(focus, &listed.items, &reveal.line.target);
            match (item, heading) {
                (Some(item), heading) => {
                    reveal.item = item;
                    reveal.heading_item = heading.map(|(item, _)| item);
                }
                // A project listed without the target, as one folded,
                // shows its heading instead.
                (None, Some((item, project))) => {
                    reveal.line = sidebar::Reveal::project(project);
                    reveal.item = item;
                    reveal.heading_item = None;
                }
                (None, None) if reveal.waits.is_some_and(|w| w > std::time::Instant::now()) => {
                    awaiting = true;
                }
                (None, None) => {
                    if let sidebar::RevealTarget::Project(project) = &reveal.line.target {
                        reveal_failed = Some(project.clone());
                    }
                    self.reveal = None;
                }
            }
        }
        let now_ms = sidebar::now_ms();
        let wake = (focus.shown_agents())
            .chain(focus.shown_snoozed().map(|(_, a)| a))
            .filter_map(|a| sidebar::clock::next_change(a, now_ms))
            .chain(
                (inputs.ops.values())
                    .filter_map(|op| op.merge.as_ref())
                    .filter_map(|m| m.next_change(now_ms)),
            )
            .chain((inputs.landed.values()).filter_map(|c| c.next_change(now_ms, inputs.still)))
            .chain(sidebar::automations::next_change(
                listed.model(),
                None,
                shell.folds.automations_folded,
                now_ms,
            ))
            .fold(now_ms + CLOCK.as_millis() as i64, i64::min);
        let peek = shell.peek.read(cx);
        let hooks = peek::Hooks {
            peek: shell.peek.downgrade(),
            shown: peek.shown().map(|(session, preview)| peek::Shown {
                session,
                preview: preview.clone(),
                branch: peek::branch(focus, session),
                memory: inputs.peek_memory.clone(),
                sender: shell.prompt_sender(preview, cx),
            }),
            worktree: shell.worktree_hover.downgrade(),
            carded: {
                let shell = self.shell.clone();
                Rc::new(move |worktree, cx| {
                    (shell.upgrade()).is_some_and(|s| s.read(cx).worktree_carded(worktree, cx))
                })
            },
            worker_carded: {
                let shell = self.shell.clone();
                Rc::new(move |session, cx| {
                    (shell.upgrade()).is_some_and(|s| s.read(cx).worker_carded(session, cx))
                })
            },
        };
        let this = self.shell.clone();
        let took_row = self.took_row.clone();
        let on_event: sidebar::OnEvent = Rc::new(move |event, window, cx| {
            if this
                .upgrade()
                .is_none_or(|s| s.read(cx).launch_holds() && !event.works_at_rest())
            {
                return;
            }
            if event.takes_row() {
                took_row.set(true);
            }
            let _ = this.update(cx, |this, cx| match event {
                sidebar::SidebarEvent::OpenProject => this.open_project(window, cx),
                sidebar::SidebarEvent::SelectProject(project) => this.project_clicked(project, cx),
                // Run as ⌘K is, so the same states hold it back.
                sidebar::SidebarEvent::Search => this.run(crate::prefix::Cmd::Search, window, cx),
                sidebar::SidebarEvent::History => this.open_history(window, cx),
                sidebar::SidebarEvent::Settings => this.open_settings(window, cx),
                sidebar::SidebarEvent::OpenChanges(worktree, scope) => {
                    this.open_changes_at(worktree, scope, window, cx)
                }
                sidebar::SidebarEvent::OpenReview(worktree) => {
                    this.open_review(worktree, window, cx)
                }
                sidebar::SidebarEvent::OpenMerge(worktree, commit, count) => {
                    this.open_merge(worktree, *commit, count, window, cx)
                }
                sidebar::SidebarEvent::ToggleProfileSwitcher => this.toggle_switcher(window, cx),
                sidebar::SidebarEvent::OpenGithub(project, at) => {
                    this.open_github(project, at, window, cx)
                }
                sidebar::SidebarEvent::HideSidebar => this.set_sidebar_hidden(true, window, cx),
                sidebar::SidebarEvent::Mention(session) => {
                    this.insert_mention(chasm_model::session_mention(session), window, cx)
                }
                sidebar::SidebarEvent::MentionWorktree(worktree) => {
                    if let Some((project, group)) = this.model.worktree(&worktree) {
                        let mention = chasm_model::WorktreeMention {
                            project: project.name.clone(),
                            branch: (!group.detached).then(|| group.label.clone()),
                            path: worktree.path,
                        };
                        this.insert_mention(mention.text(), window, cx);
                    }
                }
                sidebar::SidebarEvent::OpenPort {
                    port,
                    line,
                    outside,
                } => this.open_port(&port, line, outside, window, cx),
                event => this.sidebar_event(event, cx),
            });
        });
        let rows = Rc::new(Rows {
            port_hint: Shell::port_hints(self.shell.clone()),
            listing: listed.listing.clone(),
            items: listed.items.clone(),
            keys: listed.keys.clone(),
            hooks,
            on_event: on_event.clone(),
            now_ms,
            idle_stop: cx.try_global().copied().unwrap_or_default(),
            inputs: inputs.clone(),
            reveal: self.reveal.as_ref().map(|r| r.line.clone()),
            handover: self.handover.clone(),
            done: self.handover.as_ref().map_or(1., |h| h.done()),
            motion: self.motion.clone(),
        });
        let measured = rows.clone();
        let list = sidebar::list_style(list(self.list.clone(), move |ix, window, _| {
            rows.row(ix, window)
        }));
        let list = self.still.keep(
            self.list.clone(),
            sidebar::LIST_INSET,
            self.handover.is_some(),
            Box::new({
                let measured = measured.clone();
                move |ix, window, _| measured.row(ix, window)
            }),
            Box::new(move |ix, window, _| measured.leaving(ix, window)),
            list,
        );
        let dismiss = self.dismiss_cards.clone();
        let list = ListBounce::new(
            "sidebar-bounce",
            self.bounce.clone(),
            self.list.clone(),
            list,
        )
        .on_scroll(move |_, cx| dismiss(cx));
        // A project, a worktree or a tab dragged near the list's top or
        // bottom scrolls it.
        let scroll = |list: &ListState| {
            let (list, still) = (list.clone(), self.still.clone());
            move |at: gpui::Point<gpui::Pixels>, bounds: gpui::Bounds<gpui::Pixels>| {
                if !bounds.contains(&at) {
                    return false;
                }
                let step = if at.y < bounds.top() + px(DRAG_EDGE) {
                    -DRAG_STEP
                } else if at.y > bounds.bottom() - px(DRAG_EDGE) {
                    DRAG_STEP
                } else {
                    return false;
                };
                still.scrolled();
                list.scroll_by(px(step));
                true
            }
        };
        let (projects, worktrees, tabs) =
            (scroll(&self.list), scroll(&self.list), scroll(&self.list));
        let hold = self.shell.clone();
        let list = div()
            .id("sidebar-rows")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            // Sorted by activity, rows stay put under the pointer.
            .on_hover(move |hovered, _, cx| {
                let _ = hold.update(cx, |shell, cx| shell.hold_sidebar_order(*hovered, cx));
            })
            .on_drag_move(cx.listener(
                move |_, event: &gpui::DragMoveEvent<sidebar::ProjectDrag>, _, cx| {
                    if projects(event.event.position, event.bounds) {
                        cx.notify();
                    }
                },
            ))
            .on_drag_move(cx.listener(
                move |_, event: &gpui::DragMoveEvent<sidebar::WorktreeDrag>, _, cx| {
                    if worktrees(event.event.position, event.bounds) {
                        cx.notify();
                    }
                },
            ))
            .on_drag_move(cx.listener(
                move |_, event: &gpui::DragMoveEvent<sidebar::TabDrag>, _, cx| {
                    if tabs(event.event.position, event.bounds) {
                        cx.notify();
                    }
                },
            ))
            .relative()
            .child(self.motion.underlay())
            .child(list);
        let rest = shell.sidebar_rest(cx);
        let list = match rest.of_rows().rests() {
            true => (rest.of_rows()).wrap(div().flex_1().min_h_0().flex().flex_col().child(list)),
            false => list.into_any_element(),
        };
        let top = sidebar::TopRow {
            controls: inputs.controls,
            drag: &shell.drag,
            can_act: inputs.can_act,
            profile: inputs.profile.as_ref(),
        };
        let toast = Shell::undo_toast(&self.shell, inputs.actions.undo.as_ref(), cx);
        let sidebar = sidebar::render(
            focus,
            &top,
            list,
            toast,
            on_event,
            inputs.width,
            inputs.order.sort,
            rest,
        )
        // The rest of a double click on a button that takes its row away
        // would land on whatever moved under the pointer.
        .capture_any_mouse_down({
            let took_row = self.took_row.clone();
            move |event, _, cx| {
                if event.click_count < 2 {
                    took_row.set(false);
                } else if took_row.get() {
                    cx.stop_propagation();
                }
            }
        })
        .child(
            chasm_ui::scroll_edges::scroll_edges("shell-sidebar-view-edges", &self.list)
                .bounced(&self.bounce),
        );
        // After the list, so its rows are laid out where they are drawn.
        let sidebar = sidebar.when(self.reveal.is_some() && !awaiting, |sidebar| {
            let this = cx.entity().downgrade();
            let scroll = move |_, window: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.scroll_to_revealed(window, cx));
            };
            sidebar.child(gpui::canvas(scroll, |_, _, _, _| {}).absolute().size_0())
        });
        let sidebar =
            spin_scope(self.scope, crate::titlebar::fit_corners(sidebar)).into_any_element();
        if let Some(project) = reveal_failed {
            let shell = self.shell.clone();
            cx.defer_in(window, move |_, _, cx| {
                let _ = shell.update(cx, |shell, _| shell.project_rename_reveal_failed(&project));
            });
        }
        self.wake_at(wake, now_ms, window, cx);
        sidebar
    }
}

impl SidebarView {
    /// Redraws at `at_ms`, when a time it shows next changes, unless that
    /// redraw is already due. A hidden window skips it, and redraws when
    /// it shows again.
    fn wake_at(&mut self, at_ms: i64, now_ms: i64, window: &mut Window, cx: &mut Context<Self>) {
        // A wake already due by `at_ms` redraws in time, and the render it
        // brings asks again.
        if (self.wake.as_ref()).is_some_and(|(due, _)| *due > now_ms && *due <= at_ms) {
            return;
        }
        let delay = Duration::from_millis((at_ms - now_ms).max(0) as u64);
        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.wake = None;
                if crate::dev_control::shown(window) {
                    cx.notify();
                    // The shell draws the cards of headings and nested
                    // workers, whose merge has a clock too.
                    let _ = this.shell.update(cx, |shell, cx| {
                        if shell.merge_carded(cx) {
                            cx.notify();
                        }
                    });
                }
            });
        });
        self.wake = Some((at_ms, task));
    }
}

/// What the list's rows draw from, as of the sidebar's last render.
struct Rows {
    port_hint: sidebar::PortHint,
    listing: Rc<Listing>,
    items: Rc<Vec<Item>>,
    keys: Rc<Vec<ItemKey>>,
    hooks: peek::Hooks,
    on_event: sidebar::OnEvent,
    now_ms: i64,
    idle_stop: sidebar::IdleStop,
    inputs: Rc<SidebarInputs>,
    reveal: Option<sidebar::Reveal>,
    handover: Option<Rc<Handover>>,
    /// How far along that is in this frame, the same for a row that is
    /// measured and then drawn.
    done: f32,
    motion: sidebar::motion::Motion,
}

impl Rows {
    /// The Automations section of `listing`, taking over from the one before
    /// with `swap`.
    fn automations(&self, listing: &Listing, swap: Option<&sidebar::Swap>) -> AnyElement {
        let inputs = &self.inputs;
        let machine = |listing| sidebar::automations::Machine {
            model: &Listing::borrow_owner(listing).model,
            name: None,
            offline: (!inputs.connected).then(sidebar::automations::Offline::here),
            selected: inputs.selected,
            shown: &inputs.shown,
            unsaved: inputs.unsaved.clone(),
            on_event: self.on_event.clone(),
        };
        let before = (self.handover.as_ref()).map(|h| (machine(&h.before), h.before.folded()));
        let before = (swap.zip(before.as_ref())).map(|(swap, (machine, folded))| {
            sidebar::automations::Before {
                swap,
                machines: std::slice::from_ref(machine),
                folded: *folded,
            }
        });
        let on_toggle = &self.on_event;
        sidebar::automations::section(
            &[machine(listing)],
            listing.folded(),
            before,
            self.now_ms,
            on_toggle,
        )
    }

    fn row(&self, ix: usize, window: &Window) -> AnyElement {
        self.draw(ix, false, window)
    }

    /// The rows that leave over row `ix`, which [`Self::row`] draws with it.
    fn leaving(&self, ix: usize, window: &Window) -> AnyElement {
        self.draw(ix, true, window)
    }

    fn draw(&self, ix: usize, only_leaving: bool, window: &Window) -> AnyElement {
        #[cfg(test)]
        tests::ROWS.with(|n| n.set(n.get() + 1));
        let Some(&item) = self.items.get(ix) else {
            return div().into_any_element();
        };
        let inputs = &self.inputs;
        let focus = self.listing.borrow_dependent();
        let mark = |id: TerminalId| {
            (inputs.marks.binary_search_by_key(&id, |&(id, _)| id))
                .map_or(Mark::None, |k| inputs.marks[k].1)
        };
        let menu_ctx = |id: SessionId| inputs.actions.menu_ctx(id, inputs.can_act);
        let done = self.done;
        let launch = self.handover.as_ref().is_some_and(|h| h.launch);
        let new = (self.handover.as_ref()).is_some_and(|h| h.new.contains(&ix));
        // A row that comes does so whole, not line by line too.
        let swap = (self.handover.as_ref().filter(|h| h.launch || !new)).map(|h| sidebar::Swap {
            eases: !h.launch,
            done,
            before: h.before.borrow_dependent(),
            was: &h.was,
            is: &h.is,
        });
        let props = sidebar::Props {
            host: crate::hosts::HostId::Local,
            as_of: inputs.as_of,
            cold_empty_message: None,
            in_host_section: false,
            loaded: inputs.loaded,
            selected: inputs.selected,
            shown: &inputs.shown,
            chosen: &inputs.chosen,
            chosen_worktrees: &inputs.chosen_worktrees,
            worktree: inputs.worktree.as_ref(),
            can_act: inputs.can_act,
            lists_current: inputs.lists_current,
            mark: &mark,
            menu_ctx: &menu_ctx,
            peek: &self.hooks,
            width: inputs.width,
            idle_stop: self.idle_stop,
            chips: &inputs.chips,
            ports: &inputs.ports,
            server: inputs.server.as_ref(),
            port_hint: &self.port_hint,
            strays: &inputs.strays,
            reveal: self.reveal.as_ref(),
            drop: inputs.drop.as_ref(),
            worktree_drop: inputs.worktree_drop.as_ref(),
            tab_drop: inputs.tab_drop.as_ref(),
            ops: &inputs.ops,
            landed: &inputs.landed,
            devices: &inputs.devices,
            still: inputs.still,
            by_activity: inputs.order.sort == SidebarSort::Activity,
            icons: inputs.icons.as_ref(),
            hide_chevrons: inputs.hide_chevrons,
            compact: inputs.compact,
            renaming: inputs.renaming.as_ref(),
            github_open: inputs.github_open.as_ref(),
            swap: swap.as_ref(),
            motion: Some(&self.motion),
            tone: match inputs.ghost {
                true => sidebar::Tone::STALE,
                false if launch => sidebar::Tone(done),
                false => sidebar::Tone::LIVE,
            },
            shortcut_offset: 0,
        };
        let draw = |focus, item, props| {
            sidebar::item(
                focus,
                item,
                props,
                self.on_event.clone(),
                self.now_ms,
                window,
            )
        };
        let row = match item {
            Item::Automations => self.automations(&self.listing, props.swap),
            _ => draw(focus, item, &props),
        };
        // By itself: the rows that leave beside it keep their places.
        let row = match self.keys.get(ix) {
            Some(key) => (self.motion).place(sidebar::motion::Key::Row(key.clone()), row),
            None => row,
        };
        let Some(handover) = &self.handover else {
            return match only_leaving {
                true => div().into_any_element(),
                false => row,
            };
        };
        let last = ix + 1 == self.items.len();
        // One that goes does so whole too, as it was.
        let was = sidebar::Props {
            swap: props.swap.filter(|_| launch),
            motion: None,
            ..props.clone()
        };
        // The row that is at an end of its project in the place of one that
        // goes has the margin there at once, so that one gives it up.
        let old = |ix: Option<usize>| {
            let ix = ix.filter(|ix| !handover.new.contains(ix))?;
            match self.items.get(ix)? {
                Item::Body { edge, .. } => Some(*edge),
                _ => None,
            }
        };
        let left = |at: usize| {
            let gone: Vec<_> = (handover.gone.iter())
                .filter(|(next, ..)| *next == at)
                .collect();
            let ends = gone.len();
            let (over, under) = (old(at.checked_sub(1)), old(Some(at)));
            (gone.into_iter().enumerate())
                .map(|(k, (_, item, height))| {
                    let row = match item {
                        Item::Automations => self.automations(&handover.before, None),
                        _ => draw(handover.before.borrow_dependent(), *item, &was),
                    };
                    // One that moved far is drawn where it is too.
                    let row = div().id("left").w_full().child(row);
                    if !launch {
                        let (mut top, mut bottom) = (0., 0.);
                        if let Item::Body { edge, .. } = item {
                            if k == 0 && !edge.first && over.is_some_and(|o| o.last) {
                                top = sidebar::LAST_EXTRA;
                            }
                            if k + 1 == ends && !edge.last && under.is_some_and(|u| u.first) {
                                bottom = sidebar::FIRST_MARGIN;
                            }
                        }
                        return (div().w_full())
                            .mt(crate::style::r(-top * (1. - done)))
                            .mb(crate::style::r(-bottom * (1. - done)))
                            .child(sidebar::goes(row, done))
                            .into_any_element();
                    }
                    gpui::div()
                        .w_full()
                        .h(*height * (1. - done))
                        .overflow_hidden()
                        .opacity(1. - done)
                        .child(row)
                        .into_any_element()
                })
                .collect::<Vec<_>>()
        };
        let stack = div().w_full().flex().flex_col().children(left(ix));
        if only_leaving {
            return stack.into_any_element();
        }
        stack
            .child(match new {
                true if !launch => {
                    // At an end of its project it has the margin there, which
                    // the row that was there gave up.
                    let room = match item {
                        Item::Body { edge, .. }
                            if edge.first && !edge.last && old(Some(ix + 1)).is_some() =>
                        {
                            sidebar::FIRST_MARGIN
                        }
                        Item::Body { edge, .. }
                            if edge.last && !edge.first && old(ix.checked_sub(1)).is_some() =>
                        {
                            sidebar::LAST_EXTRA
                        }
                        _ => 0.,
                    };
                    sidebar::comes_from(row, crate::style::r(room), done)
                }
                true => div().w_full().opacity(done).child(row).into_any_element(),
                false => row,
            })
            .when(last, |d| d.children(left(ix + 1)))
            .into_any_element()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use chasm_core::channel::{Channel, ChannelPaths};
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::*;
    use crate::sync::SyncHub;

    thread_local! {
        /// How many times a sidebar found what it lists on this thread.
        pub static LISTINGS: Cell<usize> = const { Cell::new(0) };
        /// Rows ease in and out on this thread.
        pub static EASES: Cell<bool> = const { Cell::new(false) };
        /// How many of its list's rows a sidebar built on this thread.
        pub static ROWS: Cell<usize> = const { Cell::new(0) };
        /// How many times a sidebar called `remeasure_items` on this thread.
        pub static REMEASURES: Cell<usize> = const { Cell::new(0) };
        /// How many times `Shell::sidebar_inputs` ran on this thread.
        pub static INPUT_BUILDS: Cell<usize> = const { Cell::new(0) };
    }

    /// A shell in a window of its own, with no chasmd.
    /// A window past its launch, which fades things in on the real clock.
    pub(crate) fn mount(cx: &mut TestAppContext) -> (Entity<Shell>, VisualTestContext) {
        let (shell, mut window_cx) = mount_launching(cx);
        let cx = &mut window_cx;
        shell.update(cx, |shell, cx| shell.end_launch_for_test(cx));
        cx.run_until_parked_with_frame();
        (shell, window_cx)
    }

    /// A window as it opens.
    pub(in crate::shell) fn mount_launching(
        cx: &mut TestAppContext,
    ) -> (Entity<Shell>, VisualTestContext) {
        cx.update(|cx| {
            chasm_editor::init(cx);
            crate::chat::composer::init(cx);
            SyncHub::init_offline(cx);
            Actions::init(cx);
        });
        let channel = Channel::parse("test").unwrap();
        let paths = ChannelPaths::new(channel, Path::new("/nonexistent"), 0);
        let (root, mut window_cx) =
            cx.add_window_view(|window, cx| super::super::Root::new(paths, window, cx));
        let cx = &mut window_cx;
        cx.run_until_parked_with_frame();
        let shell = cx.update(|_, cx| root.read(cx).shell().clone());
        (shell, window_cx)
    }

    #[gpui::test]
    fn the_text_size_is_the_same_in_every_profile(cx: &mut TestAppContext) {
        use chasm_client::Event;
        use chasm_protocol::{ServerMsg, SubId, Topic, TopicSnapshot};

        use crate::shell::TextReset;
        cx.update(chasm_ui::theme::init);
        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let index = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        let workspace = hub.read_with(cx, |hub, _| hub.handle(&Topic::Workspace {}).unwrap());
        // The profile shown, its own folds, and the shared display state.
        let snapshot = |seq: u64, profile: &str, ui_state: &str| {
            let body = TopicSnapshot::Workspace {
                sidebar_projects: Vec::new(),
                profile: Some(profile.to_owned()),
                ui_state: Some(ui_state.to_owned()),
                display: Some(r#"{"text_size_offset":3,"terminal_size_offset":2}"#.into()),
                config: None,
                rows: Vec::new(),
            };
            let sub = SubId(2);
            vec![
                Event::Resubscribed {
                    handle: workspace,
                    sub,
                },
                Event::Topic {
                    handle: workspace,
                    msg: ServerMsg::Snapshot { sub, seq, body },
                },
            ]
        };
        hub.update(cx, |hub, cx| {
            hub.apply_events(index_events(index, true, 0, rows(1, 0)), cx);
            hub.apply_events(snapshot(0, "personal", r#"{"v":3}"#), cx);
        });
        cx.run_until_parked_with_frame();
        let sizes = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                (shell.text_size.offset, shell.terminal_size.offset)
            })
        };
        assert_eq!(sizes(cx), (3, 2));

        // Another profile shows, with a ui_state of its own; the sizes
        // stay.
        hub.update(cx, |hub, cx| {
            hub.apply_events(
                snapshot(1, "work", r#"{"v":3,"focus":{"focused":true}}"#),
                cx,
            );
        });
        cx.run_until_parked_with_frame();
        assert_eq!(sizes(cx), (3, 2));
        assert_eq!(
            cx.update(|_, cx| chasm_ui::theme::zoom(cx)),
            shell.read_with(cx, |shell, _| shell.text_size.scale())
        );

        // ⌘0 resets the one size, stored once for all the profiles.
        cx.dispatch_action(TextReset);
        cx.run_until_parked_with_frame();
        assert_eq!(sizes(cx).0, 0);
        assert!(shell.read_with(cx, |shell, _| shell.display_sent.is_some()));
        assert!(shell.read_with(cx, |shell, _| !shell.ui_dirty && shell.ui_sent.is_none()));
    }

    /// One project of `worktrees` worktrees with two agents each, the
    /// first `working` of them working.
    pub(in crate::shell) fn rows(worktrees: u16, working: u16) -> Vec<chasm_protocol::Row> {
        rows_of(worktrees, 2, working)
    }

    /// One project of `worktrees` worktrees with `agents` agents each,
    /// the first `working` of them working.
    fn rows_of(worktrees: u16, agents: u16, working: u16) -> Vec<chasm_protocol::Row> {
        use chasm_protocol::{ProjectRow, Row, SessionStatus, SessionSummary, WorktreeRow};
        let project = chasm_protocol::ProjectId("p".into());
        let mut rows = vec![Row::Project(ProjectRow {
            former: Vec::new(),
            worktrees_unread: false,
            muted: false,
            env_hint_hidden: false,
            images_unread: false,
            profile: None,
            id: project.clone(),
            name: "acme".into(),
            renamed: None,
            root: "/w/0".into(),
            common_git_dir: Some("/w/0/.git".into()),
            kind: Default::default(),
            last_harness: None,
            icon: None,
            images: Vec::new(),
            github: None,
        })];
        let mut n = 0;
        for w in 0..worktrees {
            let path = format!("/w/{w}");
            rows.push(Row::Worktree(WorktreeRow {
                project: project.clone(),
                path: path.clone(),
                branch: Some(format!("branch-{w:03}")),
                head: None,
                main: w == 0,
                base: None,
                locked: false,
                prunable: false,
                diff: None,
                uncommitted: None,
                commits: 0,
                committed_ms: None,
                created_ms: None,
                pr: None,
                issue: None,
                upstream: None,
            }));
            for _ in 0..agents {
                let status = if n < working {
                    SessionStatus::Working {}
                } else {
                    SessionStatus::Idle {}
                };
                rows.push(Row::Session(SessionSummary {
                    parent: None,
                    role: Default::default(),
                    run_of: None,
                    profile: String::new(),
                    harness: chasm_protocol::Harness::Claude,
                    approvals: Default::default(),
                    model: None,
                    mode: None,
                    effort: None,
                    defaults: None,
                    run_approvals: None,
                    id: format!("01JEB6Q8Z3M4N5P6Q7R8S9T{n:03}").parse().unwrap(),
                    cwd: path.clone(),
                    project: Some(project.clone()),
                    worktree: None,
                    title: Some(format!("agent {n}")),
                    status,
                    clock: None,
                    effective_attention: None,
                    disposition: None,
                    usage_limit: None,
                    unseen: false,
                    completed: false,
                    last_turn_failed: false,
                    draft_preview: None,
                    queued: 0,
                    armed: None,
                    unprompted: false,
                    background: None,
                    subagents: Vec::new(),
                    open_request: None,
                    open_request_ids: Vec::new(),
                    stop: None,
                    created_ms: i64::from(n),
                    changed_ms: None,
                    last_activity_ms: 1000 + i64::from(n),
                }));
                n += 1;
            }
        }
        rows
    }

    /// Mounts a shell listing `rows`, and returns how many rows its
    /// sidebar lists.
    fn mount_listing(
        cx: &mut TestAppContext,
        rows: Vec<chasm_protocol::Row>,
    ) -> (Entity<Shell>, VisualTestContext, usize) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        shell.update(cx, |shell, cx| {
            let model = SidebarModel::build_placed(rows.iter());
            shell.model = Rc::new(model);
            shell.loaded = true;
            shell.sidebar_rev += 1;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let listed = cx.update(|_, cx| {
            let sidebar = shell.read(cx).sidebar.as_ref().unwrap().0.clone();
            sidebar.read(cx).listed.as_ref().unwrap().keys.len()
        });
        (shell, window_cx, listed)
    }

    /// The key of the row at the sidebar's top, and how far into it.
    fn top(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> (ItemKey, gpui::Pixels) {
        cx.update(|_, cx| {
            let sidebar = shell.read(cx).sidebar.as_ref().unwrap().0.clone();
            let sidebar = sidebar.read(cx);
            let top = sidebar.list.logical_scroll_top();
            let keys = &sidebar.listed.as_ref().unwrap().keys;
            (keys[top.item_ix].clone(), top.offset_in_item)
        })
    }

    fn agent(n: u16) -> Selection {
        Selection::Agent(format!("01JEB6Q8Z3M4N5P6Q7R8S9T{n:03}").parse().unwrap())
    }

    /// Reveals the line of `selection` as a keyboard step does, and
    /// returns where it is then drawn and where the list shows.
    fn reveal(
        shell: &Entity<Shell>,
        cx: &mut VisualTestContext,
        selection: Selection,
    ) -> (gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>) {
        shell.update(cx, |shell, cx| shell.reveal_line(selection, cx));
        cx.run_until_parked_with_frame();
        // Its frames, which tests draw only when asked.
        while cx.run_frame() {
            cx.run_until_parked_with_frame();
        }
        // Revealed again, it is already in view: the line marks where
        // it is drawn, and the list doesn't move.
        let sidebar = cx.update(|_, cx| shell.read(cx).sidebar.as_ref().unwrap().0.clone());
        let probe = sidebar::Reveal::new(selection);
        sidebar.update(cx, |sidebar, cx| {
            sidebar.reveal = Some(Revealing {
                line: probe.clone(),
                item: 0,
                heading_item: None,
                tries: REVEAL_TRIES,
                waits: None,
            });
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let line = probe.placed.get().expect("the line is drawn");
        let view = sidebar.read_with(cx, |sidebar, _| sidebar.list.viewport_bounds());
        assert_eq!(
            sidebar::reveal_distance(line, view),
            px(0.),
            "{line:?} {view:?}"
        );
        (line, view)
    }

    #[gpui::test]
    fn a_trackpad_stretches_the_ends_and_a_slow_swipe_leaves_them(cx: &mut TestAppContext) {
        use gpui::{ScrollDelta, ScrollEvent, TouchPhase, point};
        let (shell, mut cx, _) = mount_listing(cx, projects(12, 3));
        let cx = &mut cx;
        let sidebar = sidebar_of(&shell, cx);
        let (list, bounce) = sidebar.read_with(cx, |s, _| (s.list.clone(), s.bounce.clone()));
        let at = list.viewport_bounds().center();
        let send = |cx: &mut VisualTestContext, dy: f32, touch_phase| {
            cx.simulate_event(ScrollEvent {
                position: at,
                delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
                touch_phase,
                ..Default::default()
            });
        };
        let swipe = |cx: &mut VisualTestContext, dy: f32, touch_phase| {
            send(cx, dy, touch_phase);
            cx.run_until_parked_with_frame();
        };
        let scrolled = || -f32::from(list.scroll_px_offset_for_scrollbar().y);
        let peek = shell.read_with(cx, |shell, _| shell.peek.clone());
        for (end, out) in [("top", 1.), ("bottom", -1.)] {
            for _ in 0..80 {
                swipe(cx, out * 400., TouchPhase::Moved);
            }
            cx.advance_clock(Duration::from_secs(1));
            draw_frames(cx);
            assert_eq!(bounce.borrow().offset(), 0., "{end}: still stretched");
            let rest = scrolled();

            let Selection::Agent(id) = agent_of(0, 1) else {
                unreachable!()
            };
            swipe(cx, 0., TouchPhase::Started);
            // A line the pointer rests on, whose card is on its way.
            peek.update(cx, |peek, _| peek.rest_on(id, at));
            let (listings, rows) = (LISTINGS.get(), ROWS.get());
            send(cx, out * 60., TouchPhase::Moved);
            // Before the frame, which ends it too without a connection.
            assert_eq!(peek.read_with(cx, |p, _| p.hovered().0), None, "{end}");
            cx.run_until_parked_with_frame();
            assert!(bounce.borrow().offset() * out > 0., "{end}: no stretch");
            assert_eq!(LISTINGS.get(), listings, "{end}: listed again");
            let built = ROWS.get() - rows;
            let listed = sidebar.read_with(cx, |s, _| s.listed.as_ref().unwrap().keys.len());
            assert!(built < listed, "{end}: built {built} of {listed} rows");
            swipe(cx, 0., TouchPhase::Ended);
            cx.advance_clock(Duration::from_secs(2));
            draw_frames(cx);
            assert_eq!(bounce.borrow().offset(), 0., "{end}: didn't return");
            assert_eq!(scrolled(), rest, "{end}: the list moved");

            swipe(cx, 0., TouchPhase::Started);
            for _ in 0..30 {
                swipe(cx, -out * 0.4, TouchPhase::Moved);
            }
            swipe(cx, 0., TouchPhase::Ended);
            let left = (scrolled() - rest) * out;
            assert!((11. ..=14.).contains(&left), "{end}: left by {left}");
        }
    }

    #[gpui::test]
    fn a_keyboard_step_scrolls_just_far_enough_to_show_its_line(cx: &mut TestAppContext) {
        // One card taller than the sidebar.
        let (shell, mut cx, listed) = mount_listing(cx, rows_of(1, 80, 0));
        let cx = &mut cx;
        assert!(listed < 5, "the sidebar lists {listed} rows");
        let (line, view) = reveal(&shell, cx, agent(60));
        assert!(view.bottom() - line.bottom() < px(1.), "{line:?} {view:?}");
        let (line, view) = reveal(&shell, cx, agent(3));
        assert!(line.top() - view.top() < px(1.), "{line:?} {view:?}");
    }

    /// `n` projects of `worktrees` worktrees with two agents each, the
    /// project ids `p0`, `p1`... in order.
    fn projects(n: u8, worktrees: u16) -> Vec<chasm_protocol::Row> {
        use chasm_protocol::Row;
        let mut all = Vec::new();
        for i in 0..n {
            let id = ProjectId(format!("p{i}"));
            let path = |p: &str| p.replacen("/w/", &format!("/w{i}/"), 1);
            for mut row in rows(worktrees, 0) {
                match &mut row {
                    Row::Project(p) => {
                        p.id = id.clone();
                        p.name = format!("project {i:02}");
                        p.root = path(&p.root);
                        p.common_git_dir = Some(format!("/w{i}/0/.git"));
                    }
                    Row::Worktree(w) => {
                        w.project = id.clone();
                        w.path = path(&w.path);
                    }
                    Row::Session(s) => {
                        let n = &s.id.to_string()[23..];
                        s.id = format!("01JEB6Q8Z3M4N5P6Q7R8S{i:02}{n}").parse().unwrap();
                        s.project = Some(id.clone());
                        s.cwd = path(&s.cwd);
                    }
                    _ => {}
                }
                all.push(row);
            }
        }
        all
    }

    /// Agent `n` of [`projects`]' project `p`.
    fn agent_of(p: u8, n: u16) -> Selection {
        Selection::Agent(
            format!("01JEB6Q8Z3M4N5P6Q7R8S{p:02}{n:03}")
                .parse()
                .unwrap(),
        )
    }

    fn draw_frames(cx: &mut VisualTestContext) {
        cx.run_until_parked_with_frame();
        while cx.run_frame() {
            cx.run_until_parked_with_frame();
        }
    }

    fn sidebar_of(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<SidebarView> {
        cx.update(|_, cx| shell.read(cx).sidebar.as_ref().unwrap().0.clone())
    }

    /// Where `target` and `project`'s heading are drawn, and where the
    /// list shows, without moving it.
    fn drawn(
        shell: &Entity<Shell>,
        cx: &mut VisualTestContext,
        target: sidebar::RevealTarget,
        project: &ProjectId,
    ) -> (
        Option<gpui::Bounds<gpui::Pixels>>,
        Option<gpui::Bounds<gpui::Pixels>>,
        gpui::Bounds<gpui::Pixels>,
    ) {
        let sidebar = sidebar_of(shell, cx);
        let probe = sidebar::Reveal::of(target).under(project.clone());
        sidebar.update(cx, |sidebar, cx| {
            sidebar.reveal = Some(Revealing {
                line: probe.clone(),
                item: 0,
                heading_item: None,
                tries: REVEAL_TRIES,
                waits: None,
            });
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let heading = probe.heading.as_ref().unwrap().1.get();
        let view = sidebar.read_with(cx, |sidebar, _| sidebar.list.viewport_bounds());
        (probe.placed.get(), heading, view)
    }

    fn inside(row: gpui::Bounds<gpui::Pixels>, view: gpui::Bounds<gpui::Pixels>) -> bool {
        sidebar::reveal_distance(row, view) == px(0.)
    }

    #[gpui::test]
    fn switching_project_scrolls_just_far_enough_to_show_its_heading_and_line(
        cx: &mut TestAppContext,
    ) {
        let (shell, mut cx, _) = mount_listing(cx, projects(12, 3));
        let cx = &mut cx;
        let last = ProjectId("p8".into());
        let before = top(&shell, cx);
        shell.update(cx, |shell, cx| shell.switch_project(last.clone(), cx));
        // With no visit, a switch goes to the project's latest agent.
        let target = sidebar::RevealTarget::Selection(agent_of(8, 5));
        draw_frames(cx);
        assert_ne!(top(&shell, cx), before, "the sidebar didn't scroll");
        let (line, heading, view) = drawn(&shell, cx, target.clone(), &last);
        let (line, heading) = (line.unwrap(), heading.unwrap());
        assert!(inside(heading, view), "{heading:?} {view:?}");
        assert!(inside(line, view), "{line:?} {view:?}");
        // From above, it stops as the project shows, at the bottom.
        assert!(heading.top() > view.center().y, "{heading:?} {view:?}");

        // Back at the first project, its heading shows again.
        let first = ProjectId("p0".into());
        shell.update(cx, |shell, cx| shell.switch_project(first.clone(), cx));
        let target = sidebar::RevealTarget::Selection(agent_of(0, 5));
        draw_frames(cx);
        let (line, heading, view) = drawn(&shell, cx, target, &first);
        let (line, heading) = (line.unwrap(), heading.unwrap());
        assert!(inside(line, view), "{line:?} {view:?}");
        assert!(inside(heading, view), "{heading:?} {view:?}");
        assert_eq!(top(&shell, cx).1, px(0.), "the list is scrolled into a row");

        // Switching to a project in view leaves the list where it is.
        let before = top(&shell, cx);
        shell.update(cx, |shell, cx| shell.switch_project(first.clone(), cx));
        draw_frames(cx);
        assert_eq!(top(&shell, cx), before);
    }

    #[test]
    fn a_list_holds_on_to_a_row_that_kept_its_place() {
        let carried = |old: &str, now: &str, item_ix, offset: f32| {
            let chars = |s: &str| s.chars().collect::<Vec<_>>();
            let top = gpui::ListOffset {
                item_ix,
                offset_in_item: px(offset),
            };
            let to = super::carried(&chars(old), &chars(now), top)?;
            Some((now.chars().nth(to.item_ix)?, to.offset_in_item))
        };
        assert_eq!(carried("abcde", "xabde", 3, 5.), Some(('d', px(5.))));
        // The row at the top went, and one far above too.
        assert_eq!(carried("abcde", "bde", 2, 5.), Some(('d', px(0.))));
        // It went and the one under it moved up; or it moved itself.
        assert_eq!(carried("abcqwde", "awbcde", 3, 5.), Some(('d', px(0.))));
        assert_eq!(carried("abcwde", "awbcde", 3, 5.), Some(('d', px(0.))));
        // Nothing under it stayed.
        assert_eq!(carried("abcw", "awbc", 3, 5.), Some(('c', px(0.))));
        assert_eq!(carried("ab", "xy", 1, 5.), None);
    }

    #[gpui::test]
    fn snoozing_and_waking_the_session_in_view_keep_the_users_place(cx: &mut TestAppContext) {
        use chasm_protocol::{Disposition, Row, SnoozeUntil, Topic};
        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        let rows = projects(12, 3);
        crate::shell::sidebar_toggle::tests::load_rows(cx, 0, "{}", None, rows.clone());
        let mut seq = 0;
        let mut set = |cx: &mut VisualTestContext, which: &[Selection], snoozed: bool| {
            let changed = (rows.iter().cloned())
                .filter_map(|mut row| {
                    let Row::Session(s) = &mut row else {
                        return None;
                    };
                    s.disposition = snoozed.then_some(Disposition::Snoozed {
                        until: SnoozeUntil::UntilWoken {},
                        since_ms: 1,
                    });
                    which.contains(&Selection::Agent(s.id)).then_some(row)
                })
                .collect();
            seq += 1;
            let hub = cx.update(|_, cx| SyncHub::global(cx));
            hub.update(cx, |hub, cx| {
                let index = hub.handle(&Topic::Index {}).unwrap();
                hub.apply_events(index_events(index, false, seq, changed), cx);
            });
            draw_frames(cx);
        };
        let show = |cx: &mut VisualTestContext, selection| {
            shell.update(cx, |s, cx| s.show_loose(selection, cx));
            draw_frames(cx);
        };
        let selected = |cx: &mut VisualTestContext| shell.read_with(cx, |s, _| s.selected());
        let step = |cx: &mut VisualTestContext, forward| {
            cx.dispatch_action(crate::prefix::Run(crate::prefix::Cmd::StepLine { forward }));
            draw_frames(cx);
        };

        let own = agent_of(5, 2);
        show(cx, own);
        reveal(&shell, cx, agent_of(7, 0));
        let place = top(&shell, cx);
        let start = sidebar_of(&shell, cx).read_with(cx, |s, _| s.list.logical_scroll_top());
        assert!(start.item_ix > 0, "the list isn't scrolled");
        set(cx, &[own], true);
        assert_eq!(top(&shell, cx), place, "snoozing scrolled the list");
        assert_eq!(selected(cx), Some(own));
        set(cx, &[own], false);
        assert_eq!(top(&shell, cx), place, "waking scrolled the list");

        // Both lines of its card, and the first of the list, at once.
        set(cx, &[own, agent_of(5, 3), agent_of(0, 0)], true);
        assert_eq!(top(&shell, cx), place, "snoozing several scrolled the list");

        // The keys go on from where it was, until something else shows.
        step(cx, true);
        assert_eq!(selected(cx), Some(agent_of(5, 4)));
        // Opened on purpose, its row shows, and they go on from there.
        show(cx, own);
        assert_ne!(top(&shell, cx), place, "its row wasn't revealed");
        let first = shell.read_with(cx, |s, cx| {
            let focus = s.focus_model(cx);
            focus.shown().next().map(|l| l.selection())
        });
        step(cx, true);
        assert_eq!(selected(cx), first);

        show(cx, agent_of(6, 2));
        set(cx, &[agent_of(6, 2)], true);
        step(cx, false);
        assert_eq!(selected(cx), Some(agent_of(6, 1)));
    }

    /// The Index's events, as chasmd sends them, for the view under
    /// `handle`: a snapshot of `rows` or a delta upserting them.
    pub(crate) fn index_events(
        handle: chasm_client::TopicHandle,
        snapshot: bool,
        seq: u64,
        rows: Vec<chasm_protocol::Row>,
    ) -> Vec<chasm_client::Event> {
        use chasm_client::{ConnState, Event};
        use chasm_protocol::{DaemonPhase, Op, ServerMsg, SubId, TopicSnapshot};
        let sub = SubId(1);
        if !snapshot {
            let ops = rows.into_iter().map(|r| Op::Upsert(Box::new(r))).collect();
            let msg = ServerMsg::Delta { sub, seq, ops };
            return vec![Event::Topic { handle, msg }];
        }
        let body = TopicSnapshot::Index { rows };
        vec![
            Event::State(ConnState::Connecting),
            Event::State(ConnState::Negotiating),
            Event::Welcome {
                instance: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
                build_id: "b".into(),
                build_seq: 1,
                projection_epoch: 1,
                phase: DaemonPhase::Ready {},
                store_id: String::new(),
            },
            Event::State(ConnState::Synchronizing),
            Event::Resubscribed { handle, sub },
            Event::Topic {
                handle,
                msg: ServerMsg::Snapshot { sub, seq, body },
            },
            Event::State(ConnState::Ready),
        ]
    }

    #[gpui::test]
    fn a_hidden_sidebar_leaves_no_spinners_turning(cx: &mut TestAppContext) {
        let (_, mut cx, _) = mount_listing(cx, rows(4, 3));
        let cx = &mut cx;
        let spinners =
            |cx: &mut VisualTestContext| cx.update(|_, cx| crate::icons::visible_spinners(cx));
        assert_eq!(spinners(cx), 3);

        cx.dispatch_action(crate::prefix::Run(crate::prefix::Cmd::ToggleSidebar));
        cx.run_until_parked_with_frame();
        assert_eq!(
            spinners(cx),
            0,
            "the layer turns the hidden sidebar's spinners"
        );
        let painted = chasm_ui::spin::layer_paints();
        for _ in 0..5 {
            cx.advance_clock(Duration::from_millis(34));
            cx.run_until_parked_with_frame();
        }
        assert_eq!(
            chasm_ui::spin::layer_paints(),
            painted,
            "the hidden sidebar's spinners kept turning"
        );

        // Shown again, its spinners turn again.
        cx.dispatch_action(crate::prefix::Run(crate::prefix::Cmd::ToggleSidebar));
        cx.run_until_parked_with_frame();
        assert_eq!(spinners(cx), 3);
    }

    #[gpui::test]
    fn a_frame_draws_the_pane_again_for_what_changed_unnotified(cx: &mut TestAppContext) {
        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        let panes = super::super::tests::panes();

        // A frame for the sidebar alone replays the pane.
        let sidebar = cx.update(|_, cx| shell.read(cx).sidebar.as_ref().unwrap().0.clone());
        sidebar.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        assert_eq!(
            super::super::tests::panes(),
            panes,
            "the pane drew for the sidebar"
        );

        // The pane's notice changed without the shell being notified.
        shell.update(cx, |shell, _| {
            shell.notice = Some(super::super::Notice::Failed("a notice".into()))
        });
        sidebar.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        assert!(
            super::super::tests::panes() > panes,
            "the pane kept showing a stale notice"
        );
    }

    #[gpui::test]
    fn a_change_the_window_doesnt_show_draws_no_frame(cx: &mut TestAppContext) {
        let (_, mut cx) = mount(cx);
        let cx = &mut cx;
        let frames = super::super::tests::frames();
        assert!(frames > 0, "the window never drew");

        // A draft saved in the background changes nothing on screen.
        let session = "00000000000000000000000001".parse().unwrap();
        cx.update(|_, cx| {
            Actions::global(cx).update(cx, |a, cx| {
                let empty = chasm_protocol::Draft {
                    attachments: Vec::new(),
                    rev: chasm_protocol::DraftRev(1),
                    text: String::new(),
                };
                a.live_draft(session, &empty, cx);
                a.edited(session, "typed", cx);
            })
        });
        cx.run_until_parked_with_frame();
        assert_eq!(
            super::super::tests::frames(),
            frames,
            "a draft the window doesn't show drew a frame"
        );
    }

    #[gpui::test]
    fn irrelevant_index_deltas_skip_sidebar_model_rebuild(cx: &mut TestAppContext) {
        use chasm_model::PlanUsage;
        use chasm_protocol::{
            DaemonPhase, DaemonRow, HarnessUsage, Row, TerminalKind, TerminalLifecycle,
            TerminalRow, Topic, WorktreeRef,
        };

        let mut initial = rows(4, 2);
        let daemon = DaemonRow {
            phase: DaemonPhase::Ready {},
            harnesses: Vec::new(),
            usage: Vec::new(),
            plugin_problem: None,
            disk_full: false,
            profiles: Vec::new(),
        };
        let term_id: TerminalId = "00000000000000000000000099".parse().unwrap();
        let term = TerminalRow {
            id: term_id,
            worktree: WorktreeRef {
                project: ProjectId("p".into()),
                path: "/p/w0".into(),
            },
            kind: TerminalKind::Shell,
            profile: None,
            run: chasm_model::RunSeq(1),
            lifecycle: TerminalLifecycle::Running {},
            title: Some("zsh".into()),
            cwd: Some("/p/w0".into()),
            foreground: None,
            created_ms: 100,
            last_activity_ms: 100,
            bell_seq: 0,
            last_command: None,
            command: None,
        };
        initial.push(Row::Daemon(daemon.clone()));
        initial.push(Row::Terminal(term.clone()));

        let (_, mut cx) = mount(cx);
        let cx = &mut cx;
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let index = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        hub.update(cx, |hub, cx| {
            hub.apply_events(index_events(index, true, 0, initial), cx);
        });
        cx.run_until_parked_with_frame();

        let before = SidebarModel::rebuild_count();
        // 1. Daemon usage update (not in SidebarModel).
        let mut daemon_usage = daemon;
        daemon_usage.usage.push(HarnessUsage {
            harness: chasm_model::Harness::Claude,
            usage: PlanUsage {
                at_ms: 1000,
                windows: Vec::new(),
            },
            account: None,
        });
        // 2. Terminal last_activity_ms update (not in SidebarModel).
        let mut term_activity = term.clone();
        term_activity.last_activity_ms = 9999;

        hub.update(cx, |hub, cx| {
            hub.apply_events(
                index_events(index, false, 1, vec![Row::Daemon(daemon_usage)]),
                cx,
            );
            hub.apply_events(
                index_events(index, false, 2, vec![Row::Terminal(term_activity)]),
                cx,
            );
        });
        cx.run_until_parked_with_frame();
        assert_eq!(
            SidebarModel::rebuild_count(),
            before,
            "irrelevant daemon usage and terminal output timestamps triggered SidebarModel::rebuild"
        );

        // 3. Real sidebar change (terminal title) must still rebuild.
        let mut term_title = term;
        term_title.title = Some("cargo test".into());
        hub.update(cx, |hub, cx| {
            hub.apply_events(
                index_events(index, false, 3, vec![Row::Terminal(term_title)]),
                cx,
            );
        });
        cx.run_until_parked_with_frame();
        assert_eq!(SidebarModel::rebuild_count(), before + 1);
    }

    #[gpui::test]
    fn selection_change_skips_list_remeasure(cx: &mut TestAppContext) {
        let (shell, mut cx, _) = mount_listing(cx, rows_of(2, 4, 0));
        let cx = &mut cx;

        let remeasures_before = REMEASURES.with(Cell::get);
        let inputs_before = INPUT_BUILDS.with(Cell::get);
        shell.update(cx, |shell, cx| {
            shell.loose = Some(agent(1));
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(
            REMEASURES.with(Cell::get),
            remeasures_before,
            "paint-only selection change triggered full list remeasure_items"
        );
        // One build in observe(shell) + one in sidebar_child; render reuses it.
        assert!(
            INPUT_BUILDS.with(Cell::get) - inputs_before <= 2,
            "SidebarInputs built {} times for one shell update",
            INPUT_BUILDS.with(Cell::get) - inputs_before
        );

        // Changing text_size affects row heights and must remeasure.
        shell.update(cx, |shell, cx| {
            shell.text_size = TextSize {
                offset: shell.text_size.offset + 1,
                ..shell.text_size
            };
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(REMEASURES.with(Cell::get), remeasures_before + 1);
    }

    #[gpui::test]
    fn inline_project_rename_commits_cancels_resets_and_unhides_sidebar(cx: &mut TestAppContext) {
        use chasm_protocol::{Action, ProjectKind, Topic};

        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        cx.update(|window, cx| {
            window.activate_window();
            crate::tabs::init(cx);
        });
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let index = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        let workspace = super::super::tests::workspace_events(cx, 0, Vec::new());
        hub.update(cx, |hub, cx| {
            hub.apply_events(index_events(index, true, 0, rows(2, 1)), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        let project = ProjectId("p".into());
        let rename = |a: &Action| matches!(a, Action::RenameProject { .. });
        let renaming = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| shell.renaming.as_ref()?.project().cloned())
        };
        let rename_project = |cx: &mut VisualTestContext| {
            cx.dispatch_action(crate::prefix::Run(crate::prefix::Cmd::RenameProject));
            // One frame shows the editor, the next gives it the keys.
            for _ in 0..2 {
                cx.run_until_parked_with_frame();
            }
        };

        // Select the worktree so Cmd::RenameProject targets `project`.
        let worktree = WorktreeRef {
            project: project.clone(),
            path: "/w/0".into(),
        };
        shell.update(cx, |shell, cx| {
            shell.worktree = Some(worktree.clone());
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(
            shell.read_with(cx, |shell, cx| shell
                .blocked(crate::prefix::Cmd::RenameProject, cx)),
            None
        );

        // Hide the sidebar, then invoke Cmd::RenameProject: it unhides the sidebar
        // and opens the focused inline editor.
        cx.dispatch_action(crate::prefix::Run(crate::prefix::Cmd::ToggleSidebar));
        cx.run_until_parked_with_frame();
        assert!(shell.read_with(cx, |shell, _| shell.sidebar_hidden));

        rename_project(cx);
        assert!(!shell.read_with(cx, |shell, _| shell.sidebar_hidden));
        assert_eq!(renaming(cx), Some(project.clone()));

        // Escape cancels without sending an action.
        cx.simulate_input("discarded");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked_with_frame();
        assert_eq!(renaming(cx), None);
        assert!(super::super::tests::last_acted(cx, rename).is_none());

        // Leaving text unchanged sends no action.
        rename_project(cx);
        assert_eq!(renaming(cx), Some(project.clone()));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked_with_frame();
        assert_eq!(renaming(cx), None);
        assert!(super::super::tests::last_acted(cx, rename).is_none());

        // Typing a new name and pressing Enter sends Action::RenameProject.
        rename_project(cx);
        assert_eq!(renaming(cx), Some(project.clone()));
        cx.simulate_input("app");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked_with_frame();
        assert_eq!(renaming(cx), None);
        assert_eq!(
            super::super::tests::last_acted(cx, rename).map(|(_, a)| a),
            Some(Action::RenameProject {
                project: project.clone(),
                name: "app".into(),
            })
        );

        // Clearing the input and pressing Enter sends empty name to reset.
        rename_project(cx);
        assert_eq!(renaming(cx), Some(project.clone()));
        cx.simulate_keystrokes("backspace enter");
        cx.run_until_parked_with_frame();
        assert_eq!(renaming(cx), None);
        assert_eq!(
            super::super::tests::last_acted(cx, rename).map(|(_, a)| a),
            Some(Action::RenameProject {
                project: project.clone(),
                name: String::new(),
            })
        );

        // Blur commits the edited name exactly once.
        let before_blur = super::super::tests::acted(cx)
            .into_iter()
            .filter(|(_, a)| rename(a))
            .count();
        rename_project(cx);
        assert_eq!(renaming(cx), Some(project.clone()));
        cx.simulate_input("blurred-name");
        let focus = shell.read_with(cx, |shell, _| shell.focus.clone());
        cx.update(|window, cx| {
            window.focus(&focus, cx);
            window.refresh();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(renaming(cx), None);
        let rename_actions: Vec<_> = super::super::tests::acted(cx)
            .into_iter()
            .filter(|(_, a)| rename(a))
            .collect();
        assert_eq!(rename_actions.len(), before_blur + 1);
        assert_eq!(
            rename_actions.last().map(|(_, a)| a.clone()),
            Some(Action::RenameProject {
                project: project.clone(),
                name: "blurred-name".into(),
            })
        );

        // Focus mode inline rename works on the focused heading.
        shell.update(cx, |shell, cx| {
            shell.folds.focused = true;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        rename_project(cx);
        assert_eq!(renaming(cx), Some(project.clone()));
        cx.simulate_input("focused-app");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked_with_frame();
        assert_eq!(renaming(cx), None);
        assert_eq!(
            super::super::tests::last_acted(cx, rename).map(|(_, a)| a),
            Some(Action::RenameProject {
                project: project.clone(),
                name: "focused-app".into(),
            })
        );

        // Home is blocked from Cmd::RenameProject.
        shell.update(cx, |shell, _| {
            let mut model = (*shell.model).clone();
            if let Some(p) = model.projects.iter_mut().find(|p| p.id == project) {
                p.kind = ProjectKind::Home;
            }
            shell.model = Rc::new(model);
        });
        let blocked = shell.read_with(cx, |shell, cx| {
            shell.blocked(crate::prefix::Cmd::RenameProject, cx)
        });
        assert!(
            blocked.as_deref().is_some_and(|s| s.contains("Home")),
            "{blocked:?}"
        );
    }

    #[gpui::test]
    fn draft_pen_hides_while_chat_is_on_screen(cx: &mut TestAppContext) {
        use chasm_model::DividerId;
        use chasm_protocol::layout::{
            Axis, Binding, LayoutRev, Node, Ratio, Window as LayoutWindow,
        };
        use chasm_protocol::{PaneId, WindowId};

        let mut list = rows(1, 2);
        let mut ids = Vec::new();
        for row in &mut list {
            if let chasm_protocol::Row::Session(s) = row {
                s.draft_preview = Some("unsent".into());
                ids.push(s.id);
            }
        }
        let [a, b] = [ids[0], ids[1]];
        let (shell, mut cx, _) = mount_listing(cx, list);
        let cx = &mut cx;

        let worktree = WorktreeRef {
            project: ProjectId("p".into()),
            path: "/p/w0".into(),
        };
        let pane_a = PaneId(ulid::Ulid(1));
        let pane_b = PaneId(ulid::Ulid(2));
        let tab = |root: Node, selected: PaneId, zoomed: bool| super::super::split::Tab {
            worktree: worktree.clone(),
            rev: LayoutRev(1),
            window: LayoutWindow {
                id: WindowId(ulid::Ulid(1)),
                name: None,
                selected,
                zoomed,
                root,
            },
        };
        let has_pen = |cx: &mut VisualTestContext, id: SessionId| {
            cx.debug_bounds(format!("draft-{id}").leak()).is_some()
        };

        // Single tab showing agent A: A's pen is hidden, B's shows.
        shell.update(cx, |shell, cx| {
            shell.tab = Some(tab(
                Node::Leaf {
                    pane: pane_a,
                    binding: Binding::Agent { session: a },
                    name: None,
                },
                pane_a,
                false,
            ));
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert!(!has_pen(cx, a), "open agent should not show draft pen");
        assert!(has_pen(cx, b), "offscreen agent should show draft pen");

        // Split tab showing both A and B: neither pen shows.
        let split = Node::Split {
            divider: DividerId(ulid::Ulid(1)),
            axis: Axis::LeftRight,
            ratio: Ratio::HALF,
            first: Box::new(Node::Leaf {
                pane: pane_a,
                binding: Binding::Agent { session: a },
                name: None,
            }),
            second: Box::new(Node::Leaf {
                pane: pane_b,
                binding: Binding::Agent { session: b },
                name: None,
            }),
        };
        shell.update(cx, |shell, cx| {
            shell.tab = Some(tab(split.clone(), pane_a, false));
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert!(!has_pen(cx, a), "selected split should not show draft pen");
        assert!(!has_pen(cx, b), "visible split should not show draft pen");

        // Zooming A hides B's chat, so B's pen returns.
        shell.update(cx, |shell, cx| {
            shell.tab = Some(tab(split, pane_a, true));
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert!(!has_pen(cx, a), "zoomed agent should not show draft pen");
        assert!(has_pen(cx, b), "zoomed-out split should show draft pen");

        // Switching to B's own tab shows A's pen and hides B's.
        shell.update(cx, |shell, cx| {
            shell.tab = Some(tab(
                Node::Leaf {
                    pane: pane_b,
                    binding: Binding::Agent { session: b },
                    name: None,
                },
                pane_b,
                false,
            ));
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert!(has_pen(cx, a), "left-behind agent should show draft pen");
        assert!(!has_pen(cx, b), "newly opened agent should hide draft pen");
    }
}
