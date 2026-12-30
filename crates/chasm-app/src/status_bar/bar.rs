//! The bar itself: what the config lists for its two sides, laid out from
//! either end, which of the user's own items fit between, the card each
//! opens on hover, and how one looks whose program broke off.
//!
//! Each thing in it is a view of its own, drawn from the cache while it
//! stays as it is: an item that prints ten times a second has the bar laid
//! out as often, but nothing else in it drawn. The bar itself must not be
//! drawn from a cache, as GPUI has all that is in a cached view draw again
//! with it.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use chasm_model::config::{BarEntry, BarPart};
use chasm_model::status_bar::Piece;
use chasm_protocol::{FetchBody, FetchReq, StatusItemAct, StatusItemRow, StatusItemState};
use chasm_ui::float::Floats as _;
use gpui::{
    Anchor, AnyElement, AnyView, App, AvailableSpace, Bounds, Context, DispatchPhase, Div, Element,
    ElementId, Entity, EventEmitter, FontWeight, GlobalElementId, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, Pixels, Point, Render, SharedString, Size, Stateful, StatefulInteractiveElement,
    Style, Styled, Subscription, Task, Window, anchored, deferred, div, point, prelude::*, px,
    size,
};

use super::agents::{Agents, Machine, Told};
use super::pieces::{Clicked, PictureView, Place};
use super::{BarState, OpenProcesses, OpenUpdate, OpenUsage, Own, PartView, Slot};
use crate::hosts::{HostRegistry, Hosted};
use crate::icons::{Icon, beside_text, icon};
use crate::sidebar::peek::DWELL;
use crate::style::{self, Typed as _};
use crate::sync::SyncHub;
use crate::workspace::Selection;

/// How long a program may be broken off, or run again without a word,
/// before its item changes for it.
const HOLD: Duration = Duration::from_secs(2);
/// How long the pointer may be on its way from an item to its card, or to
/// the item beside it, before the card goes.
const GRACE: Duration = Duration::from_millis(200);
/// How often an open card's "3 min ago" is brought up to date.
const TICK: Duration = Duration::from_secs(20);
/// An item's greatest width, in design pixels.
const MAX_WIDTH: f32 = 240.;
/// The part whose card lists the agents.
const AGENTS: Own = Own::Part(BarPart::Agents);
/// The room beside what is at either end of the bar, in design pixels.
const END: f32 = 13.;
/// How much room must be left over, in design pixels, for a folded item to
/// come back: one that gets a little wider and narrower doesn't have the
/// others come and go.
const SLACK: f32 = 24.;

/// What the user asked of what is in the bar, for the shell to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    Act {
        file: String,
        act: StatusItemAct,
    },
    /// The menu of what is there, at that place in the window.
    Menu {
        entry: BarEntry,
        at: Point<Pixels>,
    },
    /// A chat about the item's failure.
    Fix(Failure),
    /// This agent.
    Open(Hosted<Selection>),
}

/// What there is to say of an item whose program broke off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub file: String,
    pub path: String,
    pub error: String,
    pub stderr: Option<String>,
}

/// Whether an item's program does its work, as the item shows it: a
/// failure that is over within [`HOLD`] never shows, and one that shows
/// stays through starts that fail again.
#[derive(Debug, Default)]
struct Health(Option<Trouble>);

#[derive(Debug)]
struct Trouble {
    error: String,
    stderr: Option<String>,
    since: Instant,
    /// When its picture was printed: a newer one ends the trouble.
    printed_ms: Option<i64>,
    /// Since when the program runs again, without having printed.
    running: Option<Instant>,
    shown: bool,
}

impl Health {
    /// The trouble that shows.
    fn trouble(&self) -> Option<&Trouble> {
        self.0.as_ref().filter(|t| t.shown)
    }

    fn observe(&mut self, row: &StatusItemRow, now: Instant) {
        match (&row.state, &mut self.0) {
            (StatusItemState::Failed { error, stderr, .. }, Some(t)) => {
                t.error.clone_from(error);
                t.stderr.clone_from(stderr);
                t.printed_ms = row.printed_ms;
                t.running = None;
            }
            (StatusItemState::Failed { error, stderr, .. }, None) => {
                self.0 = Some(Trouble {
                    error: error.clone(),
                    stderr: stderr.clone(),
                    since: now,
                    printed_ms: row.printed_ms,
                    running: None,
                    shown: false,
                });
            }
            (StatusItemState::Running { .. }, Some(t)) if t.printed_ms == row.printed_ms => {
                t.running.get_or_insert(now);
            }
            _ => self.0 = None,
        }
    }

    /// Takes in the time gone by, and returns how long to wait before
    /// doing so again.
    fn settle(&mut self, now: Instant) -> Option<Duration> {
        let t = self.0.as_mut()?;
        let left = |since: Instant| {
            HOLD.checked_sub(now.saturating_duration_since(since))
                .filter(|left| !left.is_zero())
        };
        if let Some(running) = t.running {
            let left = left(running);
            if left.is_none() {
                self.0 = None;
            }
            return left;
        }
        let left = left(t.since).filter(|_| !t.shown);
        t.shown |= left.is_none();
        left
    }
}

/// The size a view takes by itself at this size of the rem; `None` once it
/// changed.
type Natural = Option<(Pixels, Size<Pixels>)>;

/// One of Chasm's own, while it has something to show.
struct OwnPart {
    view: Entity<PartView>,
    size: Natural,
    _view: [Subscription; 4],
}

struct Item {
    row: StatusItemRow,
    health: Health,
    /// Until its health is to be looked at again.
    wait: Option<Task<()>>,
    /// What it drew when the bar last took it in, and whether that was faint.
    seen: Option<(Look, bool)>,
    bar: Entity<PictureView>,
    size: Natural,
    _bar: [Subscription; 2],
}

