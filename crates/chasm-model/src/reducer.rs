//! The reducer: folds [`CanonicalEvent`]s into items and a [`LiveState`].
//!
//! Pure: no I/O, no clocks, nothing provider-specific. The caller supplies
//! each event's [`Evidence`], and every output is a function of the events
//! and their evidence alone, so a rebuild yields the same items, ordinals and
//! state.
//!
//! # Memory and checkpoints
//!
//! [`State`] holds only items the reducer can still change: streaming items,
//! tool calls and subagents awaiting their result, and requests awaiting an
//! answer, and interrupted items that can still receive a final payload.
//! Every other item has been handed to the caller as an
//! [`ItemChange::Upsert`] and is never needed again.
//!
//! A point where [`State::at_watermark`] holds has no streaming item, so
//! every item emitted so far is in a committable form. Items that may still
//! change there, such as a tool call awaiting its result, a background
//! subagent or an unanswered request, are complete and held in `State`, so
//! a checkpoint can be taken while a background task runs.
//! The caller may checkpoint there: commit the non-streaming upserts and the
//! serialized `State` together, then later deserialize it and fold the
//! evidence after that point. The result equals folding everything in one go.
//! A checkpoint is keyed by the reducer version, not a wire format.
//!
//! # Item fields the reducer owns
//!
//! An item's `turn` is the turn running when the reducer first saw it,
//! or the explicit turn on a standalone completion. Once
//! an item has started, its scope, start time and attached task and result
//! survive its [`CanonicalEvent::ItemCompleted`], which otherwise replaces
//! it whole; an item completed without a start keeps the completion's
//! `at_ms`. Requests, notices and raw items come only from their own events.
//!
//! A tool call's `ended_ms` is the evidence time of its result, or of the
//! turn or run that ended first, and its `live_tail` is the latest
//! [`CanonicalEvent::ToolProgress`] until its result comes. A call cut
//! short keeps that tail as its result's preview when the result has none.
//!
//! A subagent's `ended_ms` is the evidence time of what finished it: its
//! result, or, for one whose task still runs when its result comes or
//! that runs in the background with no result, the task's end, until
//! which it stays open. A turn or run ending first ends it then;
//! a run closed by a later run's start, with no end of its own recorded,
//! leaves no time. A detached subagent ([`AgentInfo::detached`]) whose
//! launch succeeded closes with its result and no end: what it does next
//! isn't in the evidence.
//!
//! [`AgentInfo::detached`]: crate::AgentInfo::detached
//!
//! # Subagents
//!
//! A subagent is its task: the [`TaskId`] names its
//! [`TaskState`], its launch item's `task`, its scope and its report, and
//! the task's status is its only lifecycle. Its launch item and its
//! report record how that ended, once, when it does.
//!
//! A subagent reports in one of two places. One whose call returns its
//! report has it as its launch item's `result`: a foreground subagent,
//! and any whose harness gives the launch item a result before its task
//! ends. One that runs in the background ([`TaskState::backgrounded`])
//! and has no result when its task ends gets a report item
//! ([`ItemBody::SubagentReport`]) there instead: a new item, last in the
//! timeline as it stands and in no turn, whatever turn runs. Its launch
//! item ends with it, with a result that has no text and tells how the
//! task ended, and names the report ([`AgentInfo::report`]). A subagent
//! gets one report in a run, and with it its task has ended for good: an
//! update of the task after it changes neither the report nor the task's
//! status. A launch item its task names before it comes ends as the
//! report says, whatever result it brings. One that told its end in a
//! result of its own before its reported task named it stays apart from
//! the task and the report, as one that had closed by then does.
//!
//! [`CanonicalEvent::SubagentReported`] fills the report in place, at its
//! position, whether it comes before the task's end or after. A run's end
//! stops its subagents and makes no report: their launch items end
//! interrupted, as every open call does.
//!
//! A task's model and agent type follow its launch item's
//! ([`TaskState::model`]), and [`CanonicalEvent::SubagentInfo`] and a
//! launch item's later completions add to what its [`AgentInfo`] tells
//! without dropping what they leave out. A report follows its launch
//! item the same way, whichever comes first, and is told what is learned
//! of a launch item that has ended.
//!
//! A task's end ends what it left open: the items streaming in its
//! scope, and the requests attributed to it, which expire. One opened
//! for it after that stays open, as any the agent is asked does.
//!
//! A task's steps ([`TaskState::tape`]) are told one by one
//! ([`CanonicalEvent::TaskStep`]), each by its tool call's item. A step
//! an open approval names waits ([`StepState::Waiting`]) until the
//! approval is answered, whichever of the two comes first, and is
//! [`StepState::Denied`] once that is. The steps go with the task's
//! stats to what tells how it ended: its report, or its launch item
//! while that is open, for one that reports in its result or that its
//! run's end stops. Stats told of such a subagent before its launch
//! item is there are held for it. The ended task keeps its latest steps
//! only ([`STEP_TAPE_ENDED_MAX`]).
//!
//! A call awaiting its result in the scope of a subagent that has ended
//! stays open as one of the agent's own does past its turn: its
//! subagent's end, not the call, tells that nothing runs there.
//!
//! [`AgentInfo`]: crate::AgentInfo
//! [`AgentInfo::report`]: crate::AgentInfo::report
//!
//! # Run fencing
//!
//! An event applies only while a run is running, and only if its evidence
//! and any run-scoped ID it carries (a turn, a request) belong to that run.
//! [`CanonicalEvent::RunStarted`] starts a later run instead, and
//! [`CanonicalEvent::Raw`] also applies after the latest run ends. So chasmd
//! folds a run's `RunStarted` before any other evidence of it. A run never runs again once it ends or a later run
//! starts, so replaying a closed run's evidence changes nothing: it can't
//! reopen a request, restart a turn or re-emit an item. Within a run, an item
//! or request that has closed ignores later events that would reopen it.
//!
//! Item IDs are unique within a session: every ID but a user message's names
//! its run (see [`ItemId`]), and the caller drops a later run's replay of a
//! user message. The reducer remembers closed items only until the next run
//! starts, so it relies on that: an ID reused by a later run's evidence would
//! emit a second item with a new [`ItemSeq`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::event::{CanonicalEvent, Delta, Request, Resolution, RunOutcome, TurnOutcome};
use crate::id::TaskId;
use crate::id::{AtKind, ItemId, RunSeq, ScopeId, TurnId};
use crate::item::{Item, ItemBody, ItemKind, ItemStatus, Notice, ToolOutcome, ToolResult};
use crate::live::{
    LiveState, OpenRequest, PlanUsage, RateLimitEpisode, RateLimitInfo, RunState,
    STEP_TAPE_ENDED_MAX, StepState, TaskStatus, TurnEnd, TurnState, WorkClock,
};
use crate::partial_json::partial_object;
use crate::spool::{SpoolFile, SpoolPos};

mod subagents;
mod todos;

use subagents::{Reported, UnderWay, launched_in_background};

/// Bound on a raw item's preview, in UTF-8 bytes.
pub const RAW_PREVIEW_BYTES: usize = 2048;

/// Where and when an event's evidence was observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    /// The evidence the event came from: its run is the run the event
    /// belongs to. Items the reducer creates itself, such as notices, are
    /// keyed by it.
    pub pos: SpoolPos,
    /// Unix milliseconds from `out.idx`, `in.log` or `life.log`.
    pub at_ms: i64,
}

/// An item's ordinal in its session, assigned by the reducer when it first
/// sees the item. Increasing in timeline order across all scopes and never
/// reused, so it can serve as the item's timeline position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemSeq(pub u64);

/// A change to the transcript.
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "Item outgrows the lint's limit only where serde_json's preserve_order \
              feature is on, as in the GPUI graph; most changes are upserts anyway"
)]
pub enum ItemChange {
    /// The whole item, new or changed. An item keeps its `seq` for good. One
    /// whose status isn't [`ItemStatus::Streaming`] is in a form that may be
    /// committed; a later upsert of the same ID replaces it.
    Upsert { seq: ItemSeq, item: Item },
    /// Text appended to a streaming assistant text or reasoning item.
    /// `base_len` is the text's length before it, in UTF-8 bytes.
    Append {
        id: ItemId,
        scope: ScopeId,
        base_len: usize,
        text: String,
    },
}

