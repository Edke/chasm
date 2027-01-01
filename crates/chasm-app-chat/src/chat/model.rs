//! The chat pane's rows, without GPUI.
//!
//! [`ChatModel::project`] turns the shown timeline scopes into a flat list
//! of keyed [`Row`]s: one per item, consecutive tool calls and thoughts
//! under one run row. A native subagent's launch and report are rows of
//! their own that never fold into a run. While its turn runs, a run that ends
//! the transcript shows its latest call on a live row of its own. Once a
//! turn that ran tools is over, its work folds around the prompt, async
//! questions with their context, notices and final reply. A skill's instructions take
//! no row: they are a member of the row of the skill call or prompt they
//! belong to. [`diff`]
//! compares two projections by key and says how to update the GPUI list:
//! splices only for rows that came or went, and remeasures for rows that
//! stayed but changed. A row that stays is never spliced, so the row at the
//! top of the viewport keeps its place and offset when a page of older rows
//! arrives above it.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Bound::{Excluded, Included};
use std::ops::Range;

use chasm_client::TimelineView;
use chasm_model::{
    ItemBody, ItemId, ItemStatus, LiveState, Notice, Resolution, ScopeId, ToolImage, ToolKind,
    ToolOutcome, ToolResult, TurnId, TurnOutcome, TurnState, WorkClock,
};
use chasm_protocol::{TimelinePos, TimelineRow};

/// A row's identity across projections.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Ci(i64, String),
    /// A watch's finding card.
    Finding(chasm_protocol::FindingId),
    /// The card of a watch that runs.
    Watch(chasm_protocol::WatchId),
    /// The card of an automation made in the chat.
    Automation(crate::workspace::AutomationKey),
    /// The line of an agent the chat's own started.
    Started(chasm_model::SessionId),
    /// Where a scope's older items load, above its first shown row.
    Older(ScopeId),
    /// An item on its own row, or the first part of its text.
    Item(ScopeId, ItemId),
    /// Part `n` (from 1) of an item's text, which shows in a row per
    /// block so a growing text lays out only its last.
    Part(ScopeId, ItemId, usize),
    /// Consecutive tool calls and thoughts, or a finished turn's work,
    /// named by the first item.
    Run(ScopeId, ItemId),
    /// Consecutive reads and searches in an open run that holds more,
    /// named by the first: one row that opens to list them.
    Explored(ScopeId, ItemId),
    /// The line under a prompt that typed a skill, which opens on its
    /// own: never a row, as the prompt's row draws it.
    Skill(ScopeId, ItemId),
    /// A prompt that didn't reach the agent, by its intent: never a row, as
    /// the dock draws it.
    Unsent(String),
    /// The latest call of the run named by the same item while its turn
    /// runs, with the thought after it, if any. It keeps its key as calls
    /// come, so it stays in place.
    Live(ScopeId, ItemId),
    /// A scope whose rows haven't arrived yet.
    Pending(ScopeId),
    /// The files a finished turn of the main transcript edited.
    Files(TurnId),
    /// The agent starting again for a prompt on its way, above it, where
    /// the notice that it started goes.
    Restarting,
    /// What the latest turn is doing or did, below everything else.
    Status,
}

impl RowKey {
    /// Whether it shows an item, rather than where items load.
    pub fn is_item(&self) -> bool {
        matches!(
            self,
            Self::Item(..)
                | Self::Part(..)
                | Self::Run(..)
                | Self::Explored(..)
                | Self::Live(..)
                | Self::Files(..)
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: RowKey,
    /// The tool calls and thoughts of a run row, oldest first; the calls
    /// of an explored row; the call
    /// and thought of a live row; the edits of a files row; the thoughts
    /// that follow a thought's item row in an open run, which it shows as
    /// one; a skill's instructions or a rewind's restart with kept rules;
    /// or the reply whose actions the status row offers.
    pub members: Vec<ItemId>,
    /// The calls whose images show under the row, oldest first: its own
    /// call, and those right before it that showed the agent images too,
    /// whose rows leave them to this one.
    pub images: Vec<ItemId>,
    /// The calls whose images show inline on the row's own line, oldest first:
    /// all image-bearing calls in a run header, or a live row's own call.
    pub inline_images: Vec<ItemId>,
    /// A run row with a live row below it: its header sums up its members
    /// even when there is only one.
    pub held: bool,
    /// The turn a run row folds the work of, once it is over: its header
    /// sums up its members even when there is only one.
    pub fold: Option<TurnId>,
    /// How long a turn worked, when known: on its fold, or, if it ran no
    /// tools, on the row that offers what its reply does.
    pub worked: Option<i64>,
    /// A reply that ends its turn, once the turn is over: it offers what
    /// can be done with it, unless the status row below offers that.
    pub ends_turn: bool,
    /// 0 in the main transcript, one more for the calls an explored row
    /// lists.
    pub depth: u8,
    pub gap: Gap,
    /// Changes whenever what the row shows may change its height.
    pub ver: u64,
}

impl Row {
    /// A lone call that opens on the run's own row.
    pub(super) fn inline_card(&self) -> bool {
        matches!(self.key, RowKey::Run(..))
            && self.members.len() == 1
            && !self.held
            && self.fold.is_none()
    }
}

/// Space above a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Gap {
    None,
    /// Above the first row: the transcript's top margin. It belongs to the
    /// row, not the list, so rows scrolled into it still draw there.
    Top,
    /// Between consecutive steps: tool runs, tool calls and subagents.
    Tight,
    Normal,
    /// Above a user's message that follows other rows.
    Turn,
}

/// What the end of the main transcript shows besides its items.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tail {
    /// Prompts on their way that the transcript doesn't have yet, as the
    /// user messages they will become: [`ItemId::for_action`] of each, and
    /// a version that changes whenever its height may.
    ///
    /// [`ItemId::for_action`]: chasm_model::ItemId::for_action
    pub prompts: Vec<(ItemId, u64)>,
    /// The agent starts again for the first of them.
    pub restart: Option<Restart>,
    pub status: Option<Status>,
}

/// A new run on its way after one that ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Restart {
    /// When the last run ended.
    pub ended_ms: i64,
    /// The rules it is given again.
    pub rules: Vec<chasm_model::PermissionRule>,
}

/// What the latest turn is doing, or how it ended. It stays one row of
/// one height from a prompt's send to the next, so it moves nothing above
/// it as it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// A turn works, or a prompt is on its way to start one: since
    /// `since_ms`, after `prior_ms` of work before it waited on the user.
    Working { since_ms: i64, prior_ms: i64 },
    /// A running turn waits for the user to answer a request.
    Waiting,
    /// The latest turn, `turn`, ended after `ms` of work, if known.
    Ended {
        turn: TurnId,
        outcome: Outcome,
        ms: Option<i64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed,
}

/// The status row for `live`. `sent_ms`: when the first prompt on its
/// way to start a turn was sent, if one is.
pub fn status(live: &LiveState, sent_ms: Option<i64>) -> Option<Status> {
    match live.turn {
        TurnState::Running {
            work: WorkClock::Running { since_ms, prior_ms },
            ..
        } => Some(Status::Working { since_ms, prior_ms }),
        TurnState::Running { .. } => Some(Status::Waiting),
        TurnState::Idle {} => {
            if let Some(since_ms) = sent_ms {
                return Some(Status::Working {
                    since_ms,
                    prior_ms: 0,
                });
            }
            let end = (live.last_turn_end.as_ref()).filter(|e| Some(e.turn) <= live.last_turn)?;
            let outcome = match end.outcome {
                TurnOutcome::Completed {} => Outcome::Completed,
                TurnOutcome::Interrupted {} => Outcome::Interrupted,
                TurnOutcome::Error { .. } | TurnOutcome::SignedOut {} => Outcome::Failed,
            };
            Some(Status::Ended {
                turn: end.turn,
                outcome,
                ms: live.last_worked_ms,
            })
        }
    }
}

/// A failed compaction and its turn can report the same error. The
/// compaction notice already explains what failed.
fn repeats_compaction_error(view: &TimelineView, row: &TimelineRow) -> bool {
    let ItemBody::Notice {
        notice: Notice::Error { message },
    } = &row.item.body
    else {
        return false;
    };
    let mut before = view.rows.range(..row.pos).rev().map(|(_, r)| &r.item);
    let Some(prev) = before.next() else {
        return false;
    };
    // Keep a regular turn's own error when it also compacted mid-turn.
    prev.turn == row.item.turn
        && matches!(&prev.body, ItemBody::Notice {
            notice: Notice::CompactFailed { message: Some(reason), .. }
        } if reason == message)
        && before.next().is_none_or(|item| item.turn != prev.turn)
}

/// `row` is an error that nothing follows.
fn is_last_error(view: &TimelineView, row: &TimelineRow) -> bool {
    matches!(
        &row.item.body,
        ItemBody::Notice {
            notice: Notice::Error { .. }
        }
    ) && view
        .rows
        .values()
        .next_back()
        .is_some_and(|last| last.item.id == row.item.id)
}

/// The shown rows of `turn` are changes to the agent's context alone, as
/// a context command's are: a compaction or a reset.
pub fn context_only(view: &TimelineView, turn: TurnId) -> bool {
    let mut rows = (view.rows.values().rev())
        .filter(|r| r.item.turn.is_some())
        .take_while(|r| r.item.turn == Some(turn))
        .filter(|r| !repeats_compaction_error(view, r))
        .peekable();
    rows.peek().is_some()
        && rows.all(|r| matches!(&r.item.body, ItemBody::Notice { notice } if notice.is_context()))
}

/// What a projected row is, for the gap above the next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A tool run, tool call or subagent.
    Step,
    /// A user's message.
    User,
    Other,
}

/// What the projection keeps between calls: which rows the user opened,
/// and where pages of each scope met.
#[derive(Debug, Default)]
pub struct ChatModel {
    open: HashSet<RowKey>,
    /// Per scope, the lowest shown position last time and the positions
    /// where a loaded page met the rows shown before it.
    seams: HashMap<ScopeId, (TimelinePos, BTreeSet<TimelinePos>)>,
    /// The turn running, whose files aren't listed yet.
    running: Option<TurnId>,
    waits_out_limit: bool,
    /// Calls with live output in the projected scopes, including those
    /// tucked into a run while another call has its live row.
    pub(super) streaming_calls: HashMap<ItemId, ScopeId>,
    /// The calls that show as a status bar item's card.
    item_cards: HashSet<ItemId>,
    /// The files opened in a files row, by turn and path.
    open_files: HashSet<(TurnId, String)>,
    /// Finished turns with frozen git-changed files (value hashes the file
    /// list and loaded patch revisions so the row remeasures on updates).
    git_files: HashMap<TurnId, u64>,
    /// The skills a prompt can start, as typed (`/grill`).
    skills: HashSet<String>,
    /// The main transcript's finished turns: the reply that ends each, if
    /// one does, and whether its work folds, as it ran a tool.
    ended: HashMap<TurnId, (Option<ItemId>, bool)>,
    /// How long the turns this view saw as the latest worked, so that one
    /// still says so once a later prompt is sent.
    worked: HashMap<TurnId, i64>,
    /// A call the next projection opens the explored row of, if it is in
    /// one.
    reveal: Option<ItemId>,
    /// Finished turns kept unfolded because the user was scrolled up reading
    /// a step or had text selected inside one when the turn ended.
    held_open: HashSet<TurnId>,
    /// Every step has a row of its own: no runs, folds or live row.
    detailed: bool,
    /// `detailed` changed: until [`Self::carried`], projecting takes over
    /// whether a call or thought that had a run to itself is open, which is
    /// the run's own state when folded and the item's when detailed.
    carry: bool,
}

