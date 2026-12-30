//! What the panel does to the branch: discard, rebase, push and what goes
//! with them. chasmd does the writes ([`chasm_protocol::GitAct`]), each
//! naming what the user saw, and refuses one that names something else.
//!
//! What was seen is a [`GitState`], read before the history and the files
//! that show with it, so whatever moves in between only has a write
//! refused. What commits changed is read without it: it never moves, and no
//! write names it. Each keeps the state it was read after: the commits
//! ([`Acting::history_seen`]), the files' list ([`Acting::listing_seen`])
//! and every patch ([`Source::seen`]). A refused write reads all of it
//! again and is never sent again by itself.
//!
//! The shell does what is the app's own: merging, the rebase, which other
//! places start too, toasts and banners. It tells the panel what it knows
//! of the worktree ([`Standing`]).

pub(super) mod bar;
mod commit;
mod strips;

use std::rc::Rc;

use chasm_protocol::{
    Action, Created, Discard, GitAct, GitDone, GitRefused, GitState, PullRequest, Rejection,
    Returned, SeenFile, SeenRebase, SeenRemote,
};

use self::bar::Naming;
use super::*;
use crate::actions::draft::describe;

pub(super) use self::bar::bindings;

/// What the shell knows of the worktree shown that the panel doesn't.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Standing {
    /// chasmd can't be asked for anything now.
    pub offline: bool,
    pub pr: Option<PullRequest>,
    /// The rebase or merge under way, as the base's row says it.
    pub busy: Option<String>,
    /// The branch's commits landed in the base, and it has none since.
    pub landed: bool,
    /// An agent in a turn there, by its harness's name.
    pub working: Option<&'static str>,
    /// The agent a new chat there starts, by name, while it has none.
    pub starts: Option<&'static str>,
    /// Its branch, its HEAD, and the commits it has past its base, as the
    /// sidebar has them: for what shows before its history is read.
    pub branch: Option<String>,
    pub head: Option<String>,
    pub commits: usize,
}

/// Something done that can be undone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitUndo {
    pub worktree: WorktreeRef,
    pub id: ActionId,
    /// It was a rebase, not a discard.
    pub rebase: bool,
    /// What was said when it was done.
    pub said: String,
}

/// Why something can't be done now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Blocked {
    /// For a menu.
    pub short: String,
    /// For a tooltip.
    pub tip: String,
}

/// A write under way.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Doing {
    Discard { said: String },
    Undo(GitUndo),
    PutBack { rebase: ActionId },
    Continue { onto: String },
    Abort,
    Push { commits: usize, replace: bool },
    Branch,
}

impl Doing {
    /// What didn't happen.
    fn failed(&self) -> &'static str {
        match self {
            Self::Discard { .. } => "Nothing was discarded",
            Self::Undo(_) => "Nothing was undone",
            Self::PutBack { .. } => "Nothing was put back",
            Self::Continue { .. } => "The rebase didn't go on",
            Self::Abort => "The rebase wasn't stopped",
            Self::Push { .. } => "Nothing was pushed",
            Self::Branch => "The branch wasn't created",
        }
    }

    fn says(&self) -> &'static str {
        match self {
            Self::Discard { .. } => "discarding",
            Self::Undo(_) => "undoing",
            Self::PutBack { .. } => "putting changes back",
            Self::Continue { .. } => "rebasing",
            Self::Abort => "stopping the rebase",
            Self::Push { .. } => "pushing",
            Self::Branch => "creating the branch",
        }
    }
}

/// A patch of uncommitted changes as chasmd gave it, to discard its hunks.
pub(super) struct Source {
    hunks: Vec<chasm_model::Hunk>,
    within: Vec<String>,
    /// Its end was cut off: the last hunk isn't whole.
    cut: bool,
    /// The state read before it.
    seen: Option<Rc<GitState>>,
}

impl Source {
    pub(super) fn of(patch: &FilePatch, seen: Option<Rc<GitState>>) -> Option<Rc<Self>> {
        let FilePatch::Hunks {
            hunks,
            within,
            truncated,
            ..
        } = patch
        else {
            return None;
        };
        Some(Rc::new(Source {
            hunks: hunks.clone(),
            within: within.clone(),
            cut: *truncated,
            seen,
        }))
    }