/// The reducer's state for one session. See the module docs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    live: LiveState,
    #[serde(default)]
    next_seq: u64,
    /// Items that may still change, in `seq` order.
    #[serde(default)]
    open: Vec<OpenItem>,
    /// Items of the current run that can no longer change.
    #[serde(default)]
    closed: Closed,
    /// Interrupted items retain their position and preview for a late completion.
    #[serde(default)]
    interrupted: BTreeMap<ItemId, OpenItem>,
    /// Turns a steer superseded that haven't ended, oldest first, with the
    /// provider's name for each. A steer the agent refuses ends its own
    /// turn, and the turn it superseded runs on.
    #[serde(default)]
    replaced: Vec<(TurnState, Option<String>)>,
    /// The current run's subagent reports, by task, each kept with its
    /// position for evidence that fills it later.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reports: BTreeMap<TaskId, ReportSlot>,
    /// What subagents of the current run reported before their task's end
    /// made their report item.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reported: BTreeMap<TaskId, Reported>,
    /// The steps of running tasks still under way, by task and by the
    /// step's item.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steps: BTreeMap<TaskId, BTreeMap<ItemId, UnderWay>>,
    /// The running turn, when the harness answered its prompt itself
    /// ([`CanonicalEvent::AnsweredLocally`]): it ends with no work time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answered_locally: Option<TurnId>,
    /// Who asked each call sent back this turn, a subagent or the agent
    /// itself (`None`), since the user last answered one of its flagged
    /// calls: [`MAX_SENT_BACK`] each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent_back: Vec<Option<TaskId>>,
}

/// Items of the current run that can no longer change. A run's items all
/// have a row in the timeline, so a serialized state names only where the
/// run's rows begin, and [`State::restore_closed`] takes the IDs from
/// there: a long run's would outweigh the rest of the state many times.
#[derive(Clone, Debug, Default, PartialEq)]
struct Closed {
    ids: BTreeSet<ItemId>,
    /// The ordinal the run's first item takes. `None` before the first run,
    /// and for a run whose state was serialized with its IDs, which keeps
    /// them.
    from: Option<ItemSeq>,
}

/// [`Closed`] as serialized.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ClosedForm<'a> {
    From { from: ItemSeq },
    Ids(Cow<'a, BTreeSet<ItemId>>),
}

impl Serialize for Closed {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.from {
            Some(from) => ClosedForm::From { from },
            None => ClosedForm::Ids(Cow::Borrowed(&self.ids)),
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for Closed {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match ClosedForm::deserialize(d)? {
            ClosedForm::From { from } => Closed {
                ids: BTreeSet::new(),
                from: Some(from),
            },
            ClosedForm::Ids(ids) => Closed {
                ids: ids.into_owned(),
                from: None,
            },
        })
    }
}

/// How many flagged calls in a row chasm sends back to an agent, or to one
/// of its subagents, in a turn. The user is asked about the next, so an
/// agent that can't satisfy the check doesn't loop.
pub const MAX_SENT_BACK: usize = 3;

fn flagged(req: &Request) -> bool {
    matches!(
        req,
        Request::Approval {
            flagged: Some(_),
            ..
        }
    )
}

/// Streaming `ToolInput` deltas below this size re-parse on every chunk so
/// short commands and file paths appear immediately.
const TOOL_INPUT_EAGER_BYTES: usize = 1024;
/// Maximum accumulated streaming `ToolInput` bytes parsed for live card
/// previews. Larger payloads (e.g. 100 KB `Write`/`Edit` calls) still receive
/// their complete `input` on `ItemCompleted`.
const TOOL_INPUT_PREVIEW_CAP: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct OpenItem {
    seq: ItemSeq,
    item: Item,
    /// A streaming call's input JSON so far.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    partial_input: String,
    /// Byte length of `partial_input` when `partial_object` was last parsed.
    #[serde(skip)]
    partial_parsed_len: usize,
}

/// A subagent report held in [`State::reports`]. Its `text` is already
/// committed in `timeline_items`, so checkpoint serialization omits `text` and
/// sets `elided_text` so [`State::restore_report_texts`] can reload it on
/// restore without bloating every checkpoint and rewind mark.
#[derive(Clone, Debug, PartialEq)]
struct ReportSlot {
    open: OpenItem,
    elided_text: bool,
}

