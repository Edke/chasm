//! The pure core of a session's projection: a run's evidence, the agent's
//! stdout lines and chasmd's writes to it, through its harness's
//! [`RunMapper`], chasm's own additions, and the reducer.
//!
//! A [`Projector`] holds one session's reducer state and the position it
//! has decoded to, run by run. It reads no files and no clock; the session
//! actor ([`crate::session`]) feeds it lines with their times from
//! `out.idx` and writes from `in.log`, in the order [`crate::merge`] gives,
//! so feeding the same evidence gives the same items whether it arrives
//! live, in a replay or in a rebuild.
//!
//! # Checkpoints
//!
//! [`Projector::checkpoint`] serializes the reducer state, the position and
//! the echo index below, never the mapper, nor the IDs of the run's
//! finished items, which the rows committed with it have. The position is a
//! run's stdout
//! offset and the `obs_seq` of the last evidence fed, which places the
//! writes too. A projector restored from one gets its mapper back by
//! decoding the current run's evidence before the position again with
//! [`Projector::warm`], discarding the events: the mapper is a function of
//! the run's evidence, so it ends in the state it had.
//!
//! # Echoes across runs
//!
//! A user message is the item `user:<uuid>`, and chasm sets the uuid: the
//! action ID ([`chasm_model::ActionId::user_uuid`]). The same message can be
//! echoed by more than one run: chasm sends it again after a crash, or a
//! resumed Claude replays it. A `user:` item belongs to the run that first
//! showed it, and keeps its place, time and turn; events of the same item in
//! a later run are dropped before the reducer, which would otherwise give it
//! a second ordinal. The turn the later echo starts still runs; only the
//! duplicate row goes. Other provider IDs (`msg:`, `tool:`) are new for every
//! model call, and request and position IDs carry their run, so they can't
//! repeat across runs.

use std::collections::BTreeMap;

use chasm_model::reducer::{Evidence, ItemChange, ItemSeq, State};
use chasm_model::{
    ActionId, CanonicalEvent, Item, ItemId, LiveState, Notice, ResetCause, RewoundFiles,
    RunEvidence, RunMapper, RunOutcome, RunSeq, SpoolFile, SpoolPos, TurnState,
};
use serde::{Deserialize, Serialize};

use crate::harness::HarnessDriver;

/// What a checkpoint holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    reducer: State,
    report: crate::report::Turn,
    /// The run decoded last, if any.
    run: Option<RunSeq>,
    /// The next line of `run`'s stdout.
    offset: u64,
    /// The `obs_seq` of the last evidence of `run` fed, 0 before any.
    obs_seq: u64,
    /// `run` has ended.
    ended: bool,
    /// Time of the newest evidence of session activity.
    last_activity_ms: i64,
    /// Time of the newest evidence that changed its [`Standing`]; `None`
    /// before any, and in a checkpoint from before it was kept, until the
    /// next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed_ms: Option<i64>,
    /// Every `user:` item, by the run that first showed it.
    users: BTreeMap<ItemId, u32>,
    /// The rewinds whose cuts the evidence was decoded with, oldest first,
    /// as [`crate::rewind::Cuts::key`] has them.
    #[serde(default)]
    rewinds: Vec<(ActionId, RewoundFiles)>,
    /// The session's moves the timeline shows ([`crate::moves`]).
    #[serde(default)]
    moves: Vec<ActionId>,
    /// A rewind cut the current run right here: it only has to end, for
    /// which it needs no mapper ([`RunMapper::ends_plainly`]).
    #[serde(default)]
    cut: bool,
}

/// What of a session its state changes with, as the sidebar sorts by
/// activity. The progress of background work is no part of it.
#[derive(PartialEq)]
struct Standing {
    turn: Option<chasm_model::TurnId>,
    /// The request the user is asked first.
    waits: Option<chasm_model::RequestId>,
    /// Subagents or commands of the agent's own run.
    background: bool,
}

impl Standing {
    fn of(live: &LiveState) -> Self {
        let up = matches!(live.run, chasm_model::RunState::Running { .. });
        Self {
            turn: match &live.turn {
                TurnState::Running { turn, cause, .. } if !cause.is_idle_compact() => Some(*turn),
                _ => None,
            },
            waits: live.open_requests.first().map(|r| r.id.clone()),
            background: up
                && (live.live_subagents().next().is_some()
                    || live.own_background_tasks().next().is_some()),
        }
    }

    /// Whether `self`, which follows `before`, is a change of state: a
    /// turn's start or end, the start or end of a wait on the user, or the
    /// end of the last background work.
    fn changed(&self, before: &Self) -> bool {
        self.turn != before.turn
            || self.waits != before.waits
            || (before.background && !self.background)
    }

    /// Nothing runs and nothing is asked of the user.
    fn at_rest(&self) -> bool {
        self.turn.is_none() && self.waits.is_none() && !self.background
    }
}

/// Whether `outcome` is how a process ends that was asked to, as when its
/// session is archived.
fn stops_cleanly(outcome: &RunOutcome) -> bool {
    use chasm_core::os::Signal;
    match outcome {
        RunOutcome::Stopped {} => true,
        RunOutcome::Exited {
            signal: Some(signal),
            ..
        } => [Signal::Terminate.raw(), Signal::Kill.raw()].contains(signal),
        RunOutcome::Exited { status, .. } => *status == Some(0),
        _ => false,
    }
}

/// A projection taken back to a [`crate::cache::Mark`].
pub(crate) struct WentBack {
    pub checkpoint: crate::cache::Checkpoint,
    /// The items that changed since the mark, or could have, as they were.
    pub items: Vec<(ItemSeq, Item)>,
}

/// The checkpoint of a session taken back to a mark's `state`, to go on
/// with the rewinds `rewinds`; `cut` if the last of them cuts the mark's
/// run there.
pub(crate) fn go_back(
    state: &str,
    rewinds: Vec<(ActionId, RewoundFiles)>,
    cut: bool,
    report_texts: impl FnOnce(&[ItemSeq]) -> Result<Vec<(ItemSeq, Option<String>)>, String>,
) -> Result<WentBack, String> {
    let mut saved: Saved = serde_json::from_str(state).map_err(|e| e.to_string())?;
    let elided = saved.reducer.elided_report_seqs();
    if !elided.is_empty() {
        saved.reducer.restore_report_texts(report_texts(&elided)?);
    }
    saved.rewinds = rewinds;
    saved.cut = cut;
    Ok(WentBack {
        checkpoint: crate::cache::Checkpoint {
            run: saved.run.ok_or("a mark before any run")?,
            offset: saved.offset,
            ended: saved.ended,
            state: serde_json::to_string(&saved).expect("the projection serializes"),
        },
        items: (saved.reducer.unsettled())
            .map(|(seq, item)| (seq, item.clone()))
            .collect(),
    })
}