/// What an item draws in the bar.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Nothing,
    Picture,
    /// A warning and its name, for one that broke off with no picture.
    Name,
}

impl Item {
    fn look(&self) -> Look {
        let drawn = (self.row.picture.as_ref()).is_some_and(|p| !p.bar.is_empty());
        match (drawn, self.health.trouble()) {
            (true, _) => Look::Picture,
            (false, Some(_)) => Look::Name,
            (false, None) => Look::Nothing,
        }
    }

    fn card(&self) -> &[Piece] {
        self.row.picture.as_ref().map_or(&[], |p| &p.card)
    }

    fn name(&self) -> SharedString {
        self.row.name().to_owned().into()
    }

    fn entry(&self) -> BarEntry {
        BarEntry::Program(self.row.file.clone())
    }
}

/// What a card tells of.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Of {
    /// An item, by its file.
    Item(String),
    /// Those that don't fit.
    Rest,
    /// The agents.
    Agents,
}

struct Card {
    of: Of,
    /// When the open card sequence began; carried across swaps so moving
    /// between items doesn't blink or fade again.
    opened: Instant,
    /// Whether the pointer is on what opened it, and on the card. They
    /// hear of a move from one to the other in either order.
    over_item: bool,
    over_card: bool,
    /// Where what opened it was last laid out.
    item: Option<Bounds<Pixels>>,
    /// Where the pointer has been still since that slid from under it, as
    /// an item before it changed its width. It counts as on it until it
    /// moves.
    slid: Option<Point<Pixels>>,
    /// Its left edge, which stays as what opened it slides, and the bar's
    /// right end it was placed by.
    left: Option<(Pixels, Pixels)>,
    /// An item's own pieces.
    pieces: Entity<PictureView>,
    agents: Agents,
    _clicks: Subscription,
    _tick: Task<()>,
}

pub struct StatusBar {
    state: BarState,
    /// Those whose agents the card lists.
    machines: Vec<Machine>,
    told: Told,
    /// A preview of an agent is on its way.
    asking: bool,
    own: HashMap<Own, OwnPart>,
    /// The user's own items that aren't off.
    items: Vec<Item>,
    connected: bool,
    /// How many of those with something to show the bar shows, while not
    /// all fit.
    kept: Option<usize>,
    card: Option<Card>,
    /// What the pointer rests on, until its card opens.
    resting: Option<(Of, Task<()>)>,
    /// Closes the card unless the pointer comes back.
    leaving: Option<Task<()>>,
    /// Something covers the window, so no card opens.
    covered: bool,
}

impl EventEmitter<Asked> for StatusBar {}
impl EventEmitter<OpenProcesses> for StatusBar {}
impl EventEmitter<OpenUpdate> for StatusBar {}
impl EventEmitter<OpenUsage> for StatusBar {}

/// Something in the bar as it is laid out.
struct Drawn {
    what: What,
    size: Size<Pixels>,
    /// The room it keeps at its own sides, which the bar's end leaves out.
    inset: Pixels,
}

#[derive(Clone, Copy)]
enum What {
    Own(Own),
    /// The user's, by its place among the items.
    Item(usize),
}

/// What is put at a place of the bar's row.
enum Put<'a> {
    Separator,
    Drawn(&'a Drawn),
    /// How many items don't fit.
    Count,
}