    pub(super) fn approx_bytes(&self) -> usize {
        let hunks: usize = self
            .hunks
            .iter()
            .map(|h| {
                std::mem::size_of::<chasm_model::Hunk>()
                    + h.lines
                        .iter()
                        .map(|l| l.len() + std::mem::size_of::<String>())
                        .sum::<usize>()
            })
            .sum();
        let within: usize = self
            .within
            .iter()
            .map(|w| w.len() + std::mem::size_of::<String>())
            .sum();
        hunks + within
    }

    /// What hunk `k` is called: the function it is in, else its first line
    /// changed.
    fn name(&self, k: usize) -> String {
        if let Some(within) = self.within.get(k).filter(|w| !w.is_empty()) {
            return within.clone();
        }
        let Some(hunk) = self.hunks.get(k) else {
            return String::new();
        };
        let (mut old, mut new) = (hunk.old_start, hunk.new_start);
        for line in &hunk.lines {
            match line.as_bytes().first() {
                Some(b'+') => return format!("line {new}"),
                Some(b'-') => return format!("line {old}"),
                _ => (old, new) = (old + 1, new + 1),
            }
        }
        format!("line {new}")
    }
}

#[derive(Default)]
pub(super) struct Acting {
    /// The worktree's state as chasmd told it last.
    state: Option<Rc<GitState>>,
    /// The state asked for and not answered yet: one at a time.
    req: Option<(FetchId, FetchReq)>,
    /// Something was wanted again after `req` was asked: asks again.
    again: bool,
    /// What to ask for once the state is told.
    history_due: bool,
    files_due: bool,
    /// The states told before the history and the list asked for.
    history_after: Option<Rc<GitState>>,
    listing_after: Option<Rc<GitState>>,
    /// Those told before the ones shown.
    history_seen: Option<Rc<GitState>>,
    listing_seen: Option<Rc<GitState>>,
    /// What is under way, one at a time in a worktree.
    doing: HashMap<WorktreeRef, Doing>,
    /// What was said of what was done since the app started and can be
    /// undone.
    said: HashMap<ActionId, String>,
    /// The files in which changes set aside conflict, by their rebase.
    clashes: HashMap<ActionId, Vec<String>>,
    /// The worktree whose rebase was carried on to its end, and what to
    /// say once chasmd tells how to undo it.
    finished: Option<(WorktreeRef, String)>,
    /// The rebase an agent was asked to finish: its worktree, and the
    /// branch's commit before it.
    asked: Option<(WorktreeRef, Option<String>)>,
    commit: commit::Commit,
    /// The branch being named for a detached HEAD.
    naming: Option<Naming>,
    standing: Standing,
    /// The base's menu is open.
    menu_open: bool,
}

impl Acting {
    /// The history is asked for, or about to be.
    pub(super) fn history_due(&self) -> bool {
        self.history_due
    }

    /// See [`ChangesView::abandon_reads`].
    pub(super) fn abandon_read(&mut self) {
        self.req = None;
        self.again = false;
        self.history_due = false;
        self.files_due = false;
    }

    pub(super) fn standing(&self) -> &Standing {
        &self.standing
    }

    pub(super) fn files_due(&self) -> bool {
        self.files_due
    }

    pub(super) fn state(&self) -> Option<Rc<GitState>> {
        self.state.clone()
    }

    /// The history asked for before is what shows from here on.
    pub(super) fn history_told(&mut self) {
        self.history_seen = self.history_after.take();
    }

    /// The list asked for before is what shows from here on.
    pub(super) fn listing_told(&mut self) {
        self.listing_seen = self.listing_after.take();
    }

    /// The list shown is one kept from before, or none.
    pub(super) fn listing_unseen(&mut self) {
        self.listing_seen = None;
    }

    #[cfg(test)]
    pub(super) fn asked(&self) -> Option<FetchId> {
        self.req.as_ref().map(|(id, _)| *id)
    }
}

/// Reading the state, and what is read after it.
impl ChangesView {
    /// Asks for the history once the state is told.
    pub(super) fn history_after_state(&mut self, cx: &mut Context<Self>) {
        let again = std::mem::replace(&mut self.acting.history_due, true);
        self.ask_state(again, cx);
    }

    /// Asks for the files once the state is told, or at once for those of
    /// commits.
    pub(super) fn files_after_state(&mut self, cx: &mut Context<Self>) {
        if settled(self.scope_picked()) {
            self.acting.files_due = false;
            self.acting.listing_after = None;
            return self.ask_files(cx);
        }
        let again = std::mem::replace(&mut self.acting.files_due, true);
        self.ask_state(again, cx);
    }