/// One session's projection. See the module docs.
pub struct Projector {
    /// The session's harness, whose mappers decode its runs.
    driver: &'static dyn HarnessDriver,
    saved: Saved,
    /// The current run's mapper; `None` before a run, once it ended, and
    /// after a restore until [`Projector::warm`] has rebuilt it.
    mapper: Option<Box<dyn RunMapper>>,
}

/// Where a projector stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub run: Option<RunSeq>,
    pub offset: u64,
    pub obs_seq: u64,
    pub ended: bool,
}

impl Projector {
    /// A projector of a session of `driver`'s harness with nothing decoded.
    pub(crate) fn new(driver: &'static dyn HarnessDriver) -> Self {
        Self {
            driver,
            saved: Saved::default(),
            mapper: None,
        }
    }

    /// A projector restored from [`Projector::checkpoint`]'s JSON and
    /// `ids`, which gives the IDs of the items committed with it and before
    /// from an ordinal on. If its run hasn't ended, call
    /// [`Projector::warm`] before feeding it more.
    pub(crate) fn restore(
        driver: &'static dyn HarnessDriver,
        json: &str,
        ids: impl FnOnce(ItemSeq) -> Result<Vec<ItemId>, String>,
    ) -> Result<Self, String> {
        let mut saved: Saved = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if let Some(from) = saved.reducer.closed_from() {
            saved.reducer.restore_closed(ids(from)?);
        }
        Ok(Self {
            driver,
            saved,
            mapper: None,
        })
    }

    /// Ordinals of subagent reports whose `text` was elided from the
    /// checkpoint and should be restored from `timeline_items`.
    pub(crate) fn elided_report_seqs(&self) -> Vec<ItemSeq> {
        self.saved.reducer.elided_report_seqs()
    }

    /// Restores elided subagent report texts from committed `timeline_items`.
    pub(crate) fn restore_report_texts(
        &mut self,
        texts: impl IntoIterator<Item = (ItemSeq, Option<String>)>,
    ) {
        self.saved.reducer.restore_report_texts(texts);
    }

    /// The rewinds it was decoded with.
    pub(crate) fn rewinds(&self) -> &[(ActionId, RewoundFiles)] {
        &self.saved.rewinds
    }

    /// Sets the rewinds a projector with nothing decoded is decoded with.
    pub(crate) fn set_rewinds(&mut self, rewinds: Vec<(ActionId, RewoundFiles)>) {
        assert!(self.saved.run.is_none(), "rewinds set after decoding");
        self.saved.rewinds = rewinds;
    }

    /// Whether the timeline shows move `action`.
    pub(crate) fn shows_move(&self, action: ActionId) -> bool {
        self.saved.moves.contains(&action)
    }

    /// Shows `moved` between the runs decoded and the next.
    pub(crate) fn moved(&mut self, moved: &crate::moves::Move) -> Vec<ItemChange> {
        self.saved.moves.push(moved.action);
        self.saved.reducer.insert(moved.item())
    }