impl ChatModel {
    /// Sets whether every step has a row of its own, and says whether that
    /// changed. The rows projected next carry what is open over.
    pub(super) fn set_detailed(&mut self, detailed: bool) -> bool {
        if self.detailed == detailed {
            return false;
        }
        self.detailed = detailed;
        self.carry = true;
        self.held_open.clear();
        true
    }

    /// Every scope shown was projected since [`Self::set_detailed`].
    pub(super) fn carried(&mut self) {
        self.carry = false;
    }

    pub(super) fn detailed(&self) -> bool {
        self.detailed
    }

    /// Whether finished `turn`'s work goes under a fold.
    fn folds(&self, turn: &TurnId) -> bool {
        !self.detailed && self.ended.get(turn).is_some_and(|(_, ran)| *ran)
    }

    pub(super) fn hold_open(&mut self, turn: TurnId) {
        self.held_open.insert(turn);
    }

    pub(super) fn has_held_open(&self) -> bool {
        !self.held_open.is_empty()
    }

    pub(super) fn held_turns(&self) -> Vec<TurnId> {
        self.held_open.iter().copied().collect()
    }

    pub(super) fn release_turn(&mut self, turn: TurnId) {
        self.held_open.remove(&turn);
    }

    pub(super) fn release_held(&mut self) -> bool {
        let had = !self.held_open.is_empty();
        self.held_open.clear();
        had
    }
    /// Whether the call `id` shows as the card of the status bar item it
    /// checked.
    pub(super) fn is_item_card(&self, id: &ItemId) -> bool {
        self.item_cards.contains(id)
    }

    pub fn is_open(&self, key: &RowKey) -> bool {
        self.open.contains(key)
    }

    pub fn toggle(&mut self, key: RowKey) {
        if !self.open.remove(&key) {
            self.open.insert(key);
        }
    }

    /// Opens the explored row call `item` is in at the next projection,
    /// if it is in one there.
    pub fn reveal(&mut self, item: ItemId) {
        self.reveal = Some(item);
    }

    pub fn is_file_open(&self, turn: TurnId, path: &str) -> bool {
        self.open_files.contains(&(turn, path.to_owned()))
    }

    pub fn toggle_file(&mut self, turn: TurnId, path: &str) {
        let key = (turn, path.to_owned());
        if !self.open_files.remove(&key) {
            self.open_files.insert(key);
        }
    }

    /// Sets the turn that is running, whose files row waits for its end.
    /// Takes the skills a prompt can start, as typed.
    pub fn set_skills(&mut self, skills: HashSet<String>) {
        self.skills = skills;
    }