    /// Everything is about to be read again: a state on its way may be from
    /// before what has it read, so it is asked for again. With no count of
    /// the changes to wait past, the state brings the one from before it
    /// all.
    pub(super) fn state_behind(&mut self) {
        self.acting.again |= self.acting.req.is_some();
        self.uncounted = self.moved.is_none();
    }

    /// Asks for the state unless it is asked for already. An answer on its
    /// way may be from before what has it asked for `again`.
    fn ask_state(&mut self, again: bool, cx: &mut Context<Self>) {
        let Some(worktree) = self.worktree.clone() else {
            return;
        };
        let what = FetchReq::GitState { worktree };
        if self.acting.req.is_some() {
            self.acting.again |= again;
            return;
        }
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
        self.acting.req = Some((id, what));
        self.acting.again = false;
    }

    /// Takes the answer `fetched` if it is the state asked for, and asks
    /// for what waited for it.
    pub(super) fn state_fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) -> bool {
        let Some((_, asked)) = self.acting.req.take_if(|(id, _)| *id == fetched.req) else {
            return false;
        };
        let current = (self.worktree.as_ref()).is_some_and(|w| {
            asked
                == FetchReq::GitState {
                    worktree: w.clone(),
                }
        });
        if std::mem::take(&mut self.acting.again) || !current {
            self.ask_state(false, cx);
            return true;
        }
        let (state, moved) = match &fetched.body {
            Ok(FetchBody::GitState { state, moved }) => (Some(Rc::new((**state).clone())), *moved),
            // What there is still shows; nothing can be done to it.
            _ => (None, None),
        };
        self.acting.state = state;
        if std::mem::take(&mut self.acting.history_due) {
            self.acting.history_after = self.acting.state.clone();
            self.ask_history(cx);
        }
        if std::mem::take(&mut self.acting.files_due) {
            self.acting.listing_after = self.acting.state.clone();
            self.ask_files(cx);
        }
        self.count_from(moved, cx);
        self.say_finished(cx);
        cx.notify();
        true
    }

    /// Forgets what was seen of the worktree the panel leaves.
    pub(super) fn reset_acting(&mut self) {
        let acting = &mut self.acting;
        acting.state = None;
        acting.history_seen = None;
        acting.listing_seen = None;
        acting.history_after = None;
        acting.listing_after = None;
        acting.naming = None;
        acting.menu_open = false;
    }

    /// Takes what the shell knows of the worktree.
    pub fn set_standing(&mut self, standing: Standing, cx: &mut Context<Self>) {
        if standing == self.acting.standing {
            return;
        }
        let was = std::mem::replace(&mut self.acting.standing, standing);
        // Its end changed the branch or its base.
        if was.busy.is_some() && self.acting.standing.busy.is_none() && self.worktree.is_some() {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// The state the user acts on: from before the files shown, or before
    /// the commits where the files shown never change.
    fn seen(&self) -> Option<&Rc<GitState>> {
        let files = (self.acting.listing_seen.as_ref())
            .filter(|_| !settled(&self.scope) && matches!(self.listing, Listing::Ready(_)));
        files.or(self.acting.history_seen.as_ref())
    }
}

/// What can be done now.
impl ChangesView {
    /// What is under way in the worktree, as the base's row says it.
    pub(super) fn under_way(&self) -> Option<String> {
        let doing = (self.worktree.as_ref()).and_then(|w| self.acting.doing.get(w));
        (doing.map(|d| d.says().to_owned())).or_else(|| self.acting.standing.busy.clone())
    }

    /// The agent at work in the worktree, by name.
    pub(super) fn at_work(&self) -> Option<&'static str> {
        let own = self.recipient.as_ref().filter(|r| r.working);
        own.map(|r| r.harness.map_or("The agent", crate::harness::short_name))
            .or(self.acting.standing.working)
    }

    /// Why nothing at all can be done now.
    fn held_up(&self) -> Option<Blocked> {
        if self.acting.standing.offline {
            return Some(Blocked {
                short: "not connected".into(),
                tip: "Chasm isn't connected to chasmd".into(),
            });
        }
        if let Some(what) = self.under_way() {
            return Some(Blocked {
                tip: format!("Wait: {what}"),
                short: what,
            });
        }
        self.seen().is_none().then(|| Blocked {
            short: "reading".into(),
            tip: "The changes are still being read".into(),
        })
    }

    /// Why the files can't be written now.
    pub(super) fn blocked(&self) -> Option<Blocked> {
        self.held_up().or_else(|| {
            self.at_work().map(|name| Blocked {
                short: format!("{name} is working"),
                tip: format!("{name} is working. Try again when the turn ends"),
            })
        })
    }

    fn in_rebase(&self) -> bool {
        (self.timeline.history()).is_some_and(|h| h.rebase.is_some())
    }

    /// The files shown are the uncommitted ones, which can be discarded.
    pub(super) fn discards(&self) -> bool {
        self.scope == (ChangeScope::Uncommitted {}) && !self.in_rebase() && !self.files().is_empty()
    }

    /// Why the file at `index` can't be discarded now.
    pub(super) fn discard_blocked(&self, index: usize) -> Option<Blocked> {
        self.blocked().or_else(|| {
            let path = &self.files().get(index)?.path;
            let seen = self.acting.listing_seen.as_ref()?;
            (seen.omitted > 0 && !seen.files.iter().any(|f| f.path == *path)).then(|| Blocked {
                short: "too many files".into(),
                tip: "Too many files changed to discard this one".into(),
            })
        })
    }

    /// For the menu of the file at `index`; none where it has no Discard.
    pub(super) fn file_discards(&self, index: usize) -> Option<Discards> {
        (self.discards()).then_some(())?;
        self.offered(self.discard_blocked(index))
    }

    /// For the menu of the uncommitted changes.
    pub(super) fn all_discards(&self) -> Option<Discards> {
        (!self.in_rebase()).then_some(())?;
        self.offered(self.blocked())
    }

    fn offered(&self, blocked: Option<Blocked>) -> Option<Discards> {
        Some(Discards {
            worktree: self.worktree.clone()?,
            blocked: blocked.map(|why| why.short),
        })
    }

    /// The patch of the file at `index`, if its hunks can be discarded one
    /// by one: only a file that was there before has any to keep, and with
    /// whitespace ignored they aren't those of the file.
    pub(super) fn hunks_of(&self, index: usize) -> Option<&Rc<Source>> {
        let file = self.files().get(index).filter(|_| self.discards())?;
        match self.patches.get(&file.path) {
            Some(Patch::Ready { source, .. }) if matches!(file.status, 'M' | 'R') => {
                source.as_ref().filter(|s| !s.hunks.is_empty())
            }
            _ => None,
        }
    }

    /// The latest thing that can be undone.
    pub(super) fn undoable(&self) -> Option<GitUndo> {
        let state = self.acting.state.as_ref()?;
        let discard = state.discard.map(|id| (id, false));
        let rebase = state.rebase.map(|id| (id, true));
        let (id, rebase) = discard.into_iter().chain(rebase).max()?;
        let said = (self.acting.said.get(&id).cloned()).unwrap_or_else(|| match rebase {
            true => "The last rebase".into(),
            false => "The last discard".into(),
        });
        Some(GitUndo {
            worktree: self.worktree.clone()?,
            id,
            rebase,
            said,
        })
    }
}