    pub(crate) fn driver(&self) -> &'static dyn HarnessDriver {
        self.driver
    }

    /// Starts the timeline of a projector with nothing decoded with
    /// `items`, complete, as a forked session's starts with the
    /// conversation it continues ([`crate::fork`]).
    pub(crate) fn seed(&mut self, items: Vec<Item>) -> Vec<ItemChange> {
        assert!(self.saved.run.is_none(), "seeded after decoding");
        self.saved.reducer.seed(items)
    }

    pub fn checkpoint(&self) -> String {
        serde_json::to_string(&self.saved).expect("the projection serializes")
    }

    pub fn cursor(&self) -> Cursor {
        Cursor {
            run: self.saved.run,
            offset: self.saved.offset,
            obs_seq: self.saved.obs_seq,
            ended: self.saved.ended,
        }
    }

    pub fn live(&self) -> &LiveState {
        self.saved.reducer.live()
    }

    pub(crate) fn missed_steers(&self) -> &[chasm_model::ActionId] {
        self.mapper.as_ref().map_or(&[], |m| m.missed_steers())
    }

    pub(crate) fn pending_control(&self) -> Option<(String, Vec<u8>)> {
        self.mapper.as_ref()?.pending_control()
    }

    pub(crate) fn report(&self) -> &crate::report::Turn {
        &self.saved.report
    }

    pub(crate) fn last_activity_ms(&self) -> i64 {
        self.saved.last_activity_ms
    }

    /// When the session last changed state: its turn started or ended, a
    /// wait on the user did, its background work was all done, or its run
    /// ended other than by a clean stop while it did nothing.
    pub(crate) fn changed_ms(&self) -> Option<i64> {
        let ended = || Some(self.live().last_turn_end.as_ref()?.at_ms);
        self.saved.changed_ms.or_else(ended)
    }

    pub(crate) fn shell_activity(&self) -> Option<crate::idle_stop::ShellActivity> {
        Some(crate::idle_stop::ShellActivity {
            launch: self.mapper.as_ref()?.background_shell_ms()?,
            latest: self.last_activity_ms(),
        })
    }

    pub(crate) fn prompt_cache(&self) -> Option<chasm_model::PromptCache> {
        self.mapper.as_ref()?.prompt_cache()
    }

    pub(crate) fn settled_idle_compacts(&self) -> &[String] {
        self.mapper
            .as_ref()
            .map_or(&[], |m| m.settled_idle_compacts())
    }

    pub fn open_items(&self) -> impl Iterator<Item = (ItemSeq, &Item)> {
        self.saved.reducer.open_items()
    }

    /// No item is streaming: a checkpoint may be taken.
    pub fn at_watermark(&self) -> bool {
        self.saved.reducer.at_watermark()
    }

    /// Whether the mapper of an unended run has to be rebuilt first.
    pub fn needs_warm(&self) -> bool {
        self.saved.run.is_some() && !self.saved.ended && !self.saved.cut && self.mapper.is_none()
    }

    /// Whether its run ends right here, cut by a rewind.
    pub(crate) fn is_cut(&self) -> bool {
        self.saved.cut
    }

    /// Whether a rewind can take the session back to where this stands, in
    /// the middle of a run.
    pub(crate) fn can_be_cut(&self) -> bool {
        self.at_watermark() && self.mapper.as_ref().is_some_and(|m| m.ends_plainly())
    }

    /// The ordinal the next new item takes.
    pub(crate) fn next_item(&self) -> ItemSeq {
        self.saved.reducer.next_item()
    }

    /// Decodes the runs it begins from now on with `driver`'s mappers.
    pub(crate) fn set_driver(&mut self, driver: &'static dyn HarnessDriver) {
        self.driver = driver;
    }

    /// Starts decoding `run`, which must come after the current one.
    pub fn begin_run(&mut self, run: RunSeq) {
        assert!(self.saved.run < Some(run), "run {run} doesn't come next");
        self.saved.run = Some(run);
        self.saved.offset = 0;
        self.saved.obs_seq = 0;
        self.saved.ended = false;
        self.saved.cut = false;
        self.mapper = Some(self.driver.mapper(run));
    }

    /// Rebuilds the mapper of a restored, unended run from the run's
    /// evidence `ev`, one piece of that before the cursor, in order from
    /// the first.
    pub fn warm(&mut self, ev: RunEvidence<'_>) {
        let run = self.saved.run.expect("a run to warm");
        let driver = self.driver;
        let mapper = self.mapper.get_or_insert_with(|| driver.mapper(run));
        mapper.evidence(ev);
    }

    /// Marks the mapper rebuilt, also when the run had no lines before the
    /// cursor.
    pub fn warmed(&mut self) {
        if let Some(run) = self.saved.run {
            let driver = self.driver;
            self.mapper.get_or_insert_with(|| driver.mapper(run));
        }
    }

    /// Decodes the current run's line at `offset`, which must be the cursor,
    /// read at `at_ms` and numbered `obs_seq`, if its `out.idx` record
    /// says. `attribute` fills in the chasm actions events leave out.
    pub fn line(
        &mut self,
        offset: u64,
        line: &[u8],
        at_ms: i64,
        obs_seq: Option<u64>,
        attribute: &mut dyn FnMut(&mut CanonicalEvent, Option<u128>),
    ) -> Vec<ItemChange> {
        let run = self.saved.run.expect("a run");
        let events =
            self.mapper
                .as_mut()
                .expect("a run being decoded")
                .evidence(RunEvidence::Out {
                    offset,
                    line,
                    at_ms,
                });
        self.passed(
            run,
            offset,
            line.len() as u64,
            at_ms,
            obs_seq,
            events,
            attribute,
        )
    }

    /// Passes the current run's record at `offset`, which must be the
    /// cursor, that was too long to keep: its mapper never sees it, and a
    /// warning takes its place.
    pub fn oversized(
        &mut self,
        offset: u64,
        len: u64,
        at_ms: i64,
        obs_seq: Option<u64>,
    ) -> Vec<ItemChange> {
        let run = self.saved.run.expect("a run");
        let notice = Notice::Note {
            text: format!("Skipped a {len}-byte line of the agent's output, too long to read"),
            warn: true,
            detail: Some(format!("out.bin of run {run}, at offset {offset}")),
        };
        let events = vec![CanonicalEvent::Noted { notice }];
        self.passed(run, offset, len, at_ms, obs_seq, events, &mut |_, _| {})
    }

    /// Moves the cursor past the `len` bytes at `offset` and applies the
    /// events they gave.
    #[allow(clippy::too_many_arguments)]
    fn passed(
        &mut self,
        run: RunSeq,
        offset: u64,
        len: u64,
        at_ms: i64,
        obs_seq: Option<u64>,
        events: Vec<CanonicalEvent>,
        attribute: &mut dyn FnMut(&mut CanonicalEvent, Option<u128>),
    ) -> Vec<ItemChange> {
        assert_eq!(offset, self.saved.offset, "lines are decoded in order");
        if let Some(obs_seq) = obs_seq {
            self.saved.obs_seq = self.saved.obs_seq.max(obs_seq);
        }
        self.saved.offset += len;
        let ev = Evidence {
            pos: SpoolPos {
                run,
                file: SpoolFile::Out,
                offset,
                len,
            },
            at_ms,
        };
        self.apply(run, &ev, events, None, attribute)
    }

    /// Decodes chasmd's write `req_id` of `bytes` to the current run's agent,
    /// accepted at `at_ms` and numbered `obs_seq`, which must come after
    /// the cursor. Its position is `in.log`, at that number.
    pub fn input(
        &mut self,
        req_id: u128,
        bytes: &[u8],
        at_ms: i64,
        obs_seq: u64,
        attribute: &mut dyn FnMut(&mut CanonicalEvent, Option<u128>),
    ) -> Vec<ItemChange> {
        assert!(obs_seq > self.saved.obs_seq, "writes are decoded in order");
        let run = self.saved.run.expect("a run");
        let events = self
            .mapper
            .as_mut()
            .expect("a run being decoded")
            .evidence(RunEvidence::In {
                req_id,
                bytes,
                at_ms,
            });
        self.saved.obs_seq = obs_seq;
        let ev = Evidence {
            pos: SpoolPos {
                run,
                file: SpoolFile::In,
                offset: obs_seq,
                len: bytes.len() as u64,
            },
            at_ms,
        };
        self.apply(run, &ev, events, Some(req_id), attribute)
    }

    /// Ends the current run as `outcome`, after its last line; `at_ms` is
    /// the time of its last evidence.
    pub fn end(&mut self, outcome: RunOutcome, at_ms: i64) -> Vec<ItemChange> {
        self.end_with(outcome, false, at_ms)
    }

    /// As [`Self::end`]; `missing` says that the agent printed more than
    /// could be saved.
    pub fn end_with(&mut self, outcome: RunOutcome, missing: bool, at_ms: i64) -> Vec<ItemChange> {
        let run = self.saved.run.expect("a run");
        if !matches!(outcome, RunOutcome::IdleStopped {}) {
            self.saved.last_activity_ms = self.saved.last_activity_ms.max(at_ms);
            if !(Standing::of(self.live()).at_rest() && stops_cleanly(&outcome)) {
                self.saved.changed_ms = self.saved.changed_ms.max(Some(at_ms));
            }
        }
        let driver = self.driver;
        let mut events = self
            .mapper
            .get_or_insert_with(|| driver.mapper(run))
            .end(outcome);
        // A mapper that decoded none of a cut run doesn't know it started.
        if self.saved.cut && self.live().run == (chasm_model::RunState::Running { run }) {
            events.retain(|e| !matches!(e, CanonicalEvent::RunStarted { .. }));
        }
        let at = |file| Evidence {
            pos: SpoolPos {
                run,
                file,
                offset: self.saved.offset,
                len: 0,
            },
            at_ms,
        };
        // Of a file of its own, as two notices at one position are one.
        let (lost, ev) = (at(SpoolFile::Life), at(SpoolFile::Out));
        let mut changes = Vec::new();
        if missing {
            let notice = Notice::Note {
                text: "What the agent did after this is missing: Chasm couldn't save it. \
                       The disk may have been full"
                    .to_owned(),
                warn: true,
                detail: None,
            };
            let noted = vec![CanonicalEvent::Noted { notice }];
            changes = self.apply(run, &lost, noted, None, &mut |_, _| {});
        }
        changes.extend(self.apply(run, &ev, events, None, &mut |_, _| {}));
        self.saved.ended = true;
        self.saved.cut = false;
        self.mapper = None;
        changes
    }

    fn apply(
        &mut self,
        run: RunSeq,
        ev: &Evidence,
        events: Vec<CanonicalEvent>,
        via: Option<u128>,
        attribute: &mut dyn FnMut(&mut CanonicalEvent, Option<u128>),
    ) -> Vec<ItemChange> {
        let mut changes = Vec::new();
        for mut event in events {
            if self.is_echo(run, &event) {
                continue;
            }
            // End can synthesize item completions that have no evidence
            // of their own.
            if ev.pos.len > 0 && is_activity(&event, &self.live().turn) {
                self.saved.last_activity_ms = self.saved.last_activity_ms.max(ev.at_ms);
            }
            attribute(&mut event, via);
            let previous = self.live().last_turn;
            let running = matches!(self.live().turn, TurnState::Running { .. })
                && !self.live().turn.is_idle_compacting();
            let left_work = matches!(
                &event,
                CanonicalEvent::TurnStarted { cause, .. } if !cause.is_idle_compact()
            ) && self.driver.wakes_for_tasks()
                && crate::report::left_work(self.live());
            let before = Standing::of(self.live());
            let updates = self.saved.reducer.apply(ev, event);
            if Standing::of(self.live()).changed(&before) {
                self.saved.changed_ms = self.saved.changed_ms.max(Some(ev.at_ms));
            }
            let live = self.saved.reducer.live();
            if live.last_turn != previous
                && let TurnState::Running { turn, cause, .. } = &live.turn
                && !cause.is_idle_compact()
                && !(running && matches!(cause, chasm_model::TurnCause::Steer { .. }))
                // A turn a finished background task starts goes on with
                // the work of the one that left it running.
                && !matches!(cause, chasm_model::TurnCause::Task { .. })
            {
                if left_work {
                    self.saved.report.go_on(*turn);
                } else {
                    self.saved.report.start(*turn);
                }
            }
            // Include items closed by the end itself, but not late updates
            // that arrive once the turn has already been reported.
            if running {
                for change in &updates {
                    self.saved.report.record(change);
                }
            }
            let live = self.saved.reducer.live();
            if let Some(end) = &live.last_turn_end
                && self.driver.wakes_for_tasks()
                && crate::report::left_work(live)
            {
                self.saved.report.hold(end.at_ms);
            }
            changes.extend(updates);
        }
        changes
    }

    /// Whether `event` is about a user message an earlier run showed.
    fn is_echo(&mut self, run: RunSeq, event: &CanonicalEvent) -> bool {
        let id = match event {
            CanonicalEvent::ItemStarted { id, .. }
            | CanonicalEvent::ItemDelta { id, .. }
            | CanonicalEvent::ItemResult { id, .. } => id,
            CanonicalEvent::ItemCompleted { item } => &item.id,
            _ => return false,
        };
        if !id.as_str().starts_with("user:") {
            return false;
        }
        match self.saved.users.get(id) {
            Some(first) => *first < run.0,
            None => {
                self.saved.users.insert(id.clone(), run.0);
                false
            }
        }
    }
}

