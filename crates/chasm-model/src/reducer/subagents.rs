//! Subagent tasks, their steps and reports.

use serde::{Deserialize, Serialize};

use super::{Evidence, ItemChange, OpenItem, ReportSlot, State, finish};
use crate::event::{Request, Resolution};
use crate::id::{ItemId, ScopeId, TaskId};
use crate::item::{
    AgentInfo, Item, ItemBody, ItemStatus, SubagentOutcome, SubagentStats, ToolOutcome, ToolResult,
};
use crate::live::{
    STEP_TAPE_ENDED_MAX, STEP_TAPE_MAX, Step, StepKind, StepState, StepTape, TaskKind,
    TaskProgress, TaskState, TaskStatus,
};

/// A step under way on its task's tape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UnderWay {
    /// Which step of all the task took it is ([`StepTape::push`]).
    pub(super) nth: u32,
    /// The kind it is counted as.
    pub(super) kind: StepKind,
}

/// Report evidence held for a subagent whose report item isn't made yet.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Reported {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) text: Option<String>,
    #[serde(default, skip_serializing_if = "SubagentStats::is_empty")]
    pub(super) stats: SubagentStats,
}

impl State {
    pub(super) fn task_updated(
        &mut self,
        ev: &Evidence,
        task: TaskState,
        out: &mut Vec<ItemChange>,
    ) {
        if let Some(item_id) = &task.item
            && let Some(open) = self.open.iter_mut().find(|o| &o.item.id == item_id)
            && let ItemBody::Subagent {
                task: slot @ None,
                result,
                ..
            } = &mut open.item.body
            && !(result.is_some() && self.reports.contains_key(&task.id))
        {
            *slot = Some(task.id.clone());
            out.push(open.upsert());
        }
        let id = task.id.clone();
        // A report tells how its subagent ended, once: its task stays
        // ended as it says.
        let settled = self.reports.contains_key(&id);
        match self.live.tasks.iter_mut().find(|t| t.id == task.id) {
            Some(slot) => slot.merge(task, settled),
            None => {
                let mut progress = TaskProgress::default();
                progress.merge(task.progress.clone());
                // A subagent started when its launch began to stream, which
                // its task tells only later: its clock runs from the earlier.
                let launched_ms = (task.item.as_ref())
                    .filter(|_| task.kind == TaskKind::Subagent)
                    .and_then(|item| self.open.iter().find(|o| &o.item.id == item))
                    .map(|o| o.item.at_ms);
                let started_ms = task.started_ms.unwrap_or(ev.at_ms);
                self.live.tasks.push(TaskState {
                    started_ms: Some(launched_ms.map_or(started_ms, |l| l.min(started_ms))),
                    progress,
                    tape: StepTape::default(),
                    ..task
                });
            }
        }
        if let Some(ix) = self.launch_of(&id) {
            let launch = self.open[ix].item.id.clone();
            self.name_task(&launch, out);
            // A launch item its task names only now, its report made.
            if self.end_reported(ix) {
                self.close_if_complete(ix, out);
            }
        }
        let task = self.live.task(&id).expect("just kept").clone();
        if settled || task.status == TaskStatus::Running {
            return;
        }
        self.task_ended(ev, &task, out);
        // What tells how it ended has its tape whole by now.
        if let Some(slot) = self.live.tasks.iter_mut().find(|t| t.id == id) {
            slot.tape.keep_last(STEP_TAPE_ENDED_MAX);
        }
    }