impl StatusBar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        style::observe_theme_colors(cx).detach();
        let mut bar = Self {
            state: BarState::default(),
            machines: Vec::new(),
            told: Told::default(),
            asking: false,
            own: HashMap::new(),
            items: Vec::new(),
            connected: false,
            kept: None,
            card: None,
            resting: None,
            leaving: None,
            covered: false,
        };
        bar.take_state(cx);
        bar
    }

    /// Shows `state`, and the agents of `machines` in their card, drawing
    /// only what changed in them.
    pub fn show(&mut self, state: BarState, machines: Vec<Machine>, cx: &mut Context<Self>) {
        if self.machines != machines {
            self.machines = machines;
            self.refresh_agents(cx);
        }
        if self.state != state {
            self.state = state;
            self.take_state(cx);
            cx.notify();
        }
    }

    /// Shows `resources` as the machine's memory, whose popover is `open`.
    pub fn show_memory(
        &mut self,
        resources: Option<crate::resources::StatusItem>,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        let state = BarState {
            resources,
            processes_open: open,
            ..self.state.clone()
        };
        self.show(state, self.machines.clone(), cx);
    }

    #[cfg(test)]
    pub fn state(&self) -> &BarState {
        &self.state
    }

    fn take_state(&mut self, cx: &mut Context<Self>) {
        for own in Own::ALL {
            let Some(shown) = self.state.shown(own) else {
                self.own.remove(&own);
                continue;
            };
            if let Some(part) = self.own.get(&own) {
                part.view.update(cx, |view, cx| view.show(shown, cx));
                continue;
            }
            let view = cx.new(|cx| PartView::new(shown, cx));
            let drawn = cx.observe(&view, move |this: &mut Self, _, cx| {
                if let Some(part) = this.own.get_mut(&own) {
                    part.size = None;
                    cx.notify();
                }
            });
            let processes = cx.subscribe(&view, |_, _, e: &OpenProcesses, cx| {
                cx.emit(OpenProcesses { x: e.x })
            });
            let update = cx.subscribe(&view, |_, _, _: &OpenUpdate, cx| cx.emit(OpenUpdate));
            let usage = cx.subscribe(&view, |_, _, e: &OpenUsage, cx| cx.emit(OpenUsage(e.0)));
            let part = OwnPart {
                view,
                size: None,
                _view: [drawn, processes, update, usage],
            };
            self.own.insert(own, part);
        }
    }

    /// Brings the agents' card up to date, if it is open, and again when
    /// its times read differently.
    fn refresh_agents(&mut self, cx: &mut Context<Self>) {
        let Some(card) = &mut self.card else {
            return;
        };
        if card.of != Of::Agents {
            return;
        }
        let now_ms = crate::sidebar::now_ms();
        let (agents, next) = Agents::of(&self.machines, &self.told, now_ms);
        if card.agents != agents {
            card.agents = agents;
            cx.notify();
        }
        card._tick = next.map_or_else(
            || Task::ready(()),
            |at| {
                let wait = Duration::from_millis(u64::try_from(at - now_ms).unwrap_or(0));
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| this.refresh_agents(cx));
                })
            },
        );
        self.ask_preview(cx);
    }

    /// Fetches the preview of the next agent in the open card that lacks
    /// it: one at a time, so that many cost chasmd no burst of reads.
    fn ask_preview(&mut self, cx: &mut Context<Self>) {
        if self.asking {
            return;
        }
        let missing = self.machines.iter().find_map(|m| {
            let hub = match HostRegistry::try_global(cx) {
                Some(reg) => reg.read(cx).get(&m.host)?.hub().clone(),
                None => SyncHub::try_global(cx)?,
            };
            // A lost connection is tried again when the card next changes.
            let missing = self.told.missing(m)?;
            (hub.read(cx).state().connected()).then(|| (hub, m.host.clone(), missing))
        });
        let Some((hub, host, (session, cause))) = missing else {
            return;
        };
        self.asking = true;
        let what = FetchReq::Peek {
            session,
            tail: 0,
            preview: true,
            before: None,
        };
        let me = cx.weak_entity();
        let from = hub.downgrade();
        hub.update(cx, |hub, _| {
            hub.fetch_then(what, me, move |this, _, body, cx| {
                this.asking = false;
                let preview = match body {
                    Ok(FetchBody::Peek { preview, .. }) => preview,
                    // It has none, which doesn't hold up the others'.
                    _ if from
                        .upgrade()
                        .is_some_and(|h| h.read(cx).state().connected()) =>
                    {
                        None
                    }
                    _ => return this.ask_preview(cx),
                };
                this.told.hear((host, session), cause, preview.as_ref());
                this.refresh_agents(cx);
            })
        });
    }

    /// The item of the program `file`, unless it is off or gone.
    pub fn row(&self, file: &str) -> Option<&StatusItemRow> {
        self.find(file).map(|i| &i.row)
    }

    fn find(&self, file: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.row.file == file)
    }

    /// Whether the items are up to date with `rows` and `connected`.
    pub fn has(&self, rows: &BTreeMap<String, StatusItemRow>, connected: bool) -> bool {
        let same = self.items.iter().map(|i| &i.row).eq(on(rows));
        // Who has no items has nothing that a lost connection changes.
        same && (self.connected == connected || self.items.is_empty())
    }

    /// Takes in the items as chasmd has them, and whether it is there to
    /// keep them up to date.
    pub fn set_items(
        &mut self,
        rows: &BTreeMap<String, StatusItemRow>,
        connected: bool,
        cx: &mut Context<Self>,
    ) {
        if self.has(rows, connected) {
            return;
        }
        let reconnected = std::mem::replace(&mut self.connected, connected) != connected;
        let mut old = std::mem::take(&mut self.items);
        let mut changed = Vec::new();
        for row in on(rows) {
            let known = old.iter().position(|i| i.row.file == row.file);
            let mut item = match known {
                Some(at) => old.remove(at),
                None => Self::item(row, cx),
            };
            if known.is_none() || reconnected || item.row != *row {
                item.row = row.clone();
                let now = cx.background_executor().now();
                item.health.observe(row, now);
                changed.push(row.file.clone());
            }
            self.items.push(item);
        }
        // For the others, `settle` tells whether what they show changed.
        if reconnected || !old.is_empty() {
            cx.notify();
        }
        for file in changed {
            self.settle(&file, cx);
        }
    }

    fn item(row: &StatusItemRow, cx: &mut Context<Self>) -> Item {
        let bar = cx.new(|cx| PictureView::new(Place::Bar, cx));
        let file = row.file.clone();
        let drawn = cx.observe(&bar, |this: &mut Self, bar, cx| {
            if let Some(item) = this.items.iter_mut().find(|i| i.bar == bar) {
                item.size = None;
                cx.notify();
            }
        });
        let clicks = cx.subscribe(&bar, move |_, _, e: &Clicked, cx| click(&file, e, cx));
        Item {
            row: row.clone(),
            health: Health::default(),
            wait: None,
            seen: None,
            bar,
            size: None,
            _bar: [drawn, clicks],
        }
    }

    /// Brings the item of `file` up to date with its program's health, and
    /// has it looked at again when that may change by itself.
    fn settle(&mut self, file: &str, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(item) = self.items.iter_mut().find(|i| i.row.file == file) else {
            return;
        };
        item.wait = item.health.settle(now).map(|left| {
            let file = file.to_owned();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(left).await;
                let _ = this.update(cx, |this, cx| this.settle(&file, cx));
            })
        });
        let faint = !self.connected || item.health.trouble().is_some();
        let seen = Some((item.look(), faint));
        // The picture itself says when it changed.
        let mut changed = std::mem::replace(&mut item.seen, seen) != seen;
        let pieces = item.row.picture.as_ref().map_or(&[][..], |p| &p.bar);
        item.bar.update(cx, |bar, cx| bar.show(pieces, faint, cx));
        if let Some(card) = &self.card
            && card.of == Of::Item(file.to_owned())
        {
            let pieces = item.card();
            (card.pieces).update(cx, |card, cx| card.show(pieces, faint, cx));
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn has_card(&self, of: &Of) -> bool {
        match of {
            Of::Item(file) => (self.find(file))
                .is_some_and(|i| !i.card().is_empty() || i.health.trouble().is_some()),
            Of::Rest => self.kept.is_some(),
            Of::Agents => !self.machines.is_empty(),
        }
    }

    /// The pointer came to what opens the card `of`, or left it.
    fn hovered(&mut self, of: Of, on: bool, window: &Window, cx: &mut Context<Self>) {
        if !on && self.resting.take_if(|(at, _)| *at == of).is_some() && self.leaving.is_none() {
            // The open card may have stayed only for the one to come here.
            self.stay_or_leave(cx);
        }
        if let Some(card) = self.card.as_mut().filter(|c| c.of == of) {
            if !on && card.slid == Some(window.mouse_position()) {
                return;
            }
            card.slid = None;
            card.over_item = on;
            return self.stay_or_leave(cx);
        }
        if !on || self.covered || !self.has_card(&of) {
            return;
        }
        // With a card open, the next one follows the pointer, unless it
        // only passes on its way into the card.
        let rest = if self.card.is_some() { GRACE } else { DWELL };
        let resting = of.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(rest).await;
            let _ = this.update(cx, |this, cx| this.open(resting, cx));
        });
        self.resting = Some((of, task));
    }

    /// The pointer came to the open card, or left it.
    fn card_hovered(&mut self, on: bool, cx: &mut Context<Self>) {
        if on {
            self.resting = None;
        }
        if let Some(card) = &mut self.card {
            card.over_card = on;
            self.stay_or_leave(cx);
        }
    }

    /// The pointer moved, after what opened the card slid from under it.
    fn moved(&mut self, to: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(card) = &mut self.card
            && card.slid.is_some_and(|at| at != to)
        {
            card.slid = None;
            card.over_item = card.item.is_some_and(|item| item.contains(&to));
            self.stay_or_leave(cx);
        }
    }

    /// Whether the open card waits for the pointer to move.
    fn awaits_move(&self) -> bool {
        self.card.as_ref().is_some_and(|c| c.slid.is_some())
    }

    /// Has the card go in a while if the pointer is neither on it nor on
    /// what opened it.
    fn stay_or_leave(&mut self, cx: &mut Context<Self>) {
        if (self.card.as_ref()).is_none_or(|c| c.over_item || c.over_card) {
            self.leaving = None;
            return;
        }
        self.leaving = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(GRACE).await;
            let _ = this.update(cx, |this, cx| {
                this.leaving = None;
                // One about to open takes its place, with no moment between
                // them without a card.
                if this.resting.is_none() {
                    this.card = None;
                    cx.notify();
                }
            });
        }));
    }

    fn open(&mut self, of: Of, cx: &mut Context<Self>) {
        let opened = self.card.as_ref().map_or_else(Instant::now, |c| c.opened);
        self.close();
        cx.notify();
        if self.covered || !self.has_card(&of) {
            return;
        }
        let pieces = cx.new(|cx| PictureView::new(Place::Card, cx));
        let file = match &of {
            Of::Item(file) => file.clone(),
            Of::Rest | Of::Agents => String::new(),
        };
        if let Some(item) = self.find(&file) {
            let faint = !self.connected || item.health.trouble().is_some();
            pieces.update(cx, |view, cx| view.show(item.card(), faint, cx));
        }
        let clicks = cx.subscribe(&pieces, move |_, _, e: &Clicked, cx| click(&file, e, cx));
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        });
        self.card = Some(Card {
            of,
            opened,
            over_item: true,
            over_card: false,
            item: None,
            slid: None,
            left: None,
            pieces,
            agents: Agents::default(),
            _clicks: clicks,
            _tick: tick,
        });
        self.told.prune(&self.machines);
        self.refresh_agents(cx);
    }

    pub(super) fn close(&mut self) {
        self.card = None;
        self.resting = None;
        self.leaving = None;
    }

    /// Closes the card, as Escape does; whether one was open.
    pub fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.card.is_some();
        self.close();
        if open {
            cx.notify();
        }
        open
    }

    /// Whether something covers the window, before a frame of it: no card
    /// shows then.
    pub fn cover(&mut self, covered: bool) {
        self.covered = covered;
        if covered {
            self.close();
        }
    }

    /// Lays out what the bar shows in `bounds`, and the open card.
    fn lay_out(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let rem = window.rem_size();
        let gap = style::space::S10.to_pixels(rem);
        let line = style::border::HAIRLINE;
        let sides = self.state.slots().map(|slots| {
            let drawn = slots.iter().filter_map(|slot| self.drawn(slot, window, cx));
            drawn.collect::<Vec<_>>()
        });
        let items = |side: &[Drawn]| {
            let widths = side
                .iter()
                .map(|d| (d.size.width, matches!(d.what, What::Item(_))));
            widths.collect::<Vec<_>>()
        };
        let [left, right] = [items(&sides[0]), items(&sides[1])];
        let count = left.iter().chain(&right).filter(|(_, item)| *item).count();
        let more = |n: usize| text().child(format!("+{n}"));
        let fits = Fit {
            left: &left,
            right: &right,
            more: natural(more(count), window, cx).width,
            between: gap + line + gap,
            apart: gap + gap,
        };
        let end = style::r(END).to_pixels(rem);
        let from = bounds.left() + end - sides[0].first().map_or(Pixels::ZERO, |d| d.inset);
        let to = bounds.right() - end + sides[1].last().map_or(Pixels::ZERO, |d| d.inset);
        let slack = style::r(SLACK).to_pixels(rem);
        let kept = fits.choose(to - from, slack, self.kept);
        let folded = count - kept;
        self.kept = (folded > 0).then_some(kept);

        // Too little room even to say how many there are.
        let counted = folded > 0 && (kept > 0 || fits.need(0) <= to - from);
        let shown = fits.shown(kept);
        let mut row: Vec<(Pixels, Pixels, Put)> = Vec::new();
        let mut x = from;
        for (at_left, side, shown) in [(true, &sides[0], &shown[0]), (false, &sides[1], &shown[1])]
        {
            let mut puts: Vec<(Pixels, Put)> = (shown.iter().map(|&i| &side[i]))
                .map(|drawn| (drawn.size.width, Put::Drawn(drawn)))
                .collect();
            if at_left && counted {
                puts.push((fits.more, Put::Count));
            }
            if !at_left {
                // From the bar's end, but never over what is at its left.
                x = x.max(to - fits.row(puts.iter().map(|(width, _)| *width)));
            }
            let any = !puts.is_empty();
            for (nth, (width, put)) in puts.into_iter().enumerate() {
                if nth > 0 {
                    row.push((x + gap, line, Put::Separator));
                    x += fits.between;
                }
                row.push((x, width, put));
                x += width;
            }
            if any {
                x += fits.apart;
            }
        }

        let open = self.card.as_ref().map(|c| c.of.clone());
        let mut out = Vec::new();
        // Where the open card belongs.
        let mut at = None;
        for (x, width, put) in row {
            let mut el = match put {
                Put::Separator => separator(),
                Put::Count => {
                    if open == Some(Of::Rest) {
                        at = Some((x, width));
                    }
                    self.count(more(folded), cx).into_any_element()
                }
                Put::Drawn(drawn) => match drawn.what {
                    What::Own(own) => {
                        if own == AGENTS && open == Some(Of::Agents) {
                            at = Some((x, width));
                        }
                        self.own_in_bar(own, drawn.size, cx).into_any_element()
                    }
                    What::Item(i) => {
                        let item = &self.items[i];
                        if open == Some(Of::Item(item.row.file.clone())) {
                            at = Some((x, width));
                        }
                        self.in_bar(item, drawn.size, cx).into_any_element()
                    }
                },
            };
            let scale = window.scale_factor();
            let origin = point(px((f32::from(x) * scale).round() / scale), bounds.top());
            let space = size(width, bounds.size.height).map(AvailableSpace::Definite);
            el.layout_as_root(space, window, cx);
            el.prepaint_at(origin, window, cx);
            out.push(el);
        }
        match (at, open) {
            (Some((left, width)), Some(of)) if self.has_card(&of) => {
                let item = Bounds::new(point(left, bounds.top()), size(width, bounds.size.height));
                let left = self.follow(item, bounds.right(), window.mouse_position());
                let folded: Vec<usize> = (sides.iter().zip(&shown))
                    .flat_map(|(side, shown)| {
                        let left_out = |(i, _): &(usize, &Drawn)| !shown.contains(i);
                        side.iter()
                            .enumerate()
                            .filter(left_out)
                            .map(|(_, d)| d.what)
                    })
                    .filter_map(|what| match what {
                        What::Item(i) => Some(i),
                        What::Own(_) => None,
                    })
                    .collect();
                let card = self.card_over(&of, &folded, bounds.top(), window, cx);
                out.push(place_card(card, point(left, bounds.top()), window, cx));
            }
            // What it tells of went, or is told of elsewhere now.
            (_, Some(_)) => self.close(),
            _ => {}
        }
        out
    }

    /// What `slot` shows now, and how large.
    fn drawn(&mut self, slot: &Slot, window: &mut Window, cx: &mut App) -> Option<Drawn> {
        let rem = window.rem_size();
        match slot {
            Slot::Own(own) => {
                let part = self.own.get_mut(own)?;
                let view = &part.view;
                Some(Drawn {
                    what: What::Own(*own),
                    size: measured(&mut part.size, || text().child(view.clone()), window, cx),
                    inset: own.inset().to_pixels(rem),
                })
            }
            Slot::Item(file) => {
                let at = self.items.iter().position(|i| i.row.file == *file)?;
                (self.items[at].look() != Look::Nothing).then(|| Drawn {
                    what: What::Item(at),
                    size: self.measure(at, window, cx),
                    inset: Pixels::ZERO,
                })
            }
        }
    }

    /// One of Chasm's own in the bar, `size` large.
    fn own_in_bar(&self, own: Own, size: Size<Pixels>, cx: &mut Context<Self>) -> Stateful<Div> {
        let id = SharedString::from(format!("status-part-{}", own.name()));
        let (selector, target) = (id.to_string(), id.clone());
        let view = self.own.get(&own).map(|part| cached(&part.view, size));
        let entry = own.part().map(BarEntry::Part);
        entry
            .map_or_else(text, |entry| self.with_menu(text(), entry, cx))
            .id(id)
            .debug_selector(move || selector)
            .relative()
            .h_full()
            .children(view)
            .when(own == AGENTS, |d| {
                d.on_hover(cx.listener(|this, on: &bool, window, cx| {
                    this.hovered(Of::Agents, *on, window, cx)
                }))
            })
            .children(crate::dev_control::maybe_target(|| target))
    }

    /// The count of the items that don't fit, which opens their card.
    fn count(&self, count: Div, cx: &mut Context<Self>) -> Stateful<Div> {
        count
            .id("status-more")
            .debug_selector(|| "status-more".to_owned())
            .relative()
            .h_full()
            .cursor_pointer()
            .hover(|s| s.text_color(style::text()))
            .on_hover(
                cx.listener(|this, on: &bool, window, cx| this.hovered(Of::Rest, *on, window, cx)),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if this.card.as_ref().is_none_or(|c| c.of != Of::Rest) {
                    this.open(Of::Rest, cx);
                }
            }))
            .children(crate::dev_control::maybe_target(|| "status-more"))
    }

    /// Takes in where what opened the card is now, with the pointer at
    /// `pointer`, and returns the card's left edge.
    fn follow(&mut self, item: Bounds<Pixels>, end: Pixels, pointer: Point<Pixels>) -> Pixels {
        let Some(card) = &mut self.card else {
            return item.left();
        };
        let was_on = card.item.is_some_and(|was| was.contains(&pointer));
        if was_on && card.over_item && !item.contains(&pointer) {
            card.slid = Some(pointer);
        }
        card.item = Some(item);
        match card.left {
            Some((left, of)) if of == end => left,
            _ => card.left.insert((item.left(), end)).0,
        }
    }

    /// How large item `i` is in the bar.
    fn measure(&mut self, i: usize, window: &mut Window, cx: &mut App) -> Size<Pixels> {
        let item = &mut self.items[i];
        let natural = match item.look() {
            Look::Picture => {
                let bar = &item.bar;
                measured(&mut item.size, || text().child(bar.clone()), window, cx)
            }
            _ => natural(name(item, self.connected, cx), window, cx),
        };
        let most = style::r(MAX_WIDTH).to_pixels(window.rem_size());
        size(natural.width.min(most), natural.height)
    }

    /// An item in the bar, whose picture is `size` large.
    fn in_bar(&self, item: &Item, size: Size<Pixels>, cx: &mut Context<Self>) -> Stateful<Div> {
        let of = Of::Item(item.row.file.clone());
        let id = SharedString::from(format!("status-item-{}", item.row.file));
        let selector = id.to_string();
        let target = id.clone();
        let content = match item.look() {
            Look::Name => name(item, self.connected, cx).into_any_element(),
            _ => cached(&item.bar, size),
        };
        self.with_menu(text(), item.entry(), cx)
            .id(id)
            .debug_selector(move || selector)
            .relative()
            .h_full()
            .overflow_hidden()
            .on_hover(cx.listener(move |this, on: &bool, window, cx| {
                this.hovered(of.clone(), *on, window, cx)
            }))
            .child(content)
            .children(crate::dev_control::maybe_target(|| target))
    }

    fn with_menu(&self, el: Div, entry: BarEntry, cx: &mut Context<Self>) -> Div {
        el.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.close();
                cx.emit(Asked::Menu {
                    entry: entry.clone(),
                    at: e.position,
                });
                cx.notify();
            }),
        )
    }

    /// The open card `of`, at most as tall as the window has room for over
    /// `bar`, the bar's top.
    fn card_over(
        &self,
        of: &Of,
        folded: &[usize],
        bar: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let body = div()
            .id("status-card-body")
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(style::space::S10)
            .pt(style::space::S10)
            .px(style::space::S12)
            .pb(style::r(11.));
        let body = match of {
            Of::Item(file) => {
                let item = self.find(file);
                let pieces = (self.card.as_ref())
                    .filter(|_| item.is_some_and(|i| !i.card().is_empty()))
                    .map(|c| c.pieces.clone());
                let ruled = pieces.is_some();
                body.children(pieces)
                    .children(item.and_then(|i| self.failure(i, true, ruled, cx)))
                    .into_any_element()
            }
            Of::Rest => body
                .children(folded.iter().map(|&i| self.folded(&self.items[i], cx)))
                .into_any_element(),
            Of::Agents => match &self.card {
                Some(card) => card.agents.render(cx).into_any_element(),
                None => body.into_any_element(),
            },
        };
        let rem = window.rem_size();
        let shown = self
            .card
            .as_ref()
            .map_or(1., |c| chasm_ui::fade::fade_in(c.opened, window));
        div()
            .id("status-card")
            .debug_selector(|| "status-card".to_owned())
            .opacity(shown)
            .occlude()
            .max_w(style::r(420.))
            .max_h((bar - style::r(16.).to_pixels(rem)).max(px(0.)))
            .flex()
            .flex_col()
            .rounded(style::radius::R8)
            .border_1()
            .border_color(style::edge())
            .bg(style::panel2())
            .shadow(vec![chasm_ui::shadow(style::shadow().into(), 12., 32., 0.)])
            .floats()
            .ty(style::ty::LABEL)
            .text_color(style::text2())
            .on_hover(cx.listener(|this, on: &bool, _, cx| this.card_hovered(*on, cx)))
            .child(body)
            .children(crate::dev_control::maybe_target(|| "status-card"))
    }

    /// An item that didn't fit, in the card that lists them: its name, then
    /// as it is in the bar.
    fn folded(&self, item: &Item, cx: &mut Context<Self>) -> Stateful<Div> {
        let id = SharedString::from(format!("status-folded-{}", item.row.file));
        let selector = id.to_string();
        let picture = match item.look() {
            Look::Picture => text().child(item.bar.clone()).into_any_element(),
            _ => warning(cx).into_any_element(),
        };
        self.with_menu(div(), item.entry(), cx)
            .id(id)
            .debug_selector(move || selector)
            .flex()
            .flex_col()
            .gap(style::space::S4)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(style::space::S16)
                    .child(
                        div()
                            .flex_none()
                            .text_color(match self.connected {
                                true => style::muted(),
                                false => style::faint(),
                            })
                            .child(item.name()),
                    )
                    .child(picture),
            )
            .children(self.failure(item, false, false, cx))
    }

    /// What went wrong with `item`'s program, under its name if `named`,
    /// and under a line if `ruled`.
    fn failure(
        &self,
        item: &Item,
        named: bool,
        ruled: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let trouble = item.health.trouble()?;
        let failure = Failure {
            file: item.row.file.clone(),
            path: item.row.path.clone(),
            error: trouble.error.clone(),
            stderr: trouble.stderr.clone(),
        };
        let age = (item.row.printed_ms).map(|ms| last_updated(ms, crate::sidebar::now_ms()));
        Some(
            div()
                .w(style::r(290.))
                .flex()
                .flex_col()
                .gap(style::space::S4)
                .when(ruled, |d| {
                    d.pt(style::space::S10)
                        .border_t_1()
                        .border_color(style::border())
                })
                .when(named, |d| {
                    d.child(
                        div()
                            .text_color(style::strong())
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(item.name()),
                    )
                })
                .child(
                    div()
                        .text_color(style::fail())
                        .child(SharedString::from(trouble.error.clone())),
                )
                .children(age.map(|age| {
                    div()
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child(age)
                }))
                .child(
                    div().flex().pt(style::space::S4).child(
                        crate::shell::button("status-ask", "Ask an agent to fix it")
                            .relative()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.close();
                                cx.emit(Asked::Fix(failure.clone()));
                                cx.notify();
                            }))
                            .children(crate::dev_control::maybe_target(|| "status-ask")),
                    ),
                ),
        )
    }
}