    /// The skill `prompt` starts, as typed, if its first word names one.
    pub fn typed_skill<'a>(&self, prompt: &'a str) -> Option<&'a str> {
        let word = prompt.split_whitespace().next()?;
        (prompt.starts_with(word) && self.skills.contains(word)).then_some(word)
    }

    /// Sets whether the agent waits out a usage limit and goes on by itself,
    /// which the line over the composer says: the error it met isn't shown
    /// meanwhile.
    pub fn set_waits_out_limit(&mut self, waits: bool) {
        self.waits_out_limit = waits;
    }

    pub fn set_running(&mut self, turn: Option<TurnId>) {
        self.running = turn;
    }

    /// Sets the finished turns that have frozen git-changed files to show in
    /// their files card, keyed by turn with a content/patch revision hash.
    pub fn set_git_files(&mut self, files: HashMap<TurnId, u64>) {
        self.git_files = files;
    }

    /// The rows of the main transcript. `main` is its view, if it is
    /// subscribed. `tail` ends the main transcript. A subagent's own
    /// transcript shows in the agent pane, not among these.
    pub fn project(&mut self, main: Option<&TimelineView>, tail: &Tail) -> Vec<Row> {
        let mut out = Vec::new();
        self.streaming_calls.clear();
        self.item_cards.clear();
        let working = self.running.is_some();
        self.scope(&ScopeId::Main {}, 0, main, working, &mut out);
        self.reveal = None;
        if let Some(Status::Ended {
            turn,
            outcome: Outcome::Completed,
            ms: Some(ms),
        }) = tail.status
        {
            self.worked.insert(turn, ms);
        }
        self.say_worked(&mut out);
        let mut restart = (tail.restart.as_ref())
            .filter(|restart| !main.is_some_and(|view| tells_restart(view, restart)));
        for (id, ver) in &tail.prompts {
            if main.is_some_and(|v| v.get(id).is_some()) {
                continue;
            }
            if let Some(restart) = restart.take() {
                let ver = rehash(0, restart.rules.len());
                out.push((row(RowKey::Restarting, 0, ver), Kind::Other));
            }
            let key = RowKey::Item(ScopeId::Main {}, id.clone());
            let mut h = DefaultHasher::new();
            ver.hash(&mut h);
            self.is_open(&key).hash(&mut h);
            out.push((row(key, 0, h.finish()), Kind::User));
        }
        if let Some(status) = tail.status {
            // The clock ticks in place.
            let shape = match status {
                Status::Working { .. } => Status::Working {
                    since_ms: 0,
                    prior_ms: 0,
                },
                other => other,
            };
            let mut h = DefaultHasher::new();
            shape.hash(&mut h);
            let mut foot = row(RowKey::Status, 0, h.finish());
            // After a move or the agent's end, the turn before it is over
            // and done with: its reply offers its own actions, above the
            // note.
            let left = matches!(
                status,
                Status::Ended {
                    outcome: Outcome::Completed,
                    ..
                }
            ) && main.is_some_and(|view| {
                matches!(out.last(), Some((Row { key: RowKey::Item(_, id), .. }, _))
                    if view.get(id).is_some_and(ends_stretch))
            });
            if matches!(status, Status::Ended { .. }) && !left {
                // The latest turn's rows, after its prompt.
                let start = out
                    .iter()
                    .rposition(|(_, k)| *k == Kind::User)
                    .map_or(0, |at| at + 1);
                // The status row offers what the reply that ends the turn
                // offers, where it said what the turn was doing, so the
                // turn's end moves nothing; the reply gains its own room
                // for them once the next prompt is sent.
                if let Some((r, _)) =
                    (out[start..].iter_mut()).rfind(|(r, _)| r.depth == 0 && r.ends_turn)
                    && let RowKey::Item(_, id) = &r.key
                {
                    r.ends_turn = false;
                    r.ver = rehash(r.ver, "actions below");
                    foot.members.push(id.clone());
                }
                // A completed turn without a fold says here how long it
                // worked.
                if let Status::Ended {
                    turn,
                    outcome: Outcome::Completed,
                    ms: Some(ms),
                } = status
                    && !out[start..].iter().any(|(r, _)| r.fold == Some(turn))
                {
                    foot.worked = Some(ms);
                }
                foot.ver = rehash(foot.ver, (&foot.members, foot.worked));
            }
            if !left {
                out.push((foot, Kind::Other));
            }
        }
        spaced(out)
    }

    /// Has each turn whose time is known say how long it worked: on its
    /// fold, else on the reply that ends it.
    fn say_worked(&self, out: &mut [(Row, Kind)]) {
        if self.worked.is_empty() {
            return;
        }
        let mut replies: HashMap<&ItemId, i64> = HashMap::new();
        for (turn, (reply, _)) in &self.ended {
            if let (Some(reply), false, Some(ms)) = (reply, self.folds(turn), self.worked.get(turn))
            {
                replies.insert(reply, *ms);
            }
        }
        for (row, _) in out.iter_mut().filter(|(r, _)| r.depth == 0) {
            let ms = match (&row.fold, &row.key) {
                (Some(turn), _) => self.worked.get(turn).copied(),
                (None, RowKey::Item(_, id)) if row.ends_turn => replies.get(id).copied(),
                _ => None,
            };
            if let Some(ms) = ms {
                row.worked = Some(ms);
                row.ver = rehash(row.ver, ms);
            }
        }
    }

    /// The rows of `scope` alone, as the transcript of its own view: at
    /// depth 0, folded as [`Self::project`] folds that scope, with no
    /// prompts or status row after it. `view` is the scope's view if it is
    /// subscribed. While the scope's agent is `working`, its last run shows
    /// its latest call on a live row, as the main transcript's does.
    pub fn project_scope(
        &mut self,
        scope: &ScopeId,
        view: Option<&TimelineView>,
        working: bool,
    ) -> Vec<Row> {
        let mut out = Vec::new();
        self.scope(scope, 0, view, working, &mut out);
        spaced(out)
    }

    /// Notes the scope's lowest shown position; a lower one than before
    /// means a page arrived, and the old one becomes a seam.
    fn seams(&mut self, scope: &ScopeId, low: TimelinePos) -> &BTreeSet<TimelinePos> {
        let entry = self
            .seams
            .entry(scope.clone())
            .or_insert_with(|| (low, BTreeSet::new()));
        if low < entry.0 {
            entry.1.insert(entry.0);
        } else if low > entry.0 {
            // A fresh snapshot with a shorter window.
            entry.1.clear();
        }
        entry.0 = low;
        &entry.1
    }

    fn scope(
        &mut self,
        scope: &ScopeId,
        depth: u8,
        view: Option<&TimelineView>,
        working: bool,
        out: &mut Vec<(Row, Kind)>,
    ) {
        let Some(view) = view else {
            out.push((row(RowKey::Pending(scope.clone()), depth, 0), Kind::Other));
            return;
        };
        if view.older.is_some() {
            out.push((row(RowKey::Older(scope.clone()), depth, 0), Kind::Other));
        }
        // Runs don't reach across a page seam, so a page arriving above a
        // run never changes the run's key or members.
        let seams = self.seams(scope, view.low()).clone();
        let mut run: Vec<&TimelineRow> = Vec::new();
        // A steer starts a new prompt and fold, but its files belong to
        // the work already in progress. A refused steer can also return
        // to an earlier turn. Place the card after the group's last row.
        let main = *scope == ScopeId::Main {};
        let mut roots = HashMap::new();
        let mut last = HashMap::new();
        if main {
            for (at, row) in view.rows.values().enumerate() {
                if let Some(id) = row.item.turn {
                    if let ItemBody::UserMessage {
                        steers: Some(previous),
                        ..
                    } = row.item.body
                    {
                        roots.insert(id, *roots.get(&previous).unwrap_or(&previous));
                    }
                    last.insert(*roots.get(&id).unwrap_or(&id), at);
                }
            }
        }
        let root = |id| *roots.get(&id).unwrap_or(&id);
        let running = self.running.map(root);
        // A turn that may have begun on an unloaded page lists no files.
        let cut = view
            .older
            .as_ref()
            .and_then(|_| view.rows.values().next()?.item.turn)
            .map(root);
        let mut turn = None;
        let mut edits: HashMap<TurnId, Vec<&TimelineRow>> = HashMap::new();
        if main {
            self.ended = ended(view, self.running);
            for held in &self.held_open {
                if let Some((_, ran)) = self.ended.get_mut(held) {
                    *ran = false;
                }
            }
        }
        let plans = plan_answers(view);
        let cards = super::status_items::cards(view);
        // Projected before, a check may not have been followed by another.
        self.item_cards.retain(|id| view.get(id).is_none());
        (self.item_cards).extend(cards.iter().map(|id| (*id).clone()));
        let mut items = view.rows.values().enumerate().peekable();
        while let Some((at, item)) = items.next() {
            if let ItemBody::ToolCall {
                live_tail: Some(_),
                result: None,
                ..
            } = item.item.body
                && item.item.status != ItemStatus::Interrupted
            {
                self.streaming_calls
                    .insert(item.item.id.clone(), scope.clone());
            }
            if main && item.item.turn != turn {
                self.flush_run(scope, depth, &mut run, false, out);
                if let Some(id) = turn.map(root)
                    && last[&id] < at
                    && Some(id) != running
                    && Some(id) != cut
                {
                    let rows = edits.remove(&id).unwrap_or_default();
                    self.files(id, &rows, out);
                }
                turn = item.item.turn;
            }
            if let Some(id) = turn.map(root)
                && Some(id) != running
                && Some(id) != cut
                && (is_edit(item) || matches!(item.item.body, ItemBody::TurnDiff { .. }))
            {
                edits.entry(id).or_default().push(item);
            }
            // An item with nothing to show, such as a thought with only a
            // signature, takes no row, and the tool calls around it share
            // one run.
            if is_blank(item)
                || is_plain_approval(item)
                || is_go_on(item)
                || answers_plan(&plans, item)
                || repeats_compaction_error(view, item)
                || (main && self.waits_out_limit && is_last_error(view, item))
            {
                continue;
            }
            if let ItemBody::SkillInstructions { .. } = item.item.body {
                // A skill call in a fold not yet listed takes them as it
                // is.
                let folded = (item.item.turn.filter(|_| main)).is_some_and(|t| self.folds(&t));
                if !self.attach(scope, item, out) && folded {
                    run.push(item);
                }
                continue;
            }
            // A wake-up the agent set has a row of its own.
            let wake_up = super::wakeups::wake_up_set(&item.item.body).is_some();
            // The status bar item it made has a card, which never folds.
            let card = cards.contains(&item.item.id);
            // So does a skill call, which changes how the agent goes on,
            // and a subagent type's definition, which later launches use.
            let own_line = matches!(
                item.item.body,
                ItemBody::ToolCall {
                    tool: ToolKind::Skill,
                    ..
                }
            ) || super::subagent_type::defines_subagent(&item.item.body);
            let joins = run.last().is_some_and(|last| {
                same_turn(&last.item.turn, &item.item.turn)
                    && seams
                        .range((Excluded(last.pos), Included(item.pos)))
                        .next()
                        .is_none()
            });
            // Codex can explain a decision in the message immediately
            // before asking. Leave that context beside the question.
            let explains = matches!(item.item.body, ItemBody::AssistantText { .. })
                && items.peek().is_some_and(|(_, next)| {
                    next.item.turn == item.item.turn
                        && matches!(next.item.body, ItemBody::AsyncQuestions { .. })
                });
            let its_turn = item.item.turn.filter(|_| main);
            let ended = its_turn.and_then(|t| self.ended.get(&t));
            let ends_turn = ended.is_some_and(|(end, _)| end.as_ref() == Some(&item.item.id));
            if its_turn.is_some_and(|t| self.folds(&t))
                && !ends_turn
                && !explains
                && !card
                && !hands_off(item)
                && !matches!(
                    item.item.body,
                    ItemBody::UserMessage { .. }
                        | ItemBody::Notice { .. }
                        | ItemBody::AsyncQuestions { .. }
                        | ItemBody::SubagentReport { .. }
                        | ItemBody::Plan { .. }
                )
                && !is_answered_question(item)
            {
                if !joins {
                    self.flush_run(scope, depth, &mut run, false, out);
                }
                run.push(item);
                continue;
            }
            // Thoughts are members of a run as calls are, so thinking
            // between calls doesn't split them, and thoughts in a row
            // share one row.
            let member = match item.item.body {
                ItemBody::ToolCall { .. } => !wake_up && !own_line && !card,
                ItemBody::Reasoning { .. } => true,
                _ => false,
            };
            if member {
                if !joins {
                    self.flush_run(scope, depth, &mut run, false, out);
                }
                run.push(item);
                continue;
            }
            self.flush_run(scope, depth, &mut run, false, out);
            // Cutting a run at its first prompt leaves its restart just
            // before the rewind. The run continuing it starts just after.
            // Group only immediate neighbors in the timeline.
            let (item, before) = if main
                && restart_rules(item).is_some()
                && let Some((_, rewind)) = items.next_if(|(_, next)| is_rewind(next))
            {
                (rewind, Some(item))
            } else {
                (item, None)
            };
            let at = out.len();
            self.push_item(scope, depth, item, out);
            if card {
                // Not as tall as the command it is in a run.
                let row = &mut out[at].0;
                row.ver = rehash(row.ver, "card");
            }
            // A plan's card shows how it was answered.
            if let Some(request) = plans.get(&item.item.id) {
                let row = &mut out[at].0;
                row.members.push(request.item.id.clone());
                row.ver = rehash(row.ver, (&request.item.id, request.rev));
            }
            if main && (is_rewind(item) || is_move(item)) {
                // Rules accumulate across runs. Show the latest set once.
                // A move's note has no room for them.
                let continued = items.next_if(|(_, next)| {
                    restart_rules(next).is_some_and(|rules| is_rewind(item) || rules.is_empty())
                });
                if let Some(start) = continued.map(|(_, next)| next).or(before)
                    && restart_rules(start).is_some_and(|rules| !rules.is_empty())
                {
                    let row = &mut out[at].0;
                    row.members.push(start.item.id.clone());
                    row.ver = rehash(row.ver, (&start.item.id, start.rev));
                }
            }
            if ends_turn {
                // It gains room for its actions.
                let row = &mut out[at].0;
                row.ends_turn = true;
                let mut h = DefaultHasher::new();
                (row.ver, true).hash(&mut h);
                row.ver = h.finish();
            }
        }
        // The scope's last run is live while its agent works; in the main
        // transcript, only while that run's turn is the one running.
        let live = working
            && run
                .last()
                .is_some_and(|r| !main || r.item.turn == self.running);
        self.flush_run(scope, depth, &mut run, live, out);
        if let Some(id) = turn.map(root)
            && Some(id) != running
            && Some(id) != cut
        {
            let rows = edits.get(&id).map(Vec::as_slice).unwrap_or_default();
            self.files(id, rows, out);
        }
    }

    /// Makes skill instructions `item` a member of the row of the call or
    /// prompt it belongs to, if that row is shown, and says whether it is.
    fn attach(&self, scope: &ScopeId, item: &TimelineRow, out: &mut [(Row, Kind)]) -> bool {
        let Some(parent) = &item.item.parent else {
            return false;
        };
        let key = RowKey::Item(scope.clone(), parent.clone());
        let Some((row, _)) = out.iter_mut().rev().find(|(r, _)| r.key == key) else {
            return false;
        };
        row.members.push(item.item.id.clone());
        let fold = RowKey::Item(scope.clone(), item.item.id.clone());
        row.ver = rehash(row.ver, (item.rev, self.is_open(&fold)));
        true
    }

    /// The files row of `turn`, once it is over, if it edited any file.
    fn files(&self, turn: TurnId, edits: &[&TimelineRow], out: &mut Vec<(Row, Kind)>) {
        let git_ver = self.git_files.get(&turn).copied();
        if !edits.iter().any(|e| is_edit(e)) && git_ver.is_none() {
            return;
        }
        let mut h = DefaultHasher::new();
        git_ver.hash(&mut h);
        for edit in edits {
            edit.item.id.hash(&mut h);
            edit.rev.hash(&mut h);
            self.is_file_open(turn, edit_path(edit)).hash(&mut h);
        }
        let mut open_for_turn: Vec<&str> = self
            .open_files
            .iter()
            .filter(|(t, _)| *t == turn)
            .map(|(_, p)| p.as_str())
            .collect();
        open_for_turn.sort_unstable();
        open_for_turn.hash(&mut h);
        let mut files = row(RowKey::Files(turn), 0, h.finish());
        files.members = edits.iter().map(|e| e.item.id.clone()).collect();
        out.push((files, Kind::Other));
    }

    /// An item's row.
    fn push_item(
        &mut self,
        scope: &ScopeId,
        depth: u8,
        item: &TimelineRow,
        out: &mut Vec<(Row, Kind)>,
    ) {
        let key = RowKey::Item(scope.clone(), item.item.id.clone());
        let open = self.is_open(&key);
        let kind = match &item.item.body {
            ItemBody::ToolCall {
                tool: ToolKind::Skill,
                ..
            } => Kind::Other,
            body if super::subagent_type::defines_subagent(body) => Kind::Other,
            ItemBody::Subagent { .. } | ItemBody::ToolCall { .. } => Kind::Step,
            ItemBody::UserMessage { .. } => Kind::User,
            _ => Kind::Other,
        };
        let mut ver = rev_ver(item, open);
        if let ItemBody::UserMessage { text, .. } = &item.item.body
            && self.typed_skill(text).is_some()
        {
            let line = RowKey::Skill(scope.clone(), item.item.id.clone());
            ver = rehash(ver, (true, self.is_open(&line)));
        }
        let mut row = row(key, depth, ver);
        row.images = own_images(item);
        out.push((row, kind));
    }

    /// The row of reads and searches `group`, in an open run, and when
    /// open, their rows below it, a level in.
    fn explored(
        &mut self,
        scope: &ScopeId,
        depth: u8,
        group: &[&TimelineRow],
        out: &mut Vec<(Row, Kind)>,
    ) {
        let key = RowKey::Explored(scope.clone(), group[0].item.id.clone());
        if let Some(item) = &self.reveal
            && group.iter().any(|m| m.item.id == *item)
        {
            self.open.insert(key.clone());
        }
        let open = self.is_open(&key);
        let mut h = DefaultHasher::new();
        open.hash(&mut h);
        for member in group {
            member.rev.hash(&mut h);
            member.item.id.hash(&mut h);
        }
        let mut header = row(key, depth, h.finish());
        header.members = group.iter().map(|m| m.item.id.clone()).collect();
        out.push((header, Kind::Step));
        if open {
            for member in group {
                let key = RowKey::Item(scope.clone(), member.item.id.clone());
                let ver = rev_ver(member, self.is_open(&key));
                let mut row = row(key, depth + 1, ver);
                row.images = own_images(member);
                out.push((row, Kind::Step));
            }
        }
    }

    /// A row for each of `steps`: thoughts in a row as one, and unless every
    /// step is to show, reads and searches in a row, among other work, on
    /// one row that opens to list them.
    fn list_steps(
        &mut self,
        scope: &ScopeId,
        depth: u8,
        steps: &[&TimelineRow],
        out: &mut Vec<(Row, Kind)>,
    ) {
        let groups =
            steps.chunk_by(|a, b| (is_thought(a) && is_thought(b)) || (explores(a) && explores(b)));
        for group in groups {
            let [lead, rest @ ..] = group else { continue };
            if !self.detailed
                && explores(lead)
                && group.len() >= EXPLORED_MIN
                && group.len() < steps.len()
            {
                self.explored(scope, depth, group, out);
                continue;
            }
            if !is_thought(lead) {
                for member in group {
                    match member.item.body {
                        ItemBody::SkillInstructions { .. } => {
                            self.attach(scope, member, out);
                        }
                        _ => self.push_item(scope, depth, member, out),
                    }
                }
                continue;
            }
            let key = RowKey::Item(scope.clone(), lead.item.id.clone());
            let mut ver = rev_ver(lead, self.is_open(&key));
            for member in rest {
                ver = rehash(ver, (&member.item.id, member.rev));
            }
            let mut member = row(key, depth, ver);
            member.members = rest.iter().map(|m| m.item.id.clone()).collect();
            out.push((member, Kind::Step));
        }
    }

    /// Folded, a call alone in its run, or a run of thoughts, opens on the
    /// run's row; detailed, on the item's. Has the one now shown be as the
    /// other was.
    fn carry_open(&mut self, scope: &ScopeId, run: &[&TimelineRow], live: bool) {
        let calls = run.iter().filter(|m| is_call(m)).count();
        if calls > 0 && (run.len() > 1 || live) {
            return;
        }
        let Some(first) = run.first() else { return };
        let on_run = RowKey::Run(scope.clone(), first.item.id.clone());
        let on_item = RowKey::Item(scope.clone(), first.item.id.clone());
        let (from, to) = match self.detailed {
            true => (on_run, on_item),
            false => (on_item, on_run),
        };
        match self.is_open(&from) {
            true => self.open.insert(to),
            false => self.open.remove(&to),
        };
    }

    /// Pushes `run`'s rows. A `live` run shows its latest call on a live
    /// row, below a run row of the calls and thoughts before it, if any.
    /// A finished turn's fold, open, lists what it holds.
    fn flush_run(
        &mut self,
        scope: &ScopeId,
        depth: u8,
        run: &mut Vec<&TimelineRow>,
        live: bool,
        out: &mut Vec<(Row, Kind)>,
    ) {
        let Some(first) = run.first() else { return };
        let turn = (first.item.turn).filter(|_| *scope == ScopeId::Main {});
        let first = first.item.id.clone();
        if self.carry && !(turn.and_then(|t| self.ended.get(&t))).is_some_and(|(_, ran)| *ran) {
            self.carry_open(scope, run, live);
        }
        if self.detailed {
            self.list_steps(scope, depth, run, out);
            run.clear();
            return;
        }
        let fold = turn.filter(|t| self.folds(t));
        let latest = run.iter().rposition(is_call);
        let (head, tail) = match latest {
            Some(at) if live => run.split_at(at),
            _ => (run.as_slice(), &[][..]),
        };
        if !head.is_empty() {
            let key = RowKey::Run(scope.clone(), first.clone());
            let open = self.is_open(&key);
            let held = !tail.is_empty();
            let mut h = DefaultHasher::new();
            (open, held, fold).hash(&mut h);
            for member in head {
                member.rev.hash(&mut h);
                member.item.id.hash(&mut h);
            }
            let mut header = row(key, depth, h.finish());
            header.members = head.iter().map(|m| m.item.id.clone()).collect();
            header.inline_images = head
                .iter()
                .filter(|m| !images(m).is_empty())
                .map(|m| m.item.id.clone())
                .collect();
            header.held = held;
            header.fold = fold;
            if header.inline_card() {
                header.images = own_images(head[0]);
            }
            header.ver = rehash(header.ver, &header.inline_images);
            out.push((header, Kind::Step));
            // Open, a run of thoughts shows their text and a lone call its
            // card on the run's own row; a longer run or a fold lists what
            // it holds.
            let calls = head.iter().filter(|m| is_call(m)).count();
            if open && ((calls > 0 && (head.len() > 1 || held)) || fold.is_some()) {
                self.list_steps(scope, depth, head, out);
            }
        }
        if let [call, after @ ..] = tail {
            // The thought shown is the latest one after the call.
            let thought = after.last();
            let call_key = RowKey::Item(scope.clone(), call.item.id.clone());
            let mut h = DefaultHasher::new();
            self.is_open(&call_key).hash(&mut h);
            for member in std::iter::once(call).chain(thought) {
                member.rev.hash(&mut h);
                member.item.id.hash(&mut h);
            }
            let mut live = row(RowKey::Live(scope.clone(), first), depth, h.finish());
            live.members = std::iter::once(call)
                .chain(thought)
                .map(|m| m.item.id.clone())
                .collect();
            live.images = own_images(call);
            live.inline_images = own_images(call);
            live.ver = rehash(live.ver, (&live.images, &live.inline_images));
            out.push((live, Kind::Step));
        }
        run.clear();
    }
}

