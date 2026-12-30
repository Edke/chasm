//! The timeline: the branch's commits over the files, from which what the
//! diff shows is chosen.
//!
//! chasmd reads the history ([`FetchReq::WorktreeHistory`]) as it reads the
//! files, and again as either moves; what was read stays up meanwhile. The
//! scope shown ([`ChangesView::scope`]) says which rows are chosen. One
//! picked shows in the timeline at once, and in the diff once its files are
//! read ([`ChangesView::next`]).
//!
//! What is chosen is followed as the branch changes: what was uncommitted
//! to the commit it became, a commit to the one it was rewritten as, and
//! what is gone to everything.

mod card;
mod draw;
mod keys;
mod menu;
mod rows;
mod split;

use gpui::ScrollHandle;

use super::*;
use chasm_protocol::{HistoryCommit, WorktreeHistory};

pub(super) use self::card::Card;
pub(super) use self::draw::{ARROW, bar_button, files_named, key_ring};
pub(super) use self::keys::Area;
pub(super) use self::keys::bindings;
pub use self::menu::CommitMenu;
pub(super) use self::rows::{Chosen, Row, Shown};
use self::rows::{detached, find, own, successor};
pub(super) use self::rows::{dirty, own_total};

/// The height of the row over the commits, in design pixels.
const TOP: f32 = 34.;
/// The height of the base's row.
const BASE: f32 = 35.;

/// Narrower than this, what the closed list's row says is shortened.
const TIGHT: f32 = 440.;

/// The most of the panel's height the list takes unless dragged: beside
/// the chat, and over the files' tree when maximised.
const SHARE: f32 = 0.32;
const SHARE_WIDE: f32 = 0.66;

/// How long the files of another scope are waited for with the ones before
/// them still up.
const SWITCH_WAIT: std::time::Duration = std::time::Duration::from_millis(600);

/// Histories of worktrees shown before that are kept, the latest last.
const HISTORIES: usize = 8;

/// An end of a range of the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    Work,
    Commit(String),
}

/// The commits a link asked to be shown, once the history tells whether
/// they are still there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wanted {
    scope: ChangeScope,
    /// What the link names, copied when they aren't.
    hash: String,
}

/// Whose history was read.
type Of = (WorktreeRef, Option<SessionId>);

#[derive(Default)]
pub(super) struct Timeline {
    history: Option<Box<WorktreeHistory>>,
    /// Why it couldn't be read.
    failed: Option<String>,
    /// The history asked for and not answered yet: one at a time.
    req: Option<(FetchId, FetchReq)>,
    /// It changed after `req` was asked: asks again.
    dirty: bool,
    kept: Vec<(Of, Box<WorktreeHistory>)>,
    /// The scope's turn was picked as the last one, which it follows.
    last: bool,
    /// The last step was towards the newer commits.
    newer: bool,
    /// Where the range chosen was begun.
    from: Option<End>,
    /// HEAD when what is uncommitted was last seen since the scope was
    /// chosen.
    work_on: Option<String>,
    /// The uncommitted changes went, and the history that tells where to
    /// is being read.
    emptied: Option<Changes>,
    wanted: Option<Wanted>,
    /// The commits shown by [`ChangesView::show_commit`], by hash, for what
    /// the history doesn't list. What a hash names never changes.
    named: HashMap<String, HistoryCommit>,
    /// A rebase asked for here stopped, and is to be shown once the history
    /// tells where.
    pub(super) stopping: bool,
    /// Asks for the scope picked to show though its files aren't read.
    switching: Option<Task<()>>,
    /// The base's row was opened or closed.
    base_open: Option<bool>,
    scroll: ScrollHandle,
    /// The row chosen is brought into view at the next frame.
    reveal: bool,
    /// The list's height is held at this content's, in design pixels, so
    /// what is read under it stays where it is.
    held: Option<f32>,
    /// The history to come is the first read since the panel came to the
    /// worktree.
    first: bool,
    /// The list as last drawn there.
    drawn: Option<Room>,
    /// The room the list had when that history came, which it keeps, so
    /// what shows under it stays where it is.
    room: Option<Room>,
    /// A press on a commit that may become a range.
    ranging: bool,
    split: split::Split,
    /// The card's whole message shows.
    body_open: bool,
    menu_open: bool,
    keys_open: bool,
    pub(super) area: Area,
    /// The keys were used last, not the pointer: where they are is marked.
    keyed: bool,
}