/// Doing it.
impl ChangesView {
    fn act(&mut self, act: GitAct, doing: Doing, cx: &mut Context<Self>) {
        if let Some(worktree) = self.worktree.clone() {
            self.act_in(worktree, act, doing, cx);
        }
    }

    fn act_in(&mut self, worktree: WorktreeRef, act: GitAct, doing: Doing, cx: &mut Context<Self>) {
        if self.acting.doing.contains_key(&worktree) {
            return;
        }
        self.acting.doing.insert(worktree.clone(), doing.clone());
        cx.emit(ChangesEvent::Acting);
        let action = Action::Git {
            worktree: worktree.clone(),
            act,
        };
        let me = cx.weak_entity();
        self.hub.update(cx, |hub, _| {
            hub.act_then(action, me, move |this: &mut Self, id, result, cx| {
                this.acted_in(id, worktree, doing, result, cx)
            })
        });
        cx.notify();
    }

    /// Discards every change of the file at `path`, which `worktree` shows.
    pub fn discard_file(&mut self, worktree: &WorktreeRef, path: &str, cx: &mut Context<Self>) {
        let here = self.worktree.as_ref() == Some(worktree);
        let index = self.files().iter().position(|f| f.path == path);
        let Some(index) =
            index.filter(|i| here && self.discards() && self.discard_blocked(*i).is_none())
        else {
            return;
        };
        let Some(seen) = self.acting.listing_seen.clone() else {
            return;
        };
        let file = &self.files()[index];
        let moved = file.old_path.as_deref().filter(|_| file.status == 'R');
        let files: Option<Vec<SeenFile>> = ([Some(path), moved].into_iter().flatten())
            .map(|path| seen.files.iter().find(|f| f.path == path).cloned())
            .collect();
        let doing = Doing::Discard {
            said: format!("Discarded {}", one_line(basename(path))),
        };
        match files {
            Some(files) => self.discard(&seen, Discard::Files { files }, doing, cx),
            None => self.outdated(&doing, path, cx),
        }
    }