/// The images `row`'s call showed the agent.
pub(super) fn images(row: &TimelineRow) -> &[ToolImage] {
    match &row.item.body {
        ItemBody::ToolCall {
            result: Some(result),
            ..
        } => &result.images,
        _ => &[],
    }
}

/// `row`'s item, if its call showed the agent images.
fn own_images(row: &TimelineRow) -> Vec<ItemId> {
    let id = (!images(row).is_empty()).then(|| row.item.id.clone());
    id.into_iter().collect()
}

/// Moves the images of calls listed one after another under the last of
/// them, where they sit side by side.
fn gather_images(out: &mut [(Row, Kind)]) {
    for at in 1..out.len() {
        let (before, [(row, _), ..]) = out.split_at_mut(at) else {
            continue;
        };
        let (prev, _) = &mut before[at - 1];
        let listed = |row: &Row| matches!(row.key, RowKey::Item(..)) && !row.images.is_empty();
        if !listed(prev) || !listed(row) || prev.depth != row.depth {
            continue;
        }
        let mut images = std::mem::take(&mut prev.images);
        row.ver = rehash(row.ver, (&images, prev.ver));
        prev.ver = rehash(prev.ver, "images below");
        images.append(&mut row.images);
        row.images = images;
    }
}

/// The fewest reads and searches in a row an open run lists on one row.
const EXPLORED_MIN: usize = 3;

/// Whether `row` is a call that looks rather than changes: a read, or a
/// search for files or text. One that showed the agent an image doesn't
/// count, as the row of several would hide it.
fn explores(row: &&TimelineRow) -> bool {
    images(row).is_empty()
        && matches!(
            row.item.body,
            ItemBody::ToolCall {
                tool: ToolKind::Read | ToolKind::Glob | ToolKind::Grep,
                ..
            }
        )
}

fn is_rewind(row: &TimelineRow) -> bool {
    matches!(
        row.item.body,
        ItemBody::Notice {
            notice: Notice::Rewound { .. }
        }
    )
}

fn is_move(row: &TimelineRow) -> bool {
    matches!(
        row.item.body,
        ItemBody::Notice {
            notice: Notice::Moved { .. }
        }
    )
}

/// Whether `row` notes that what came before it is over: the agent went on
/// elsewhere, ended or started again.
fn ends_stretch(row: &TimelineRow) -> bool {
    is_move(row)
        || matches!(
            row.item.body,
            ItemBody::Notice {
                notice: Notice::RunEnded { .. } | Notice::Restarted { .. }
            }
        )
}

/// Whether `view` says that the agent started again as `restart` has it,
/// or ends in a note that will say it.
fn tells_restart(view: &TimelineView, restart: &Restart) -> bool {
    let started = (view.rows.values().rev())
        .find(|row| restart_rules(row).is_some())
        .is_some_and(|row| row.item.at_ms >= restart.ended_ms);
    started
        || (view.rows.values().next_back())
            .is_some_and(|last| is_rewind(last) || (is_move(last) && restart.rules.is_empty()))
}

pub(super) fn restart_rules(row: &TimelineRow) -> Option<&[chasm_model::PermissionRule]> {
    match &row.item.body {
        ItemBody::Notice {
            notice: Notice::Restarted { rules },
        } => Some(rules),
        _ => None,
    }
}

fn is_call(row: &&TimelineRow) -> bool {
    matches!(row.item.body, ItemBody::ToolCall { .. })
}

fn is_thought(row: &&TimelineRow) -> bool {
    matches!(row.item.body, ItemBody::Reasoning { .. })
}

/// Whether `row` has nothing to show: a thought with no text yet, finished
/// text or a plan that is blank, or a task list with no tasks.
pub fn is_blank(row: &TimelineRow) -> bool {
    let finished = row.item.status != ItemStatus::Streaming;
    match &row.item.body {
        ItemBody::Reasoning { text } => text.trim().is_empty(),
        ItemBody::AssistantText { text, .. } => finished && text.trim().is_empty(),
        ItemBody::Plan { markdown } => finished && markdown.trim().is_empty(),
        ItemBody::TodoList { todos } => todos.is_empty(),
        ItemBody::TurnDiff { .. } => true,
        _ => false,
    }
}

/// Whether `row` is a question the user answered: part of the
/// conversation, it stays out of its turn's fold.
fn is_answered_question(row: &TimelineRow) -> bool {
    matches!(
        &row.item.body,
        ItemBody::Request {
            req: chasm_model::Request::Question { .. },
            resolution: Some(Resolution::Answered { .. }),
            ..
        }
    )
}

/// Whether `row` is chasm's prompt to go on after a move.
fn is_go_on(row: &TimelineRow) -> bool {
    matches!(&row.item.body, ItemBody::UserMessage { source, .. }
        if super::sender::goes_on(source.as_ref()))
}

/// Whether `row` is a request the user allowed once: the call it let run
/// shows that already, so it takes no row. Denials, Always allow and what
/// Chasm answered itself keep theirs.
fn is_plain_approval(row: &TimelineRow) -> bool {
    matches!(
        &row.item.body,
        ItemBody::Request {
            req: chasm_model::Request::Approval { .. },
            resolution: Some(Resolution::Approved { always: false, .. }),
            ..
        }
    )
}

/// The request that asked to approve each plan of `view`, by the plan's
/// item: a plan's card shows its answer, so the request takes no row.
fn plan_answers(view: &TimelineView) -> HashMap<&ItemId, &TimelineRow> {
    let plans: HashSet<&ItemId> = (view.rows.values())
        .filter(|row| matches!(row.item.body, ItemBody::Plan { .. }))
        .map(|row| &row.item.id)
        .collect();
    (view.rows.values())
        .filter_map(|row| match &row.item.body {
            ItemBody::Request {
                req:
                    chasm_model::Request::Approval {
                        item: Some(plan), ..
                    },
                ..
            } if plans.contains(plan) => Some((plan, row)),
            _ => None,
        })
        .collect()
}

/// Whether `row` is the request of a plan in `plans`.
fn answers_plan(plans: &HashMap<&ItemId, &TimelineRow>, row: &TimelineRow) -> bool {
    matches!(
        &row.item.body,
        ItemBody::Request {
            req: chasm_model::Request::Approval { item: Some(plan), .. },
            ..
        } if plans.get(plan).is_some_and(|request| request.item.id == row.item.id)
    )
}

/// Whether `row` is a call that edited a file.
fn is_edit(row: &TimelineRow) -> bool {
    matches!(
        &row.item.body,
        ItemBody::ToolCall {
            tool: ToolKind::Edit | ToolKind::Write,
            result: Some(ToolResult {
                outcome: ToolOutcome::Success,
                ..
            }),
            ..
        }
    ) && !edit_path(row).is_empty()
}

/// The file an edit call names.
pub fn edit_path(row: &TimelineRow) -> &str {
    match &row.item.body {
        ItemBody::ToolCall { input, .. } => input
            .get("file_path")
            .and_then(|p| p.as_str())
            .unwrap_or(""),
        _ => "",
    }
}

/// The finished turns of `view`, each with the reply that ends it (its
/// last item, if that is text; notices don't count, as they stay out of
/// the fold, nor do reports) and whether it ran a tool, so its work folds.
/// A handoff to a subagent is a row of its own, so it alone folds
/// nothing.
fn ended(view: &TimelineView, running: Option<TurnId>) -> HashMap<TurnId, (Option<ItemId>, bool)> {
    let mut turns: HashMap<TurnId, (&TimelineRow, bool)> = HashMap::new();
    for row in view.rows.values() {
        let Some(turn) = row.item.turn.filter(|t| Some(*t) != running) else {
            continue;
        };
        if is_blank(row) || is_plain_approval(row) || is_go_on(row) {
            continue;
        }
        let call = matches!(
            row.item.body,
            ItemBody::ToolCall { .. } | ItemBody::Subagent { .. }
        ) && !hands_off(row)
            && super::status_items::item_checked(&row.item.body).is_none();
        let last = matches!(
            row.item.body,
            ItemBody::Notice { .. } | ItemBody::SubagentReport { .. }
        );
        let entry = turns.entry(turn).or_insert((row, false));
        if !last {
            entry.0 = row;
        }
        entry.1 |= call;
    }
    turns
        .into_iter()
        .map(|(turn, (last, ran))| {
            let reply = matches!(last.item.body, ItemBody::AssistantText { .. })
                .then(|| last.item.id.clone());
            (turn, (reply, ran))
        })
        .collect()
}

/// Whether `turn` ran at least one foldable tool call.
pub(super) fn turn_ran_foldable_tool(view: &TimelineView, turn: TurnId) -> bool {
    ended(view, None).get(&turn).is_some_and(|(_, ran)| *ran)
}