/// The items not switched off, in their order.
fn on(rows: &BTreeMap<String, StatusItemRow>) -> impl Iterator<Item = &StatusItemRow> {
    (rows.values()).filter(|r| r.state != StatusItemState::Off {})
}

fn click(file: &str, clicked: &Clicked, cx: &mut Context<StatusBar>) {
    cx.emit(Asked::Act {
        file: file.to_owned(),
        act: StatusItemAct::Click {
            id: clicked.id.clone(),
        },
    });
}

/// How old a picture printed at `ms` is, in words.
fn last_updated(ms: i64, now_ms: i64) -> String {
    let minutes = (now_ms - ms).max(0) / 60_000;
    let ago = match minutes {
        0 => return "Last updated just now".to_owned(),
        m if m < 60 => format!("{m} min"),
        m if m < 1440 => format!("{} h", m / 60),
        m if m < 2880 => "1 day".to_owned(),
        m => format!("{} days", m / 1440),
    };
    format!("Last updated {ago} ago")
}

/// The bar's text, beside the bar itself.
fn text() -> Div {
    div()
        .flex()
        .items_center()
        .ty(style::ty::CAPTION)
        .whitespace_nowrap()
        .text_color(style::muted())
}

fn separator() -> AnyElement {
    div()
        .h_full()
        .flex()
        .items_center()
        .child(super::sep())
        .into_any_element()
}