    /// Discards hunk `k` of the file at `index`.
    pub(super) fn discard_hunk(&mut self, index: usize, k: usize, cx: &mut Context<Self>) {
        let Some(source) = self.hunks_of(index).cloned() else {
            return;
        };
        if self.hunk_blocked(index, &source, k).is_some() {
            return;
        }
        let file = &self.files()[index];
        let (path, old_path) = (file.path.clone(), file.old_path.clone());
        let doing = Doing::Discard {
            said: format!("Discarded part of {}", one_line(basename(&path))),
        };
        let seen = source.seen.as_ref();
        let known = seen.and_then(|s| s.files.iter().find(|f| f.path == path));
        let (Some(seen), Some(file), Some(hunk)) = (seen, known, source.hunks.get(k)) else {
            return self.outdated(&doing, &path, cx);
        };
        let what = Discard::Hunk {
            file: file.clone(),
            old_path,
            hunk: hunk.clone(),
        };
        self.discard(seen, what, doing, cx);
    }

    /// Why hunk `k` of the file at `index` can't be discarded now.
    fn hunk_blocked(&self, index: usize, source: &Source, k: usize) -> Option<Blocked> {
        if source.cut && k + 1 == source.hunks.len() {
            return Some(Blocked {
                short: "too long".into(),
                tip: "It is too long to show whole. Discard the file instead".into(),
            });
        }
        self.discard_blocked(index)
    }

    /// Discards everything uncommitted in `worktree`.
    pub fn discard_all(&mut self, worktree: &WorktreeRef, cx: &mut Context<Self>) {
        if self.worktree.as_ref() != Some(worktree) || self.in_rebase() || self.blocked().is_some()
        {
            return;
        }
        let Some(seen) = self.seen().cloned() else {
            return;
        };
        let files = (self.timeline.history())
            .and_then(|h| h.uncommitted)
            .map_or(0, |u| u.files as usize);
        let doing = Doing::Discard {
            said: format!("Discarded {}", plural(files, "file", "files")),
        };
        let what = Discard::All {
            version: seen.version.clone(),
        };
        self.discard(&seen, what, doing, cx);
    }

    fn discard(&mut self, seen: &GitState, what: Discard, doing: Doing, cx: &mut Context<Self>) {
        let act = GitAct::Discard {
            head: seen.head.clone(),
            branch: seen.branch.clone(),
            what,
        };
        self.act(act, doing, cx);
    }

    /// Undoes `undo`, in whichever worktree it was done.
    pub fn undo(&mut self, undo: GitUndo, cx: &mut Context<Self>) {
        let act = match undo.rebase {
            true => GitAct::UndoRebase { rebase: undo.id },
            false => GitAct::UndoDiscard { discard: undo.id },
        };
        self.act_in(undo.worktree.clone(), act, Doing::Undo(undo), cx);
    }

    /// Undoes the latest thing done in this worktree since the app
    /// started, for the undo key; false if there is none or the panel
    /// hasn't the keys.
    pub fn undo_key(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !self.focus.contains_focused(window, cx) || self.blocked().is_some() {
            return false;
        }
        let known = |undo: &GitUndo| self.acting.said.contains_key(&undo.id);
        let Some(undo) = self.undoable().filter(known) else {
            return false;
        };
        self.undo(undo, cx);
        true
    }