/// The final reply item of `turn`, if it ends in assistant text.
pub(super) fn turn_final_reply(view: &TimelineView, turn: TurnId) -> Option<ItemId> {
    ended(view, None)
        .get(&turn)
        .and_then(|(reply, _)| reply.clone())
}

/// Whether `row` launches a subagent, or defines the type of one that
/// launches use: its handoff card or line is a row of its own, in a
/// running turn or a finished one, and never folds.
fn hands_off(row: &TimelineRow) -> bool {
    matches!(&row.item.body, ItemBody::Subagent { .. })
        || super::subagent_type::defines_subagent(&row.item.body)
}

fn same_turn(a: &Option<TurnId>, b: &Option<TurnId>) -> bool {
    a == b
}

pub(super) fn ci_notice(id: i64, text: String) -> Row {
    let mut notice = row(RowKey::Ci(id, text), 0, 0);
    notice.gap = Gap::Normal;
    notice
}

/// The row of a watch's finding card, drawn again when what it lists
/// changes, as when its full copy comes or it is opened (`expanded`), or
/// what it offers to do with its watch (`offers`).
pub(super) fn finding_card(
    card: &chasm_protocol::WatchFinding,
    offers: super::findings::Offers,
    expanded: bool,
) -> Row {
    let shown = super::findings::shown_items(card, expanded);
    let ver = rehash(0, (super::findings::found(card), shown, offers));
    let mut row = row(RowKey::Finding(card.id), 0, ver);
    row.gap = Gap::Normal;
    row
}

/// The row of a running watch's card, drawn again once its spec is in
/// (`loaded`), and as it pauses, for a reason that takes its own lines
/// (`paused`), or resumes.
pub(super) fn watch_card(
    watch: &chasm_protocol::WatchSummary,
    loaded: super::watches::Loaded,
    paused: Option<String>,
) -> Row {
    let mut row = row(
        RowKey::Watch(watch.id.clone()),
        0,
        rehash(0, (loaded, paused)),
    );
    row.gap = Gap::Normal;
    row
}

/// The row of an automation's card, drawn again when what it is `drawn`
/// from changes.
pub(super) fn automation_card(id: crate::workspace::AutomationKey, drawn: impl Hash) -> Row {
    let mut row = row(RowKey::Automation(id), 0, rehash(0, drawn));
    row.gap = Gap::Normal;
    row
}

/// The row of an agent the chat's own started: one line, whatever it says.
pub(super) fn started_agent(id: chasm_model::SessionId) -> Row {
    let mut row = row(RowKey::Started(id), 0, 0);
    row.gap = Gap::Normal;
    row
}

/// Has the started agents among placed `rows` follow the work before them
/// and each other as closely as steps do.
pub(super) fn tighten_started(rows: &mut [Row]) {
    for ix in 1..rows.len() {
        let after_step = matches!(
            rows[ix - 1].key,
            RowKey::Started(_) | RowKey::Run(..) | RowKey::Explored(..) | RowKey::Live(..)
        );
        if after_step && matches!(rows[ix].key, RowKey::Started(_)) {
            rows[ix].gap = Gap::Tight;
            rows[ix].ver = 1;
        }
    }
}

fn row(key: RowKey, depth: u8, ver: u64) -> Row {
    Row {
        key,
        members: Vec::new(),
        images: Vec::new(),
        inline_images: Vec::new(),
        held: false,
        fold: None,
        worked: None,
        ends_turn: false,
        depth,
        gap: Gap::None,
        ver,
    }
}

/// `ver` changed by `what`.
pub(super) fn rehash(ver: u64, what: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    ver.hash(&mut h);
    what.hash(&mut h);
    h.finish()
}

fn rev_ver(row: &TimelineRow, open: bool) -> u64 {
    let mut h = DefaultHasher::new();
    row.rev.hash(&mut h);
    open.hash(&mut h);
    h.finish()
}

/// `rows` with each item row that `split` gives parts for cut into a row
/// per part: the item's own row is the first, and parts after it follow
/// without a gap. `split` gives each part's version, which changes
/// whenever what the part shows may change its height; an item with no
/// parts keeps its row.
pub fn split(
    rows: impl IntoIterator<Item = Row>,
    mut split: impl FnMut(usize, &ScopeId, &ItemId) -> Vec<u64>,
) -> Vec<Row> {
    let rows = rows.into_iter();
    let mut out = Vec::with_capacity(rows.size_hint().0);
    for mut row in rows {
        let RowKey::Item(scope, id) = &row.key else {
            out.push(row);
            continue;
        };
        let vers = split(out.len(), scope, id);
        let Some((first, rest)) = vers.split_first() else {
            out.push(row);
            continue;
        };
        let (scope, id) = (scope.clone(), id.clone());
        let mut h = DefaultHasher::new();
        first.hash(&mut h);
        row.gap.hash(&mut h);
        row.ver = h.finish();
        let (depth, ends_turn, worked) = (row.depth, row.ends_turn, row.worked);
        out.push(row);
        for (n, ver) in rest.iter().enumerate() {
            let mut part = self::row(RowKey::Part(scope.clone(), id.clone(), n + 1), depth, *ver);
            part.gap = Gap::None;
            part.ends_turn = ends_turn;
            part.worked = worked;
            out.push(part);
        }
    }
    out
}

/// How to turn a list of `old` rows into `new` ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Patch {
    /// In `old`'s indexes, highest first, so each applies as is.
    pub splices: Vec<Splice>,
    /// Rows that stayed but changed, in `new`'s indexes; apply after the
    /// splices.
    pub remeasure: Vec<Range<usize>>,
}

/// `old` rows replaced by `count` new ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Splice {
    pub old: Range<usize>,
    pub count: usize,
}

impl Patch {
    fn remeasure(&mut self, ix: usize) {
        match self.remeasure.last_mut() {
            Some(r) if r.end == ix => r.end += 1,
            _ => self.remeasure.push(ix..ix + 1),
        }
    }

    /// Parts of one reply have ordinal keys, so only a suffix can
    /// appear or disappear. Earlier parts can still change their layout.
    pub fn reply(start: usize, old: &[Row], new: &[Row]) -> Self {
        let mut patch = Self::default();
        for (i, (a, b)) in old.iter().zip(new).enumerate() {
            debug_assert_eq!(a.key, b.key);
            if a.ver != b.ver {
                patch.remeasure(start + i);
            }
        }
        if old.len() != new.len() {
            let shared = old.len().min(new.len());
            patch.splices.push(Splice {
                old: start + shared..start + old.len(),
                count: new.len() - shared,
            });
        }
        patch
    }
}

/// `out`'s rows with the gaps between them, each row's version covering
/// its gap.
fn spaced(mut out: Vec<(Row, Kind)>) -> Vec<Row> {
    gather_images(&mut out);
    let mut prev: Option<(Kind, u8)> = None;
    for (row, kind) in out.iter_mut() {
        row.gap = match prev {
            None => Gap::Top,
            Some((Kind::Step, depth)) if *kind == Kind::Step && depth == row.depth => Gap::Tight,
            Some(_) if *kind == Kind::User => Gap::Turn,
            Some(_) => Gap::Normal,
        };
        prev = Some((*kind, row.depth));
        let mut h = DefaultHasher::new();
        row.ver.hash(&mut h);
        row.gap.hash(&mut h);
        row.ver = h.finish();
    }
    out.into_iter().map(|(row, _)| row).collect()
}

/// Matches rows by key, in order: every row in both lists stays, and only
/// the gaps between them are spliced.
pub fn diff(old: &[Row], new: &[Row]) -> Patch {
    let index: HashMap<&RowKey, usize> = old.iter().enumerate().map(|(i, r)| (&r.key, i)).collect();
    let mut patch = Patch::default();
    // The next unmatched row of each list.
    let (mut o, mut n) = (0, 0);
    for (ni, row) in new.iter().enumerate() {
        let Some(&oi) = index.get(&row.key) else {
            continue;
        };
        if oi < o {
            // Out of order: it was already spliced out, so it is new here.
            continue;
        }
        if oi > o || ni > n {
            patch.splices.push(Splice {
                old: o..oi,
                count: ni - n,
            });
        }
        if old[oi].ver != row.ver {
            patch.remeasure(ni);
        }
        o = oi + 1;
        n = ni + 1;
    }
    if o < old.len() || n < new.len() {
        patch.splices.push(Splice {
            old: o..old.len(),
            count: new.len() - n,
        });
    }
    patch.splices.reverse();
    patch
}

#[cfg(test)]
mod tests {
    use chasm_client::{Event, Store, TopicHandle, View};
    use chasm_model::{Item, ItemStatus, TaskId};
    use chasm_protocol::{
        ItemRev, Op, PageCursor, Row as WireRow, ServerMsg, SubId, Topic, TopicSnapshot,
    };
    use gpui::{ListAlignment, ListOffset, ListState, px};

    use super::*;

    const H: TopicHandle = TopicHandle(1);

    fn session() -> chasm_model::SessionId {
        "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
    }

    fn item(pos: u64, body: ItemBody) -> TimelineRow {
        TimelineRow {
            pos: TimelinePos(pos),
            rev: ItemRev { epoch: 1, n: 1 },
            item: Item {
                id: ItemId::user(&format!("i{pos}")),
                scope: ScopeId::Main {},
                parent: None,
                turn: None,
                status: ItemStatus::Complete,
                at_ms: 0,
                body,
            },
            text_total: None,
        }
    }

    fn text(pos: u64) -> TimelineRow {
        item(
            pos,
            ItemBody::AssistantText {
                text: format!("text {pos}"),
                resume_at: None,
            },
        )
    }

    fn tool(pos: u64) -> TimelineRow {
        item(
            pos,
            ItemBody::ToolCall {
                tool: ToolKind::Bash,
                name: "Bash".into(),
                input: serde_json::json!({"command": "ls"}),
                result: None,
                ended_ms: None,
                live_tail: None,
            },
        )
    }

    /// A store tracking a main-scope timeline, fed by `msgs` in turn.
    struct Feed {
        store: Store,
        seq: u64,
    }

    impl Feed {
        fn new(rows: Vec<TimelineRow>, len: u64, older: Option<u64>) -> Self {
            let mut store = Store::new();
            store.track(
                H,
                Topic::Timeline {
                    session: session(),
                    scope: ScopeId::Main {},
                    tail: 100,
                },
            );
            let mut feed = Self { store, seq: 0 };
            feed.store
                .apply(Event::Resubscribed {
                    handle: H,
                    sub: SubId(1),
                })
                .unwrap();
            feed.send(ServerMsg::Snapshot {
                sub: SubId(1),
                seq: 0,
                body: TopicSnapshot::Timeline {
                    rows,
                    len,
                    older: older.map(cursor),
                },
            });
            feed
        }

        fn send(&mut self, mut msg: ServerMsg) {
            match &mut msg {
                ServerMsg::Snapshot { seq, .. }
                | ServerMsg::Delta { seq, .. }
                | ServerMsg::PageAdded { seq, .. } => *seq = self.seq,
                _ => {}
            }
            self.seq += 1;
            self.store.apply(Event::Topic { handle: H, msg }).unwrap();
        }

        fn delta(&mut self, ops: Vec<Op>) {
            self.send(ServerMsg::Delta {
                sub: SubId(1),
                seq: 0,
                ops,
            });
        }

        fn page(&mut self, rows: Vec<TimelineRow>, older: Option<u64>) {
            self.send(ServerMsg::PageAdded {
                sub: SubId(1),
                seq: 0,
                rows,
                older: older.map(cursor),
            });
        }

        fn view(&self) -> &TimelineView {
            match &self.store.get(H).unwrap().view {
                View::Timeline(v) => v,
                v => panic!("{v:?}"),
            }
        }

        fn project(&self, model: &mut ChatModel) -> Vec<Row> {
            self.project_with(model, &Tail::default())
        }