impl ReportSlot {
    fn new(open: OpenItem) -> Self {
        Self {
            open,
            elided_text: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct ReportSlotForm {
    seq: ItemSeq,
    item: Item,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    elided_text: bool,
}

fn clone_without_report_text(item: &Item) -> Option<Item> {
    let ItemBody::SubagentReport {
        task,
        launch,
        title,
        model,
        agent_type,
        outcome,
        text: Some(_),
        stats,
        output_file,
    } = &item.body
    else {
        return None;
    };
    Some(Item {
        id: item.id.clone(),
        scope: item.scope.clone(),
        parent: item.parent.clone(),
        turn: item.turn,
        status: item.status,
        at_ms: item.at_ms,
        body: ItemBody::SubagentReport {
            task: task.clone(),
            launch: launch.clone(),
            title: title.clone(),
            model: model.clone(),
            agent_type: agent_type.clone(),
            outcome: *outcome,
            text: None,
            stats: stats.clone(),
            output_file: output_file.clone(),
        },
    })
}

impl Serialize for ReportSlot {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let (item, elided_text) = match clone_without_report_text(&self.open.item) {
            Some(stripped) => (stripped, true),
            None => (self.open.item.clone(), self.elided_text),
        };
        ReportSlotForm {
            seq: self.open.seq,
            item,
            elided_text,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for ReportSlot {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let form = ReportSlotForm::deserialize(d)?;
        Ok(Self {
            open: OpenItem {
                seq: form.seq,
                item: form.item,
                partial_input: String::new(),
                partial_parsed_len: 0,
            },
            elided_text: form.elided_text,
        })
    }
}

impl OpenItem {
    fn is_streaming(&self) -> bool {
        self.item.status == ItemStatus::Streaming
    }

    fn upsert(&self) -> ItemChange {
        ItemChange::Upsert {
            seq: self.seq,
            item: self.item.clone(),
        }
    }

    fn into_upsert(self) -> ItemChange {
        ItemChange::Upsert {
            seq: self.seq,
            item: self.item,
        }
    }
}

impl State {
    pub fn live(&self) -> &LiveState {
        &self.live
    }

    /// The items that may still change, with their ordinals, in `seq`
    /// order: streaming items, and complete ones awaiting a result or an
    /// answer. A view of the transcript overlays them on what was committed.
    pub fn open_items(&self) -> impl Iterator<Item = (ItemSeq, &Item)> {
        self.open.iter().map(|o| (o.seq, &o.item))
    }

    /// Every item given out that a later event may still change, in the
    /// form it was last given: the open ones, and those that ended and can
    /// still be completed or filled. No other item changes again.
    pub fn unsettled(&self) -> impl Iterator<Item = (ItemSeq, &Item)> {
        (self.open.iter())
            .chain(self.interrupted.values())
            .chain(self.reports.values().map(|r| &r.open))
            .map(|o| (o.seq, &o.item))
    }

    /// Ordinals of subagent reports whose `text` was elided when this state
    /// was serialized and should be restored from committed timeline rows via
    /// [`State::restore_report_texts`].
    pub fn elided_report_seqs(&self) -> Vec<ItemSeq> {
        self.reports
            .values()
            .filter(|r| r.elided_text)
            .map(|r| r.open.seq)
            .collect()
    }

    /// Restores elided subagent report texts from committed timeline rows.
    pub fn restore_report_texts(
        &mut self,
        texts: impl IntoIterator<Item = (ItemSeq, Option<String>)>,
    ) {
        let mut by_seq: BTreeMap<ItemSeq, Option<String>> = texts.into_iter().collect();
        for slot in self.reports.values_mut() {
            if slot.elided_text {
                if let Some(restored) = by_seq.remove(&slot.open.seq)
                    && let ItemBody::SubagentReport { text, .. } = &mut slot.open.item.body
                {
                    *text = restored;
                }
                slot.elided_text = false;
            }
        }
    }

    /// The ordinal the next new item takes.
    pub fn next_item(&self) -> ItemSeq {
        ItemSeq(self.next_seq)
    }

    /// Where the rows begin whose IDs [`State::restore_closed`] takes, for
    /// a state restored from its serialized form.
    pub fn closed_from(&self) -> Option<ItemSeq> {
        self.closed.from
    }

    /// Completes a restored state with `ids`, those of every row of the
    /// timeline from [`State::closed_from`] on.
    pub fn restore_closed(&mut self, ids: impl IntoIterator<Item = ItemId>) {
        let open: BTreeSet<&ItemId> = self.open.iter().map(|o| &o.item.id).collect();
        let closed = ids.into_iter().filter(|id| !open.contains(id));
        self.closed.ids.extend(closed);
    }

    /// Puts `items` first in the timeline, as they are, before any
    /// evidence. A fork's note titles the session after the one it
    /// forked, `<title> (fork)`, and a handover's after the one handed
    /// over, `<title>`; otherwise the first user message does.
    pub fn seed(&mut self, items: Vec<Item>) -> Vec<ItemChange> {
        assert_eq!(self.next_seq, 0, "seeded after other items");
        let title = items.iter().find_map(|item| match &item.body {
            ItemBody::Notice {
                notice: Notice::Forked { title, .. },
            } => Some(title.as_ref().map(|t| format!("{t} (fork)"))),
            ItemBody::Notice {
                notice: Notice::HandedOver { title, .. },
            } => Some(title.clone()),
            _ => None,
        });
        if let Some(Some(title)) = title {
            self.live.first_prompt = Some(title);
        }
        items
            .into_iter()
            .map(|item| {
                self.track_questions(&item);
                if self.live.first_prompt.is_none()
                    && let ItemBody::UserMessage {
                        text, attachments, ..
                    } = &item.body
                {
                    self.live.first_prompt = crate::prompt_title_with(text, attachments);
                }
                let seq = ItemSeq(self.next_seq);
                self.next_seq += 1;
                ItemChange::Upsert { seq, item }
            })
            .collect()
    }

    /// Adds `item`, complete, after those there are, unless it is there.
    pub fn insert(&mut self, item: Item) -> Vec<ItemChange> {
        let mut out = Vec::new();
        if !self.is_known(&item.id) {
            self.final_item(item, &mut out);
        }
        out
    }

    /// Only a regular follow-up moves past every inline question. A
    /// structured reply leaves questions from the same message open.
    fn track_questions(&mut self, item: &Item) {
        if item.scope != (ScopeId::Main {}) || item.status != ItemStatus::Complete {
            return;
        }
        let pending = &mut self.live.pending_questions;
        match &item.body {
            ItemBody::AsyncQuestions { questions, .. } => {
                for q in questions {
                    if !pending.iter().any(|p| p.id == q.id) {
                        pending.push(crate::PendingQuestion {
                            id: q.id.clone(),
                            asked_ms: item.at_ms,
                            title: q.title.clone(),
                            options: q.options.clone(),
                        });
                    }
                }
            }
            ItemBody::UserMessage { text, .. } => crate::async_questions::settle(pending, text),
            _ => {}
        }
    }

    /// No item is streaming: a safe point to checkpoint.
    pub fn at_watermark(&self) -> bool {
        !self.open.iter().any(OpenItem::is_streaming)
    }

    /// Folds one event and returns the item changes it causes, in order.
    pub fn apply(&mut self, ev: &Evidence, event: CanonicalEvent) -> Vec<ItemChange> {
        let out = self.fold(ev, event);
        for change in &out {
            if let ItemChange::Upsert { item, .. } = change {
                self.track_questions(item);
            }
        }
        if self.live.first_prompt.is_none() {
            self.live.first_prompt = out.iter().find_map(|change| match change {
                ItemChange::Upsert { item, .. }
                    if item.scope == (ScopeId::Main {}) && item.status != ItemStatus::Streaming =>
                {
                    match &item.body {
                        ItemBody::UserMessage {
                            text, attachments, ..
                        } => crate::prompt_title_with(text, attachments)
                            .or_else(|| attachments.first().map(|a| a.label())),
                        _ => None,
                    }
                }
                _ => None,
            });
        }
        let running = matches!(self.live.turn, TurnState::Running { .. })
            && !self.live.turn.is_idle_compacting();
        todos::clock(&mut self.live.todos, running, ev.at_ms);
        // A turn's clock runs while no request waits on the user in the
        // agent's way.
        let blocked = (self.live.open_requests.iter()).any(|r| self.live.blocks_agent(&r.req));
        if let TurnState::Running { work, .. } = &mut self.live.turn {
            if !blocked {
                work.resume(ev.at_ms);
            } else {
                work.pause(ev.at_ms);
            }
        }
        out
    }

    fn fold(&mut self, ev: &Evidence, event: CanonicalEvent) -> Vec<ItemChange> {
        let mut out = Vec::new();
        if let CanonicalEvent::Raw { at, json } = event {
            if self.latest_run() == Some(ev.pos.run) {
                self.raw(ev, at, json.0.get(), &mut out);
            }
            return out;
        }
        if let CanonicalEvent::RunStarted {
            run,
            provider_session,
        } = event
        {
            if run == ev.pos.run {
                self.run_started(ev, run, provider_session, &mut out);
            }
            return out;
        }
        let Some(run) = self.running_run().filter(|run| *run == ev.pos.run) else {
            return out;
        };
        if self.live.provider_retry.is_some() && self.resumes_after_retry(&event) {
            self.settle_retry(&mut out);
        }
        match event {
            CanonicalEvent::RunStarted { .. } | CanonicalEvent::Raw { .. } => {
                unreachable!("handled above")
            }
            CanonicalEvent::TurnStarted { turn, cause } => {
                if turn.run == run && self.live.last_turn.is_none_or(|last| turn > last) {
                    if cause.is_idle_compact() {
                        // A quiet idle compaction runs without overwriting the
                        // user's last turn, work time, error or attention state.
                        self.live.turn = TurnState::Running {
                            turn,
                            cause,
                            since_ms: ev.at_ms,
                            work: WorkClock::start(ev.at_ms),
                        };
                        self.live.native_turn = None;
                        return out;
                    }
                    if !matches!(cause, crate::TurnCause::Steer { .. }) {
                        self.settle_retry(&mut out);
                        self.sent_back.clear();
                    }
                    let replaced = std::mem::replace(&mut self.live.turn, TurnState::Idle {});
                    if matches!(cause, crate::TurnCause::Steer { .. })
                        && matches!(replaced, TurnState::Running { .. })
                    {
                        self.replaced.push((replaced, self.live.native_turn.take()));
                    } else {
                        self.replaced.clear();
                        self.live.pending_steers.clear();
                    }
                    self.live.turn = TurnState::Running {
                        turn,
                        cause,
                        since_ms: ev.at_ms,
                        work: WorkClock::start(ev.at_ms),
                    };
                    self.live.last_turn = Some(turn);
                    // It tries the provider anew: if the limit an earlier
                    // run ran into still holds, it is reported again.
                    if (self.live.rate_limit_rejection.as_ref()).is_some_and(|ep| ep.run != run) {
                        self.live.rate_limit_rejection = None;
                    }
                    self.live.last_worked_ms = None;
                    self.live.last_turn_error = None;
                    self.live.last_turn_end = None;
                    self.live.native_turn = None;
                }
            }
            CanonicalEvent::SteerPending { turn, action } => {
                if self.current_turn() == Some(turn) {
                    self.live.pending_steers.push(crate::PendingSteer {
                        turn,
                        action,
                        since_ms: ev.at_ms,
                    });
                }
            }
            CanonicalEvent::UserMessageRecorded { action } => {
                self.live.pending_steers.retain(|p| p.action != action);
            }
            CanonicalEvent::TurnNamed { turn, native } => {
                if matches!(self.live.turn, TurnState::Running { turn: t, .. } if t == turn) {
                    self.live.native_turn = Some(native);
                }
            }
            CanonicalEvent::TurnEnded { turn, outcome } => {
                self.turn_ended(ev, turn, outcome, &mut out);
            }
            CanonicalEvent::ItemStarted {
                id,
                kind,
                scope,
                parent,
            } => {
                if self.is_known(&id) {
                    return out;
                }
                let Some(body) = empty_body(kind) else {
                    return out;
                };
                if scope == (ScopeId::Main {}) {
                    self.settle_retry(&mut out);
                }
                let mut item = Item {
                    id,
                    scope,
                    parent,
                    turn: self.current_turn(),
                    status: ItemStatus::Streaming,
                    at_ms: ev.at_ms,
                    body,
                };
                self.link_task(&mut item);
                let id = item.id.clone();
                self.open_item(item, &mut out);
                // A launch item whose task reported before it started ends
                // as the report says, and streams on until its completion.
                self.name_task(&id, &mut out);
                let ix = self.open.len() - 1;
                if self.end_reported(ix) {
                    out.push(self.open[ix].upsert());
                }
            }
            CanonicalEvent::ItemDelta { id, delta } => {
                let Some(open) = self.open.iter_mut().find(|o| o.item.id == id) else {
                    return out;
                };
                if !open.is_streaming() {
                    return out;
                }
                let text = match delta {
                    Delta::Text { text } => text,
                    Delta::ToolInput { partial_json } => {
                        // The call's card fills in as its input streams;
                        // its completion carries the whole input.
                        let ItemBody::ToolCall { input, .. } = &mut open.item.body else {
                            return out;
                        };
                        if open.partial_input.len() >= TOOL_INPUT_PREVIEW_CAP {
                            return out;
                        }
                        let room = TOOL_INPUT_PREVIEW_CAP - open.partial_input.len();
                        let take = if partial_json.len() <= room {
                            partial_json.as_str()
                        } else {
                            &partial_json[..partial_json.floor_char_boundary(room)]
                        };
                        open.partial_input.push_str(take);
                        let len = open.partial_input.len();
                        let should_parse = len <= TOOL_INPUT_EAGER_BYTES
                            || len >= TOOL_INPUT_PREVIEW_CAP
                            || len.saturating_sub(open.partial_parsed_len)
                                >= (len / 4).max(TOOL_INPUT_EAGER_BYTES);
                        if should_parse {
                            open.partial_parsed_len = len;
                            if let Some(partial) = partial_object(&open.partial_input)
                                && partial != *input
                            {
                                *input = partial;
                                out.push(open.upsert());
                            }
                        }
                        return out;
                    }
                };
                if let ItemBody::AssistantText { text: buf, .. }
                | ItemBody::Reasoning { text: buf } = &mut open.item.body
                {
                    let base_len = buf.len();
                    buf.push_str(&text);
                    out.push(ItemChange::Append {
                        id,
                        scope: open.item.scope.clone(),
                        base_len,
                        text,
                    });
                } else if let ItemBody::Plan { markdown } = &mut open.item.body {
                    // Timeline appends only target assistant text and reasoning.
                    markdown.push_str(&text);
                    out.push(open.upsert());
                }
            }
            CanonicalEvent::ItemCompleted { item } => self.item_completed(ev, item, &mut out),
            CanonicalEvent::ItemResult { id, result } => {
                let Some(ix) = self.open.iter().position(|o| o.item.id == id) else {
                    return out;
                };
                let open = &mut self.open[ix];
                if !matches!(
                    open.item.body,
                    ItemBody::ToolCall { result: None, .. }
                        | ItemBody::Subagent { result: None, .. }
                ) {
                    return out;
                }
                set_result(&mut open.item, result);
                let background = task_runs(&self.live, &open.item);
                if !background {
                    self.keep_stats(ix);
                    finish(&mut self.open[ix].item, ev.at_ms);
                }
                let open = &self.open[ix];
                if open.is_streaming() || background {
                    // Kept for its completion, which carries it over, or
                    // its task's end.
                    out.push(open.upsert());
                } else {
                    self.close(ix, &mut out);
                }
            }
            CanonicalEvent::WorkObserved {} => {}
            CanonicalEvent::AnsweredLocally { turn } => {
                if matches!(self.live.turn, TurnState::Running { turn: t, .. } if t == turn) {
                    self.answered_locally = Some(turn);
                }
            }
            CanonicalEvent::ToolProgress { id, tail } => {
                // A call whose input still streams hasn't started running.
                let Some(open) = self
                    .open
                    .iter_mut()
                    .find(|o| o.item.id == id && !o.is_streaming())
                else {
                    return out;
                };
                if let ItemBody::ToolCall {
                    live_tail,
                    result: None,
                    ..
                } = &mut open.item.body
                    && live_tail.as_ref() != Some(&tail)
                {
                    *live_tail = Some(tail);
                    out.push(open.upsert());
                }
            }
            CanonicalEvent::RequestOpened { id, req } => {
                let item_id = ItemId::request(&id);
                if id.run != run || self.is_known(&item_id) {
                    return out;
                }
                let open = OpenRequest {
                    id: id.clone(),
                    req: req.clone(),
                    opened_ms: ev.at_ms,
                };
                let sent_back = self.sends_back(&req);
                if sent_back {
                    self.sent_back.push(req.subagent().cloned());
                    self.live.sending_back.push(open);
                } else {
                    self.live.open_requests.push(open);
                    self.step_asked(&req, StepState::Running, StepState::Waiting);
                }
                let item = Item {
                    id: item_id,
                    scope: ScopeId::Main {},
                    parent: None,
                    turn: self.current_turn(),
                    status: ItemStatus::Complete,
                    at_ms: ev.at_ms,
                    body: ItemBody::Request {
                        id,
                        req,
                        // Nothing waits on the user, so it never reads as
                        // a request that does.
                        resolution: sent_back.then_some(Resolution::Denied {
                            action: None,
                            message: None,
                            sent_back,
                        }),
                    },
                };
                self.open_item(item, &mut out);
            }
            CanonicalEvent::RequestResolved { id, how } => {
                let item_id = ItemId::request(&id);
                let Some(ix) = self.open.iter().position(|o| o.item.id == item_id) else {
                    return out;
                };
                let mut asked = None;
                if let ItemBody::Request {
                    req, resolution, ..
                } = &mut self.open[ix].item.body
                {
                    let to = match how {
                        Resolution::Denied { .. } => StepState::Denied,
                        _ => StepState::Running,
                    };
                    let by_user = matches!(
                        how,
                        Resolution::Approved { .. }
                            | Resolution::Denied {
                                sent_back: false,
                                ..
                            }
                    );
                    asked = Some((req.clone(), to, by_user));
                    *resolution = Some(how);
                }
                let waited = self.live.open_requests.iter().any(|r| r.id == id);
                self.live.open_requests.retain(|r| r.id != id);
                self.live.sending_back.retain(|r| r.id != id);
                if let Some((req, to, by_user)) = asked {
                    let from = match waited {
                        true => StepState::Waiting,
                        false => StepState::Running,
                    };
                    self.step_asked(&req, from, to);
                    if by_user && flagged(&req) {
                        self.sent_back.retain(|by| by.as_ref() != req.subagent());
                    }
                }
                self.close(ix, &mut out);
            }
            CanonicalEvent::TaskUpdated { task } => self.task_updated(ev, task, &mut out),
            CanonicalEvent::TaskProgress { task, progress } => {
                self.task_progress(&task, progress);
            }
            CanonicalEvent::TaskStep {
                task,
                step,
                kind,
                state,
            } => self.task_step(&task, step, kind, state),
            CanonicalEvent::SubagentInfo { id, agent } => {
                self.subagent_info(&id, agent, &mut out);
            }
            CanonicalEvent::SubagentReported { task, text, stats } => {
                self.subagent_reported(&task, Reported { text, stats }, &mut out);
            }
            CanonicalEvent::Usage { usage } => {
                if !self.live.turn.is_idle_compacting() {
                    self.live.usage = Some(usage);
                }
            }
            CanonicalEvent::Todos { op } => todos::apply(&mut self.live.todos, op, ev.at_ms),
            CanonicalEvent::Context {
                model,
                tokens,
                window,
            } => self.context(model, tokens, window),
            CanonicalEvent::Commands { commands } => self.live.commands = commands,
            CanonicalEvent::RulesAllowed { rules } => {
                for rule in rules {
                    if !self.live.allow_rules.contains(&rule) {
                        self.live.allow_rules.push(rule);
                    }
                }
            }
            CanonicalEvent::Models { models } => self.live.models = models,
            CanonicalEvent::ChoiceAnswered {} => self.live.choices_answered += 1,
            CanonicalEvent::AgentError { message } => {
                let turn = self.current_turn();
                self.notice(ev, Notice::Error { message }, turn, &mut out);
            }
            CanonicalEvent::Speed { report } => {
                if report.tier == crate::STANDARD
                    && self
                        .live
                        .auto_unavailable
                        .as_ref()
                        .and_then(|r| r.code.as_deref())
                        == Some("auto_mode_fast_mode")
                {
                    self.live.auto_unavailable = None;
                }
                self.live.speed = Some(report);
            }
            CanonicalEvent::ModeAnswered {
                id,
                accepted,
                restoring,
            } => {
                self.live.mode_answer = Some(crate::ModeAnswer {
                    run: ev.pos.run,
                    id,
                    accepted,
                    restoring,
                });
            }
            CanonicalEvent::AutoUnavailable { reason, code } => {
                self.live.auto_unavailable = Some(crate::AutoRestriction { reason, code });
            }
            CanonicalEvent::AutoUnsupported { models } => self.live.auto_unsupported = models,
            CanonicalEvent::Mode { mode } => {
                if mode == "auto" {
                    self.live.auto_unavailable = None;
                }
                self.live.mode = Some(mode);
            }
            CanonicalEvent::Effort { effort } => self.live.effort = effort,
            CanonicalEvent::ModelSwitched { model } => {
                // A switch before the session's first turn, or to the
                // model it had, changes nothing it said.
                let changed = self.live.model.as_ref().is_some_and(|was| *was != model);
                if changed && self.live.last_turn.is_some() {
                    // Named as the agent lists it, if it lists its models.
                    let named = self.live.model_option(&model).map(|m| m.name.clone());
                    let notice = Notice::ModelChanged {
                        model: named.unwrap_or_else(|| model.clone()),
                    };
                    self.notice(ev, notice, self.current_turn(), &mut out);
                }
                self.context(Some(model), None, None);
            }
            CanonicalEvent::ContextSplit {
                tokens,
                system,
                window,
                compacts_at,
            } => {
                // It measured the turn before; a turn running since has
                // newer figures of its own.
                if matches!(self.live.turn, TurnState::Running { .. }) {
                    return out;
                }
                let context = self.live.context.get_or_insert_default();
                context.tokens = Some(tokens);
                context.system = Some(system);
                context.compacts_at = compacts_at;
                if window.is_some() {
                    context.window = window;
                }
            }
            CanonicalEvent::RateLimit { limit } => self.rate_limit(ev, run, limit),
            CanonicalEvent::ProviderRetry { retry } => {
                if self.current_turn().is_some() {
                    let previous = self
                        .live
                        .provider_retry
                        .as_ref()
                        .and_then(|w| w.retry.attempt);
                    let next = retry.as_ref().and_then(|r| r.attempt);
                    if !matches!((previous, next), (Some(a), Some(b)) if b > a) {
                        self.settle_retry(&mut out);
                    }
                    self.live.provider_retry = retry.map(|retry| crate::RetryWait {
                        retry,
                        at_ms: ev.at_ms,
                        pos: ev.pos.clone(),
                    });
                }
            }
            CanonicalEvent::Compacted {
                pre_tokens,
                post_tokens,
            } => {
                // What a compaction left is the context until the next call
                // measures it; without a figure it's unknown. Its split
                // isn't measured until the next turn ends.
                let context = self.live.context.get_or_insert_default();
                context.tokens = post_tokens;
                context.system = None;
                let idle = self.compaction_is_idle();
                let notice = Notice::Compacted {
                    pre_tokens,
                    post_tokens,
                    idle,
                };
                self.end_compaction(ev, notice, &mut out);
            }
            CanonicalEvent::Compacting {} => {
                let id = ItemId::at(AtKind::Notice, &ev.pos);
                if !self.is_known(&id) && self.compaction().is_none() {
                    let idle = self.live.turn.is_idle_compacting();
                    let item = Item {
                        id,
                        scope: ScopeId::Main {},
                        parent: None,
                        turn: (!idle).then(|| self.current_turn()).flatten(),
                        status: ItemStatus::Streaming,
                        at_ms: ev.at_ms,
                        body: ItemBody::Notice {
                            notice: Notice::Compacting { idle },
                        },
                    };
                    self.open_item(item, &mut out);
                }
            }
            CanonicalEvent::CompactFailed { message } => {
                let idle = self.compaction_is_idle();
                self.end_compaction(ev, Notice::CompactFailed { message, idle }, &mut out);
            }
            CanonicalEvent::ContextReset { cause } => {
                // The new conversation's size is unknown until it is
                // measured; the window and where it compacts stand.
                if let Some(context) = &mut self.live.context {
                    context.tokens = None;
                    context.system = None;
                }
                let notice = Notice::ContextReset { cause };
                self.notice(ev, notice, self.current_turn(), &mut out);
            }
            CanonicalEvent::Noted { notice } => {
                self.notice(ev, notice, self.current_turn(), &mut out);
            }
            CanonicalEvent::Goal { goal } => {
                // A report of what it already was, such as a resume's, or
                // of its usage alone, marks nothing in the transcript.
                let notice = match (&self.live.goal, &goal) {
                    (Some(was), None) => Some(Notice::Goal {
                        objective: was.objective.clone(),
                        status: None,
                    }),
                    (was, Some(now))
                        if was.as_ref().is_none_or(|was| {
                            was.objective != now.objective || was.status != now.status
                        }) =>
                    {
                        Some(Notice::Goal {
                            objective: now.objective.clone(),
                            status: Some(now.status),
                        })
                    }
                    _ => None,
                };
                self.live.goal = goal;
                if let Some(notice) = notice {
                    self.notice(ev, notice, self.current_turn(), &mut out);
                }
            }
            CanonicalEvent::Handshake { stage } => {
                self.live.handshake = Some(crate::RunHandshake { run, stage });
            }
            CanonicalEvent::RunEnded { outcome } => {
                let cut_turn = self
                    .current_turn()
                    .filter(|_| !self.live.turn.is_idle_compacting());
                let cut_tasks = self
                    .live
                    .tasks
                    .iter()
                    .any(|t| t.status == TaskStatus::Running);
                let limit = self.limit_after(&outcome);
                self.close_run(Some(ev.at_ms), &mut out);
                self.live.rate_limit_rejection = limit;
                let notice = match &outcome {
                    // The conversation goes on in the next run as if it
                    // hadn't ended: nothing in it marks the stop.
                    RunOutcome::IdleStopped {} => None,
                    RunOutcome::Rewound {
                        rewind,
                        prompt,
                        files,
                        context,
                    } => Some(Notice::Rewound {
                        rewind: *rewind,
                        prompt: prompt.clone(),
                        files: files.clone(),
                        context: *context,
                    }),
                    _ => Some(Notice::RunEnded {
                        outcome: outcome.clone(),
                    }),
                };
                if let Some(notice) = notice {
                    self.notice(ev, notice, None, &mut out);
                }
                self.live.run = RunState::Ended {
                    run,
                    outcome,
                    at_ms: ev.at_ms,
                    cut_turn,
                    cut_tasks,
                };
            }
        }
        out
    }

    /// The running run's rejection, if the session waits for it still once
    /// the run ends with `outcome`: its reset is known, no turn is cut short
    /// or went through since, and the run wasn't stopped for good or rewound.
    fn limit_after(&self, outcome: &RunOutcome) -> Option<RateLimitEpisode> {
        let waits = matches!(self.live.turn, TurnState::Idle {})
            && match outcome {
                RunOutcome::Exited { .. }
                | RunOutcome::Interrupted { .. }
                | RunOutcome::Restarted {}
                | RunOutcome::IdleStopped {} => true,
                RunOutcome::Stopped {}
                | RunOutcome::Rewound { .. }
                | RunOutcome::SpawnFailed { .. } => false,
            };
        (self.live.rate_limit_rejection.clone()).filter(|episode| {
            let went_through = self.live.last_turn_end.as_ref().is_some_and(|end| {
                end.since_ms > episode.since_ms && matches!(end.outcome, TurnOutcome::Completed {})
            });
            waits && !went_through && episode.resets_at_ms.is_some()
        })
    }

    // Account telemetry and background tasks can continue during backoff.
    fn resumes_after_retry(&self, event: &CanonicalEvent) -> bool {
        use CanonicalEvent::*;
        match event {
            ItemDelta { id, .. } | ItemResult { id, .. } | ToolProgress { id, .. } => {
                self.open.iter().any(|o| {
                    o.item.id == *id
                        && o.item.scope == ScopeId::Main {}
                        && !task_runs(&self.live, &o.item)
                })
            }
            RequestOpened { .. }
            | Todos { .. }
            | Compacting {}
            | Compacted { .. }
            | CompactFailed { .. }
            | ContextReset { .. } => true,
            _ => false,
        }
    }

    fn settle_retry(&mut self, out: &mut Vec<ItemChange>) {
        if let Some(crate::RetryWait { retry, at_ms, pos }) = self.live.provider_retry.take() {
            self.notice(
                &Evidence { pos, at_ms },
                Notice::ProviderRetry { retry },
                self.current_turn(),
                out,
            );
        }
    }

    fn running_run(&self) -> Option<RunSeq> {
        match self.live.run {
            RunState::Running { run } => Some(run),
            _ => None,
        }
    }

    fn latest_run(&self) -> Option<RunSeq> {
        match self.live.run {
            RunState::NotStarted {} => None,
            RunState::Running { run } | RunState::Ended { run, .. } => Some(run),
        }
    }

    fn current_turn(&self) -> Option<TurnId> {
        match self.live.turn {
            TurnState::Running { turn, .. } => Some(turn),
            TurnState::Idle {} => None,
        }
    }

    fn is_known(&self, id: &ItemId) -> bool {
        self.closed.ids.contains(id) || self.open.iter().any(|o| &o.item.id == id)
    }

    fn next_seq(&mut self) -> ItemSeq {
        let seq = ItemSeq(self.next_seq);
        self.next_seq += 1;
        seq
    }

    /// Emits a new item that can still change and keeps it.
    fn open_item(&mut self, item: Item, out: &mut Vec<ItemChange>) {
        let open = OpenItem {
            seq: self.next_seq(),
            item,
            partial_input: String::new(),
            partial_parsed_len: 0,
        };
        out.push(open.upsert());
        self.open.push(open);
    }

    /// Emits a new item that is final.
    fn final_item(&mut self, item: Item, out: &mut Vec<ItemChange>) {
        let seq = self.next_seq();
        self.record_closed(
            OpenItem {
                seq,
                item,
                partial_input: String::new(),
                partial_parsed_len: 0,
            },
            out,
        );
    }

    /// Emits the open item at `ix` in its final form and drops it.
    fn close(&mut self, ix: usize, out: &mut Vec<ItemChange>) {
        let open = self.open.remove(ix);
        self.record_closed(open, out);
    }

    fn record_closed(&mut self, mut open: OpenItem, out: &mut Vec<ItemChange>) {
        open.partial_input.clear();
        open.partial_parsed_len = 0;
        self.closed.ids.insert(open.item.id.clone());
        if open.item.status == ItemStatus::Interrupted
            || matches!(&open.item.body, ItemBody::ToolCall { result: Some(result), .. }
                if result.outcome == ToolOutcome::Interrupted)
        {
            out.push(open.upsert());
            self.interrupted.insert(open.item.id.clone(), open);
        } else {
            out.push(open.into_upsert());
        }
    }

    /// Whether chasm sends `req` back to the agent instead of asking the
    /// user: a call its safety check flagged while it bypasses permissions,
    /// unless [`MAX_SENT_BACK`] of the same agent's went back already.
    fn sends_back(&self, req: &Request) -> bool {
        let mode = self.live.mode.as_deref().and_then(crate::AgentMode::parse);
        let before = self
            .sent_back
            .iter()
            .filter(|by| by.as_ref() == req.subagent());
        flagged(req) && mode == Some(crate::AgentMode::Bypass) && before.count() < MAX_SENT_BACK
    }

    fn run_started(
        &mut self,
        ev: &Evidence,
        run: RunSeq,
        provider_session: Option<String>,
        out: &mut Vec<ItemChange>,
    ) {
        // Again after a process that ran, not after one that never started.
        let restarted = matches!(
            &self.live.run,
            RunState::Ended { outcome, .. } if !matches!(outcome, RunOutcome::SpawnFailed { .. })
        );
        match self.live.run {
            // The same run again, such as its init frame after chasmd recorded
            // the spawn: only fills in what it reports.
            RunState::Running { run: current } if current == run => {
                if provider_session.is_some() {
                    self.live.provider_session = provider_session;
                }
                return;
            }
            RunState::Running { run: current } | RunState::Ended { run: current, .. }
                if run <= current =>
            {
                return;
            }
            RunState::Running { .. } => {
                // The previous run's end was never recorded. Close it without
                // inventing an outcome or a time.
                self.close_run(None, out);
            }
            _ => {}
        }
        // A run chasm restarts waits for the limit as the one before it did;
        // any other is started to go on.
        if !matches!(
            &self.live.run,
            RunState::Ended {
                outcome: RunOutcome::Restarted {},
                ..
            }
        ) {
            self.live.rate_limit_rejection = None;
        }
        self.live.run = RunState::Running { run };
        self.live.turn = TurnState::Idle {};
        self.live.native_turn = None;
        self.replaced.clear();
        self.live.pending_steers.clear();
        self.live.tasks.clear();
        // A new process starts in the agent's own mode and effort.
        self.live.mode = None;
        self.live.auto_unsupported.clear();
        self.live.auto_unavailable = None;
        self.live.effort = None;
        self.live.speed = None;
        self.live.choices_answered = 0;
        self.closed = Closed {
            ids: BTreeSet::new(),
            from: Some(ItemSeq(self.next_seq)),
        };
        self.interrupted.clear();
        self.reports.clear();
        self.reported.clear();
        self.steps.clear();
        if provider_session.is_some() {
            self.live.provider_session = provider_session;
        }
        // A new process after an ended one: nothing the old one held
        // carries over but the conversation and what chasm gives it again.
        if restarted {
            let rules = self.live.allow_rules.clone();
            self.notice_as(AtKind::Restart, ev, Notice::Restarted { rules }, None, out);
        }
    }

    fn turn_ended(
        &mut self,
        ev: &Evidence,
        turn: TurnId,
        outcome: TurnOutcome,
        out: &mut Vec<ItemChange>,
    ) {
        if matches!(
            self.live.turn,
            TurnState::Running { turn: t, cause: crate::TurnCause::Compact { idle: true }, .. }
                if t == turn
        ) {
            self.interrupt_streaming(ev.at_ms, |item| item.scope == (ScopeId::Main {}), out);
            self.live.turn = TurnState::Idle {};
            self.live.native_turn = None;
            return;
        }
        // Only the running turn, or one a steer superseded, can end.
        let Some(current) = self.current_turn() else {
            return;
        };
        if turn > current || turn.run != current.run {
            return;
        }
        if turn == current && self.replaced.is_empty() {
            self.settle_retry(out);
        }
        self.live.pending_steers.retain(|p| p.turn != turn);
        // A turn ending while an older one it superseded still runs is a
        // refused steer: the older turn goes on, and what the steer left open
        // belongs to it.
        let running_turn = |t: &TurnState| match t {
            TurnState::Running { turn, .. } => Some(*turn),
            TurnState::Idle {} => None,
        };
        let older = if turn < current {
            self.replaced.retain(|(t, _)| running_turn(t) != Some(turn));
            (self.replaced.iter())
                .filter_map(|(t, _)| running_turn(t))
                .filter(|t| *t < turn)
                .max()
        } else if let Some((resumed, native)) = self.replaced.pop() {
            self.live.turn = resumed;
            self.live.native_turn = native;
            running_turn(&self.live.turn)
        } else {
            None
        };
        let resumed_older = older.is_some();
        if let Some(back) = older {
            for open in &mut self.open {
                if open.item.turn == Some(turn) {
                    open.item.turn = Some(back);
                }
            }
        }
        // Main-scope items of the turn that never completed won't, nor will
        // a subagent of it still waiting for its result with no task
        // running. Subagent items may outlive the turn; their task's end
        // closes them, and one acknowledged as launched into the
        // background works on though its task isn't reported yet.
        let mut ix = 0;
        while !resumed_older && ix < self.open.len() {
            let open = &self.open[ix];
            let unfinished = open.is_streaming()
                || (matches!(open.item.body, ItemBody::Subagent { .. })
                    && awaiting_result(&open.item)
                    && !task_runs(&self.live, &open.item)
                    && !launched_in_background(&open.item));
            if unfinished
                && open.item.scope == (ScopeId::Main {})
                && open.item.turn.is_none_or(|t| t <= turn)
            {
                self.open[ix].item.status = ItemStatus::Interrupted;
                finish(&mut self.open[ix].item, ev.at_ms);
                self.close(ix, out);
            } else {
                ix += 1;
            }
        }
        if turn == current && !resumed_older {
            let since_ms = match self.live.turn {
                TurnState::Running { since_ms, .. } => since_ms,
                TurnState::Idle {} => ev.at_ms,
            };
            self.live.last_worked_ms = if self.answered_locally.take() == Some(turn) {
                None
            } else {
                self.worked_ms(ev.at_ms)
            };
            self.live.turn = TurnState::Idle {};
            self.live.native_turn = None;
            if let TurnOutcome::Error { message } = &outcome {
                self.live.last_turn_error = Some(message.clone());
            }
            self.live.last_turn_end = Some(TurnEnd {
                turn,
                outcome: outcome.clone(),
                since_ms,
                at_ms: ev.at_ms,
            });
        }
        match outcome {
            TurnOutcome::Completed {} => {}
            TurnOutcome::Interrupted {} => {
                self.notice(ev, Notice::Interrupted {}, Some(turn), out);
            }
            TurnOutcome::Error { message } => {
                self.notice(ev, Notice::Error { message }, Some(turn), out);
            }
            TurnOutcome::SignedOut {} => {
                self.notice(ev, Notice::SignedOut {}, Some(turn), out);
            }
        }
    }

    /// Keeps the provider's latest report, and opens, extends or ends the
    /// run's rejection episode. A rejection once a known reset time has
    /// passed starts another; a status this doesn't know leaves it.
    fn rate_limit(&mut self, ev: &Evidence, run: RunSeq, limit: RateLimitInfo) {
        match limit.status.as_str() {
            "rejected" => match &mut self.live.rate_limit_rejection {
                Some(episode) if episode.active_at(ev.at_ms) => {
                    if limit.resets_at_ms.is_some() {
                        episode.resets_at_ms = limit.resets_at_ms;
                    }
                }
                slot => {
                    *slot = Some(RateLimitEpisode {
                        run,
                        offset: ev.pos.offset,
                        since_ms: ev.at_ms,
                        resets_at_ms: limit.resets_at_ms,
                    });
                }
            },
            "allowed" | "allowed_warning" => self.live.rate_limit_rejection = None,
            _ => {}
        }
        if !limit.windows.is_empty() {
            self.live.plan_usage = Some(PlanUsage {
                at_ms: ev.at_ms,
                windows: limit.windows,
            });
        }
    }

    fn context(&mut self, model: Option<String>, tokens: Option<u64>, window: Option<u64>) {
        if let Some(model) = model
            && self.live.model.as_ref() != Some(&model)
        {
            // Another model's window and breakdown don't apply; the
            // context it holds still does.
            if self.live.model.is_some()
                && self
                    .live
                    .auto_unavailable
                    .as_ref()
                    .and_then(|r| r.code.as_deref())
                    == Some("auto_mode_model")
            {
                self.live.auto_unavailable = None;
            }
            self.live.model = Some(model);
            if let Some(context) = &mut self.live.context {
                context.window = None;
                context.system = None;
                context.compacts_at = None;
            }
        }
        if tokens.is_none() && window.is_none() {
            return;
        }
        let context = self.live.context.get_or_insert_default();
        if tokens.is_some() {
            context.tokens = tokens;
        }
        if window.is_some() {
            context.window = window;
        }
    }

    fn item_completed(&mut self, ev: &Evidence, mut item: Item, out: &mut Vec<ItemChange>) {
        // Requests, notices and raw items come only from their own events.
        let reducer_owned = matches!(
            item.body,
            ItemBody::Request { .. }
                | ItemBody::Notice { .. }
                | ItemBody::Raw { .. }
                | ItemBody::SubagentReport { .. }
        );
        if reducer_owned {
            return;
        }
        if let ItemBody::Subagent { agent, .. } = &mut item.body {
            // The reducer's alone.
            agent.report = None;
        }
        let explicit_turn = item
            .turn
            .filter(|t| t.run == ev.pos.run && self.live.last_turn.is_some_and(|last| *t <= last));
        if self.closed.ids.contains(&item.id) {
            if explicit_turn.is_some() && explicit_turn != self.current_turn() {
                self.complete_interrupted(item, out);
            }
            return;
        }
        if item.status == ItemStatus::Streaming {
            item.status = ItemStatus::Complete;
        }
        self.link_task(&mut item);
        // A revised tool or subagent card can arrive during a backoff.
        if self.live.provider_retry.is_some()
            && item.scope == (ScopeId::Main {})
            && explicit_turn.is_none_or(|t| Some(t) == self.current_turn())
            && !matches!(item.body, ItemBody::UserMessage { .. })
            && !self
                .open
                .iter()
                .any(|o| o.item.id == item.id && !o.is_streaming())
        {
            self.settle_retry(out);
        }
        match self.open.iter().position(|o| o.item.id == item.id) {
            Some(ix) => {
                let open = &mut self.open[ix];
                if !open.is_streaming() {
                    // Already complete, awaiting a result or an answer. A
                    // call's provider may still revise what it describes
                    // until the result comes.
                    match (&mut open.item.body, item.body) {
                        (
                            ItemBody::ToolCall {
                                tool,
                                name,
                                input,
                                result: None,
                                ..
                            },
                            ItemBody::ToolCall {
                                tool: new_tool,
                                name: new_name,
                                input: new_input,
                                ..
                            },
                        ) if *tool != new_tool || *name != new_name || *input != new_input => {
                            *tool = new_tool;
                            *name = new_name;
                            *input = new_input;
                        }
                        (
                            ItemBody::Subagent {
                                description,
                                prompt,
                                agent,
                                result: None,
                                ..
                            },
                            ItemBody::Subagent {
                                description: new_description,
                                prompt: new_prompt,
                                agent: new_agent,
                                ..
                            },
                        ) => {
                            // What the completion leaves out of the agent
                            // stays as it was told before.
                            let changed = agent.merge(new_agent);
                            if !changed && *description == new_description && *prompt == new_prompt
                            {
                                return;
                            }
                            *description = new_description;
                            *prompt = new_prompt;
                        }
                        _ => return,
                    }
                    out.push(open.upsert());
                    self.name_task(&item.id, out);
                    return;
                }
                // The completed body replaces the streamed one; where the item
                // sits, when it started and what was already attached stay.
                item.scope = open.item.scope.clone();
                item.parent = item.parent.or_else(|| open.item.parent.clone());
                item.turn = open.item.turn;
                item.at_ms = open.item.at_ms;
                carry_attachments(&open.item.body, &mut item.body);
                open.item = item;
                open.partial_input = String::new();
                open.partial_parsed_len = 0;
                self.completed(ix, ev.at_ms, out);
            }
            None => {
                item.turn = explicit_turn.or_else(|| self.current_turn());
                if item.scope == (ScopeId::Main {})
                    && item.turn == self.current_turn()
                    && let ItemBody::UserMessage { steers, .. } = &mut item.body
                    && let Some((TurnState::Running { turn, .. }, _)) = self.replaced.last()
                {
                    *steers = Some(*turn);
                }
                if let ItemBody::ToolCall {
                    live_tail,
                    ended_ms,
                    ..
                } = &mut item.body
                {
                    // The reducer's alone.
                    *live_tail = None;
                    *ended_ms = None;
                }
                // Its place in the timeline first, then what is already
                // known of its end.
                let seq = self.next_seq();
                self.open.push(OpenItem {
                    seq,
                    item,
                    partial_input: String::new(),
                    partial_parsed_len: 0,
                });
                self.completed(self.open.len() - 1, ev.at_ms, out);
            }
        }
    }

    /// Settles open item `ix`, which has just taken its completed form:
    /// what is already known of its end ends it, and it stays open only
    /// for a result or a task still to come.
    fn completed(&mut self, ix: usize, at_ms: i64, out: &mut Vec<ItemChange>) {
        let id = self.open[ix].item.id.clone();
        self.name_task(&id, out);
        if !self.end_reported(ix) {
            // Its task ended before it came, with no report to make.
            let ended = match &self.open[ix].item.body {
                ItemBody::Subagent {
                    task: Some(task),
                    agent,
                    ..
                } => {
                    agent.report.is_none()
                        && (self.live.task(task)).is_some_and(|t| t.status != TaskStatus::Running)
                }
                _ => false,
            };
            if ended {
                self.keep_stats(ix);
            }
        }
        let background = task_runs(&self.live, &self.open[ix].item);
        let open = &mut self.open[ix];
        if !awaiting_result(&open.item) && !background {
            finish(&mut open.item, at_ms);
        }
        if awaiting_result(&open.item) || background {
            out.push(open.upsert());
        } else {
            self.close(ix, out);
        }
    }

    fn complete_interrupted(&mut self, mut item: Item, out: &mut Vec<ItemChange>) {
        let Some(old) = self.interrupted.get(&item.id) else {
            return;
        };
        if old.item.body.kind() != item.body.kind() || item.status != ItemStatus::Complete {
            return;
        }
        if let (
            ItemBody::ToolCall {
                result: before,
                ended_ms: end,
                ..
            },
            ItemBody::ToolCall {
                result: Some(after),
                ended_ms,
                live_tail,
                ..
            },
        ) = (&old.item.body, &mut item.body)
        {
            if after.preview.is_empty()
                && let Some(before) = before
            {
                after.preview.clone_from(&before.preview);
            }
            *ended_ms = *end;
            *live_tail = None;
        } else if matches!(item.body, ItemBody::ToolCall { .. }) {
            return;
        }
        // One its report ended stays ended as the report says.
        if let ItemBody::Subagent { agent, .. } = &old.item.body
            && agent.report.is_some()
        {
            carry_attachments(&old.item.body, &mut item.body);
        }
        item.turn = old.item.turn;
        item.at_ms = old.item.at_ms;
        item.scope = old.item.scope.clone();
        item.parent = old.item.parent.clone();
        let id = item.id.clone();
        out.push(ItemChange::Upsert { seq: old.seq, item });
        self.interrupted.remove(&id);
    }

    /// How long the running turn has worked as of `at_ms`, if one runs
    /// and its start is known.
    fn worked_ms(&self, at_ms: i64) -> Option<i64> {
        match &self.live.turn {
            TurnState::Running { since_ms, work, .. } if *since_ms > 0 => {
                Some(work.worked_ms(at_ms))
            }
            _ => None,
        }
    }

    /// Ends the running run's open items: streaming items are interrupted,
    /// results that never came and background subagents still running are
    /// marked interrupted, and open requests expire. Subagents end at
    /// `at_ms`, the run's end, if known.
    fn close_run(&mut self, at_ms: Option<i64>, out: &mut Vec<ItemChange>) {
        self.settle_retry(out);
        for mut open in std::mem::take(&mut self.open) {
            // No report item will tell of its steps.
            if let ItemBody::Subagent {
                task: Some(task),
                agent,
                ..
            } = &mut open.item.body
                && agent.report.is_none()
                && let Some(task) = self.live.tasks.iter().find(|t| &t.id == task)
            {
                agent.stats.merge_tape(&task.tape);
            }
            if open.is_streaming() {
                open.item.status = ItemStatus::Interrupted;
            } else if awaiting_result(&open.item) {
                set_result(
                    &mut open.item,
                    ToolResult {
                        outcome: ToolOutcome::Interrupted,
                        preview: String::new(),
                        full: None,
                        exit_code: None,
                        patch: Vec::new(),
                        images: Vec::new(),
                    },
                );
            } else if let ItemBody::Subagent {
                result: Some(result),
                ended_ms: None,
                ..
            } = &mut open.item.body
            {
                result.outcome = ToolOutcome::Interrupted;
            } else if let ItemBody::Request { resolution, .. } = &mut open.item.body {
                *resolution = Some(Resolution::Expired {});
            }
            if let Some(at_ms) = at_ms {
                finish(&mut open.item, at_ms);
            }
            self.closed.ids.insert(open.item.id.clone());
            out.push(open.into_upsert());
        }
        if let Some(at_ms) = at_ms
            && matches!(self.live.turn, TurnState::Running { .. })
            && !self.live.turn.is_idle_compacting()
        {
            self.live.last_worked_ms = self.worked_ms(at_ms);
        }
        self.live.open_requests.clear();
        self.live.sending_back.clear();
        self.sent_back.clear();
        self.live.rate_limit_rejection = None;
        // Nothing of a run fills its reports or interrupted items once it has ended.
        self.interrupted.clear();
        self.reports.clear();
        self.reported.clear();
        self.steps.clear();
        for task in &mut self.live.tasks {
            if task.status == TaskStatus::Running {
                task.status = TaskStatus::Stopped;
            }
            task.tape.keep_last(STEP_TAPE_ENDED_MAX);
        }
        self.live.turn = TurnState::Idle {};
        self.live.native_turn = None;
        self.replaced.clear();
        self.live.pending_steers.clear();
    }

    fn interrupt_streaming(
        &mut self,
        at_ms: i64,
        filter: impl Fn(&Item) -> bool,
        out: &mut Vec<ItemChange>,
    ) {
        let mut ix = 0;
        while ix < self.open.len() {
            if self.open[ix].is_streaming() && filter(&self.open[ix].item) {
                self.open[ix].item.status = ItemStatus::Interrupted;
                finish(&mut self.open[ix].item, at_ms);
                self.close(ix, out);
            } else {
                ix += 1;
            }
        }
    }

    fn notice(
        &mut self,
        ev: &Evidence,
        notice: Notice,
        turn: Option<TurnId>,
        out: &mut Vec<ItemChange>,
    ) {
        self.notice_as(AtKind::Notice, ev, notice, turn, out);
    }

    /// Where the compaction under way is in [`Self::open`].
    fn compaction(&self) -> Option<usize> {
        self.open.iter().position(|o| {
            matches!(
                o.item.body,
                ItemBody::Notice {
                    notice: Notice::Compacting { .. }
                }
            )
        })
    }

    /// Whether the compaction ending now was started by Chasm while idle.
    fn compaction_is_idle(&self) -> bool {
        self.live.turn.is_idle_compacting()
            || self.compaction().is_some_and(|ix| {
                matches!(
                    self.open[ix].item.body,
                    ItemBody::Notice {
                        notice: Notice::Compacting { idle: true }
                    }
                )
            })
    }

    /// Ends the compaction under way as `notice`, in its place; one that
    /// wasn't reported starting is a notice of its own here.
    fn end_compaction(&mut self, ev: &Evidence, notice: Notice, out: &mut Vec<ItemChange>) {
        match self.compaction() {
            Some(ix) => {
                let item = &mut self.open[ix].item;
                item.body = ItemBody::Notice { notice };
                item.status = ItemStatus::Complete;
                self.close(ix, out);
            }
            None => {
                let turn = (!self.live.turn.is_idle_compacting())
                    .then(|| self.current_turn())
                    .flatten();
                self.notice(ev, notice, turn, out);
            }
        }
    }

    fn notice_as(
        &mut self,
        kind: AtKind,
        ev: &Evidence,
        notice: Notice,
        turn: Option<TurnId>,
        out: &mut Vec<ItemChange>,
    ) {
        let id = ItemId::at(kind, &ev.pos);
        if self.is_known(&id) {
            return;
        }
        let item = Item {
            id,
            scope: ScopeId::Main {},
            parent: None,
            turn,
            status: ItemStatus::Complete,
            at_ms: ev.at_ms,
            body: ItemBody::Notice { notice },
        };
        self.final_item(item, out);
    }

    fn raw(&mut self, ev: &Evidence, at: SpoolPos, json: &str, out: &mut Vec<ItemChange>) {
        let id = ItemId::at(AtKind::Raw, &at);
        if self.is_known(&id) {
            return;
        }
        // A subagent transcript's frames belong to that subagent.
        let (scope, parent) = match &at.file {
            SpoolFile::Sidecar { task } => {
                let parent = self.live.tasks.iter().find(|t| &t.id == task);
                let parent = parent.and_then(|t| t.item.clone());
                (ScopeId::Agent { task: task.clone() }, parent)
            }
            _ => (ScopeId::Main {}, None),
        };
        let item = Item {
            id,
            scope,
            parent,
            turn: self.current_turn(),
            status: ItemStatus::Complete,
            at_ms: ev.at_ms,
            body: ItemBody::Raw {
                at,
                preview: truncate(json, RAW_PREVIEW_BYTES).to_owned(),
            },
        };
        self.final_item(item, out);
    }
}

/// The body a streaming item of `kind` starts with, or `None` for kinds the
/// reducer only creates from their own events.
fn empty_body(kind: ItemKind) -> Option<ItemBody> {
    Some(match kind {
        ItemKind::UserMessage {} => ItemBody::UserMessage {
            text: String::new(),
            action: None,
            attachments: Vec::new(),
            source: None,
            steers: None,
        },
        ItemKind::AssistantText {} => ItemBody::AssistantText {
            text: String::new(),
            resume_at: None,
        },
        ItemKind::Reasoning {} => ItemBody::Reasoning {
            text: String::new(),
        },
        ItemKind::ToolCall { tool, name } => ItemBody::ToolCall {
            tool,
            name,
            input: serde_json::Value::Null,
            result: None,
            ended_ms: None,
            live_tail: None,
        },
        ItemKind::Subagent {} => ItemBody::Subagent {
            task: None,
            description: String::new(),
            prompt: String::new(),
            result: None,
            ended_ms: None,
            agent: Default::default(),
        },
        ItemKind::TodoList {} => ItemBody::TodoList { todos: Vec::new() },
        ItemKind::Plan {} => ItemBody::Plan {
            markdown: String::new(),
        },
        ItemKind::SkillInstructions {} => ItemBody::SkillInstructions {
            text: String::new(),
        },
        ItemKind::Request {}
        | ItemKind::Notice {}
        | ItemKind::TurnDiff {}
        | ItemKind::Raw {}
        | ItemKind::SubagentReport {} => {
            return None;
        }
    })
}

/// A complete tool call or subagent whose result hasn't arrived.
fn awaiting_result(item: &Item) -> bool {
    item.status == ItemStatus::Complete
        && matches!(
            item.body,
            ItemBody::ToolCall { result: None, .. } | ItemBody::Subagent { result: None, .. }
        )
}

/// Copies what other events attached to a streaming item onto its completed
/// body, where the completion lacks it.
fn carry_attachments(from: &ItemBody, to: &mut ItemBody) {
    match (from, to) {
        (
            ItemBody::ToolCall {
                result: from_result,
                live_tail: from_tail,
                ended_ms: from_ended,
                ..
            },
            ItemBody::ToolCall {
                result,
                live_tail,
                ended_ms,
                ..
            },
        ) => {
            if result.is_none() {
                result.clone_from(from_result);
            }
            // The reducer's alone.
            *live_tail = if result.is_none() {
                from_tail.clone()
            } else {
                None
            };
            *ended_ms = *from_ended;
        }
        (
            ItemBody::Subagent {
                task: from_task,
                result: from_result,
                ended_ms: from_ended,
                agent: from_agent,
                ..
            },
            ItemBody::Subagent {
                task,
                result,
                ended_ms,
                agent,
                ..
            },
        ) => {
            if task.is_none() {
                task.clone_from(from_task);
            }
            // The result its report gave it stays.
            if result.is_none() || from_agent.report.is_some() {
                result.clone_from(from_result);
            }
            let mut merged = from_agent.clone();
            merged.merge(std::mem::take(agent));
            *agent = merged;
            // The reducer's alone.
            *ended_ms = *from_ended;
        }
        _ => {}
    }
}

/// Whether `item` is a subagent whose task still runs, as far as its
/// result, if any, tells.
fn task_runs(live: &LiveState, item: &Item) -> bool {
    let ItemBody::Subagent {
        task: Some(id),
        result,
        ..
    } = &item.body
    else {
        return false;
    };
    // A result that says it failed or was cut short isn't one of a start.
    if result
        .as_ref()
        .is_some_and(|r| r.outcome != ToolOutcome::Success)
    {
        return false;
    }
    live.tasks
        .iter()
        .any(|t| &t.id == id && t.status == TaskStatus::Running)
}

/// Records that tool call or subagent `item` finished at `at_ms`, unless it
/// already had. A detached subagent's acknowledged launch isn't its end.
fn finish(item: &mut Item, at_ms: i64) {
    if item.subagent_launched() {
        return;
    }
    if let ItemBody::ToolCall { ended_ms, .. } | ItemBody::Subagent { ended_ms, .. } =
        &mut item.body
    {
        ended_ms.get_or_insert(at_ms);
    }
}

/// Attaches `new` to `item`. A call cut short with no output of its own
/// keeps what it printed while it ran.
fn set_result(item: &mut Item, mut new: ToolResult) {
    match &mut item.body {
        ItemBody::ToolCall {
            result, live_tail, ..
        } => {
            let printed = live_tail.take();
            if new.outcome == ToolOutcome::Interrupted
                && new.preview.is_empty()
                && let Some(printed) = printed
            {
                new.preview = printed;
            }
            *result = Some(new);
        }
        ItemBody::Subagent { result, .. } => *result = Some(new),
        _ => {}
    }
}

fn truncate(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

#[cfg(test)]
mod tests;