    /// Asks the shell to rebase onto the base as it was seen.
    pub(super) fn rebase(&mut self, cx: &mut Context<Self>) {
        let base = self.timeline.history().and_then(|h| h.base.as_ref());
        let (Some(worktree), Some(onto), Some(seen)) = (
            self.worktree.clone(),
            base.and_then(|b| b.tip.clone()),
            self.seen(),
        ) else {
            return;
        };
        let version = seen.version.clone();
        cx.emit(ChangesEvent::Rebase(worktree, SeenRebase { version, onto }));
    }

    /// The rebase `id` the shell asked for ended: `said` of it, for its
    /// undo, and where the changes it set aside conflict.
    pub fn rebased(
        &mut self,
        id: ActionId,
        said: Option<String>,
        kept: Option<&Returned>,
        cx: &mut Context<Self>,
    ) {
        if let Some(said) = said {
            self.acting.said.insert(id, said);
        }
        self.note_clash(Some(id), kept);
        if self.worktree.is_some() {
            self.refresh(cx);
        }
    }

    /// The rebase asked for of the worktree shown stopped: shows where.
    pub fn rebase_stopped(&mut self, cx: &mut Context<Self>) {
        self.timeline.stopping = true;
        self.refresh(cx);
    }

    fn note_clash(&mut self, rebase: Option<ActionId>, kept: Option<&Returned>) {
        if let (Some(rebase), Some(Returned::Kept { conflicts, .. })) = (rebase, kept)
            && !conflicts.is_empty()
        {
            self.acting.clashes.insert(rebase, conflicts.clone());
        }
    }

    pub(super) fn put_back(&mut self, rebase: ActionId, conflicts: bool, cx: &mut Context<Self>) {
        let act = GitAct::PutBack { rebase, conflicts };
        self.act(act, Doing::PutBack { rebase }, cx);
    }

    pub(super) fn continue_rebase(&mut self, cx: &mut Context<Self>) {
        let onto = (self.timeline.history())
            .and_then(|h| h.base.as_ref())
            .map_or("the base", |b| b.name.as_str())
            .to_owned();
        if let Some(version) = self.seen().map(|s| s.version.clone()) {
            self.act(
                GitAct::ContinueRebase {
                    version,
                    from: None,
                },
                Doing::Continue { onto },
                cx,
            );
        }
    }

    pub(super) fn abort_rebase(&mut self, cx: &mut Context<Self>) {
        if let Some(version) = self.seen().map(|s| s.version.clone()) {
            self.act(GitAct::AbortRebase { version }, Doing::Abort, cx);
        }
    }

    pub(super) fn push_branch(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = self.push_offer().filter(|o| o.blocked.is_none()) else {
            return;
        };
        let history = self.timeline.history();
        let Some((branch, head)) = history.and_then(|h| Some((h.branch.clone()?, h.head.clone()?)))
        else {
            return;
        };
        let act = GitAct::Push {
            branch,
            head,
            to: offer.to,
            replace: offer.replace,
        };
        let doing = Doing::Push {
            commits: offer.commits,
            replace: offer.replace,
        };
        self.act(act, doing, cx);
    }

    /// Asks the agent comments go to to resolve the conflicts and finish
    /// the rebase.
    pub(super) fn ask_to_resolve(&mut self, cx: &mut Context<Self>) {
        let (Some(to), Some(worktree)) = (self.recipient.clone(), self.worktree.clone()) else {
            return;
        };
        let Some(text) = self.timeline.history().and_then(resolve_prompt) else {
            return;
        };
        let before = self.rebased_from();
        let sent = (self.actions).update(cx, |actions, cx| actions.send_text(to.id, text, cx));
        match sent {
            Some(_) => self.acting.asked = Some((worktree, before)),
            None => cx.emit(ChangesEvent::Failed(format!(
                "“{}” can't be asked now.",
                to.title
            ))),
        }
        cx.notify();
    }

    /// The branch's commit before the rebase under way.
    fn rebased_from(&self) -> Option<String> {
        self.timeline.history()?.rebase.as_ref()?.before.clone()
    }

    /// An agent was asked to finish the rebase there is now, whichever of
    /// its commits it has come to.
    pub(super) fn was_asked(&self) -> bool {
        (self.acting.asked.as_ref()).is_some_and(|(worktree, before)| {
            Some(worktree) == self.worktree.as_ref() && *before == self.rebased_from()
        })
    }