        fn project_with(&self, model: &mut ChatModel, tail: &Tail) -> Vec<Row> {
            let view = self.view();
            model.project(Some(view), tail)
        }
    }

    fn cursor(before: u64) -> PageCursor {
        PageCursor {
            epoch: 1,
            before: TimelinePos(before),
        }
    }

    fn upsert(row: TimelineRow) -> Op {
        Op::Upsert(Box::new(WireRow::Item(row)))
    }

    fn keys(rows: &[Row]) -> Vec<RowKey> {
        rows.iter().map(|r| r.key.clone()).collect()
    }

    /// Applies `patch` to `old`'s keys the way the list applies it, filling
    /// spliced-in slots from `new`.
    fn replay(old: &[Row], new: &[Row], patch: &Patch) -> Vec<Option<RowKey>> {
        let mut keys: Vec<Option<RowKey>> = old.iter().map(|r| Some(r.key.clone())).collect();
        for s in &patch.splices {
            keys.splice(s.old.clone(), std::iter::repeat_n(None, s.count));
        }
        assert_eq!(keys.len(), new.len());
        for (slot, row) in keys.iter_mut().zip(new) {
            match slot {
                Some(k) => assert_eq!(k, &row.key, "a kept row moved"),
                None => *slot = Some(row.key.clone()),
            }
        }
        keys
    }

    fn list_with(rows: &[Row]) -> ListState {
        ListState::new(rows.len(), ListAlignment::Bottom, px(600.))
    }

    fn apply(list: &ListState, patch: &Patch) {
        for s in &patch.splices {
            list.splice(s.old.clone(), s.count);
        }
        for r in &patch.remeasure {
            list.remeasure_items(r.clone());
        }
    }

    fn rewind(pos: u64) -> TimelineRow {
        let notice = Notice::Rewound {
            rewind: chasm_client::new_action_id(),
            prompt: "edit this".into(),
            files: chasm_model::RewoundFiles::Kept {},
            context: false,
        };
        item(pos, ItemBody::Notice { notice })
    }

    fn restart(pos: u64, rules: Vec<chasm_model::PermissionRule>) -> TimelineRow {
        let notice = Notice::Restarted { rules };
        item(pos, ItemBody::Notice { notice })
    }

    #[test]
    fn a_rewind_keeps_the_restart_rules_across_a_page_boundary() {
        let rule = chasm_model::PermissionRule {
            tool: "Read".into(),
            content: None,
        };
        let start = restart(1, vec![rule]);
        let rewind = rewind(2);
        let mut model = ChatModel::default();
        let mut feed = Feed::new(vec![rewind.clone()], 2, Some(2));
        let before = feed.project(&mut model);
        feed.page(vec![start.clone()], None);
        let rows = feed.project(&mut model);
        assert_eq!(
            keys(&rows),
            [RowKey::Item(ScopeId::Main {}, rewind.item.id)]
        );
        assert_eq!(rows[0].members, [start.item.id]);
        assert_ne!(before.last().unwrap().ver, rows[0].ver);
    }

    #[test]
    fn a_page_and_a_stream_in_one_batch_keep_the_top_row() {
        let mut model = ChatModel::default();
        let rows: Vec<_> = (10..20).map(text).collect();
        let mut streaming = text(20);
        streaming.item.status = ItemStatus::Streaming;
        let mut all = rows.clone();
        all.push(streaming.clone());
        let mut feed = Feed::new(all, 30, Some(10));
        let old = feed.project(&mut model);
        assert_eq!(old[0].key, RowKey::Older(ScopeId::Main {}));

        // The reader is 17 px into the item at position 13.
        let list = list_with(&old);
        let top = old
            .iter()
            .position(|r| r.key == RowKey::Item(ScopeId::Main {}, ItemId::user("i13")))
            .unwrap();
        list.scroll_to(ListOffset {
            item_ix: top,
            offset_in_item: px(17.),
        });

        // One batch: a page arrives, the streaming item grows, a new item.
        feed.page((2..10).map(text).collect(), Some(2));
        feed.delta(vec![
            Op::Append {
                id: streaming.item.id.clone(),
                rev: ItemRev { epoch: 1, n: 2 },
                base_len: "text 20".len() as u32,
                text: " more".into(),
            },
            upsert(text(21)),
            Op::Len { len: 31 },
        ]);
        let new = feed.project(&mut model);
        let patch = diff(&old, &new);
        replay(&old, &new, &patch);
        // No splice touches the top row.
        for s in &patch.splices {
            assert!(!s.old.contains(&top), "{s:?}");
        }
        apply(&list, &patch);
        assert_eq!(list.item_count(), new.len());
        let after = list.logical_scroll_top();
        assert_eq!(new[after.item_ix].key, old[top].key);
        assert_eq!(after.offset_in_item, px(17.));
        // The streaming row is remeasured, not replaced.
        let streaming_ix = new
            .iter()
            .position(|r| r.key == RowKey::Item(ScopeId::Main {}, streaming.item.id.clone()))
            .unwrap();
        assert!(patch.remeasure.iter().any(|r| r.contains(&streaming_ix)));
    }

    #[test]
    fn consecutive_tool_calls_share_a_run_row() {
        let mut model = ChatModel::default();
        let mut feed = Feed::new(vec![text(0), tool(1), tool(2), text(3)], 4, None);
        let rows = feed.project(&mut model);
        let run = RowKey::Run(ScopeId::Main {}, ItemId::user("i1"));
        assert_eq!(
            keys(&rows),
            vec![
                RowKey::Item(ScopeId::Main {}, ItemId::user("i0")),
                run.clone(),
                RowKey::Item(ScopeId::Main {}, ItemId::user("i3")),
            ]
        );
        assert_eq!(rows[1].members.len(), 2);

        // Opening the run lists its calls below the same header row.
        model.toggle(run.clone());
        let open = feed.project(&mut model);
        let patch = diff(&rows, &open);
        assert_eq!(
            patch.splices,
            vec![Splice {
                old: 2..2,
                count: 2
            }]
        );
        assert_eq!(patch.remeasure, std::iter::once(1..2).collect::<Vec<_>>());
        assert_eq!(open[2].gap, Gap::Tight);

        // A call joining the run at the tail keeps its key.
        feed.delta(vec![upsert(tool(4)), Op::Len { len: 5 }]);
        let grown = feed.project(&mut model);
        assert_eq!(grown[1].key, run);
        let patch = diff(&open, &grown);
        replay(&open, &grown, &patch);
    }

    /// Thoughts are run members wherever they fall: before a run's first
    /// call, between calls, or with no call at all. Only text splits runs.
    /// Open, a run lists thoughts in a row as one row.
    #[test]
    fn thoughts_join_runs_and_share_rows() {
        let thought = |pos| {
            item(
                pos,
                ItemBody::Reasoning {
                    text: format!("thought {pos}"),
                },
            )
        };
        // A model call's thinking, then a call; two thoughts and a call;
        // a note and a call; two thoughts and a reply.
        let feed = Feed::new(
            vec![
                thought(0),
                tool(1),
                thought(2),
                thought(3),
                tool(4),
                text(5),
                tool(6),
                text(7),
                thought(8),
                thought(9),
                text(10),
            ],
            11,
            None,
        );
        let key = |n: &str| ItemId::user(n);
        let main = || ScopeId::Main {};
        let mut model = ChatModel::default();
        let rows = feed.project(&mut model);
        assert_eq!(
            keys(&rows),
            vec![
                RowKey::Run(main(), key("i0")),
                RowKey::Item(main(), key("i5")),
                RowKey::Run(main(), key("i6")),
                RowKey::Item(main(), key("i7")),
                RowKey::Run(main(), key("i8")),
                RowKey::Item(main(), key("i10")),
            ]
        );
        assert_eq!(
            rows[0].members,
            ["i0", "i1", "i2", "i3", "i4"].map(key).to_vec()
        );
        assert_eq!(rows[4].members, vec![key("i8"), key("i9")]);

        // Open, the first run lists its thoughts between its calls, the
        // two in a row as one; the lone call and the thoughts alone show
        // on their own rows.
        for n in ["i0", "i6", "i8"] {
            model.toggle(RowKey::Run(main(), key(n)));
        }
        let rows = feed.project(&mut model);
        assert_eq!(
            keys(&rows)[..5],
            [
                RowKey::Run(main(), key("i0")),
                RowKey::Item(main(), key("i0")),
                RowKey::Item(main(), key("i1")),
                RowKey::Item(main(), key("i2")),
                RowKey::Item(main(), key("i4")),
            ]
        );
        assert_eq!(rows[3].members, vec![key("i3")]);
        assert_eq!(
            keys(&rows)[5..],
            [
                RowKey::Item(main(), key("i5")),
                RowKey::Run(main(), key("i6")),
                RowKey::Item(main(), key("i7")),
                RowKey::Run(main(), key("i8")),
                RowKey::Item(main(), key("i10")),
            ]
        );
    }

    /// While its turn runs, the transcript's last run shows its latest call
    /// on a live row that keeps its key as calls come; the run row above
    /// holds the calls and thoughts before it.
    #[test]
    fn a_running_turns_last_run_shows_its_latest_call_live() {
        let thought = |pos, text: &str| {
            let mut row = item(pos, ItemBody::Reasoning { text: text.into() });
            row.item.status = ItemStatus::Streaming;
            in_turn(1, row)
        };
        let main = |n: &str| ItemId::user(n);
        let (run, live) = (
            RowKey::Run(ScopeId::Main {}, main("i1")),
            RowKey::Live(ScopeId::Main {}, main("i1")),
        );
        let mut model = ChatModel::default();
        model.set_running(Some(turn(1)));
        let mut feed = Feed::new(vec![in_turn(1, text(0)), in_turn(1, tool(1))], 2, None);

        // One call: only the live row.
        let one = feed.project(&mut model);
        assert_eq!(keys(&one)[1..], *std::slice::from_ref(&live));
        assert_eq!(one[1].members, vec![main("i1")]);

        // A thought without text yet shows nowhere and splits nothing.
        feed.delta(vec![upsert(thought(2, "")), Op::Len { len: 3 }]);
        let blank = feed.project(&mut model);
        assert_eq!(keys(&blank), keys(&one));

        // The next call moves the first into a held run row above.
        feed.delta(vec![upsert(in_turn(1, tool(3))), Op::Len { len: 4 }]);
        let two = feed.project(&mut model);
        assert_eq!(keys(&two)[1..], [run.clone(), live.clone()]);
        assert_eq!(two[1].members, vec![main("i1")]);
        assert!(two[1].held);
        assert_eq!(two[2].members, vec![main("i3")]);

        // A thought with text after the latest call shows on the live row.
        feed.delta(vec![
            upsert(thought(4, "Check the log.")),
            Op::Len { len: 5 },
        ]);
        let thinking = feed.project(&mut model);
        assert_eq!(keys(&thinking), keys(&two));
        assert_eq!(thinking[2].members, vec![main("i3"), main("i4")]);

        // Once the turn ends, its work folds into one run row, the text
        // before the calls with it, and the live row goes.
        model.set_running(None);
        let done = feed.project(&mut model);
        assert_eq!(keys(&done), [RowKey::Run(ScopeId::Main {}, main("i0"))]);
        assert_eq!(
            done[0].members,
            vec![main("i0"), main("i1"), main("i3"), main("i4")]
        );
        assert_eq!(done[0].fold, Some(turn(1)));
        assert!(!done[0].held);
    }