    /// Ends what task `task`, which has ended and has no report item,
    /// leaves open, and tells how it ended where that is told: on its
    /// launch item, or on the report item made here.
    fn task_ended(&mut self, ev: &Evidence, task: &TaskState, out: &mut Vec<ItemChange>) {
        let id = task.id.clone();
        self.steps.remove(&id);
        // A finished subagent streams nothing more, and nothing it asked
        // can be answered.
        let scope = ScopeId::Agent { task: id.clone() };
        self.interrupt_streaming(ev.at_ms, |item| item.scope == scope, out);
        self.expire_requests_of(&id, out);
        let launch = self.launch_of(&id);
        // Whether its launch item has a result, and has ended with it.
        let reported = launch.and_then(|ix| match &self.open[ix].item.body {
            ItemBody::Subagent {
                result: Some(_),
                ended_ms,
                ..
            } => Some(ended_ms.is_some()),
            _ => None,
        });
        if let (Some(ix), Some(ended)) = (launch, reported) {
            if ended {
                self.reported.remove(&id);
                return;
            }
            // Held since its result, it ends with its task, and as its
            // task did: its result only said it started.
            if let ItemBody::Subagent {
                result: Some(result),
                ..
            } = &mut self.open[ix].item.body
            {
                match task.status {
                    TaskStatus::Failed => result.outcome = ToolOutcome::Error,
                    TaskStatus::Stopped => result.outcome = ToolOutcome::Interrupted,
                    TaskStatus::Running | TaskStatus::Completed => {}
                }
            }
            self.keep_stats(ix);
            finish(&mut self.open[ix].item, ev.at_ms);
            self.close_if_complete(ix, out);
            return;
        }
        if task.kind != TaskKind::Subagent {
            return;
        }
        // In the foreground its result is still to come, and one whose
        // launch item ended by itself has reported there.
        let ended_alone = launch.is_none()
            && (task.item.as_ref()).is_some_and(|item| self.closed.ids.contains(item));
        if !task.backgrounded || ended_alone {
            match launch {
                Some(ix) if self.keep_stats(ix) => out.push(self.open[ix].upsert()),
                Some(_) => {}
                // Held for a launch item still to come.
                None if !ended_alone => {}
                None => {
                    self.reported.remove(&id);
                }
            }
            return;
        }
        let Some(outcome) = SubagentOutcome::of(task.status) else {
            return;
        };
        let report = ItemId::subagent_report(ev.pos.run, &id);
        let mut title = task.description.clone();
        let mut launch_id = task.item.clone();
        let mut output_file = None;
        if let Some(ix) = launch {
            let open = &mut self.open[ix];
            if let ItemBody::Subagent {
                description, agent, ..
            } = &open.item.body
            {
                if title.is_empty() {
                    title.clone_from(description);
                }
                output_file.clone_from(&agent.output_file);
            }
            launch_id = Some(open.item.id.clone());
            end_as(&mut open.item, outcome, &report, ev.at_ms);
            self.close_if_complete(ix, out);
        }
        let mut stats = SubagentStats {
            duration_ms: task.started_ms.map(|start| (ev.at_ms - start).max(0)),
            steps: task.progress.steps,
            tokens: task.progress.tokens,
            tape: task.tape.clone(),
            ..SubagentStats::default()
        };
        let reported = self.reported.remove(&id).unwrap_or_default();
        stats.merge(reported.stats);
        let item = Item {
            id: report.clone(),
            scope: ScopeId::Main {},
            parent: None,
            turn: None,
            status: ItemStatus::Complete,
            at_ms: ev.at_ms,
            body: ItemBody::SubagentReport {
                task: id.clone(),
                launch: launch_id,
                title,
                model: task.model.clone(),
                agent_type: task.agent_type.clone(),
                outcome,
                text: reported.text,
                stats,
                output_file,
            },
        };
        let open = OpenItem {
            seq: self.next_seq(),
            item,
            partial_input: String::new(),
            partial_parsed_len: 0,
        };
        self.closed.ids.insert(report);
        out.push(open.upsert());
        self.reports.insert(id, ReportSlot::new(open));
    }

    /// Closes open item `ix`, unless it still streams, which closes on
    /// its completion and is only upserted.
    fn close_if_complete(&mut self, ix: usize, out: &mut Vec<ItemChange>) {
        if self.open[ix].is_streaming() {
            out.push(self.open[ix].upsert());
        } else {
            self.close(ix, out);
        }
    }

    /// Where the open launch item of subagent `task` is.
    fn launch_of(&self, task: &TaskId) -> Option<usize> {
        self.open.iter().position(
            |o| matches!(&o.item.body, ItemBody::Subagent { task: Some(t), .. } if t == task),
        )
    }