fn warning(cx: &App) -> Div {
    let glyph = icon(Icon::Warn, style::icon::I13).text_color(style::wait());
    beside_text(glyph, style::ty::CAPTION, cx)
}

/// An item that broke off before it had a picture.
fn name(item: &Item, connected: bool, cx: &App) -> Div {
    text()
        .gap(style::space::S5)
        .text_color(style::text2())
        .when(!connected, |d| d.opacity(0.5))
        .child(warning(cx))
        .child(item.name())
}

/// `view` drawn from the cache in a box of `size`.
fn cached<V: Render>(view: &Entity<V>, size: Size<Pixels>) -> AnyElement {
    let mut frame = div().flex_none().w(size.width).h(size.height);
    (AnyView::from(view.clone()).cached(frame.style().clone())).into_any_element()
}

/// The size `el` takes by itself, which `known` holds until it changes.
fn measured(
    known: &mut Natural,
    el: impl FnOnce() -> Div,
    window: &mut Window,
    cx: &mut App,
) -> Size<Pixels> {
    let rem = window.rem_size();
    match *known {
        Some((at, size)) if at == rem => size,
        _ => {
            let size = natural(el(), window, cx);
            *known = Some((rem, size));
            size
        }
    }
}

/// The size `el` takes by itself.
fn natural(el: Div, window: &mut Window, cx: &mut App) -> Size<Pixels> {
    let space = size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
    el.into_any_element().layout_as_root(space, window, cx)
}