    /// An approval allowed once takes no row, and the calls around it
    /// share one run; the others keep theirs.
    #[test]
    fn only_an_approval_allowed_once_takes_no_row() {
        let request = |pos, resolution| {
            item(
                pos,
                ItemBody::Request {
                    id: chasm_model::RequestId {
                        run: chasm_model::RunSeq(1),
                        provider: format!("r{pos}"),
                    },
                    req: chasm_model::Request::Approval {
                        tool: "Bash".into(),
                        input: serde_json::json!({"command": "ls"}),
                        item: None,
                        always: None,
                        options: None,
                        subagent: None,
                        flagged: None,
                    },
                    resolution,
                },
            )
        };
        let approved = |always| {
            Some(Resolution::Approved {
                action: None,
                always,
                rules: Vec::new(),
                mode: None,
            })
        };
        let mut model = ChatModel::default();
        let feed = Feed::new(
            vec![
                request(0, approved(false)),
                tool(1),
                request(2, approved(false)),
                tool(3),
                request(4, approved(true)),
                request(
                    5,
                    Some(Resolution::Denied {
                        action: None,
                        message: None,
                        sent_back: false,
                    }),
                ),
                request(6, Some(Resolution::Refused {})),
                request(7, None),
            ],
            8,
            None,
        );
        let rows = feed.project(&mut model);
        let key = |n: &str| ItemId::user(n);
        assert_eq!(
            keys(&rows),
            vec![
                RowKey::Run(ScopeId::Main {}, key("i1")),
                RowKey::Item(ScopeId::Main {}, key("i4")),
                RowKey::Item(ScopeId::Main {}, key("i5")),
                RowKey::Item(ScopeId::Main {}, key("i6")),
                RowKey::Item(ScopeId::Main {}, key("i7")),
            ]
        );
        assert_eq!(rows[0].members.len(), 2);
    }

    #[test]
    fn a_page_never_extends_a_shown_run() {
        let mut model = ChatModel::default();
        let mut feed = Feed::new(vec![tool(5), tool(6)], 7, Some(5));
        let old = feed.project(&mut model);
        let run = RowKey::Run(ScopeId::Main {}, ItemId::user("i5"));
        assert_eq!(old[1].key, run);
        let list = list_with(&old);
        list.scroll_to(ListOffset {
            item_ix: 1,
            offset_in_item: px(4.),
        });

        // The page ends in a tool call of the same turn: a run of its own.
        feed.page(vec![text(2), tool(3), tool(4)], Some(2));
        let new = feed.project(&mut model);
        assert_eq!(
            keys(&new),
            vec![
                RowKey::Older(ScopeId::Main {}),
                RowKey::Item(ScopeId::Main {}, ItemId::user("i2")),
                RowKey::Run(ScopeId::Main {}, ItemId::user("i3")),
                run.clone(),
            ]
        );
        let patch = diff(&old, &new);
        // The shown run only moves closer to the run above it.
        assert_eq!(
            patch.splices,
            vec![Splice {
                old: 1..1,
                count: 2
            }]
        );
        assert_eq!(new[3].gap, Gap::Tight);
        apply(&list, &patch);
        assert_eq!(
            list.logical_scroll_top(),
            ListOffset {
                item_ix: 3,
                offset_in_item: px(4.)
            }
        );
    }

    fn launch(pos: u64, task: &str) -> TimelineRow {
        item(
            pos,
            ItemBody::Subagent {
                task: Some(TaskId(task.into())),
                description: "look around".into(),
                prompt: "p".into(),
                result: None,
                ended_ms: None,
                agent: Default::default(),
            },
        )
    }

    /// The handoff to a native subagent is a row of its own: in a running
    /// turn, between the runs of calls around it, and once the turn is
    /// over, between the folds of its work, keeping its place and key.
    #[test]
    fn a_handoff_never_folds_into_its_turns_work() {
        let main = |n: &str| ItemId::user(n);
        let item_key = |n: &str| RowKey::Item(ScopeId::Main {}, main(n));
        let run = |n: &str| RowKey::Run(ScopeId::Main {}, main(n));
        let rows = vec![
            in_turn(1, prompt(0)),
            in_turn(1, tool(1)),
            in_turn(1, launch(2, "t1")),
            in_turn(1, tool(3)),
            in_turn(1, text(4)),
        ];
        let feed = Feed::new(rows, 5, None);
        let mut model = ChatModel::default();
        model.set_running(Some(turn(1)));
        let live = feed.project(&mut model);
        assert_eq!(
            keys(&live),
            [
                item_key("i0"),
                run("i1"),
                item_key("i2"),
                run("i3"),
                item_key("i4"),
            ]
        );

        model.set_running(None);
        let done = feed.project(&mut model);
        assert_eq!(
            keys(&done),
            [
                item_key("i0"),
                run("i1"),
                item_key("i2"),
                run("i3"),
                item_key("i4"),
            ]
        );
        assert_eq!(done[1].fold, Some(turn(1)));
        assert_eq!(done[2].fold, None);
        assert_eq!(done[3].fold, Some(turn(1)));
        assert_eq!(done[3].members, [main("i3")]);
        // Opening the folds lists their calls, never the handoff.
        model.toggle(run("i1"));
        model.toggle(run("i3"));
        let open = feed.project(&mut model);
        let handoffs = keys(&open).iter().filter(|k| **k == item_key("i2")).count();
        assert_eq!(handoffs, 1);
    }

    #[test]
    fn diff_handles_removals_and_replacements() {
        let rows = |ks: &[u64]| -> Vec<Row> {
            ks.iter()
                .map(|k| {
                    row(
                        RowKey::Item(ScopeId::Main {}, ItemId::user(&k.to_string())),
                        0,
                        *k,
                    )
                })
                .collect()
        };
        let old = rows(&[1, 2, 3, 4, 5]);
        let new = rows(&[0, 2, 4, 6]);
        let patch = diff(&old, &new);
        assert_eq!(
            patch.splices,
            vec![
                Splice {
                    old: 4..5,
                    count: 1
                },
                Splice {
                    old: 2..3,
                    count: 0
                },
                Splice {
                    old: 0..1,
                    count: 1
                },
            ]
        );
        replay(&old, &new, &patch);
        assert_eq!(diff(&new, &new), Patch::default());
        let patch = diff(&[], &new);
        assert_eq!(
            patch.splices,
            vec![Splice {
                old: 0..0,
                count: 4
            }]
        );
    }

    fn prompt(pos: u64) -> TimelineRow {
        item(
            pos,
            ItemBody::UserMessage {
                text: format!("prompt {pos}"),
                attachments: Vec::new(),
                action: None,
                source: None,
                steers: None,
            },
        )
    }

    /// Once a turn that ran tools is over, its work folds into one run row
    /// between its prompt and the reply that ends it, which alone offers
    /// its actions; a turn that ran none folds nothing, and a running turn
    /// stays unfolded.
    #[test]
    fn a_finished_turn_folds_its_work_under_its_prompt() {
        let main = |n: &str| ItemId::user(n);
        let item_key = |n: &str| RowKey::Item(ScopeId::Main {}, main(n));
        let rows = vec![
            in_turn(1, prompt(0)),
            in_turn(1, text(1)),
            in_turn(1, tool(2)),
            in_turn(1, text(3)),
            in_turn(2, prompt(4)),
            in_turn(2, text(5)),
            in_turn(3, prompt(6)),
            in_turn(3, tool(7)),
        ];
        let feed = Feed::new(rows, 8, None);
        let mut model = ChatModel::default();
        model.set_running(Some(turn(3)));
        let rows = feed.project(&mut model);
        assert_eq!(
            keys(&rows),
            [
                item_key("i0"),
                RowKey::Run(ScopeId::Main {}, main("i1")),
                item_key("i3"),
                item_key("i4"),
                item_key("i5"),
                item_key("i6"),
                RowKey::Live(ScopeId::Main {}, main("i7")),
            ]
        );
        assert_eq!(rows[1].members, vec![main("i1"), main("i2")]);
        assert_eq!(rows[1].fold, Some(turn(1)));
        let ends: Vec<bool> = rows.iter().map(|r| r.ends_turn).collect();
        assert_eq!(ends, [false, false, true, false, true, false, false]);

        // Open, the fold lists what it holds.
        model.toggle(RowKey::Run(ScopeId::Main {}, main("i1")));
        let open = feed.project(&mut model);
        assert_eq!(keys(&open)[2..4], [item_key("i1"), item_key("i2")]);
    }

    /// A plan stays outside its finished turn's fold, and its card holds
    /// the request that asked to approve it, which takes no row itself.
    /// Detailed, a turn's steps have rows of their own while it runs and
    /// once it is over, and a lone call stays as open as it was.
    #[test]
    fn detailed_steps_are_never_grouped() {
        let rows = vec![
            in_turn(1, prompt(0)),
            in_turn(1, tool(1)),
            in_turn(1, tool(2)),
            in_turn(1, text(3)),
            in_turn(2, prompt(4)),
            in_turn(2, tool(5)),
            in_turn(2, text(6)),
            in_turn(2, tool(7)),
            in_turn(2, tool(8)),
        ];
        let feed = Feed::new(rows, 9, None);
        let mut model = ChatModel::default();
        model.set_running(Some(turn(2)));
        let id = |pos: u64| ItemId::user(&format!("i{pos}"));
        let key = |pos| RowKey::Item(ScopeId::Main {}, id(pos));
        let run = |pos| RowKey::Run(ScopeId::Main {}, id(pos));
        let folded = keys(&feed.project(&mut model));
        assert!(folded.contains(&run(1)) && folded.contains(&run(5)));
        model.toggle(run(5));

        assert!(model.set_detailed(true));
        let shown = keys(&feed.project(&mut model));
        model.carried();
        assert_eq!(shown, (0..9).map(key).collect::<Vec<_>>());
        assert!(model.is_open(&key(5)));
        model.set_running(None);
        assert_eq!(keys(&feed.project(&mut model)), shown);

        model.set_running(Some(turn(2)));
        model.toggle(key(5));
        assert!(model.set_detailed(false));
        assert_eq!(keys(&feed.project(&mut model)), folded);
        assert!(!model.is_open(&run(5)));
    }

    #[test]
    fn a_plan_stays_out_of_the_fold_and_holds_its_answer() {
        let plan = item(
            2,
            ItemBody::Plan {
                markdown: "1. Read the code".into(),
            },
        );
        let answer = |resolution: Option<Resolution>| {
            let mut row = item(
                3,
                ItemBody::Request {
                    id: chasm_model::RequestId {
                        run: chasm_model::RunSeq(1),
                        provider: "plan".into(),
                    },
                    req: chasm_model::Request::Approval {
                        tool: "ExitPlanMode".into(),
                        input: serde_json::json!({"plan": "1. Read the code"}),
                        item: Some(ItemId::user("i2")),
                        always: None,
                        options: None,
                        subagent: None,
                        flagged: None,
                    },
                    resolution: resolution.clone(),
                },
            );
            // An answer is a new revision of the request.
            row.rev.n += u64::from(resolution.is_some());
            row
        };
        let rows = |resolution| {
            [
                prompt(0),
                tool(1),
                plan.clone(),
                answer(resolution),
                tool(4),
                text(5),
            ]
            .into_iter()
            .map(|r| in_turn(1, r))
            .collect()
        };
        let key = |n: &str| RowKey::Item(ScopeId::Main {}, ItemId::user(n));
        let run = |n: &str| RowKey::Run(ScopeId::Main {}, ItemId::user(n));
        let mut model = ChatModel::default();
        let pending = Feed::new(rows(None), 6, None).project(&mut model);
        let approved = Some(Resolution::Approved {
            action: None,
            always: false,
            rules: Vec::new(),
            mode: Some(chasm_model::AgentMode::AcceptEdits),
        });
        let done = Feed::new(rows(approved), 6, None).project(&mut model);
        assert_eq!(
            keys(&done),
            [key("i0"), run("i1"), key("i2"), run("i4"), key("i5")]
        );
        assert_eq!(done[2].members, [ItemId::user("i3")]);
        // Answered, the card is drawn again.
        assert_ne!(pending[2].ver, done[2].ver);
    }