    /// Gives open launch item `ix` what its subagent's work came to where
    /// no report item will: the stats held for it, under what the item
    /// was told itself, and its task's tape. Whether that changed the
    /// item.
    pub(super) fn keep_stats(&mut self, ix: usize) -> bool {
        let ItemBody::Subagent {
            task: Some(task),
            agent,
            ..
        } = &mut self.open[ix].item.body
        else {
            return false;
        };
        let mut stats = self.reported.remove(task).unwrap_or_default().stats;
        stats.merge((*agent.stats).clone());
        if let Some(task) = self.live.task(task) {
            stats.merge_tape(&task.tape);
        }
        let changed = *agent.stats != stats;
        *agent.stats = stats;
        changed
    }

    /// Expires the open requests attributed to subagent `task`.
    fn expire_requests_of(&mut self, task: &TaskId, out: &mut Vec<ItemChange>) {
        let mut ix = 0;
        while ix < self.open.len() {
            match &mut self.open[ix].item.body {
                ItemBody::Request {
                    req, resolution, ..
                } if req.subagent() == Some(task) => {
                    *resolution = Some(Resolution::Expired {});
                    self.close(ix, out);
                }
                _ => ix += 1,
            }
        }
        (self.live.open_requests).retain(|r| r.req.subagent() != Some(task));
        (self.live.sending_back).retain(|r| r.req.subagent() != Some(task));
    }

    /// Keeps the task and the report of open subagent item `id` telling
    /// what the item does: its model and agent type, its output file,
    /// and its description where they have none.
    pub(super) fn name_task(&mut self, id: &ItemId, out: &mut Vec<ItemChange>) {
        let Some(open) = self.open.iter().find(|o| &o.item.id == id) else {
            return;
        };
        let ItemBody::Subagent {
            task: Some(task),
            description,
            agent,
            ..
        } = &open.item.body
        else {
            return;
        };
        if let Some(slot) = self.live.tasks.iter_mut().find(|t| &t.id == task) {
            name_model(&mut slot.model, agent);
            if agent.agent_type.is_some() {
                slot.agent_type.clone_from(&agent.agent_type);
            }
            if slot.description.is_empty() {
                slot.description.clone_from(description);
            }
        }
        let Some(report) = self.reports.get_mut(task) else {
            return;
        };
        let ItemBody::SubagentReport {
            launch,
            title,
            model: report_model,
            agent_type,
            output_file,
            ..
        } = &mut report.open.item.body
        else {
            return;
        };
        let mut changed = false;
        if launch.is_none() {
            *launch = Some(id.clone());
            changed = true;
        }
        if title.is_empty() && !description.is_empty() {
            title.clone_from(description);
            changed = true;
        }
        changed |= name_report(report_model, agent_type, output_file, agent);
        if changed {
            out.push(report.open.upsert());
        }
    }

    /// Ends open subagent item `ix` as its report says and when it
    /// does, if its task has one already: a launch item that comes
    /// after its task's end, whatever result it brings. Whether it did.
    pub(super) fn end_reported(&mut self, ix: usize) -> bool {
        let item = &mut self.open[ix].item;
        let ItemBody::Subagent {
            task: Some(task),
            agent,
            ..
        } = &item.body
        else {
            return false;
        };
        if agent.report.is_some() {
            return false;
        }
        let Some(report) = self.reports.get(task) else {
            return false;
        };
        let ItemBody::SubagentReport { outcome, .. } = &report.open.item.body else {
            return false;
        };
        end_as(item, *outcome, &report.open.item.id, report.open.item.at_ms);
        true
    }

    pub(super) fn task_progress(&mut self, task: &TaskId, progress: TaskProgress) {
        let running = self.live.running_task_mut(task);
        if let Some(slot) = running {
            slot.progress.merge(progress);
        }
    }