/// The room the commits take over the files.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Room {
    /// The closed list's row.
    Row,
    List(Pixels),
}

impl Timeline {
    /// The panel came to a worktree.
    pub(super) fn arrive(&mut self) {
        (self.first, self.drawn, self.room) = (true, None, None);
    }

    /// See [`ChangesView::abandon_reads`].
    pub(super) fn abandon_read(&mut self) {
        self.req = None;
        self.dirty = false;
    }

    /// There is no history yet, nor why there is none.
    pub(super) fn unread(&self) -> bool {
        self.history.is_none() && self.failed.is_none()
    }

    #[cfg(test)]
    pub(super) fn asked(&self) -> Option<FetchId> {
        self.req.as_ref().map(|(id, _)| *id)
    }

    /// The history as chasmd told it last.
    pub(super) fn history(&self) -> Option<&WorktreeHistory> {
        self.history.as_deref()
    }

    /// The scope's turn is the last one, and goes on to the next.
    pub(super) fn follows_last(&self) -> bool {
        self.last
    }

    /// Brings the row chosen into view at the next frame.
    pub(super) fn reveal(&mut self) {
        self.reveal = true;
    }

    fn show_body(&mut self) {
        self.body_open = true;
    }

    /// Lets the list take the height its rows need.
    pub(super) fn release(&mut self) {
        self.held = None;
        self.room = None;
    }
}

/// Reading the history.
impl ChangesView {
    fn history_want(&self) -> Option<FetchReq> {
        Some(FetchReq::WorktreeHistory {
            worktree: self.worktree.clone()?,
            session: self.recipient.as_ref().map(|r| r.id),
        })
    }

    /// Asks for the history again, once the one asked for before is
    /// answered.
    pub(super) fn read_history(&mut self, cx: &mut Context<Self>) {
        if self.history_want().is_none() {
            self.timeline.history = None;
            return;
        }
        if self.timeline.req.is_some() {
            self.timeline.dirty = true;
            return;
        }
        self.history_after_state(cx);
    }

    /// Asks for the history, the worktree's state having been told.
    pub(super) fn ask_history(&mut self, cx: &mut Context<Self>) {
        let Some(what) = self.history_want() else {
            return;
        };
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
        self.timeline.req = Some((id, what));
    }