fn is_activity(event: &CanonicalEvent, turn: &TurnState) -> bool {
    use CanonicalEvent::*;
    if turn.is_idle_compacting()
        || matches!(event, TurnStarted { cause, .. } if cause.is_idle_compact())
    {
        return false;
    }
    match event {
        TurnStarted { .. }
        | TurnNamed { .. }
        | TurnEnded { .. }
        | AnsweredLocally { .. }
        | ItemStarted { .. }
        | ItemDelta { .. }
        | ItemCompleted { .. }
        | ItemResult { .. }
        | ToolProgress { .. }
        | WorkObserved {}
        | RequestOpened { .. }
        | RequestResolved { .. }
        | TaskUpdated { .. }
        | TaskProgress { .. }
        | TaskStep { .. }
        | SubagentInfo { .. }
        | SubagentReported { .. }
        | Todos { .. }
        | Compacting {}
        | Compacted { .. }
        | CompactFailed { .. }
        | ContextReset {
            cause: ResetCause::Clear | ResetCause::PlanExit,
        }
        | Noted {
            notice: Notice::Vcs { .. } | Notice::Published { .. },
        } => true,
        // These reports can also arrive on startup, while idle, or in
        // response to a setting change.
        ProviderRetry { .. }
        | ContextReset { .. }
        | AgentError { .. }
        | Noted { .. }
        | Goal { .. }
        | Usage { .. } => {
            matches!(turn, TurnState::Running { .. })
        }
        // Context snapshots may describe earlier turns. Quota, settings
        // and capabilities can describe the account or provider.
        // The projector accounts for run ends separately.
        SteerPending { .. }
        | UserMessageRecorded { .. }
        | RateLimit { .. }
        | Context { .. }
        | ContextSplit { .. }
        | Commands { .. }
        | Models { .. }
        | ModelSwitched { .. }
        | ModeAnswered { .. }
        | AutoUnavailable { .. }
        | AutoUnsupported { .. }
        | Mode { .. }
        | Effort { .. }
        | Speed { .. }
        | ChoiceAnswered {}
        | RulesAllowed { .. }
        | RunStarted { .. }
        | RunEnded { .. }
        | Handshake { .. }
        | Raw { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use chasm_model::ItemBody;

    use super::*;
    use crate::harness::claude::Claude;

    #[test]
    fn a_quiet_run_does_not_count_as_activity() {
        let mut projector = Projector::new(crate::harness::driver(chasm_model::Harness::Agy));
        projector.begin_run(RunSeq(1));
        let init =
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#;
        projector.input(1, init, 100, 1, &mut |_, _| {});
        projector.end(RunOutcome::IdleStopped {}, 200);
        assert_eq!(projector.last_activity_ms(), 0);
    }

    #[test]
    fn background_work_changes_no_state_until_it_is_all_done() {
        let mut p = Projector::new(&Claude);
        p.begin_run(RunSeq(1));
        let task = |id: &str| {
            format!(
                r#"{{"type":"system","subtype":"task_started","task_id":"{id}","tool_use_id":"toolu_{id}","task_type":"local_agent","description":"look","is_backgrounded":true}}"#
            )
        };
        let done = |id: &str| {
            format!(
                r#"{{"type":"system","subtype":"task_notification","task_id":"{id}","status":"completed"}}"#
            )
        };
        let child = |id: &str| {
            format!(
                r#"{{"type":"assistant","parent_tool_use_id":"toolu_a","message":{{"id":"m{id}","content":[{{"type":"tool_use","id":"toolu_{id}","name":"Bash","input":{{"command":"ls"}}}}]}}}}"#
            )
        };
        let call = |id: &str| {
            format!(
                r#"{{"type":"assistant","parent_tool_use_id":null,"message":{{"id":"m{id}","content":[{{"type":"tool_use","id":"toolu_{id}","name":"Agent","input":{{"description":"look","prompt":"look"}}}}]}}}}"#
            )
        };
        let steps = [
            (
                r#"{"type":"system","subtype":"init","model":"m"}"#.to_owned(),
                None,
            ),
            (call("a"), Some(200)),
            (call("b"), Some(200)),
            (task("a"), Some(200)),
            (task("b"), Some(200)),
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"ok"}"#
                    .to_owned(),
                Some(600),
            ),
            (child("c"), Some(600)),
            (child("d"), Some(600)),
            (done("a"), Some(600)),
            (done("b"), Some(1000)),
        ];
        for (i, (line, changed)) in steps.into_iter().enumerate() {
            let at_ms = (i as i64 + 1) * 100;
            let line = format!("{line}\n");
            p.line(
                p.cursor().offset,
                line.as_bytes(),
                at_ms,
                None,
                &mut |_, _| {},
            );
            assert_eq!(p.changed_ms(), changed, "{line}");
            let kept = Projector::restore(&Claude, &p.checkpoint(), |_| Ok(Vec::new()));
            assert_eq!(kept.unwrap().changed_ms(), changed, "{line}");
            // An older checkpoint has only the turn's end.
            if i == 7 {
                assert_eq!(p.last_activity_ms(), 800);
                p.saved.changed_ms = None;
                assert_eq!(p.changed_ms(), Some(600));
            }
        }
    }

    #[test]
    fn a_clean_stop_changes_no_state_of_a_session_at_rest() {
        let exited = |status, signal| RunOutcome::Exited { status, signal };
        for (turn_over, outcome, changed) in [
            (true, exited(Some(0), None), 2),
            (true, exited(None, Some(15)), 2),
            (true, exited(Some(1), None), 9),
            (false, exited(Some(0), None), 9),
        ] {
            let mut p = Projector::new(&Claude);
            p.begin_run(RunSeq(1));
            let mut lines = vec![
                r#"{"type":"assistant","message":{"id":"m","content":[{"type":"text","text":"hi"}]}}"#,
            ];
            if turn_over {
                lines.push(
                    r#"{"type":"result","subtype":"success","is_error":false,"result":"hi"}"#,
                );
            }
            for (i, line) in lines.into_iter().enumerate() {
                let line = format!("{line}\n");
                let at = p.cursor().offset;
                p.line(at, line.as_bytes(), i as i64 + 1, None, &mut |_, _| {});
            }
            p.end(outcome.clone(), 9);
            assert_eq!(p.changed_ms(), Some(changed), "{turn_over} {outcome:?}");
        }
    }

    #[test]
    fn what_could_not_be_saved_is_told_before_the_end() {
        for missing in [false, true] {
            let mut projector = Projector::new(&Claude);
            projector.begin_run(RunSeq(1));
            let init = "{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"m\"}\n";
            projector.line(0, init.as_bytes(), 1, None, &mut |_, _| {});
            let outcome = RunOutcome::Exited {
                status: Some(0),
                signal: None,
            };
            let changes = projector.end_with(outcome.clone(), missing, 9);
            let mut items = Items::new();
            collect(&mut items, changes);
            let notices: Vec<_> = (items.into_values())
                .filter_map(|item| match item.body {
                    ItemBody::Notice { notice } => Some(notice),
                    _ => None,
                })
                .collect();
            let (end, before) = notices.split_last().unwrap();
            assert_eq!(*end, Notice::RunEnded { outcome });
            assert_eq!(before.len(), usize::from(missing));
            for notice in before {
                assert!(matches!(notice, Notice::Note { warn: true, .. }));
            }
        }
    }

    #[test]
    fn context_work_advances_activity_but_idle_provider_reports_do_not() {
        let mut projector = Projector::new(&Claude);
        projector.begin_run(RunSeq(1));
        for (i, (line, activity)) in [
            (r#"{"type":"system","subtype":"init","model":"m"}"#, 0),
            (r#"{"type":"system","subtype":"status","status":"compacting"}"#, 200),
            (r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"pre_tokens":100}}"#, 300),
            (r#"{"type":"conversation_reset","trigger":"clear"}"#, 400),
            (r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#, 400),
            (r#"{"type":"keep_alive"}"#, 400),
        ].into_iter().enumerate()
        {
            let at_ms = (i as i64 + 1) * 100;
            let bytes = format!("{line}\n");
            projector.line(projector.cursor().offset, bytes.as_bytes(), at_ms, None, &mut |_, _| {});
            assert_eq!(projector.last_activity_ms(), activity, "{line}");
        }
    }

    /// The stdout lines of a fake-claude scenario script.
    fn script_lines(script: &str) -> Vec<Vec<u8>> {
        script
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with(">>>"))
            .map(|l| format!("{l}\n").into_bytes())
            .collect()
    }

    const APPROVAL: &str = include_str!("../../chasm-claude/scenarios/approval-pending/script-0");
    const RESUME_1: &str = include_str!("../../chasm-claude/scenarios/resume/script-0");
    const RESUME_2: &str = include_str!("../../chasm-claude/scenarios/resume/script-1");
    const TASKS_1: &str = include_str!("../../chasm-claude/scenarios/task-list/script-0");
    const TASKS_2: &str = include_str!("../../chasm-claude/scenarios/task-list/script-1");

    type Items = BTreeMap<ItemSeq, Item>;

    fn collect(items: &mut Items, changes: Vec<ItemChange>) {
        for change in changes {
            if let ItemChange::Upsert { seq, item } = change {
                items.insert(seq, item);
            }
        }
    }

    /// `p` restored from its checkpoint, committed with `items`.
    fn restored(p: &Projector, items: &Items) -> Projector {
        Projector::restore(p.driver, &p.checkpoint(), |from| {
            Ok(items.range(from..).map(|(_, i)| i.id.clone()).collect())
        })
        .unwrap()
    }

    /// Feeds `lines` of run `run` from line `from`, ending the run if `end`.
    fn feed(p: &mut Projector, items: &mut Items, run: RunSeq, lines: &[Vec<u8>], end: bool) {
        if p.cursor().run != Some(run) {
            p.begin_run(run);
        }
        let mut offset = p.cursor().offset;
        let skip = lines
            .iter()
            .scan(0u64, |at, l| {
                let start = *at;
                *at += l.len() as u64;
                Some(start)
            })
            .take_while(|start| *start < offset)
            .count();
        for (n, line) in lines.iter().enumerate().skip(skip) {
            collect(items, p.line(offset, line, n as i64, None, &mut |_, _| {}));
            offset += line.len() as u64;
        }
        if end {
            let outcome = RunOutcome::Exited {
                status: Some(0),
                signal: None,
            };
            collect(items, p.end(outcome, 99));
        }
    }

    /// The task list, model and context carry across runs and through a
    /// checkpoint at any watermark of either run.
    #[test]
    fn live_facts_survive_checkpoints_and_runs() {
        let runs = [script_lines(TASKS_1), script_lines(TASKS_2)];
        let feed_all = |p: &mut Projector, items: &mut Items, from: usize| {
            for (n, lines) in runs.iter().enumerate().skip(from) {
                feed(p, items, RunSeq(n as u32 + 1), lines, true);
            }
        };
        let mut whole = Projector::new(&Claude);
        let mut want = Items::new();
        feed_all(&mut whole, &mut want, 0);
        let live = whole.live();
        let steps: Vec<_> = live
            .todos
            .iter()
            .map(|t| (t.id.as_deref(), t.content.as_str(), t.status))
            .collect();
        use chasm_model::TodoStatus::{Completed, InProgress};
        assert_eq!(
            steps,
            [
                (Some("1"), "write tests", Completed),
                (Some("2"), "ship it", InProgress)
            ]
        );
        assert!(live.todos[0].started_ms.is_some() && live.todos[0].ended_ms.is_some());
        assert_eq!(live.model.as_deref(), Some("claude-opus-5-5"));
        let context = live.context.as_ref().unwrap();
        assert_eq!(
            (context.tokens, context.window),
            (Some(26453), Some(200000))
        );

        let mut checked = 0;
        for (n, lines) in runs.iter().enumerate() {
            let run = RunSeq(n as u32 + 1);
            for cut in 0..=lines.len() {
                let mut first = Projector::new(&Claude);
                let mut got = Items::new();
                for (m, earlier) in runs[..n].iter().enumerate() {
                    feed(&mut first, &mut got, RunSeq(m as u32 + 1), earlier, true);
                }
                feed(&mut first, &mut got, run, &lines[..cut], false);
                if !first.at_watermark() {
                    continue;
                }
                checked += 1;
                let mut restored = restored(&first, &got);
                let mut offset = 0;
                for (i, line) in lines[..cut].iter().enumerate() {
                    restored.warm(RunEvidence::Out {
                        offset,
                        line,
                        at_ms: i as i64,
                    });
                    offset += line.len() as u64;
                }
                restored.warmed();
                feed_all(&mut restored, &mut got, n);
                assert_eq!(got, want, "run {run} cut at line {cut}");
                assert_eq!(restored.live(), whole.live(), "run {run} cut at line {cut}");
            }
        }
        assert!(checked > 10, "{checked}");
    }

    #[test]
    fn a_message_echoed_again_by_a_later_run_is_one_item() {
        let first = script_lines(RESUME_1);
        let mut second = script_lines(RESUME_2);
        // The resumed run replays the first run's prompt before its own.
        let echo = first
            .iter()
            .find(|l| l.windows(10).any(|w| w == b"\"isReplay\""))
            .unwrap()
            .clone();
        second.insert(2, echo);
        let mut p = Projector::new(&Claude);
        let mut items = Items::new();
        feed(&mut p, &mut items, RunSeq(1), &first, true);
        // Restored between the runs, as a restart would.
        let mut p = restored(&p, &items);
        assert!(!p.needs_warm());
        feed(&mut p, &mut items, RunSeq(2), &second, true);
        let users: Vec<&str> = items
            .values()
            .filter_map(|i| match &i.body {
                ItemBody::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            users,
            ["run sleep 60 && echo done", "what happened to the command?"]
        );
    }

    #[test]
    fn a_later_run_reusing_message_and_tool_ids_makes_new_items() {
        // The second process numbers its messages and tool calls afresh,
        // so it says the same IDs again about new content.
        let lines = script_lines(APPROVAL);
        let mut p = Projector::new(&Claude);
        let mut items = Items::new();
        feed(&mut p, &mut items, RunSeq(1), &lines, true);
        let first = items.len();
        feed(&mut p, &mut items, RunSeq(2), &lines, true);
        let ids: std::collections::HashSet<_> = items.values().map(|i| &i.id).collect();
        assert_eq!(ids.len(), items.len(), "one item ID at two positions");
        let said = |run: &str| {
            items
                .values()
                .filter(|i| i.id.as_str().starts_with(&format!("msg:{run}:")))
                .count()
        };
        assert!(said("1") > 0);
        assert_eq!(said("1"), said("2"));
        // The repeated user message is the first run's, shown once; the
        // second run adds a notice that it started.
        let restarts = items
            .values()
            .filter(|i| {
                matches!(
                    i.body,
                    ItemBody::Notice {
                        notice: chasm_model::Notice::Restarted { .. }
                    }
                )
            })
            .count();
        assert_eq!(restarts, 1);
        assert!(items.len() - restarts < 2 * first);
    }

    /// A harness whose mapper reads chasmd's writes and the agent's lines as
    /// one stream, and whose every event depends on all evidence before
    /// it, so evidence fed out of order, twice or not at all shows.
    mod order {
        use std::collections::BTreeMap;

        use chasm_model::{ActionId, Delta, ItemBody, ItemKind, ScopeId, TaskId, TurnCause};
        use proptest::prelude::*;
        use rusqlite::Connection;

        use super::super::*;
        use super::{Items, restored};
        use crate::Shared;
        use crate::harness::{HarnessDriver, Reply};
        use crate::resume::Check;
        use crate::source::RunSource;

        struct Ordered;

        #[derive(Default)]
        struct OrderMapper {
            run: u32,
            seen: Vec<String>,
            open: Option<ItemId>,
        }

        impl OrderMapper {
            fn text(&self) -> String {
                self.seen.join(",")
            }

            fn done(&self, id: ItemId, at_ms: i64) -> CanonicalEvent {
                CanonicalEvent::ItemCompleted {
                    item: Item {
                        id,
                        scope: ScopeId::Main {},
                        parent: None,
                        turn: None,
                        status: chasm_model::ItemStatus::Complete,
                        at_ms,
                        body: ItemBody::AssistantText {
                            text: self.text(),
                            resume_at: None,
                        },
                    },
                }
            }
        }

        impl RunMapper for OrderMapper {
            fn evidence(&mut self, ev: RunEvidence<'_>) -> Vec<CanonicalEvent> {
                let mut out = Vec::new();
                if self.seen.is_empty() {
                    out.push(CanonicalEvent::RunStarted {
                        run: RunSeq(self.run),
                        provider_session: None,
                    });
                }
                match ev {
                    RunEvidence::In { req_id, at_ms, .. } => {
                        self.seen.push(format!("in{req_id}"));
                        let id = ItemId::message_block(RunSeq(self.run), &format!("in{req_id}"), 0);
                        out.push(self.done(id, at_ms));
                    }
                    RunEvidence::Out {
                        offset,
                        line,
                        at_ms,
                    } => {
                        self.seen.push(format!("out{offset}"));
                        match (line.first(), self.open.clone()) {
                            (Some(b'('), None) => {
                                let id = ItemId::message_block(
                                    RunSeq(self.run),
                                    &format!("o{offset}"),
                                    0,
                                );
                                self.open = Some(id.clone());
                                out.push(CanonicalEvent::ItemStarted {
                                    id,
                                    kind: ItemKind::AssistantText {},
                                    scope: ScopeId::Main {},
                                    parent: None,
                                });
                            }
                            (Some(b')'), Some(id)) => {
                                self.open = None;
                                out.push(self.done(id, at_ms));
                            }
                            (_, Some(id)) => out.push(CanonicalEvent::ItemDelta {
                                id,
                                delta: Delta::Text { text: self.text() },
                            }),
                            (_, None) => {
                                let id = ItemId::message_block(
                                    RunSeq(self.run),
                                    &format!("l{offset}"),
                                    0,
                                );
                                out.push(self.done(id, at_ms));
                            }
                        }
                    }
                }
                out
            }

            fn end(&mut self, _: RunOutcome) -> Vec<CanonicalEvent> {
                match self.open.take() {
                    Some(id) => vec![self.done(id, 0)],
                    None => Vec::new(),
                }
            }
        }

        impl HarnessDriver for Ordered {
            fn argv(
                &self,
                _: &BTreeMap<String, String>,
                _: &crate::plugin::Plugins,
                _: crate::harness::Launch<'_>,
            ) -> Result<Vec<String>, String> {
                unimplemented!()
            }
            fn inherits(&self, _: &str) -> bool {
                unimplemented!()
            }
            fn sync_markers(&self) -> Vec<String> {
                unimplemented!()
            }
            fn tool_output(&self, _: &[u8], _: &str) -> Option<String> {
                unimplemented!()
            }
            fn tool_image(&self, _: &[u8], _: &str, _: usize) -> Option<Vec<u8>> {
                unimplemented!()
            }
            fn mapper(&self, run: RunSeq) -> Box<dyn RunMapper> {
                Box::new(OrderMapper {
                    run: run.0,
                    ..OrderMapper::default()
                })
            }
            fn valid_native_id(&self, _: &str) -> bool {
                unimplemented!()
            }
            fn prompt(
                &self,
                _: &str,
                _: ActionId,
                _: &[chasm_model::PromptContent],
                _: Option<&str>,
                _: &std::collections::BTreeMap<String, String>,
                _: chasm_model::AgentMode,
            ) -> Option<Vec<u8>> {
                unimplemented!()
            }
            fn interrupt(
                &self,
                _: &str,
                _: &TurnCause,
                _: Option<&str>,
                _: Option<&str>,
            ) -> Option<Vec<u8>> {
                unimplemented!()
            }
            fn stop_task(&self, _: &str, _: &TaskId) -> Option<Vec<u8>> {
                unimplemented!()
            }
            fn probe_context(&self, _: &str) -> Option<Vec<u8>> {
                unimplemented!()
            }
            fn reply(&self, _: &str, _: &chasm_model::Request, _: Reply<'_>) -> Option<Vec<u8>> {
                unimplemented!()
            }
            fn resume_check(
                &self,
                _: &Shared,
                _: &str,
                _: &str,
            ) -> Result<(Check, String, Option<u64>), String> {
                unimplemented!()
            }
            fn capture(
                &self,
                _: &Connection,
                _: &RunSource,
                _: &chasm_config::Config,
                _: &str,
                _: RunSeq,
                _: Option<&str>,
            ) -> Result<(), String> {
                unimplemented!()
            }
        }

        /// One piece of a run's merged evidence: a write, or a line
        /// opening a streaming item, closing it, or neither.
        #[derive(Clone, Debug)]
        enum Ev {
            In,
            Out(u8),
        }

        /// A piece of evidence as fed: a write's `req_id`, or a line and its
        /// offset.
        type Fed = Result<u128, (u64, Vec<u8>)>;

        /// A run's evidence as fed, with its numbers.
        fn numbered(run: &[Ev]) -> Vec<(u64, Fed)> {
            let mut offset = 0;
            run.iter()
                .enumerate()
                .map(|(i, ev)| {
                    let obs_seq = 2 * i as u64 + 1;
                    match ev {
                        Ev::In => (obs_seq, Ok(i as u128)),
                        Ev::Out(c) => {
                            let line = vec![*c, b'\n'];
                            let at = offset;
                            offset += line.len() as u64;
                            (obs_seq, Err((at, line)))
                        }
                    }
                })
                .collect()
        }

        /// Feeds run `run`'s evidence from what `p` decoded of it on, and
        /// ends it if `end`; collects every change in order.
        fn feed(
            p: &mut Projector,
            changes: &mut Vec<ItemChange>,
            run: RunSeq,
            evs: &[Ev],
            upto: usize,
            end: bool,
        ) {
            if p.cursor().run != Some(run) {
                p.begin_run(run);
            }
            let cursor = p.cursor();
            for (obs_seq, ev) in numbered(evs).into_iter().take(upto) {
                match ev {
                    Ok(req_id) if obs_seq > cursor.obs_seq => changes.extend(p.input(
                        req_id,
                        b"w",
                        obs_seq as i64,
                        obs_seq,
                        &mut |_, _| {},
                    )),
                    Err((offset, line)) if offset >= cursor.offset => changes.extend(p.line(
                        offset,
                        &line,
                        obs_seq as i64,
                        Some(obs_seq),
                        &mut |_, _| {},
                    )),
                    _ => {}
                }
            }
            if end {
                let outcome = RunOutcome::Exited {
                    status: Some(0),
                    signal: None,
                };
                changes.extend(p.end(outcome, 99));
            }
        }

        /// Restores `p` from its checkpoint, committed with `items`, and
        /// warms it from the current run's evidence before the cursor, as
        /// the session actor does.
        fn restart(p: &Projector, items: &Items, runs: &[Vec<Ev>]) -> Projector {
            let mut restored = restored(p, items);
            let cursor = restored.cursor();
            if restored.needs_warm() {
                let run = cursor.run.unwrap();
                for (obs_seq, ev) in numbered(&runs[run.0 as usize - 1]) {
                    match &ev {
                        Ok(req_id) if obs_seq <= cursor.obs_seq => restored.warm(RunEvidence::In {
                            req_id: *req_id,
                            bytes: b"w",
                            at_ms: obs_seq as i64,
                        }),
                        Err((offset, line)) if *offset < cursor.offset => {
                            restored.warm(RunEvidence::Out {
                                offset: *offset,
                                line,
                                at_ms: obs_seq as i64,
                            })
                        }
                        _ => {}
                    }
                }
                restored.warmed();
            }
            restored
        }

        fn runs() -> impl Strategy<Value = Vec<Vec<Ev>>> {
            let ev = prop_oneof![
                Just(Ev::In),
                Just(Ev::Out(b'(')),
                Just(Ev::Out(b')')),
                Just(Ev::Out(b'.')),
            ];
            prop::collection::vec(prop::collection::vec(ev, 0..16), 1..4)
        }

        /// The items a run of changes leaves.
        fn items(changes: &[ItemChange]) -> BTreeMap<ItemSeq, Item> {
            let mut items = BTreeMap::new();
            for change in changes {
                if let ItemChange::Upsert { seq, item } = change {
                    items.insert(*seq, item.clone());
                }
            }
            items
        }

        proptest! {
            /// Restarted at any watermark between any two pieces of
            /// evidence, a projector gives the same changes as one that
            /// never stopped, and ends in the same state.
            #[test]
            fn any_split_or_restart_gives_identical_events(
                runs in runs(),
                cuts in prop::collection::vec((any::<prop::sample::Index>(), any::<prop::sample::Index>()), 1..4),
            ) {
                let mut whole = Projector::new(&Ordered);
                let mut want = Vec::new();
                for (n, evs) in runs.iter().enumerate() {
                    feed(&mut whole, &mut want, RunSeq(n as u32 + 1), evs, evs.len(), true);
                }
                let mut cuts: Vec<(usize, usize)> = cuts
                    .iter()
                    .map(|(r, at)| {
                        let r = r.index(runs.len());
                        (r, at.index(runs[r].len() + 1))
                    })
                    .collect();
                cuts.sort_unstable();

                let mut p = Projector::new(&Ordered);
                let mut got = Vec::new();
                let mut from = 0;
                for (r, at) in cuts {
                    for (n, evs) in runs.iter().enumerate().take(r).skip(from) {
                        feed(&mut p, &mut got, RunSeq(n as u32 + 1), evs, evs.len(), true);
                    }
                    from = r;
                    feed(&mut p, &mut got, RunSeq(r as u32 + 1), &runs[r], at, false);
                    if p.at_watermark() {
                        p = restart(&p, &items(&got), &runs);
                    }
                }
                for (n, evs) in runs.iter().enumerate().skip(from) {
                    feed(&mut p, &mut got, RunSeq(n as u32 + 1), evs, evs.len(), true);
                }
                prop_assert_eq!(&got, &want);
                prop_assert_eq!(items(&got), items(&want));
                prop_assert_eq!(p.live(), whole.live());
                prop_assert_eq!(p.checkpoint(), whole.checkpoint());
            }
        }
    }
}