    #[test]
    fn async_questions_and_their_context_stay_outside_the_work_fold() {
        let ask = item(
            4,
            ItemBody::AsyncQuestions {
                context: String::new(),
                questions: vec![chasm_model::AsyncQuestion {
                    id: "q".into(),
                    title: "Which colour?".into(),
                    options: vec!["Blue".into()],
                }],
            },
        );
        let rows = [prompt(0), text(1), tool(2), text(3), ask, text(5)]
            .into_iter()
            .map(|r| in_turn(1, r))
            .collect();
        let feed = Feed::new(rows, 6, None);
        let mut model = ChatModel::default();
        let rows = feed.project(&mut model);
        let key = |n: &str| RowKey::Item(ScopeId::Main {}, ItemId::user(n));
        let fold = RowKey::Run(ScopeId::Main {}, ItemId::user("i1"));
        assert_eq!(
            keys(&rows),
            [key("i0"), fold.clone(), key("i3"), key("i4"), key("i5")]
        );
        assert!(rows.last().unwrap().ends_turn);
        model.toggle(fold);
        let open = feed.project(&mut model);
        assert_eq!(
            keys(&open)[2..],
            [key("i1"), key("i2"), key("i3"), key("i4"), key("i5")]
        );
    }

    /// An item of turn `n`.
    fn in_turn(n: u32, mut row: TimelineRow) -> TimelineRow {
        row.item.turn = Some(turn(n));
        row
    }

    fn turn(n: u32) -> TurnId {
        TurnId {
            run: chasm_model::RunSeq(1),
            n,
        }
    }

    fn edit(pos: u64, path: &str, outcome: Option<ToolOutcome>) -> TimelineRow {
        item(
            pos,
            ItemBody::ToolCall {
                tool: ToolKind::Edit,
                name: "Edit".into(),
                input: serde_json::json!({"file_path": path}),
                result: outcome.map(|outcome| ToolResult {
                    outcome,
                    preview: String::new(),
                    full: None,
                    patch: Vec::new(),
                    exit_code: None,
                    images: Vec::new(),
                }),
                ended_ms: None,
                live_tail: None,
            },
        )
    }

    #[test]
    fn steers_share_one_files_card_only_after_the_work_ends() {
        let steer = |n, pos| {
            let mut row = in_turn(n, prompt(pos));
            let ItemBody::UserMessage { steers, .. } = &mut row.item.body else {
                unreachable!()
            };
            *steers = Some(turn(n - 1));
            row
        };
        let ok = Some(ToolOutcome::Success);
        let before = in_turn(1, edit(2, "a", ok));
        let after = in_turn(2, edit(4, "b", ok));
        let mut feed = Feed::new(vec![in_turn(1, prompt(1)), before.clone()], 2, None);
        let mut model = ChatModel::default();
        let cards = |rows: Vec<Row>| {
            rows.into_iter()
                .filter(|r| matches!(r.key, RowKey::Files(_)))
                .collect::<Vec<_>>()
        };
        model.set_running(Some(turn(1)));
        assert!(cards(feed.project(&mut model)).is_empty());
        feed.delta(vec![upsert(steer(2, 3)), upsert(after.clone())]);
        model.set_running(Some(turn(2)));
        assert!(cards(feed.project(&mut model)).is_empty());
        feed.delta(vec![upsert(steer(3, 5)), upsert(in_turn(3, text(6)))]);
        model.set_running(Some(turn(3)));
        assert!(cards(feed.project(&mut model)).is_empty());

        model.set_running(None);
        let partial = Feed::new(
            vec![after.clone(), steer(3, 5), in_turn(3, text(6))],
            6,
            Some(4),
        );
        assert!(cards(partial.project(&mut ChatModel::default())).is_empty());
        let rows = feed.project(&mut model);
        assert_eq!(rows.last().unwrap().key, RowKey::Files(turn(1)));
        let files = cards(rows);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].members, [before.item.id, after.item.id]);

        // A fresh view has only the timeline to reconstruct the groups.
        feed.delta(vec![
            upsert(in_turn(4, prompt(7))),
            upsert(in_turn(4, edit(8, "c", ok))),
        ]);
        let restored = cards(feed.project(&mut ChatModel::default()));
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].members, files[0].members);
        assert_eq!(restored[1].key, RowKey::Files(turn(4)));
    }

    #[test]
    fn a_finished_turn_lists_the_files_it_edited() {
        let ok = Some(ToolOutcome::Success);
        let rows = vec![
            in_turn(1, text(1)),
            in_turn(1, edit(2, "/w/a.rs", ok)),
            in_turn(1, edit(3, "/w/b.rs", Some(ToolOutcome::Error))),
            in_turn(1, tool(4)),
            in_turn(1, text(5)),
            in_turn(2, text(6)),
            in_turn(2, edit(7, "/w/c.rs", ok)),
        ];
        let feed = Feed::new(rows.clone(), 7, None);
        let mut model = ChatModel::default();
        model.set_running(Some(turn(2)));
        let projected = feed.project(&mut model);
        let files = |rows: &[Row]| {
            (rows.iter())
                .filter(|r| matches!(r.key, RowKey::Files(_)))
                .map(|r| (r.key.clone(), r.members.clone()))
                .collect::<Vec<_>>()
        };
        // Only the successful edit counts, and the running turn waits; the
        // row closes its turn, after the reply.
        assert_eq!(
            files(&projected),
            [(RowKey::Files(turn(1)), vec![rows[1].item.id.clone()])]
        );
        let at = projected
            .iter()
            .position(|r| r.key == RowKey::Files(turn(1)));
        assert_eq!(
            projected[at.unwrap() - 1].key,
            RowKey::Item(ScopeId::Main {}, rows[4].item.id.clone())
        );

        model.set_running(None);
        let ended = feed.project(&mut model);
        assert_eq!(files(&ended).len(), 2);
        assert_eq!(ended.last().unwrap().key, RowKey::Files(turn(2)));

        // Opening a file remeasures the row in place.
        model.toggle_file(turn(1), "/w/a.rs");
        let opened = feed.project(&mut model);
        let patch = diff(&ended, &opened);
        assert!(patch.splices.is_empty());
        assert_eq!(patch.remeasure.len(), 1);

        // A turn that may have begun on a page not loaded yet lists none.
        let paged = Feed::new(rows[2..].to_vec(), 7, Some(3));
        assert_eq!(
            files(&paged.project(&mut model)),
            [(RowKey::Files(turn(2)), vec![rows[6].item.id.clone()])]
        );
    }

    /// A sent prompt shows as the user message it becomes, under the key
    /// that message has, so its arrival only remeasures the row in place;
    /// the reply comes in between it and the status row, which keeps its
    /// row from the send to the turn's end.
    #[test]
    fn a_sent_prompt_keeps_its_row_as_it_is_echoed() {
        let mut model = ChatModel::default();
        let mut feed = Feed::new((1..4).map(text).collect(), 3, None);
        let action = chasm_client::new_action_id();
        let id = ItemId::for_action(action);
        let key = RowKey::Item(ScopeId::Main {}, id.clone());
        let sent = Tail {
            prompts: vec![(id.clone(), 1)],
            restart: None,
            status: Some(Status::Working {
                since_ms: 5,
                prior_ms: 0,
            }),
        };
        let before = feed.project(&mut model);
        let old = feed.project_with(&mut model, &sent);
        assert_eq!(
            keys(&old[before.len()..]),
            [key.clone(), RowKey::Status],
            "the prompt and the status row end the transcript"
        );
        assert_eq!(old[before.len()].gap, Gap::Turn, "a user message's gap");

        // The turn runs: its clock moves nothing.
        let running = Tail {
            status: Some(Status::Working {
                since_ms: 9,
                prior_ms: 0,
            }),
            ..sent.clone()
        };
        let new = feed.project_with(&mut model, &running);
        assert_eq!(diff(&old, &new), Patch::default());

        // The echo and the reply's start arrive together.
        let mut echo = item(
            4,
            ItemBody::UserMessage {
                text: "t".into(),
                attachments: Vec::new(),
                action: Some(action),
                source: None,
                steers: None,
            },
        );
        echo.item.id = id.clone();
        feed.delta(vec![upsert(echo), upsert(text(5))]);
        let echoed = feed.project_with(&mut model, &running);
        let patch = diff(&new, &echoed);
        let kept = replay(&new, &echoed, &patch);
        assert_eq!(kept.len(), new.len() + 1);
        assert!(
            patch.splices.iter().all(|s| s.old.start > before.len()),
            "the prompt's row was spliced: {patch:?}"
        );
        assert_eq!(echoed.last().unwrap().key, RowKey::Status);
        // The transcript has it now: the pending copy no longer shows.
        let after = feed.project_with(
            &mut model,
            &Tail {
                prompts: Vec::new(),
                ..running
            },
        );
        assert_eq!(diff(&echoed, &after), Patch::default());

        // The turn ends: the status row changes in place.
        let ended = Tail {
            prompts: Vec::new(),
            restart: None,
            status: Some(Status::Ended {
                turn: TurnId {
                    run: chasm_model::RunSeq(1),
                    n: 1,
                },
                outcome: Outcome::Completed,
                ms: Some(4000),
            }),
        };
        let done = feed.project_with(&mut model, &ended);
        let patch = diff(&after, &done);
        assert!(patch.splices.is_empty());
        assert_eq!(patch.remeasure, vec![done.len() - 1..done.len()]);
    }

    /// A prompt sent to an agent that ended moves nothing after its send:
    /// the line that tells of the restart is above it from the start, and the
    /// notice takes that line's place. The reply's actions and time stay put.
    #[test]
    fn a_restart_moves_neither_the_prompt_it_is_for_nor_the_last_reply() {
        let mut model = ChatModel::default();
        let exit = |pos| {
            let outcome = chasm_model::RunOutcome::Exited {
                status: Some(0),
                signal: None,
            };
            let mut row = item(
                pos,
                ItemBody::Notice {
                    notice: Notice::RunEnded { outcome },
                },
            );
            row.item.at_ms = 50;
            row
        };
        let mut earlier = restart(0, Vec::new());
        earlier.item.at_ms = 10;
        let rows = vec![earlier, in_turn(1, prompt(1)), in_turn(1, text(2)), exit(3)];
        let mut feed = Feed::new(rows, 4, None);
        let ended = Tail {
            status: Some(Status::Ended {
                turn: turn(1),
                outcome: Outcome::Completed,
                ms: Some(8000),
            }),
            ..Tail::default()
        };
        let before = feed.project_with(&mut model, &ended);
        let reply = |rows: &[Row]| (rows[2].ends_turn, rows[2].worked, rows[2].ver);
        assert!(!before.iter().any(|r| r.key == RowKey::Status));
        assert_eq!((before[2].ends_turn, before[2].worked), (true, Some(8000)));

        let id = ItemId::for_action(chasm_client::new_action_id());
        let sent = Tail {
            prompts: vec![(id.clone(), 1)],
            restart: Some(Restart {
                ended_ms: 50,
                rules: Vec::new(),
            }),
            status: Some(Status::Working {
                since_ms: 60,
                prior_ms: 0,
            }),
        };
        let starting = feed.project_with(&mut model, &sent);
        let prompt = RowKey::Item(ScopeId::Main {}, id);
        assert_eq!(
            keys(&starting[before.len()..]),
            [RowKey::Restarting, prompt, RowKey::Status]
        );
        assert_eq!(reply(&starting), reply(&before));

        let mut started = restart(4, Vec::new());
        started.item.at_ms = 60;
        feed.delta(vec![upsert(started)]);
        let running = feed.project_with(&mut model, &sent);
        assert_eq!(running.len(), starting.len());
        assert_eq!(
            keys(&running[before.len() + 1..]),
            keys(&starting[before.len() + 1..])
        );
        assert_eq!(running[before.len()].gap, starting[before.len()].gap);
    }
}