    /// Takes the answer `fetched` if it is the history asked for.
    pub(super) fn history_fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) -> bool {
        let Some((_, asked)) = self.timeline.req.take_if(|(id, _)| *id == fetched.req) else {
            return false;
        };
        let again = std::mem::take(&mut self.timeline.dirty);
        if Some(&asked) != self.history_want().as_ref() {
            self.read_history(cx);
            return true;
        }
        match &fetched.body {
            Ok(FetchBody::WorktreeHistory { history }) => {
                self.timeline.failed = None;
                self.acting.history_told();
                self.take_history(history.clone(), cx);
                self.commit_told(cx);
                self.asked_told();
            }
            Ok(other) => self.timeline.failed = Some(format!("chasmd answered {other:?}")),
            Err(e) => self.timeline.failed = Some(fetch_error(e)),
        }
        if self.timeline.failed.is_some() {
            // Nothing tells whether it is there.
            if let Some(wanted) = self.timeline.wanted.take() {
                self.set_scope(wanted.scope, cx);
            }
        }
        // One read before the files were may not know of the commit yet.
        let older = again && self.timeline.history().is_some_and(dirty);
        if !older
            && let Some(changes) = self.timeline.emptied.take()
            && *self.scope_picked() == (ChangeScope::Uncommitted {})
        {
            self.listed(changes, cx);
        }
        if again {
            self.read_history(cx);
        }
        cx.notify();
        true
    }

    /// Shows `history`, and what was chosen where it is now.
    fn take_history(&mut self, history: Box<WorktreeHistory>, cx: &mut Context<Self>) {
        self.hold_above();
        if std::mem::take(&mut self.timeline.first) {
            self.timeline.room = self.timeline.drawn;
        }
        let was = self.timeline.history.replace(history);
        self.follow_comments(was.as_deref());
        if let Some(wanted) = self.timeline.wanted.take() {
            self.show_wanted(wanted, cx);
        } else {
            self.follow_scope(was.as_deref(), cx);
        }
        let now = self.timeline.history.as_deref().expect("just read");
        if let Some(End::Commit(oid)) = &self.timeline.from {
            self.timeline.from = successor(was.as_deref(), now, oid).map(End::Commit);
        }
        let conflicts = |history: Option<&WorktreeHistory>| {
            let rebase = history.and_then(|h| h.rebase.as_ref());
            rebase.map(|r| r.conflicts.clone()).unwrap_or_default()
        };
        if conflicts(was.as_deref()) != conflicts(self.timeline.history()) {
            let reading = self.reading();
            self.retree();
            self.relist();
            self.resume(reading, None);
        }
        // What the card says may have changed, and whether there is one.
        self.recard();
    }

    /// Brings the scope up to date with the history, `was` being the one
    /// before.
    fn follow_scope(&mut self, was: Option<&WorktreeHistory>, cx: &mut Context<Self>) {
        let Some(now) = self.timeline.history.as_deref() else {
            return;
        };
        let everything = ChangeScope::Branch {};
        let scope = self.scope_picked().clone();
        let stopped = now.rebase.is_some() && std::mem::take(&mut self.timeline.stopping);
        let to = match &scope {
            _ if stopped => (scope != ChangeScope::Stopped {}).then_some(ChangeScope::Stopped {}),
            // A stopped rebase is what there is to see to.
            ChangeScope::Branch {} | ChangeScope::From { .. }
                if self.scope_default && now.rebase.is_some() =>
            {
                Some(ChangeScope::Stopped {})
            }
            ChangeScope::Branch {} | ChangeScope::From { .. } => None,
            ChangeScope::Stopped {} => now.rebase.is_none().then_some(everything),
            ChangeScope::Uncommitted {} => {
                if now.uncommitted.is_none() {
                    // It couldn't be told.
                    return;
                }
                // The comment being written holds the files as they were.
                if dirty(now) || self.drafting.is_some() {
                    if self.drafting.is_none() {
                        self.timeline.work_on = now.head.clone();
                    }
                    return;
                }
                let became = (self.timeline.work_on.take())
                    .and_then(|head| {
                        own(now).iter().position(|c| c.oid == head).or_else(|| {
                            let fork = now.base.as_ref()?.fork.as_ref();
                            (fork == Some(&head)).then_some(own(now).len())
                        })
                    })
                    .filter(|new| *new > 0)
                    .map(|new| ChangeScope::Commits {
                        first: own(now)[new - 1].oid.clone(),
                        last: own(now)[0].oid.clone(),
                    });
                if let Some(commits) = became {
                    return self.rename_scope(commits, cx);
                }
                Some(everything)
            }
            ChangeScope::Commits { first, last } => {
                let ends = successor(was, now, first).zip(successor(was, now, last));
                match ends {
                    Some((f, l)) if (&f, &l) == (first, last) => None,
                    Some((first, last)) => {
                        return self.rename_scope(ChangeScope::Commits { first, last }, cx);
                    }
                    // One never listed was asked for by its hash.
                    None if was.is_none_or(|w| find(w, last).is_none()) => None,
                    None => Some(everything),
                }
            }
            ChangeScope::Since { first } => match (successor(was, now, first), own(now).first()) {
                (Some(first), Some(last)) if now.uncommitted.is_some() && !dirty(now) => {
                    let last = last.oid.clone();
                    return self.rename_scope(ChangeScope::Commits { first, last }, cx);
                }
                (Some(same), _) if same == *first => None,
                (Some(first), _) => return self.rename_scope(ChangeScope::Since { first }, cx),
                (None, _) => Some(everything),
            },
            // The timeline lists no last turn beside a stopped rebase.
            ChangeScope::Turn { .. } if self.timeline.last && now.rebase.is_some() => {
                Some(ChangeScope::Stopped {})
            }
            ChangeScope::Turn { .. } => {
                // The last turn is the one that changed something last.
                let shown = self.shown();
                let last = shown.filter(|_| self.timeline.last);
                (last.and_then(|s| s.scope_of(Row::Last))).filter(|last| *last != scope)
            }
        };
        if let Some(to) = to {
            let last = self.timeline.last && matches!(to, ChangeScope::Turn { .. });
            self.set_scope(to, cx);
            self.timeline.last = last;
        }
    }

    /// The scope shown is now called `scope`: the same changes, or nearly,
    /// so what is up stays up while they are read. A commit's patches are
    /// read once, and these may be from before the last edit in it.
    fn rename_scope(&mut self, scope: ChangeScope, cx: &mut Context<Self>) {
        if self.next.is_some() {
            return self.set_scope(scope, cx);
        }
        self.scope = scope;
        self.follow_review(cx);
        for patch in self.patches.values_mut() {
            if let Patch::Ready { stale, .. } = patch {
                *stale = true;
            }
        }
        self.timeline.emptied = None;
        self.refresh_files(cx);
    }

    /// The comments on commits rewritten since `was` go to what those are
    /// now, whose lines they are found among as its files are read.
    fn follow_comments(&mut self, was: Option<&WorktreeHistory>) {
        let (Some(was), Some(now), Some(worktree)) =
            (was, self.timeline.history.as_deref(), &self.worktree)
        else {
            return;
        };
        let moved = |home: &Option<ChangeScope>| {
            let to = |oid: &String| successor(Some(was), now, oid);
            let scope = match home.as_ref()? {
                ChangeScope::Commits { first, last } => ChangeScope::Commits {
                    first: to(first)?,
                    last: to(last)?,
                },
                ChangeScope::Since { first } => ChangeScope::Since { first: to(first)? },
                _ => return None,
            };
            (Some(&scope) != home.as_ref()).then_some(scope)
        };
        let comments = self.comments.get(worktree);
        let saved: Vec<_> = (comments.into_iter().flatten())
            .filter_map(|c| Some((c.id, moved(&c.home)?)))
            .collect();
        let draft = self.drafting.as_ref().and_then(|d| moved(&d.home));
        for (id, home) in saved {
            let label = self.label_of(&home);
            let list = (self.worktree.as_ref()).and_then(|w| self.comments.get_mut(w));
            if let Some(comment) = list.into_iter().flatten().find(|c| c.id == id) {
                (comment.home, comment.scope) = (Some(home), label);
            }
        }
        if let Some(home) = draft {
            let label = self.label_of(&home);
            if let Some(drafting) = &mut self.drafting {
                (drafting.home, drafting.scope) = (Some(home), label);
            }
        }
    }

    /// Whether the uncommitted changes going may be a commit's doing, which
    /// a history read after `changes` will tell: they wait for it.
    pub(super) fn await_history(&mut self, changes: &Changes, cx: &mut Context<Self>) -> bool {
        let gone = *self.scope_picked() == (ChangeScope::Uncommitted {})
            && self.next.is_none()
            && changes.files.is_empty()
            && !self.files().is_empty();
        let wait = gone
            && (self.timeline.req.is_some()
                || self.acting.history_due()
                || self.timeline.history().is_some_and(dirty));
        self.timeline.emptied = wait.then(|| changes.clone());
        if wait && !self.acting.history_due() {
            self.read_history(cx);
        }
        wait
    }

    /// Keeps the history of the worktree the panel leaves and shows what
    /// was kept of `to`'s.
    pub(super) fn swap_history(&mut self, left: Option<Of>, to: Option<Of>) {
        let timeline = &mut self.timeline;
        // Another agent of the worktree has the same commits, but not the
        // same last turn.
        let same = (left.as_ref().zip(to.as_ref()))
            .filter(|((left, _), (to, _))| left == to)
            .and(timeline.history.clone())
            .map(|mut history| {
                history.last_turn = None;
                history
            });
        if let (Some(of), Some(history)) = (left, timeline.history.take()) {
            timeline.kept.retain(|(o, _)| *o != of);
            timeline.kept.push((of, history));
            if timeline.kept.len() > HISTORIES {
                timeline.kept.remove(0);
            }
        }
        timeline.failed = None;
        timeline.held = None;
        timeline.work_on = None;
        timeline.emptied = None;
        timeline.last = false;
        timeline.from = None;
        let at = (to.as_ref()).and_then(|to| timeline.kept.iter().position(|(of, _)| of == to));
        let other = || {
            let (worktree, _) = to.as_ref()?;
            let (_, history) = timeline.kept.iter().rfind(|((w, _), _)| w == worktree)?;
            let mut history = history.clone();
            history.last_turn = None;
            Some(history)
        };
        timeline.history = match at {
            Some(at) => Some(timeline.kept.remove(at).1),
            None => same.or_else(other),
        };
        timeline.scroll.set_offset(Default::default());
    }

    /// The worktree is another: nothing opened in the last one's list is.
    pub(super) fn reset_timeline(&mut self) {
        self.timeline.base_open = None;
        self.timeline.wanted = None;
        self.timeline.stopping = false;
        self.timeline.body_open = false;
    }
}