    /// The history was read: a rebase that is over was asked for no longer,
    /// as the next may start from the same commit.
    pub(super) fn asked_told(&mut self) {
        if !self.in_rebase() {
            let here = self.worktree.as_ref();
            self.acting.asked.take_if(|(w, _)| Some(&*w) == here);
        }
    }
}

/// Said where the undo of a rebase took the branch back but couldn't put
/// back all of the changes set aside.
pub(super) const HALF_UNDONE: &str = "The branch is back as it was before the rebase, but its \
     uncommitted changes aren't all in the files yet. They are safe: “Put them back” finishes it.";

/// What came of it.
impl ChangesView {
    /// Says that `what` isn't as it was seen, and reads everything again.
    fn outdated(&mut self, doing: &Doing, what: &str, cx: &mut Context<Self>) {
        let failed = doing.failed();
        cx.emit(ChangesEvent::Failed(format!(
            "{failed}: {what} changed meanwhile."
        )));
        self.refresh(cx);
    }

    fn acted_in(
        &mut self,
        id: ActionId,
        worktree: WorktreeRef,
        doing: Doing,
        result: ActResult,
        cx: &mut Context<Self>,
    ) {
        self.acting.doing.remove(&worktree);
        match result {
            ActResult::Done { created, .. } => self.done(id, &worktree, doing, created, cx),
            ActResult::Rejected { reason } => self.refused(&worktree, &doing, &reason, cx),
        }
        if self.worktree.as_ref() == Some(&worktree) {
            self.refresh(cx);
        }
        cx.notify();
    }

    fn done(
        &mut self,
        id: ActionId,
        worktree: &WorktreeRef,
        doing: Doing,
        created: Option<Created>,
        cx: &mut Context<Self>,
    ) {
        let aside = "changes still set aside";
        let mut undo = None;
        let text = match (doing, created) {
            (Doing::Discard { said }, _) => {
                self.acting.said.insert(id, said.clone());
                undo = Some(GitUndo {
                    worktree: worktree.clone(),
                    id,
                    rebase: false,
                    said: said.clone(),
                });
                said
            }
            (Doing::Undo(undone), created) => {
                self.acting.said.remove(&undone.id);
                self.acting.clashes.remove(&undone.id);
                cx.emit(ChangesEvent::Undone(undone.id));
                if let Some(Created::Git(GitDone::RebaseUndone {
                    set_aside: Some(_), ..
                })) = created
                {
                    cx.emit(ChangesEvent::Failed(HALF_UNDONE.into()));
                    return;
                }
                format!("Undone: {}", lowered(&undone.said))
            }
            (
                Doing::PutBack { rebase },
                Some(Created::Git(GitDone::PutBack { files, conflicts })),
            ) => {
                self.acting.clashes.remove(&rebase);
                match conflicts.is_empty() {
                    true => format!(
                        "Put back the changes in {}",
                        plural(files as usize, "file", "files")
                    ),
                    false => format!(
                        "Put the changes back, in conflict in {}",
                        listed_names(&conflicts)
                    ),
                }
            }
            (
                Doing::Continue { onto },
                Some(Created::Rebased {
                    commits, set_aside, ..
                }),
            ) => {
                let rebase = self.set_aside_by(worktree);
                self.note_clash(rebase, set_aside.as_deref());
                let mut said = rebased(commits, &onto);
                if self.worktree.as_ref() == Some(worktree) {
                    // Its undo is told with the state read next.
                    self.acting.finished = Some((worktree.clone(), said));
                    return;
                }
                if matches!(set_aside.as_deref(), Some(Returned::Kept { .. })) {
                    said = format!("{said}, {aside}");
                }
                said
            }
            (
                Doing::Abort,
                Some(Created::Git(GitDone::RebaseAborted {
                    branch, set_aside, ..
                })),
            ) => {
                let rebase = self.set_aside_by(worktree);
                self.note_clash(rebase, set_aside.as_deref());
                let branch = branch.unwrap_or_else(|| "The branch".into());
                match set_aside.as_deref() {
                    Some(Returned::Kept { .. }) => {
                        format!("Stopped the rebase, {aside}")
                    }
                    _ => format!("Stopped the rebase. {branch} is as it was"),
                }
            }
            (Doing::Push { replace: true, .. }, _) => "Replaced the pushed commits".into(),
            (Doing::Push { commits, .. }, _) => {
                format!("Pushed {}", plural(commits, "commit", "commits"))
            }
            (Doing::Branch, Some(Created::Git(GitDone::BranchCreated { name }))) => {
                if self.worktree.as_ref() == Some(worktree) {
                    self.stop_naming(cx);
                }
                format!("Created {name}")
            }
            // chasmd did it, and what it says of it isn't known.
            _ => return,
        };
        cx.emit(ChangesEvent::Said { text, undo });
    }