/// Lays `card` out over everything, its bottom left a little above `at`.
fn place_card(
    card: Stateful<Div>,
    at: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let gap = style::space::S4.to_pixels(window.rem_size());
    let mut layer = div()
        .size_full()
        .child(
            deferred(
                anchored()
                    .anchor(Anchor::BottomLeft)
                    .position(point(at.x, at.y - gap))
                    .snap_to_window_with_margin(px(8.))
                    .child(card),
            )
            .with_priority(1),
        )
        .into_any_element();
    let space = window.viewport_size().map(AvailableSpace::Definite);
    layer.layout_as_root(space, window, cx);
    layer.prepaint_at(Point::default(), window, cx);
    layer
}

/// The widths that decide how many of the user's items the bar shows. All
/// of Chasm's own stay.
struct Fit<'a> {
    /// What is at either side, from its left, and whether it is an item.
    left: &'a [(Pixels, bool)],
    right: &'a [(Pixels, bool)],
    /// The width of the count of those that don't fit, which ends the left.
    more: Pixels,
    /// Between two neighbours, and at least between the sides.
    between: Pixels,
    apart: Pixels,
}

impl Fit<'_> {
    /// What each side shows with `n` items: those at the left go first, the
    /// last before the others, then those at the right from its inner end.
    fn shown(&self, n: usize) -> [Vec<usize>; 2] {
        let count = |side: &[(Pixels, bool)]| side.iter().filter(|(_, item)| *item).count();
        let of_right = n.min(count(self.right));
        let kept = |side: &[(Pixels, bool)], items: std::ops::Range<usize>| {
            let mut nth = 0;
            let keep = |&(_, (_, item)): &(usize, &(Pixels, bool))| {
                nth += usize::from(*item);
                !item || items.contains(&(nth - 1))
            };
            side.iter()
                .enumerate()
                .filter(keep)
                .map(|(i, _)| i)
                .collect()
        };
        let right = count(self.right);
        [
            kept(self.left, 0..n - of_right),
            kept(self.right, right - of_right..right),
        ]
    }

    /// The width of things side by side.
    fn row(&self, widths: impl Iterator<Item = Pixels>) -> Pixels {
        widths.enumerate().fold(Pixels::ZERO, |total, (i, width)| {
            let between = if i > 0 { self.between } else { Pixels::ZERO };
            total + between + width
        })
    }

    /// The room it all takes with `n` items and the count of the rest.
    fn need(&self, n: usize) -> Pixels {
        let [left, right] = self.shown(n);
        let more = (n < self.items()).then_some(self.more);
        let left = self.row(left.iter().map(|&i| self.left[i].0).chain(more));
        let right = self.row(right.iter().map(|&i| self.right[i].0));
        match left > Pixels::ZERO && right > Pixels::ZERO {
            true => left + self.apart + right,
            false => left + right,
        }
    }

    fn items(&self) -> usize {
        (self.left.iter().chain(self.right).filter(|(_, item)| *item)).count()
    }

    /// The most items that fit in `room`.
    fn most(&self, room: Pixels) -> usize {
        (0..=self.items())
            .rev()
            .find(|&n| self.need(n) <= room)
            .unwrap_or(0)
    }

    /// How many items to show in `room`: as many as before (`kept`; `None`
    /// is all) while they fit, and more only once `slack` is left over.
    fn choose(&self, room: Pixels, slack: Pixels, kept: Option<usize>) -> usize {
        let most = self.most(room);
        match kept {
            Some(kept) if kept < most && self.need(kept) <= room => {
                self.most(room - slack).max(kept)
            }
            _ => most,
        }
    }
}