/// What is chosen.
impl ChangesView {
    /// The scope picked: the one shown, or the one whose files are being
    /// read to be shown.
    pub(super) fn scope_picked(&self) -> &ChangeScope {
        self.next.as_ref().unwrap_or(&self.scope)
    }

    /// The history with what is picked of it.
    pub(super) fn shown(&self) -> Option<Shown<'_>> {
        self.shown_of(self.scope_picked())
    }

    /// The history with `scope` chosen.
    fn shown_of<'a>(&'a self, scope: &'a ChangeScope) -> Option<Shown<'a>> {
        let history = self.timeline.history.as_deref()?;
        Some(Shown {
            history,
            scope,
            last: self.timeline.last,
            session: self.recipient.as_ref().map(|r| r.id),
            by_turn: self.by_turn,
            open: self.timeline_open(),
            base_open: self.base_open(history),
        })
    }

    /// The history with the scope the diff shows, which is behind the one
    /// picked while that is read.
    pub(super) fn drawn(&self) -> Option<Shown<'_>> {
        self.shown_of(&self.scope)
    }

    /// The panel covers the tabs with room for the files beside the diff.
    pub(super) fn wide(&self) -> bool {
        let width = self.panel_width();
        self.maximised && (width <= px(0.) || width >= px(780.))
    }

    pub(super) fn tight(&self) -> bool {
        let width = self.panel_width();
        width > px(0.) && width < px(TIGHT)
    }

    /// The commits are listed: as chosen for the layout, else over the
    /// tabs, and beside the chat only where there is nothing to fold away.
    pub(super) fn timeline_open(&self) -> bool {
        let chosen = match self.wide() {
            true => self.open_wide,
            false => self.open_beside,
        };
        let folds = |h: &WorktreeHistory| {
            h.rebase.is_none() && !detached(h) && (!own(h).is_empty() || dirty(h))
        };
        chosen.unwrap_or_else(|| {
            let shut =
                |h: &WorktreeHistory| h.rebase.is_none() && self.timeline.room == Some(Room::Row);
            let history = self.timeline.history.as_deref();
            self.wide() || history.is_some_and(|h| !folds(h) && !shut(h))
        })
    }

    pub(super) fn toggle_timeline(&mut self, cx: &mut Context<Self>) {
        let open = Some(!self.timeline_open());
        match self.wide() {
            true => self.open_wide = open,
            false => self.open_beside = open,
        }
        self.timeline.reveal = true;
        self.release_above();
        self.store_prefs(cx);
        cx.notify();
    }

    fn base_open(&self, history: &WorktreeHistory) -> bool {
        !detached(history)
            && (self.timeline.base_open)
                .unwrap_or(history.rebase.is_none() && own(history).is_empty() && !dirty(history))
    }

    pub(super) fn toggle_base(&mut self, cx: &mut Context<Self>) {
        let Some(history) = self.timeline.history.as_deref() else {
            return;
        };
        if detached(history) {
            return;
        }
        let open = !self.base_open(history);
        self.timeline.base_open = Some(open);
        self.release_above();
        if open {
            self.show_base();
        }
        cx.notify();
    }

    /// Opens the list with what the base has that the branch lacks.
    fn go_to_base(&mut self, cx: &mut Context<Self>) {
        self.timeline.base_open = Some(true);
        if !self.timeline_open() {
            self.toggle_timeline(cx);
        }
        self.timeline.reveal = false;
        self.show_base();
        cx.notify();
    }

    /// Scrolls the list so the base's row is at its top.
    fn show_base(&mut self) {
        let Some(shown) = self.shown() else { return };
        let rows = shown.rows();
        let to = rows.iter().take_while(|row| **row != Row::Base);
        // What is above is held over the top, so one row more shows.
        let top: f32 = to.map(|row| row.height()).sum::<f32>() - TOP - 26.;
        self.timeline.split.scroll_to = Some(top.max(0.));
    }

    /// Lists commits under the turns that made them, or not. A turn chosen
    /// by its heading becomes its commits.
    pub(super) fn toggle_by_turn(&mut self, cx: &mut Context<Self>) {
        let commits = match self.shown() {
            Some(shown) if self.by_turn && matches!(shown.chosen(), Chosen::Turn(_)) => {
                shown.span().and_then(|(new, old)| shown.between(new, old))
            }
            _ => None,
        };
        self.by_turn = !self.by_turn;
        self.release_above();
        if let Some(commits) = commits {
            self.set_scope(commits, cx);
        }
        self.timeline.reveal = true;
        self.store_prefs(cx);
        cx.notify();
    }

    /// Chooses `row`, or with `extend` the range from where it was begun to
    /// it.
    pub(super) fn choose(&mut self, row: Row, extend: bool, cx: &mut Context<Self>) {
        let Some(shown) = self.shown() else { return };
        let end = |place: usize| match place.checked_sub(1) {
            None => End::Work,
            Some(at) => End::Commit(shown.own()[at].oid.clone()),
        };
        let place = shown.place_of(row);
        let begun = self.begun_at(&shown).or_else(|| Some(shown.span()?.1));
        let (scope, from) = match (extend, begun, place) {
            (true, Some(from), Some(to)) => (shown.between(from, to), Some(end(from))),
            _ => (shown.scope_of(row), place.map(end)),
        };
        let Some(scope) = scope else { return };
        self.show_changes(cx);
        self.timeline.body_open = false;
        self.set_scope(scope, cx);
        self.timeline.from = from;
        self.timeline.last = row == Row::Last;
        self.timeline.reveal = true;
        cx.notify();
    }

    /// The place in the branch the range chosen was begun at.
    fn begun_at(&self, shown: &Shown) -> Option<usize> {
        let at = match self.timeline.from.as_ref()? {
            End::Work => 0,
            End::Commit(oid) => shown.own().iter().position(|c| c.oid == *oid)? + 1,
        };
        let (new, old) = shown.span()?;
        (at == new || at == old).then_some(at)
    }

    /// The row the keys are on.
    fn cursor(&self) -> Option<Row> {
        let shown = self.shown()?;
        shown.cursor(self.begun_at(&shown))
    }

    /// The row [`Self::step_commit`] goes to.
    fn step_to(&self, older: bool, extend: bool) -> Option<Row> {
        let shown = self.shown()?;
        shown.step(older, extend, self.begun_at(&shown))
    }

    /// What another step the way of the last one would show.
    pub(super) fn step_scope(&self) -> Option<ChangeScope> {
        let row = self.step_to(!self.timeline.newer, false)?;
        self.shown()?.scope_of(row)
    }

    /// Chooses the next row towards the older commits or the newer.
    pub(super) fn step_commit(&mut self, older: bool, extend: bool, cx: &mut Context<Self>) {
        self.timeline.newer = !older;
        if let Some(row) = self.step_to(older, extend) {
            self.choose(row, extend, cx);
        }
    }

    /// Shows `scope` in place of what is up: at once if it was up before,
    /// else once its files are read, or in a moment without them.
    pub(super) fn switch_scope(&mut self, scope: ChangeScope, cx: &mut Context<Self>) {
        self.timeline.last = false;
        self.timeline.from = None;
        self.timeline.emptied = None;
        // What is picked now goes before commits still waited for.
        self.timeline.wanted = None;
        let history = self.timeline.history().filter(|h| dirty(h));
        self.timeline.work_on = history.and_then(|h| h.head.clone());
        self.release_above();
        let kept = (self.kept.iter())
            .any(|k| Some(&k.worktree) == self.worktree.as_ref() && k.scope == scope);
        let up = matches!(self.listing, Listing::Ready(_)) && self.viewing.is_none();
        if scope == self.scope || kept || !up {
            self.enter_scope(scope, cx);
            // What commits changed stays as it was read.
            if !(settled(&self.scope) && matches!(self.listing, Listing::Ready(_))) {
                self.refresh_files(cx);
            }
            return self.read_ahead(cx);
        }
        // A turn's file still waited for was of the scope left.
        if matches!(self.going, Some((_, Goal::TurnFile))) {
            self.going = None;
        }
        self.next = Some(scope);
        self.timeline.switching = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SWITCH_WAIT).await;
            this.update(cx, |this, cx| {
                if let Some(scope) = this.next.clone() {
                    this.enter_scope(scope, cx);
                    cx.notify();
                }
            })
            .ok();
        }));
        self.refresh_files(cx);
        cx.notify();
    }

    /// Drops the scope picked whose files aren't read.
    pub(super) fn drop_next(&mut self) {
        self.next = None;
        self.timeline.switching = None;
    }

    /// The scope a worktree is first shown at.
    pub(super) fn first_scope(&self) -> ChangeScope {
        match self.timeline.history().is_some_and(|h| h.rebase.is_some()) {
            true => ChangeScope::Stopped {},
            false => self.departure.scope().unwrap_or(ChangeScope::Branch {}),
        }
    }

    /// The diff shows `scope` from here on.
    pub(super) fn enter_scope(&mut self, scope: ChangeScope, cx: &mut Context<Self>) {
        // Asked for since this scope was picked, a turn's file is of it.
        let going = (self
            .going
            .take_if(|(_, goal)| matches!(goal, Goal::TurnFile)))
        .filter(|_| self.next.as_ref() == Some(&scope));
        self.drop_next();
        if scope != self.scope {
            self.put_away(cx);
            self.going = going.or(self.going.take());
            self.scope = scope;
            self.restore();
            self.recard();
            self.follow_review(cx);
            self.arrive(cx);
        }
    }

    /// Shows the commits `scope` names if they are in the branch or its
    /// base's list; else says so with an event, for `hash` to be copied.
    /// Commits missing from a history that is being read again wait for it.
    pub fn show_commits(&mut self, scope: ChangeScope, hash: String, cx: &mut Context<Self>) {
        let wanted = Wanted { scope, hash };
        let known = self.timeline.history.is_some() && !self.reading_history();
        match known || self.lists(&wanted.scope) {
            true => self.show_wanted(wanted, cx),
            false => self.timeline.wanted = Some(wanted),
        }
    }

    /// Shows `commit`, which the worktree's repository has, whether or not
    /// the history lists it.
    pub fn show_commit(&mut self, commit: HistoryCommit, cx: &mut Context<Self>) {
        self.show_run(vec![commit], cx);
    }

    /// Shows the commits of `run`, each the first parent of the one before
    /// it, as [`Self::show_commit`] shows one.
    pub fn show_run(&mut self, run: Vec<HistoryCommit>, cx: &mut Context<Self>) {
        let (Some(last), Some(first)) = (run.first(), run.last()) else {
            return;
        };
        let scope = ChangeScope::Commits {
            first: first.oid.clone(),
            last: last.oid.clone(),
        };
        let named = run.into_iter().map(|c| (c.oid.clone(), c));
        self.timeline.named.extend(named);
        self.timeline.wanted = None;
        self.show_scope(scope, cx);
        self.timeline.reveal = true;
        cx.notify();
    }

    /// The commit `scope` is, shown by its hash, that the history read
    /// doesn't list.
    fn unlisted(&self, scope: &ChangeScope) -> Option<&HistoryCommit> {
        let ChangeScope::Commits { first, last } = scope else {
            return None;
        };
        let listed = (self.timeline.history()).is_some_and(|h| find(h, last).is_some());
        (self.timeline.named.get(last)).filter(|_| first == last && !listed)
    }

    fn show_wanted(&mut self, wanted: Wanted, cx: &mut Context<Self>) {
        match self.lists(&wanted.scope) {
            true => {
                self.show_scope(wanted.scope, cx);
                self.timeline.reveal = true;
            }
            false => cx.emit(ChangesEvent::NoCommit(wanted.hash)),
        }
    }

    /// Whether the history read lists the commits of `scope`; false while
    /// none is read.
    pub fn lists(&self, scope: &ChangeScope) -> bool {
        self.shown_of(scope)
            .is_some_and(|shown| shown.chosen() != Chosen::Elsewhere)
    }

    /// Whether a history was read and isn't being read again, so
    /// [`Self::lists`] knows.
    pub fn knows_commits(&self, worktree: &WorktreeRef) -> bool {
        self.worktree.as_ref() == Some(worktree)
            && self.timeline.history.is_some()
            && !self.reading_history()
    }

    /// The history is asked for, or about to be.
    fn reading_history(&self) -> bool {
        self.timeline.req.is_some() || self.acting.history_due()
    }
}