    /// Counts a step of running task `task`, or settles one counted
    /// before.
    pub(super) fn task_step(
        &mut self,
        task: &TaskId,
        step: ItemId,
        kind: Option<StepKind>,
        state: StepState,
    ) {
        // An approval that names the step holds it.
        let asked = (self.live.open_requests.iter()).any(|r| {
            matches!(&r.req, Request::Approval { item: Some(i), subagent: Some(t), .. }
                if *i == step && t == task)
        });
        let state = match state {
            StepState::Running if asked => StepState::Waiting,
            state => state,
        };
        let running = self.live.running_task_mut(task);
        let Some(slot) = running else {
            return;
        };
        let under_way = self.steps.entry(task.clone()).or_default();
        match under_way.get_mut(&step) {
            Some(at) => {
                let was = slot.tape.get(at.nth).map(|s| s.state);
                let state = match (was, state) {
                    // Its result tells no more than that it didn't run.
                    (Some(StepState::Denied), StepState::Failed) => StepState::Denied,
                    _ => state,
                };
                let kind = kind.unwrap_or(at.kind);
                slot.tape.set(at.nth, at.kind, Step { kind, state });
                at.kind = kind;
                if !state.is_under_way() {
                    under_way.remove(&step);
                }
            }
            None => {
                let kind = kind.unwrap_or(StepKind::Other);
                let nth = slot.tape.push(Step { kind, state });
                if state.is_under_way() {
                    under_way.insert(step, UnderWay { nth, kind });
                    // Steps never told to end aren't kept for ever: the
                    // tape has long dropped the oldest of so many, and
                    // one of those told to end after all counts anew.
                    if under_way.len() > STEP_TAPE_MAX {
                        let dropped = slot.tape.dropped();
                        under_way.retain(|_, at| at.nth >= dropped);
                    }
                }
            }
        }
        if under_way.is_empty() {
            self.steps.remove(task);
        }
    }

    /// Makes the step under way that approval `req` of a subagent names
    /// `to`, where it is `from`.
    pub(super) fn step_asked(&mut self, req: &Request, from: StepState, to: StepState) {
        let Request::Approval {
            item: Some(item),
            subagent: Some(task),
            ..
        } = req
        else {
            return;
        };
        let Some(at) = self.steps.get(task).and_then(|steps| steps.get(item)) else {
            return;
        };
        let running = self.live.running_task_mut(task);
        if let Some(slot) = running
            && slot.tape.get(at.nth).is_some_and(|s| s.state == from)
        {
            let step = Step {
                kind: at.kind,
                state: to,
            };
            slot.tape.set(at.nth, at.kind, step);
        }
    }

    pub(super) fn subagent_info(
        &mut self,
        id: &ItemId,
        newer: AgentInfo,
        out: &mut Vec<ItemChange>,
    ) {
        if let Some(open) = self.open.iter_mut().find(|o| &o.item.id == id)
            && let ItemBody::Subagent {
                agent,
                ended_ms: None,
                ..
            } = &mut open.item.body
        {
            if agent.merge(newer) {
                out.push(open.upsert());
                self.name_task(id, out);
            }
            return;
        }
        // Ended, its report tells what is learned of it since.
        let report = self.reports.values_mut().find(|r| {
            matches!(&r.open.item.body, ItemBody::SubagentReport { launch: Some(l), .. } if l == id)
        });
        let Some(report) = report else {
            return;
        };
        let ItemBody::SubagentReport {
            task,
            model,
            agent_type,
            output_file,
            ..
        } = &mut report.open.item.body
        else {
            return;
        };
        if !name_report(model, agent_type, output_file, &newer) {
            return;
        }
        if let Some(slot) = self.live.tasks.iter_mut().find(|t| &t.id == task) {
            slot.model.clone_from(model);
            slot.agent_type.clone_from(agent_type);
        }
        out.push(report.open.upsert());
    }

    pub(super) fn subagent_reported(
        &mut self,
        task: &TaskId,
        new: Reported,
        out: &mut Vec<ItemChange>,
    ) {
        if let Some(report) = self.reports.get_mut(task) {
            let ItemBody::SubagentReport { text, stats, .. } = &mut report.open.item.body else {
                return;
            };
            let mut changed = fill(text, &new.text);
            changed |= stats.merge(new.stats);
            if changed {
                out.push(report.open.upsert());
            }
            return;
        }
        let launch = self.launch_of(task);
        let in_result = launch.is_some_and(|ix| {
            matches!(
                self.open[ix].item.body,
                ItemBody::Subagent {
                    result: Some(_),
                    ..
                }
            )
        });
        // One not yet heard of may still run in the background.
        let apart = !in_result
            && (self.live.task(task))
                .is_none_or(|t| t.backgrounded && t.status == TaskStatus::Running);
        if !apart {
            // It reports in its launch item's result: its stats go there.
            let Some(ix) = launch else {
                // Held for a launch item still to come.
                let gone = (self.live.task(task))
                    .and_then(|t| t.item.as_ref())
                    .is_some_and(|item| self.closed.ids.contains(item));
                if !gone {
                    let held = self.reported.entry(task.clone()).or_default();
                    held.stats.merge(new.stats);
                }
                return;
            };
            if let ItemBody::Subagent {
                agent,
                ended_ms: None,
                ..
            } = &mut self.open[ix].item.body
                && agent.stats.merge(new.stats)
            {
                out.push(self.open[ix].upsert());
            }
            return;
        }
        let held = self.reported.entry(task.clone()).or_default();
        if new.text.is_some() {
            held.text = new.text;
        }
        held.stats.merge(new.stats);
    }