impl Render for StatusBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bar = div()
            .w_full()
            .h(style::height::H26)
            .flex_none()
            .border_t_1()
            .border_color(style::border())
            .bg(style::panel())
            .overflow_hidden()
            .child(Strip(cx.entity()));
        crate::titlebar::fit_corners(bar)
    }
}

/// What is in the bar: which of the items fit is known only once the bar is
/// laid out.
struct Strip(Entity<StatusBar>);

impl Element for Strip {
    type RequestLayoutState = ();
    type PrepaintState = Vec<AnyElement>;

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
        let style = Style {
            size: size(gpui::relative(1.).into(), gpui::relative(1.).into()),
            ..Style::default()
        };
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        (self.0).update(cx, |bar, cx| bar.lay_out(bounds, window, cx))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        parts: &mut Vec<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        for part in parts {
            part.paint(window, cx);
        }
        if self.0.read(cx).awaits_move() {
            let bar = self.0.downgrade();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture {
                    let _ = bar.update(cx, |bar, cx| bar.moved(e.position, cx));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: (Pixels, bool) = (px(50.), true);
    const OWN: (Pixels, bool) = (px(100.), false);

    const fn fit<'a>(left: &'a [(Pixels, bool)], right: &'a [(Pixels, bool)]) -> Fit<'a> {
        Fit {
            left,
            right,
            more: px(20.),
            between: px(10.),
            apart: px(20.),
        }
    }

    #[test]
    fn items_fold_from_the_middle_of_the_bar_and_chasms_own_stay() {
        let (left, right) = ([OWN, ITEM, ITEM], [ITEM, OWN, ITEM]);
        let fit = fit(&left, &right);
        assert_eq!(fit.shown(4), [vec![0, 1, 2], vec![0, 1, 2]]);
        // Those at the left first, its last before the other.
        assert_eq!(fit.shown(3), [vec![0, 1], vec![0, 1, 2]]);
        assert_eq!(fit.shown(2), [vec![0], vec![0, 1, 2]]);
        // Then those at the right, the inner one first.
        assert_eq!(fit.shown(1), [vec![0], vec![1, 2]]);
        assert_eq!(fit.shown(0), [vec![0], vec![1]]);
        // 220 at either side, and what is between them.
        assert_eq!(fit.need(4), px(460.));
        // The count takes the place of an item: 100 + 50 + 20.
        assert_eq!(fit.need(3), px(190. + 20. + 220.));
        assert_eq!(fit.need(0), px(130. + 20. + 100.));
        assert_eq!(fit.choose(px(460.), px(24.), None), 4);
        assert_eq!(fit.choose(px(459.), px(24.), None), 3);
        assert_eq!(fit.choose(px(0.), px(24.), None), 0);
    }

    fn row(state: StatusItemState, printed_ms: i64) -> StatusItemRow {
        StatusItemRow {
            file: "buildbox.py".into(),
            path: "/Users/me/.config/chasm/statusbar/buildbox.py".into(),
            state,
            picture: None,
            printed_ms: Some(printed_ms),
            warnings: Vec::new(),
        }
    }

    fn failed() -> StatusItemState {
        StatusItemState::Failed {
            error: "exited with 1".into(),
            stderr: None,
            again_ms: None,
        }
    }

    const RUNNING: StatusItemState = StatusItemState::Running { since_ms: 0 };

    #[test]
    fn a_failure_shows_only_once_it_lasts() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut health = Health::default();
        health.observe(&row(failed(), 1), at(0));
        assert_eq!(health.settle(at(0)), Some(HOLD));
        // Up again after a second, with a new picture.
        health.observe(&row(RUNNING, 2), at(1000));
        assert_eq!(health.settle(at(1000)), None);
        assert!(health.0.is_none());

        // Up again without one: a failure still, but not one that shows.
        health.observe(&row(failed(), 2), at(5000));
        health.observe(&row(RUNNING, 2), at(6000));
        assert_eq!(health.settle(at(7500)), Some(Duration::from_millis(500)));
        assert!(health.trouble().is_none());
        assert_eq!(health.settle(at(8000)), None);
        assert!(health.0.is_none());
    }

    #[test]
    fn a_failure_that_shows_stays_through_starts_that_fail() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut health = Health::default();
        health.observe(&row(failed(), 1), at(0));
        assert_eq!(health.settle(at(2000)), None);
        assert!(health.trouble().is_some());
        health.observe(&row(RUNNING, 1), at(3000));
        health.settle(at(3000));
        assert!(health.trouble().is_some());
        health.observe(&row(failed(), 1), at(3100));
        health.settle(at(3100));
        assert!(health.trouble().is_some());
        health.observe(&row(StatusItemState::Waiting { again_ms: 0 }, 1), at(4000));
        assert!(health.trouble().is_none());
    }
}