/// Keeping what is read in the diff where it is on screen.
impl ChangesView {
    /// The lists over the diff keep their heights from here on while it is
    /// scrolled, as their rows come and go. At its top they are free: there
    /// the change is what is looked at.
    pub(super) fn hold_above(&mut self) {
        let top = self.list.logical_scroll_top();
        // Nothing is being read before the files are listed.
        let reading = matches!(self.listing, Listing::Ready(_))
            && (top.item_ix > 0 || top.offset_in_item > px(0.));
        if self.wide() || !reading {
            (self.tree_held, self.timeline.held) = (None, None);
            return;
        }
        self.tree_held.get_or_insert(self.tree_shown.len());
        if let Some(shown) = self.shown() {
            let height = shown.rows().iter().map(|r| r.height()).sum();
            self.timeline.held.get_or_insert(height);
        }
    }

    /// The lists over the diff take the heights their rows need.
    pub(super) fn release_above(&mut self) {
        self.tree_held = None;
        self.timeline.release();
    }
}

/// How long ago `ms` was, in words.
fn long_ago(ms: i64, now_ms: i64) -> String {
    let minutes = (now_ms - ms).max(0) / 60_000;
    let of = |n: i64, one, many| format!("{} ago", plural(n as usize, one, many));
    match minutes {
        0 => "just now".to_owned(),
        m if m < 60 => format!("{m} min ago"),
        m if m < 1440 => of(m / 60, "hour", "hours"),
        m => of(m / 1440, "day", "days"),
    }
}