    /// Fills in a subagent item's task from a task already linked to it,
    /// unless the item stays apart from it.
    pub(super) fn link_task(&self, item: &mut Item) {
        let ItemBody::Subagent { task: slot, .. } = &mut item.body else {
            return;
        };
        if slot.is_none() {
            *slot = (self.live.tasks.iter())
                .find(|t| t.item.as_ref() == Some(&item.id))
                .map(|t| t.id.clone());
        }
        if slot
            .as_ref()
            .is_some_and(|task| self.reported_apart(&item.id, task))
        {
            *slot = None;
        }
    }

    /// Whether open item `id`, not yet linked to a task, had a result of
    /// its own before task `task`, which has reported, named it. Such an
    /// item has told its own end: it stays apart from the task and its
    /// report, as one that had closed by then does.
    fn reported_apart(&self, id: &ItemId, task: &TaskId) -> bool {
        self.reports.contains_key(task)
            && self.open.iter().any(|o| {
                &o.item.id == id
                    && matches!(
                        &o.item.body,
                        ItemBody::Subagent {
                            task: None,
                            result: Some(_),
                            ..
                        }
                    )
            })
    }
}

/// Names in `slot` the model `agent` tells of: the one it ran, else the
/// one it was asked to run where none is named, which tells less.
/// Whether that changed it.
fn name_model(slot: &mut Option<String>, agent: &AgentInfo) -> bool {
    let named = match (&agent.model, &slot) {
        (Some(model), _) => model,
        (None, None) => match &agent.requested_model {
            Some(model) => model,
            None => return false,
        },
        (None, Some(_)) => return false,
    };
    if slot.as_ref() == Some(named) {
        return false;
    }
    *slot = Some(named.clone());
    true
}

/// Makes `slot` what `new` tells, if it tells anything else. Whether it
/// did.
fn fill(slot: &mut Option<String>, new: &Option<String>) -> bool {
    if new.is_none() || slot == new {
        return false;
    }
    slot.clone_from(new);
    true
}

/// Makes a report's `model`, `agent_type` and `output_file` what `agent`
/// tells of its subagent. Whether that changed any.
fn name_report(
    model: &mut Option<String>,
    agent_type: &mut Option<String>,
    output_file: &mut Option<String>,
    agent: &AgentInfo,
) -> bool {
    let mut changed = name_model(model, agent);
    changed |= fill(agent_type, &agent.agent_type);
    changed |= fill(output_file, &agent.output_file);
    changed
}

/// Whether `item` is a subagent acknowledged as launched into the
/// background ([`AgentInfo::launch_ack`]).
pub(super) fn launched_in_background(item: &Item) -> bool {
    matches!(
        &item.body,
        ItemBody::Subagent { agent, .. } if agent.background && agent.launch_ack.is_some()
    )
}

/// Ends subagent `item` at `at_ms` and as `outcome` says, in place of any
/// result it brought: with a result that has no text, naming its report.
fn end_as(item: &mut Item, outcome: SubagentOutcome, report: &ItemId, at_ms: i64) {
    if let ItemBody::Subagent {
        result,
        agent,
        ended_ms,
        ..
    } = &mut item.body
    {
        *result = Some(ToolResult {
            outcome: outcome.tool_outcome(),
            preview: String::new(),
            full: None,
            exit_code: None,
            patch: Vec::new(),
            images: Vec::new(),
        });
        agent.report = Some(report.clone());
        *ended_ms = Some(at_ms);
    }
}