    /// The rebase whose changes are set aside in `worktree`, the one shown.
    fn set_aside_by(&self, worktree: &WorktreeRef) -> Option<ActionId> {
        let state = self.acting.state.as_ref();
        let state = state.filter(|_| self.worktree.as_ref() == Some(worktree))?;
        state.set_aside.first().map(|s| s.rebase)
    }

    fn refused(
        &mut self,
        worktree: &WorktreeRef,
        doing: &Doing,
        reason: &Rejection,
        cx: &mut Context<Self>,
    ) {
        match (doing, reason) {
            // The panel shows where it stopped.
            (Doing::Continue { .. }, Rejection::RebaseStopped { .. })
                if self.worktree.as_ref() == Some(worktree) => {}
            // It asks what to do then.
            (Doing::PutBack { rebase }, Rejection::Git(GitRefused::Conflicts { files })) => {
                self.acting.clashes.insert(*rebase, files.clone());
            }
            _ => {
                let failed = doing.failed();
                cx.emit(ChangesEvent::Failed(format!(
                    "{failed}: {}.",
                    describe(reason).trim_end_matches('.')
                )));
            }
        }
    }

    /// Says the rebase carried on is done, now that how to undo it is told.
    fn say_finished(&mut self, cx: &mut Context<Self>) {
        let shown = self.worktree.clone();
        let Some((worktree, said)) =
            (self.acting.finished).take_if(|(w, _)| Some(&*w) == shown.as_ref())
        else {
            return;
        };
        let id = self.acting.state.as_ref().and_then(|s| s.rebase);
        let undo = id.map(|id| {
            self.acting.said.insert(id, said.clone());
            GitUndo {
                worktree,
                id,
                rebase: true,
                said: said.clone(),
            }
        });
        cx.emit(ChangesEvent::Said { text: said, undo });
    }
}

/// What a finished rebase says.
pub fn rebased(commits: Option<u64>, onto: &str) -> String {
    match commits {
        Some(n) => format!(
            "Rebased {} onto {onto}",
            plural(n as usize, "commit", "commits")
        ),
        None => format!("Rebased onto {onto}"),
    }
}

/// A few of `paths` by name, and how many more there are.
fn listed_names(paths: &[String]) -> String {
    const NAMED: usize = 3;
    let names: Vec<_> = (paths.iter().take(NAMED))
        .map(|p| one_line(basename(p)))
        .collect();
    match paths.len().saturating_sub(NAMED) {
        0 => names.join(", "),
        more => format!("{} and {more} more", names.join(", ")),
    }
}

/// `text` within a sentence.
fn lowered(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What asks an agent to finish the rebase that stopped. It goes on with
/// Chasm's command, as git's own leaves the changes set aside where they are
/// and the rebase without its undo.
fn resolve_prompt(history: &chasm_protocol::WorktreeHistory) -> Option<String> {
    let rebase = history.rebase.as_ref()?;
    let branch = history.branch.as_deref().unwrap_or("this branch");
    let base = (history.base.as_ref()).map_or("its base", |b| b.name.as_str());
    let at = match &rebase.commit {
        Some(c) => format!(" at commit {} (“{}”)", short_oid(&c.oid), c.subject),
        None => String::new(),
    };
    let mut files: Vec<String> = (rebase.conflicts.iter())
        .filter(|c| !c.resolved)
        .map(|c| format!("- {}", c.path))
        .collect();
    let more = (rebase.conflicts_total as usize).saturating_sub(rebase.conflicts.len());
    if more > 0 {
        files.push(format!("- and {more} more, which `git status` lists"));
    }
    Some(format!(
        "The rebase of {branch} onto {base} stopped{at} with conflicts in:\n\n{}\n\n\
         Resolve them, keeping what both sides meant, and run `chasm worktree rebase --continue`. \
         Repeat until the rebase is done. Regenerate lock files and other generated files instead \
         of merging them by hand. If you can't tell what is right, leave the rebase as it is and \
         ask me.",
        files.join("\n")
    ))
}
