//! One run of `codex app-server` as [`CanonicalEvent`]s.

use chasm_model::{LiveTail, PREVIEW_MAX, preview, raw_json, raw_json_or_text};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use chasm_model::{
    AgentInfo, AgentMode, AlwaysOffer, CanonicalEvent, Delta, Goal, GoalStatus, Handshake, Item,
    ItemBody, ItemId, ItemKind, ItemStatus, ModelOption, PlanSpan, PlanWindow, Question,
    QuestionOption, RateLimitInfo, Request, RequestId, ResetCause, Resolution, RunEvidence,
    RunMapper, RunOutcome, RunSeq, RunTracker, ScopeId, StdoutLine, TaskId, TaskKind, TaskState,
    TaskStatus, Todo, TodoOp, TodoStatus, ToolKind, ToolOutcome, ToolResult, TurnCause, TurnId,
    TurnOutcome, UsageSnapshot,
};
use serde_json::Value;

use crate::tools::{self, Call as ToolCall};
use crate::wire;

mod agents;
mod catalog;
mod terminals;
#[cfg(test)]
mod tests;
pub use catalog::model_list;
use catalog::{approval_mode, report_approvals, report_speed, speed, tier_id};
use terminals::Command;

/// The decision that approves every call like the one asked about for
/// the rest of the thread, and how chasm offers it.
pub const ACCEPT_FOR_SESSION: &str = chasm_model::CODEX_ACCEPT_FOR_SESSION;

/// How Codex's report that its automatic reviewer approved a call starts,
/// up to the risk it saw. The call itself shows, so the report doesn't.
///
/// Codex reports every review's outcome as a `guardianWarning`, whose text
/// is all that tells an approval from a refusal: it names no review, comes
/// before the review's `item/autoApprovalReview/completed`, and for some
/// tools comes without one. Codex's own TUI tells them apart by this text.
const REVIEW_APPROVED: &str = "Automatic approval review approved (";

/// Decodes one run of Codex's app server: what chasm wrote to it and what
/// it wrote back, in the order the shim observed them.
///
/// The events depend only on that evidence, its offsets and times, so
/// decoding a run again from its start gives the same events and item IDs.
/// A chasm turn starts with a prompt or manual compaction and lasts until
/// Codex completes the turn. Item keys:
///
/// - a prompt is `user:<uuid>` of the chasm action it carries;
/// - a tool call is `tool:` Codex's item ID;
/// - assistant text, reasoning and plans are block 0 of Codex's item ID;
/// - Codex's request of chasm is `req:` its run and JSON-RPC ID.
///
/// A turn's last reply can be forked from: its `resume_at` is Codex's ID
/// of the turn, which a fork keeps through. Codex says only once the turn
/// completes that nothing followed a reply, so the latest reply completes
/// once something else starts, or the turn ends.
pub struct CodexMapper {
    run: RunTracker,
    model: Option<String>,
    effort: Option<String>,
    models: Option<Vec<ModelOption>>,
    turns: u32,
    turn: Option<TurnId>,
    /// The turns Codex's running turn is to chasm: its prompt's, then one
    /// per prompt steering it.
    chain: Vec<TurnId>,
    /// Codex's ID of the turn running, once it names it.
    native_turn: Option<String>,
    /// The directory Codex uses for relative paths in a turn diff.
    cwd: String,
    /// Successful main-thread file changes and the latest cumulative
    /// diff received since the last of them.
    changed: Vec<String>,
    turn_diff: Option<(String, i64)>,
    /// Ended turns can still receive item completions.
    ended_turns: HashMap<String, TurnId>,
    /// chasm's requests awaiting Codex's response, by their JSON IDs.
    calls: HashMap<String, Call>,
    /// The thread's token totals Codex last reported, and what they were
    /// when the running turn started.
    totals: Totals,
    turn_base: Totals,
    window: Option<u64>,
    /// What the running turn failed with, if Codex said so before it
    /// completed.
    failure: Option<String>,
    /// Codex announced a retry during this native turn.
    saw_retry: bool,
    /// The turn's model calls were refused as unauthorized (HTTP 401):
    /// Codex has no login to send.
    unauthorized: bool,
    /// A manual request or automatic compaction item awaits completion.
    compacting: bool,
    /// Assistant messages, reasoning and plans being streamed, in the order
    /// they started.
    texts: Vec<Text>,
    /// Codex's IDs of the texts it completed: what it streams of one
    /// later changes nothing.
    done_texts: HashSet<String>,
    /// The latest reply Codex completed, while nothing came after it.
    last_reply: Option<Text>,
    /// The plan's usage windows Codex reported, each as last reported:
    /// a report holds only those that changed.
    plan: Vec<PlanWindow>,
    /// Tool calls by Codex's item ID.
    tools: HashMap<String, Tool>,
    /// Command exits that raced a Stop response, awaiting its verdict.
    stopping: std::collections::BTreeMap<String, ToolResult>,
    /// Codex's requests of chasm awaiting an answer.
    asks: Vec<RequestId>,
    /// The IDs of the questions of each question request in `asks`, in
    /// order, by provider ID.
    question_ids: HashMap<String, Vec<String>>,
    /// The subagents of the run's thread, and theirs, by thread ID.
    agents: HashMap<String, Agent>,
    /// The nicknames Codex gave threads as they started.
    nicknames: HashMap<String, String>,
}

/// A subagent: a thread Codex started for an agent of the run, shown as
/// one card, its subagent item, with the thread's own items under it.
struct Agent {
    card: Item,
    /// The card's name is a placeholder, until Codex names the thread.
    unnamed: bool,
    /// Its latest reply, which is its report once its turn ends.
    report: Option<String>,
    /// What its turn failed with, if Codex said so first.
    error: Option<String>,
    ended: bool,
    /// When each of its items Codex started was seen, by Codex's ID.
    started: HashMap<String, i64>,
}

/// Where a thread's items show: the run's own in the main transcript, a
/// subagent's under its card.
#[derive(Clone)]
struct Origin {
    scope: ScopeId,
    parent: Option<ItemId>,
    ended_turn: Option<TurnId>,
}

impl Origin {
    const MAIN: Origin = Origin {
        scope: ScopeId::Main {},
        parent: None,
        ended_turn: None,
    };

    fn is_main(&self) -> bool {
        self.scope == ScopeId::Main {}
    }
}

enum Call {
    Initialize,
    Skills,
    Models,
    Config,
    Open,
    /// A new thread in place of the run's ([`wire::clear`]).
    Clear {
        turn: TurnId,
    },
    Compact {
        turn: TurnId,
    },
    Turn {
        turn: TurnId,
        mode: Option<AgentMode>,
    },
    Steer {
        turn: TurnId,
    },
    SetModel {
        model: String,
    },
    SetEffort {
        effort: String,
    },
    SetSpeed {
        tier: String,
    },
    Goal,
    Terminals(Vec<String>),
    CheckTerminal {
        key: String,
        native: String,
    },
    Terminate {
        key: String,
        native: String,
    },
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Reply,
    Reasoning,
    Plan,
}

impl TextKind {
    fn of(item: &Value) -> Option<Self> {
        match item["type"].as_str()? {
            "agentMessage" => Some(Self::Reply),
            "reasoning" => Some(Self::Reasoning),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }
}

/// One Codex item being streamed. Its chasm item opens with its first text.
struct Text {
    native: String,
    open: bool,
    kind: TextKind,
    /// Reasoning that has a summary: its raw content then isn't shown.
    summarized: bool,
    text: String,
    at_ms: i64,
    turn: Option<TurnId>,
}

struct Tool {
    call: ToolCall,
    done: bool,
    command: Option<Command>,
    /// Output Codex streamed, up to a little past what a preview holds.
    streamed: String,
    /// The end of a command's streamed output, while it runs.
    live: LiveTail,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
}

impl RunMapper for CodexMapper {
    fn pending_control(&self) -> Option<(String, Vec<u8>)> {
        if let Some(stop) = self.terminal_control() {
            return Some(stop);
        }
        let turn = self
            .tools
            .values()
            .filter_map(|tool| match tool.command {
                Some(Command::Pending { turn, .. }) => Some(turn),
                _ => None,
            })
            .max()?;
        let key = format!("terminals-{turn}");
        let msg = wire::list_terminals(&key, self.run.session()?);
        Some((key, wire::line(&msg)))
    }

    fn evidence(&mut self, ev: RunEvidence<'_>) -> Vec<CanonicalEvent> {
        let mut out = Vec::new();
        match ev {
            RunEvidence::Out {
                offset,
                line,
                at_ms,
            } => {
                let at = StdoutLine::new(offset, line, at_ms);
                self.out(&at, &mut out);
            }
            RunEvidence::In { bytes, at_ms, .. } => {
                for line in bytes.split(|&b| b == b'\n') {
                    if let Ok(msg) = serde_json::from_slice::<Value>(line)
                        && msg.is_object()
                    {
                        self.run.ensure(None, &mut out);
                        self.written(&msg, at_ms, &mut out);
                    }
                }
            }
        }
        out
    }

    fn end(&mut self, outcome: RunOutcome) -> Vec<CanonicalEvent> {
        let mut out = Vec::new();
        self.run.ensure(None, &mut out);
        self.settle_reply(None, &mut out);
        for (native, result) in std::mem::take(&mut self.stopping) {
            self.finish_terminal(&native, result, &mut out);
        }
        out.push(CanonicalEvent::RunEnded { outcome });
        out
    }
}

impl CodexMapper {
    pub fn new(run: RunSeq) -> Self {
        Self {
            run: RunTracker::new(run),
            model: None,
            effort: None,
            models: None,
            turns: 0,
            turn: None,
            chain: Vec::new(),
            native_turn: None,
            cwd: String::new(),
            changed: Vec::new(),
            turn_diff: None,
            ended_turns: HashMap::new(),
            calls: HashMap::new(),
            totals: Totals::default(),
            turn_base: Totals::default(),
            window: None,
            failure: None,
            saw_retry: false,
            unauthorized: false,
            compacting: false,
            texts: Vec::new(),
            done_texts: HashSet::new(),
            last_reply: None,
            plan: Vec::new(),
            tools: HashMap::new(),
            stopping: Default::default(),
            asks: Vec::new(),
            question_ids: HashMap::new(),
            agents: HashMap::new(),
            nicknames: HashMap::new(),
        }
    }

    /// A line of Codex's stdout.
    fn out(&mut self, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let text = at.payload();
        if text.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        self.run.ensure(None, out);
        if self.try_fast_delta(text, at, out) {
            return;
        }
        let known = match serde_json::from_slice::<Value>(text) {
            Ok(msg) if let Some(ev) = CanonicalEvent::interaction(self.run.seq, &msg) => {
                out.push(ev);
                true
            }
            Ok(msg) if msg["method"].is_string() && msg.get("id").is_some() => {
                self.request(&msg, at, out)
            }
            Ok(msg) if msg["method"].is_string() => self.notification(&msg, at, out),
            Ok(msg) if msg.get("id").is_some() => self.response(&msg, out),
            _ => false,
        };
        if !known {
            let json = raw_json_or_text(text);
            out.push(CanonicalEvent::Raw {
                at: at.position(self.run.seq),
                json,
            });
        }
    }

    /// A message chasm wrote to Codex: a request, or its answer to one of
    /// Codex's.
    fn written(&mut self, msg: &Value, at_ms: i64, out: &mut Vec<CanonicalEvent>) {
        let Some(id) = msg.get("id").map(wire::provider_id) else {
            return;
        };
        let Some(method) = msg["method"].as_str() else {
            return self.answered(&id, msg, out);
        };
        let call = match method {
            "initialize" => Call::Initialize,
            "skills/extraRoots/set" => Call::Skills,
            "model/list" => Call::Models,
            "config/read" => Call::Config,
            "thread/start" if self.run.session().is_some() => self.clear(msg, out),
            "thread/start" | "thread/resume" | "thread/fork" => {
                if let Some(cwd) = msg["params"]["cwd"].as_str() {
                    self.cwd = cwd.to_owned();
                }
                Call::Open
            }
            "turn/start" => self.prompt(msg, false, at_ms, out),
            "thread/compact/start" => {
                let turn = self.start_turn(TurnCause::Compact { idle: false }, out);
                self.compacting = true;
                out.push(CanonicalEvent::Compacting {});
                Call::Compact { turn }
            }
            "turn/steer" => self.prompt(msg, true, at_ms, out),
            "thread/settings/update" => {
                let params = &msg["params"];
                match (params["model"].as_str(), params["effort"].as_str()) {
                    (Some(model), _) => Call::SetModel {
                        model: model.to_owned(),
                    },
                    (None, Some(effort)) => Call::SetEffort {
                        effort: effort.to_owned(),
                    },
                    _ if params.get("serviceTier").is_some() => Call::SetSpeed {
                        tier: tier_id(
                            params["serviceTier"]
                                .as_str()
                                .unwrap_or(chasm_model::STANDARD),
                        )
                        .into(),
                    },
                    _ => Call::Other,
                }
            }
            "thread/goal/set" => match wire::initial_goal_action(msg) {
                None => Call::Goal,
                Some(action) => {
                    // Track the queued action without adding a user message.
                    // A refusal ends its turn and releases the next prompt.
                    self.settle_reply(None, out);
                    let cause = TurnCause::Prompt {
                        action: Some(action),
                        message: None,
                    };
                    Call::Turn {
                        turn: self.start_turn(cause, out),
                        mode: None,
                    }
                }
            },
            "thread/goal/clear" => Call::Goal,
            "thread/backgroundTerminals/list" => self.listing_terminals(&msg["id"]),
            "thread/backgroundTerminals/terminate" => self.stopping_terminal(msg),
            _ => Call::Other,
        };
        self.calls.insert(id, call);
    }

    /// A new thread chasm started in place of the run's: the turn of the
    /// prompt that asked for it, which shows as the notice it gives
    /// rather than as a message.
    fn clear(&mut self, msg: &Value, out: &mut Vec<CanonicalEvent>) -> Call {
        self.settle_reply(None, out);
        let cause = TurnCause::Prompt {
            action: wire::clear_action(msg),
            message: None,
        };
        Call::Clear {
            turn: self.start_turn(cause, out),
        }
    }

    /// A turn chasm started: the prompt's turn. Or a prompt joining the
    /// running turn (`steer`), which continues as the prompt's.
    fn prompt(
        &mut self,
        msg: &Value,
        steer: bool,
        at_ms: i64,
        out: &mut Vec<CanonicalEvent>,
    ) -> Call {
        self.settle_reply(None, out);
        let action = wire::turn_action(msg);
        let id = msg["id"].as_str().unwrap_or_default();
        let steer = steer && self.turn.is_some();
        let cause = match steer {
            true => TurnCause::Steer { action },
            false => TurnCause::Prompt {
                action,
                message: Some(id.to_owned()),
            },
        };
        let turn = self.start_turn(cause, out);
        if steer && let Some(action) = action {
            out.push(CanonicalEvent::SteerPending { turn, action });
        }
        let text = msg["params"]["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["type"] == "text")
            .filter_map(|i| i["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let item_id = match action {
            Some(action) => ItemId::for_action(action),
            None => ItemId::user(&format!("{}-{id}", self.run.seq)),
        };
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id: item_id,
                scope: ScopeId::Main {},
                parent: None,
                turn: Some(turn),
                status: ItemStatus::Complete,
                at_ms,
                body: ItemBody::UserMessage {
                    attachments: Vec::new(),
                    text,
                    action,
                    source: None,
                    steers: None,
                },
            },
        });
        match steer {
            true => Call::Steer { turn },
            false => Call::Turn {
                turn,
                mode: approval_mode(&msg["params"]),
            },
        }
    }

    /// chasm's answer to Codex's request `id`. An approval's `cancel` and
    /// a question answered with no answers at all are chasm declining it,
    /// for the user or for an interrupt.
    fn answered(&mut self, id: &str, msg: &Value, out: &mut Vec<CanonicalEvent>) {
        let declined = msg["result"]["answers"]
            .as_object()
            .is_some_and(|a| a.is_empty());
        let how = match msg["result"]["decision"].as_str() {
            _ if msg.get("error").is_some() => Resolution::Refused {},
            None if declined => Resolution::Denied {
                action: None,
                message: None,
                sent_back: false,
            },
            Some(decision @ ("accept" | ACCEPT_FOR_SESSION)) => Resolution::Approved {
                action: None,
                always: decision == ACCEPT_FOR_SESSION,
                rules: Vec::new(),
                mode: None,
            },
            Some(_) => Resolution::Denied {
                action: None,
                message: None,
                sent_back: false,
            },
            None => Resolution::Answered {
                action: None,
                answers: self.answers(id, &msg["result"]["answers"]),
            },
        };
        self.resolve(id, how, out);
    }

    /// Codex's response to one of chasm's requests. Returns `false` for one
    /// chasm didn't send.
    fn response(&mut self, msg: &Value, out: &mut Vec<CanonicalEvent>) -> bool {
        let Some(call) = self.calls.remove(&wire::provider_id(&msg["id"])) else {
            return false;
        };
        let error = msg.get("error").map(|e| {
            e["message"]
                .as_str()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or("Codex refused the request")
                .to_owned()
        });
        let result = &msg["result"];
        match (call, error) {
            (Call::Terminals(items), error) => self.terminals(items, result, error, out),
            (Call::CheckTerminal { key, native }, error) => {
                self.checked_terminal(key, native, result, error, out)
            }
            (Call::Terminate { key, native }, error) => {
                self.terminated(key, native, result, error, out)
            }
            (Call::Initialize, None) => out.push(CanonicalEvent::Handshake {
                stage: Handshake::Initialized {
                    appends_system_prompt: false,
                },
            }),
            (Call::Initialize | Call::Open, Some(e)) => self.fail(e, out),
            // Without the user's instructions the thread opens with chasm's
            // alone: a configuration Codex can't read is no reason to fail.
            (Call::Config, error) => out.push(CanonicalEvent::Handshake {
                stage: Handshake::Configured {
                    developer_instructions: result["config"]["developer_instructions"]
                        .as_str()
                        .filter(|_| error.is_none())
                        .map(str::to_owned),
                    unread: error.is_some() || !result["config"].is_object(),
                },
            }),
            (Call::Skills, Some(e)) => {
                self.notice(format!("Codex can't load chasm's skill: {e}"), out);
            }
            (Call::Models, None) => self.list_models(&result["data"], out),
            (Call::Models, Some(e)) => {
                self.notice(format!("Codex can't list its models: {e}"), out);
            }
            (Call::Open, None) => self.thread(result, out),
            (Call::Clear { turn }, error) => self.cleared(turn, result, error, out),
            (Call::Turn { turn, mode }, None) => {
                report_approvals(mode, out);
                if self.turn == Some(turn) {
                    self.name_turn(result["turn"]["id"].as_str(), out);
                }
            }
            // Acceptance says nothing about the compaction's outcome.
            (Call::Compact { .. } | Call::Steer { .. }, None) => {}
            (Call::Compact { turn }, Some(message)) => {
                if self.turn == Some(turn) {
                    out.push(CanonicalEvent::CompactFailed {
                        message: Some(message.clone()),
                    });
                    self.end_turn(TurnOutcome::Error { message }, out);
                }
            }
            (Call::Steer { turn }, Some(e)) => {
                // The steered turn is Codex's and goes on: the prompt it
                // didn't take ends as the steer's own turn.
                let message = format!("Codex didn't take the prompt: {e}");
                if self.chain.first() != Some(&turn) && self.chain.contains(&turn) {
                    self.chain.retain(|t| *t != turn);
                    self.turn = self.chain.last().copied();
                    out.push(CanonicalEvent::TurnEnded {
                        turn,
                        outcome: TurnOutcome::Error { message },
                    });
                } else {
                    self.notice(message, out);
                }
            }
            (Call::Turn { turn, .. }, Some(e)) => {
                if self.turn == Some(turn) {
                    self.end_turn(TurnOutcome::Error { message: e }, out);
                } else {
                    self.notice(e, out);
                }
            }
            (Call::SetModel { model }, None) => {
                self.model = Some(model.clone());
                out.push(CanonicalEvent::ModelSwitched { model });
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            (Call::SetModel { model }, Some(e)) => {
                self.notice(format!("Codex can't switch to {model}: {e}"), out);
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            (Call::SetSpeed { tier }, error) => {
                if let Some(e) = error {
                    self.notice(format!("Codex can't change service tier: {e}"), out);
                } else {
                    out.push(speed(tier));
                }
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            (Call::SetEffort { effort }, None) => {
                self.set_effort(Some(&effort), out);
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            (Call::SetEffort { effort }, Some(e)) => {
                self.notice(format!("Codex can't reason at {effort}: {e}"), out);
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            // Its notification tells what the goal now is.
            (Call::Goal, None) => {}
            (Call::Goal, Some(e)) => {
                self.notice(format!("Codex didn't change the goal: {e}"), out);
            }
            (Call::Skills, None) | (Call::Other, _) => {}
        }
        true
    }

    /// The thread the run opened, which readies it.
    fn thread(&mut self, result: &Value, out: &mut Vec<CanonicalEvent>) {
        let Some(thread) = result["thread"]["id"].as_str().filter(|s| !s.is_empty()) else {
            return self.fail("Codex opened a thread without naming it".to_owned(), out);
        };
        self.run.ensure(Some(thread), out);
        if let Some(cwd) = result["cwd"].as_str() {
            self.cwd = cwd.to_owned();
        }
        out.push(CanonicalEvent::Handshake {
            stage: Handshake::Ready {
                session: thread.to_owned(),
            },
        });
        if let Some(model) = result["model"].as_str() {
            self.report_model(model, out);
        }
        report_approvals(approval_mode(result), out);
        report_speed(result, out);
        if let Some(effort) = result["reasoningEffort"].as_str() {
            self.set_effort(Some(effort), out);
        }
    }

    /// Codex's answer to a [`Call::Clear`]: the run goes on in the new
    /// thread, with none of the old one's turns, totals or goal.
    fn cleared(
        &mut self,
        turn: TurnId,
        result: &Value,
        error: Option<String>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let thread = result["thread"]["id"].as_str().filter(|s| !s.is_empty());
        let outcome = match (error, thread) {
            (Some(e), _) => TurnOutcome::Error {
                message: format!("Codex can't start a new thread: {e}"),
            },
            (None, None) => TurnOutcome::Error {
                message: "Codex started a thread without naming it".to_owned(),
            },
            (None, Some(_)) => {
                out.push(CanonicalEvent::ContextReset {
                    cause: ResetCause::Clear,
                });
                out.push(CanonicalEvent::Goal { goal: None });
                self.ended_turns.clear();
                self.totals = Totals::default();
                self.turn_base = Totals::default();
                self.thread(result, out);
                TurnOutcome::Completed {}
            }
        };
        if self.turn == Some(turn) {
            self.end_turn(outcome, out);
        } else if let TurnOutcome::Error { message } = outcome {
            self.notice(message, out);
        }
    }

    /// The run can't take prompts: `message` ends a turn of its own, so it
    /// shows and stays with the live state.
    fn fail(&mut self, message: String, out: &mut Vec<CanonicalEvent>) {
        out.push(CanonicalEvent::Handshake {
            stage: Handshake::Failed {},
        });
        self.ensure_turn(out);
        self.end_turn(TurnOutcome::Error { message }, out);
    }

    /// One of Codex's notifications. Returns `false` for one chasm doesn't
    /// know, which the caller keeps raw.
    fn notification(
        &mut self,
        msg: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let params = &msg["params"];
        // Codex tells every client of the threads it starts besides the
        // run's own, such as the agents a turn spawns: theirs aren't the
        // run's.
        if let (Some(ours), Some(theirs)) = (self.run.session(), params["threadId"].as_str())
            && ours != theirs
        {
            // A subagent's own work shows under its card.
            if self.agents.contains_key(theirs) {
                let theirs = theirs.to_owned();
                self.agent_notification(&theirs, msg, at, out);
            }
            return true;
        }
        let method = msg["method"].as_str().unwrap_or_default();
        let native = match method {
            "turn/started" | "turn/completed" => params["turn"]["id"].as_str(),
            _ => params["turnId"].as_str(),
        };
        if let Some(turn) = native.and_then(|id| self.ended_turns.get(id)).copied() {
            if method == "item/commandExecution/outputDelta" {
                return self.tool_progress(method, params, true, at, out);
            }
            if method == "item/completed" {
                let origin = Origin {
                    ended_turn: Some(turn),
                    ..Origin::MAIN
                };
                self.item_completed(&params["item"], &origin, at, out);
                return true;
            }
            if method == "turn/diff/updated"
                || method.starts_with("item/")
                || matches!(
                    method,
                    "turn/started" | "turn/completed" | "turn/plan/updated" | "error"
                )
            {
                return true;
            }
        }
        if self.tool_progress(method, params, true, at, out) {
            return true;
        }
        match method {
            "turn/started" => {
                if let (Some(active), Some(started)) = (self.native_turn.as_deref(), native)
                    && active != started
                {
                    self.start_turn(TurnCause::Resume {}, out);
                }
                self.ensure_turn(out);
                self.name_turn(native, out);
            }
            "turn/completed" => self.turn_completed(&params["turn"], out),
            "turn/diff/updated" => {
                // A native turn spanning several prompts has no separate
                // cumulative diff for each prompt.
                if self.chain.len() == 1
                    && self.changed.len() > 1
                    && self
                        .native_turn
                        .as_deref()
                        .is_none_or(|id| Some(id) == native)
                    && let Some(diff) = params["diff"].as_str()
                {
                    self.turn_diff = Some((diff.to_owned(), at.at_ms()));
                }
            }
            "turn/plan/updated" => {
                if let Some(steps) = params["plan"].as_array() {
                    let todos = steps.iter().filter_map(plan_step).collect();
                    out.push(CanonicalEvent::Todos {
                        op: TodoOp::Replace { todos },
                    });
                }
            }
            // The steer RPC only acknowledges receipt. Codex echoes
            // clientUserMessageId as clientId when it takes the input.
            "item/started" | "item/completed" if params["item"]["type"] == "userMessage" => {
                if native.is_some()
                    && native == self.native_turn.as_deref()
                    && let Some(action) = params["item"]["clientId"]
                        .as_str()
                        .and_then(|id| id.parse().ok())
                {
                    out.push(CanonicalEvent::UserMessageRecorded { action });
                }
            }
            "item/started" => self.item_started(&params["item"], at, out),
            "item/completed" => self.item_completed(&params["item"], &Origin::MAIN, at, out),
            "item/agentMessage/delta" => self.delta(params, TextKind::Reply, at, out),
            "item/plan/delta" => self.delta(params, TextKind::Plan, at, out),
            "item/reasoning/summaryTextDelta" => {
                self.delta(params, TextKind::Reasoning, at, out);
                let native = params["itemId"].as_str().unwrap_or_default();
                if let Some(ix) = self.text_ix(native) {
                    self.texts[ix].summarized = true;
                }
            }
            // A model that reasons in the open, with no summary, streams
            // its reasoning here. It reads as the summary does, and where
            // there is a summary it is the one shown.
            "item/reasoning/textDelta" => {
                let native = params["itemId"].as_str().unwrap_or_default();
                if !self
                    .text_ix(native)
                    .is_some_and(|ix| self.texts[ix].summarized)
                {
                    self.delta(params, TextKind::Reasoning, at, out);
                }
            }
            "item/reasoning/summaryPartAdded" => {
                // A new paragraph of the summary.
                let native = params["itemId"].as_str().unwrap_or_default();
                if let Some(ix) = self.text_ix(native)
                    && !self.texts[ix].text.is_empty()
                {
                    self.push_text(ix, "\n\n", at, out);
                }
            }
            "thread/goal/updated" => {
                if let Some(goal) = goal(&params["goal"]) {
                    out.push(CanonicalEvent::Goal { goal: Some(goal) });
                }
            }
            "thread/goal/cleared" => out.push(CanonicalEvent::Goal { goal: None }),
            "thread/started" => {
                let thread = &params["thread"];
                if let (Some(id), Some(nickname)) =
                    (thread["id"].as_str(), thread["agentNickname"].as_str())
                {
                    self.named(id, nickname, out);
                }
            }
            "account/rateLimits/updated" => {
                if let Some(limit) = rate_limit(&params["rateLimits"], &mut self.plan) {
                    out.push(CanonicalEvent::RateLimit { limit });
                }
            }
            "thread/tokenUsage/updated" => {
                self.usage(&params["tokenUsage"], params["turnId"].as_str(), out);
            }
            "thread/settings/updated" => {
                let settings = &params["threadSettings"];
                report_speed(settings, out);
                if let Some(model) = settings["model"].as_str()
                    && self.model.as_deref() != Some(model)
                {
                    self.report_model(model, out);
                }
                // A null effort is the model's default.
                if settings.get("effort").is_some() {
                    self.set_effort(settings["effort"].as_str(), out);
                }
            }
            "model/rerouted" => {
                if let Some(model) = params["toModel"].as_str() {
                    self.report_model(model, out);
                }
            }
            "error" => {
                // A call refused for want of a login is retried as any
                // other until Codex gives up, though no retry can succeed:
                // the turn ends signed out, which says so itself.
                if unauthorized(&params["error"]) {
                    self.unauthorized = true;
                    if params["willRetry"] != true {
                        self.failure = params["error"]["message"].as_str().map(str::to_owned);
                    }
                    return true;
                }
                // Codex retries some failures itself; the turn's end says
                // how one it gave up on ended it.
                if params["willRetry"] == true {
                    self.saw_retry = true;
                    out.push(CanonicalEvent::ProviderRetry {
                        retry: Some(provider_retry(&params["error"])),
                    });
                } else {
                    if std::mem::take(&mut self.saw_retry) {
                        out.push(CanonicalEvent::ProviderRetry { retry: None });
                    }
                    self.failure = params["error"]["message"].as_str().map(str::to_owned);
                }
            }
            // Codex trying HTTPS after a refused WebSocket says nothing
            // the signed-out turn doesn't.
            "warning" if self.unauthorized => {}
            "guardianWarning"
                if params["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with(REVIEW_APPROVED)) => {}
            "warning" | "guardianWarning" => {
                if let Some(message) = params["message"].as_str().filter(|m| !m.trim().is_empty()) {
                    self.notice(message.to_owned(), out);
                }
            }
            "configWarning" => {
                let summary = params["summary"]
                    .as_str()
                    .unwrap_or("Codex's config has a problem");
                self.notice(summary.to_owned(), out);
            }
            "serverRequest/resolved" => {
                // Codex settled it without chasm's answer: the turn it was
                // for ended.
                let id = wire::provider_id(&params["requestId"]);
                self.resolve(&id, Resolution::Cancelled {}, out);
            }
            // What Codex reports that chasm reads elsewhere or has no
            // place for: the user's own message echoed, the thread's
            // status and name (its index file holds the name), Codex's
            // hooks and MCP servers starting, and accounts.
            "thread/status/changed"
            | "thread/readState/changed"
            | "thread/name/updated"
            | "thread/compacted"
            | "thread/closed"
            | "thread/archived"
            | "thread/unarchived"
            | "thread/environment/connected"
            | "thread/environment/disconnected"
            | "turn/moderationMetadata"
            | "item/commandExecution/terminalInteraction"
            | "item/autoApprovalReview/started"
            | "item/autoApprovalReview/completed"
            | "hook/started"
            | "hook/completed"
            | "skills/changed"
            | "mcpServer/startupStatus/updated"
            | "account/updated"
            | "remoteControl/status/changed"
            | "deprecationNotice"
            | "fs/changed"
            | "app/list/updated" => {}
            _ => return false,
        }
        true
    }

    /// Codex ended a turn.
    fn turn_completed(&mut self, turn: &Value, out: &mut Vec<CanonicalEvent>) {
        if self.turn.is_none()
            || matches!((self.native_turn.as_deref(), turn["id"].as_str()),
                (Some(active), Some(ended)) if active != ended)
        {
            return;
        }
        let error = turn["error"]["message"]
            .as_str()
            .filter(|m| !m.trim().is_empty())
            .map(str::to_owned);
        let ours = turn["id"]
            .as_str()
            .is_some_and(|id| self.native_turn.as_deref() == Some(id));
        let fork_at = match turn["status"].as_str() {
            Some("completed") if ours && self.failure.is_none() => self.native_turn.clone(),
            _ => None,
        };
        self.settle_reply(fork_at, out);
        let unauthorized = std::mem::take(&mut self.unauthorized) || unauthorized(&turn["error"]);
        let outcome = match turn["status"].as_str() {
            Some("interrupted") => TurnOutcome::Interrupted {},
            Some("failed") if unauthorized => {
                self.failure = None;
                TurnOutcome::SignedOut {}
            }
            Some("failed") => TurnOutcome::Error {
                message: error
                    .or_else(|| self.failure.take())
                    .unwrap_or_else(|| "the turn failed".to_owned()),
            },
            _ => match self.failure.take() {
                Some(message) => TurnOutcome::Error { message },
                None => TurnOutcome::Completed {},
            },
        };
        // A compaction that fails never completes: it failed with the
        // turn's error, or, after the turn's answer, without failing the
        // turn. One the turn's interrupt cut short ends with it.
        if self.compacting {
            match &outcome {
                TurnOutcome::Interrupted {} => {}
                TurnOutcome::Error { message } => out.push(CanonicalEvent::CompactFailed {
                    message: Some(message.clone()),
                }),
                _ => out.push(CanonicalEvent::CompactFailed { message: None }),
            }
        }
        self.end_turn(outcome, out);
    }

    fn tool_progress(
        &mut self,
        method: &str,
        params: &Value,
        keep_output: bool,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let output = matches!(
            method,
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta"
        );
        if !output
            && !matches!(
                method,
                "item/fileChange/patchUpdated" | "item/mcpToolCall/progress"
            )
        {
            return false;
        }
        if output {
            self.tool_output_delta(
                method,
                params["itemId"].as_str(),
                params["delta"].as_str(),
                keep_output,
                at,
                out,
            );
            return true;
        }
        let Some(native) = params["itemId"].as_str() else {
            return true;
        };
        if self.tools.get(native).is_none_or(|tool| tool.done) {
            return true;
        }
        out.push(CanonicalEvent::WorkObserved {});
        true
    }

    fn tool_output_delta(
        &mut self,
        method: &str,
        native: Option<&str>,
        delta: Option<&str>,
        keep_output: bool,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let Some(native) = native else {
            return;
        };
        let Some(tool) = self.tools.get_mut(native).filter(|tool| !tool.done) else {
            return;
        };
        let Some(delta) = delta.filter(|delta| !delta.is_empty()) else {
            return;
        };
        if keep_output {
            if tool.streamed.len() <= PREVIEW_MAX {
                tool.streamed.push_str(delta);
            }
            if method == "item/commandExecution/outputDelta" {
                tool.live.push(delta);
                if let Some(tail) = tool.live.report(at.at_ms()) {
                    out.push(CanonicalEvent::ToolProgress {
                        id: ItemId::tool(self.run.seq, native),
                        tail,
                    });
                    return;
                }
            }
        }
        out.push(CanonicalEvent::WorkObserved {});
    }

    fn item_started(&mut self, item: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let Some(native) = item["id"].as_str() else {
            return;
        };
        if let Some(kind) = TextKind::of(item) {
            if self.done_texts.contains(native) || self.text_ix(native).is_some() {
                return;
            }
            let ix = self.text(native, kind, at, out);
            if let Some(text) = item["text"].as_str().filter(|t| !t.is_empty()) {
                self.push_text(ix, text, at, out);
            }
            return;
        }
        match item["type"].as_str().unwrap_or_default() {
            "subAgentActivity" | "collabAgentToolCall" => {
                self.agent_item(item, false, &Origin::MAIN, at, out);
            }
            "contextCompaction" => {
                if !self.compacting {
                    self.settle_reply(None, out);
                    self.compacting = true;
                    out.push(CanonicalEvent::Compacting {});
                }
            }
            _ => {
                if let Some(call) = tools::call(item) {
                    self.tool_start(native, call, &Origin::MAIN, at, out);
                }
            }
        }
    }

    fn item_completed(
        &mut self,
        item: &Value,
        origin: &Origin,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let Some(native) = item["id"].as_str() else {
            return;
        };
        if let Some(kind) = TextKind::of(item) {
            // A question is actionable as soon as its item completes,
            // even if nothing else streams before the turn ends.
            if kind == TextKind::Reply
                && let Some(body) = crate::async_questions::message(native, item)
            {
                if !self.done_texts.insert(native.to_owned()) {
                    return;
                }
                if origin.ended_turn.is_none() {
                    self.ensure_turn(out);
                    self.settle_reply(None, out);
                }
                let at_ms = self
                    .text_ix(native)
                    .map_or_else(|| at.at_ms(), |ix| self.texts.remove(ix).at_ms);
                out.push(CanonicalEvent::ItemCompleted {
                    item: Item {
                        id: ItemId::message_block(self.run.seq, native, 0),
                        scope: ScopeId::Main {},
                        parent: None,
                        turn: origin.ended_turn.or(self.turn),
                        status: ItemStatus::Complete,
                        at_ms,
                        body,
                    },
                });
                return;
            }
            let text = if kind == TextKind::Reasoning {
                reasoning_text(item)
            } else {
                item["text"].as_str().unwrap_or_default().to_owned()
            };
            if let Some(turn) = origin.ended_turn {
                if !text.is_empty() && self.done_texts.insert(native.to_owned()) {
                    complete_text(
                        self.run.seq,
                        Text {
                            native: native.to_owned(),
                            open: true,
                            kind,
                            summarized: false,
                            text,
                            at_ms: at.at_ms(),
                            turn: Some(turn),
                        },
                        ItemStatus::Complete,
                        None,
                        out,
                    );
                }
            } else {
                self.complete_text(native, kind, &text, at, out);
            }
            return;
        }
        match item["type"].as_str().unwrap_or_default() {
            "subAgentActivity" | "collabAgentToolCall" => {
                self.agent_item(item, true, origin, at, out);
            }
            "contextCompaction" => {
                if origin.ended_turn.is_some() {
                    return;
                }
                self.compacting = false;
                self.settle_reply(None, out);
                out.push(CanonicalEvent::Compacted {
                    pre_tokens: None,
                    post_tokens: None,
                });
            }
            _ => {
                if let Some(call) = tools::call(item) {
                    self.tool_end(native, call, item, origin, at, out);
                }
            }
        }
    }

    /// The index of the text Codex streams as item `native`, started at
    /// `at` if it isn't yet.
    fn text(
        &mut self,
        native: &str,
        kind: TextKind,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> usize {
        if let Some(ix) = self.text_ix(native) {
            return ix;
        }
        self.ensure_turn(out);
        self.texts.push(Text {
            native: native.to_owned(),
            open: false,
            kind,
            summarized: false,
            text: String::new(),
            at_ms: at.at_ms(),
            turn: self.turn,
        });
        self.texts.len() - 1
    }

    fn text_ix(&self, native: &str) -> Option<usize> {
        self.texts.iter().position(|t| t.native == native)
    }

    /// A streamed part of an item's text.
    fn delta(
        &mut self,
        params: &Value,
        kind: TextKind,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        self.delta_str(
            params["itemId"].as_str(),
            params["delta"].as_str(),
            kind,
            at,
            out,
        );
    }

    fn delta_str(
        &mut self,
        native: Option<&str>,
        delta: Option<&str>,
        kind: TextKind,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let (Some(native), Some(delta)) = (native, delta) else {
            return;
        };
        if delta.is_empty() || self.done_texts.contains(native) {
            return;
        }
        let ix = self.text(native, kind, at, out);
        self.push_text(ix, delta, at, out);
    }

    /// Appends `delta` to text `ix`, opening its item first if it has
    /// none.
    fn push_text(
        &mut self,
        ix: usize,
        delta: &str,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let id = self.open_text(ix, at, out);
        self.texts[ix].text.push_str(delta);
        out.push(CanonicalEvent::ItemDelta {
            id,
            delta: Delta::Text {
                text: delta.to_owned(),
            },
        });
    }

    fn open_text(
        &mut self,
        ix: usize,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> ItemId {
        if !self.texts[ix].open {
            self.settle_reply(None, out);
        }
        let run = self.run.seq;
        let text = &mut self.texts[ix];
        let id = ItemId::message_block(run, &text.native, 0);
        if !text.open {
            text.open = true;
            text.at_ms = at.at_ms();
            out.push(CanonicalEvent::ItemStarted {
                id: id.clone(),
                kind: match text.kind {
                    TextKind::Reply => ItemKind::AssistantText {},
                    TextKind::Reasoning => ItemKind::Reasoning {},
                    TextKind::Plan => ItemKind::Plan {},
                },
                scope: ScopeId::Main {},
                parent: None,
            });
        }
        id
    }

    /// Codex's final text of item `native`, which settles it.
    fn complete_text(
        &mut self,
        native: &str,
        kind: TextKind,
        text: &str,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if !self.done_texts.insert(native.to_owned()) {
            return;
        }
        let ix = self.text(native, kind, at, out);
        // Codex's text is final, so what wasn't streamed shows now.
        match text.strip_prefix(self.texts[ix].text.as_str()) {
            Some(rest) if !rest.is_empty() => self.push_text(ix, rest, at, out),
            Some(_) => {}
            None if kind == TextKind::Plan && text.is_empty() => {}
            None => {
                self.open_text(ix, at, out);
                self.texts[ix].text = text.to_owned();
            }
        }
        let text = self.texts.remove(ix);
        match text.kind {
            TextKind::Reply => self.last_reply = Some(text),
            TextKind::Reasoning | TextKind::Plan => {
                complete_text(self.run.seq, text, ItemStatus::Complete, None, out)
            }
        }
    }

    /// Completes the reply held as the turn's last, which can be forked
    /// from through Codex's turn `fork_at` if given.
    fn settle_reply(&mut self, fork_at: Option<String>, out: &mut Vec<CanonicalEvent>) {
        if let Some(text) = self.last_reply.take() {
            complete_text(self.run.seq, text, ItemStatus::Complete, fork_at, out);
        }
    }

    /// Completes the texts being streamed.
    fn flush_text(&mut self, status: ItemStatus, out: &mut Vec<CanonicalEvent>) {
        self.settle_reply(None, out);
        for text in std::mem::take(&mut self.texts) {
            complete_text(self.run.seq, text, status, None, out);
        }
    }

    /// A tool call starts.
    fn tool_start(
        &mut self,
        native: &str,
        call: ToolCall,
        origin: &Origin,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if self.tools.contains_key(native) {
            return;
        }
        if origin.is_main() && origin.ended_turn.is_none() {
            self.settle_reply(None, out);
            self.ensure_turn(out);
        }
        let id = ItemId::tool(self.run.seq, native);
        let body = ItemBody::ToolCall {
            tool: call.kind,
            name: call.name.clone(),
            input: call.input.clone(),
            result: None,
            ended_ms: None,
            live_tail: None,
        };
        out.push(CanonicalEvent::ItemStarted {
            id: id.clone(),
            kind: body.kind(),
            scope: origin.scope.clone(),
            parent: origin.parent.clone(),
        });
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id,
                scope: origin.scope.clone(),
                parent: origin.parent.clone(),
                turn: self.turn,
                status: ItemStatus::Complete,
                at_ms: at.at_ms(),
                body,
            },
        });
        self.tools.insert(
            native.to_owned(),
            Tool {
                command: (origin.is_main() && call.kind == ToolKind::Bash)
                    .then_some(Command::Started(at.at_ms())),
                call,
                done: false,
                streamed: String::new(),
                live: LiveTail::default(),
            },
        );
    }

    /// A tool call ended: its input as Codex last described it, and its
    /// result.
    fn tool_end(
        &mut self,
        native: &str,
        call: ToolCall,
        item: &Value,
        origin: &Origin,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if self.tools.get(native).is_some_and(|t| t.done) {
            return;
        }
        let changes = item["changes"]
            .as_array()
            .filter(|_| item["type"] == "fileChange");
        let Some(changes) = changes.filter(|changes| changes.len() > 1) else {
            let call = self.record_edit(call, item, origin);
            return self.finish_tool(native, call, item, origin, at, out);
        };
        // Keep the native ID for the call its approval refers to.
        // Additional files only become calls once the set is final.
        for (index, change) in changes.iter().enumerate() {
            let single = serde_json::json!({"type": "fileChange", "changes": [change],
                "status": item["status"], "startedAtMs": item["startedAtMs"]});
            let call =
                self.record_edit(tools::call(&single).expect("file change"), &single, origin);
            if index == 0 {
                self.finish_tool(native, call, &single, origin, at, out);
            } else {
                let id = ItemId::patch_file(self.run.seq, native, index);
                out.push(self.completed_tool(id, call, &single, origin, at));
            }
        }
    }

    /// Give relative and absolute names of the same file one identity in
    /// the work summary, the turn diff and the files card.
    fn record_edit(&mut self, mut call: ToolCall, item: &Value, origin: &Origin) -> ToolCall {
        if item["type"] == "fileChange"
            && let Some(path) = call.input["file_path"].as_str().filter(|p| !p.is_empty())
        {
            let path = tools::edit_path(&self.cwd, path);
            if origin.is_main() && origin.ended_turn.is_none() && item["status"] == "completed" {
                self.changed.push(path.clone());
                self.turn_diff = None;
            }
            call.input["file_path"] = path.into();
        }
        call
    }

    fn completed_tool(
        &self,
        id: ItemId,
        call: ToolCall,
        item: &Value,
        origin: &Origin,
        at: &StdoutLine<'_>,
    ) -> CanonicalEvent {
        let streamed = item["id"]
            .as_str()
            .and_then(|id| self.tools.get(id))
            .map_or("", |t| t.streamed.as_str());
        CanonicalEvent::ItemCompleted {
            item: Item {
                id,
                scope: origin.scope.clone(),
                parent: origin.parent.clone(),
                turn: origin.ended_turn.or(self.turn),
                status: ItemStatus::Complete,
                at_ms: item["startedAtMs"].as_i64().unwrap_or(at.at_ms()),
                body: ItemBody::ToolCall {
                    tool: call.kind,
                    name: call.name,
                    input: call.input,
                    result: Some(self.tool_result(item, streamed, at)),
                    ended_ms: None,
                    live_tail: None,
                },
            },
        }
    }

    fn finish_tool(
        &mut self,
        native: &str,
        call: ToolCall,
        item: &Value,
        origin: &Origin,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let command = self.tools.get(native).and_then(|t| t.command.as_ref());
        let terminal = origin.is_main()
            && matches!(
                command,
                Some(Command::Pending { .. } | Command::Running { .. })
            );
        if (origin.ended_turn.is_some() && !terminal) || matches!(command, Some(Command::Unlisted))
        {
            out.push(self.completed_tool(
                ItemId::tool(self.run.seq, native),
                call,
                item,
                origin,
                at,
            ));
            return;
        }
        if !self.tools.contains_key(native) {
            self.tool_start(native, call.clone(), origin, at, out);
        }
        let tool = self.tools.get_mut(native).expect("started above");
        tool.done = true;
        let turn = origin.ended_turn.or(self.turn);
        if tool.call != call {
            tool.call = call.clone();
            out.push(CanonicalEvent::ItemCompleted {
                item: Item {
                    id: ItemId::tool(self.run.seq, native),
                    scope: origin.scope.clone(),
                    parent: origin.parent.clone(),
                    turn,
                    status: ItemStatus::Complete,
                    at_ms: at.at_ms(),
                    body: ItemBody::ToolCall {
                        tool: call.kind,
                        name: call.name,
                        input: call.input,
                        result: None,
                        ended_ms: None,
                        live_tail: None,
                    },
                },
            });
        }
        let streamed = std::mem::take(&mut tool.streamed);
        tool.live.take();
        let result = self.tool_result(item, &streamed, at);
        if terminal {
            return self.complete_terminal(native, result, out);
        }
        out.push(CanonicalEvent::ItemResult {
            id: ItemId::tool(self.run.seq, native),
            result,
        });
    }

    fn tool_result(&self, item: &Value, streamed: &str, at: &StdoutLine<'_>) -> ToolResult {
        let ended = tools::outcome(item, streamed);
        let (preview, cut) = preview(&ended.output);
        let whole = tools::whole(item);
        ToolResult {
            outcome: ended.outcome,
            preview: preview.to_owned(),
            full: (cut && whole).then(|| at.position(self.run.seq)),
            patch: ended.patch,
            exit_code: ended.exit_code,
            images: tools::images(item, ended.outcome, &at.position(self.run.seq)),
        }
    }

    /// One of Codex's requests of chasm. Returns `false` for one without
    /// an ID chasm can answer.
    fn request(&mut self, msg: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) -> bool {
        let id = &msg["id"];
        if !(id.is_string() || id.is_number()) {
            return false;
        }
        let params = &msg["params"];
        let method = msg["method"].as_str().unwrap_or_default();
        let item = params["itemId"].as_str();
        let always = || AlwaysOffer::Option {
            option_id: ACCEPT_FOR_SESSION.to_owned(),
            label: chasm_model::ALLOW_FOR_SESSION.to_owned(),
            warning: None,
        };
        let req = match method {
            "item/commandExecution/requestApproval" => {
                let offered = match params["availableDecisions"].as_array() {
                    Some(decisions) => decisions.iter().any(|d| d == ACCEPT_FOR_SESSION),
                    None => true,
                };
                // Network access and wider permissions show whole, as
                // what the card asks besides a command.
                let (tool, mut input) = if let Some(network) = params
                    .get("networkApprovalContext")
                    .filter(|n| n.is_object())
                {
                    ("Network".to_owned(), network.clone())
                } else {
                    let mut input = serde_json::json!({
                        "command": tools::script(params["command"].as_str().unwrap_or_default()),
                        "cwd": params["cwd"],
                    });
                    match params.get("additionalPermissions").filter(|p| !p.is_null()) {
                        Some(more) => {
                            input["additionalPermissions"] = more.clone();
                            ("Shell".to_owned(), input)
                        }
                        None => ("Bash".to_owned(), input),
                    }
                };
                if let Some(reason) = params["reason"].as_str() {
                    input["reason"] = reason.into();
                }
                Request::Approval {
                    tool,
                    input,
                    item: item.map(|i| ItemId::tool(self.run.seq, i)),
                    always: offered.then(always),
                    options: None,
                    subagent: None,
                    flagged: None,
                }
            }
            "item/fileChange/requestApproval" => {
                let call = item.and_then(|i| self.tools.get(i)).map(|t| t.call.clone());
                let (tool, mut input) = match call {
                    Some(call) => (call.name, call.input),
                    None => ("Edit".to_owned(), serde_json::json!({})),
                };
                if let Some(reason) = params["reason"].as_str() {
                    input["reason"] = reason.into();
                }
                Request::Approval {
                    tool,
                    input,
                    item: item.map(|i| ItemId::tool(self.run.seq, i)),
                    always: Some(always()),
                    options: None,
                    subagent: None,
                    flagged: None,
                }
            }
            "item/tool/requestUserInput" => match questions(&params["questions"]) {
                Some(questions) => Request::Question { questions },
                None => Request::Unsupported {
                    subtype: method.to_owned(),
                    raw: raw_json(at.bytes()),
                },
            },
            _ => Request::Unsupported {
                subtype: method.to_owned(),
                raw: raw_json(at.bytes()),
            },
        };
        let req_id = RequestId {
            run: self.run.seq,
            provider: wire::provider_id(id),
        };
        if let Request::Question { questions } = &req {
            let ids = questions.iter().filter_map(|q| q.id.clone()).collect();
            self.question_ids.insert(req_id.provider.clone(), ids);
        }
        out.push(CanonicalEvent::RequestOpened {
            id: req_id.clone(),
            req,
        });
        self.asks.push(req_id);
        true
    }

    /// What chasm's answer `by_id`, `{id: {"answers": [...]}}`, says of
    /// each question of request `provider`, in the questions' order: its
    /// picks and words joined by `, `.
    fn answers(&self, provider: &str, by_id: &Value) -> Vec<String> {
        let ids = self.question_ids.get(provider).into_iter().flatten();
        let answers: Vec<String> = ids
            .map(|id| {
                let given = by_id[id]["answers"].as_array().into_iter().flatten();
                let given: Vec<&str> = given.filter_map(Value::as_str).collect();
                given.join(", ")
            })
            .collect();
        match answers.iter().all(String::is_empty) {
            true => Vec::new(),
            false => answers,
        }
    }

    fn resolve(&mut self, provider: &str, how: Resolution, out: &mut Vec<CanonicalEvent>) {
        self.question_ids.remove(provider);
        if let Some(ix) = self.asks.iter().position(|r| r.provider == provider) {
            let id = self.asks.remove(ix);
            out.push(CanonicalEvent::RequestResolved { id, how });
        }
    }

    /// Remembers the models Codex listed, and reports them.
    fn list_models(&mut self, data: &Value, out: &mut Vec<CanonicalEvent>) {
        let listed = model_list(data);
        if self.models.as_ref() != Some(&listed) {
            self.models = Some(listed.clone());
            out.push(CanonicalEvent::Models { models: listed });
        }
    }

    /// Reports the model the thread runs on.
    fn report_model(&mut self, model: &str, out: &mut Vec<CanonicalEvent>) {
        self.model = Some(model.to_owned());
        out.push(CanonicalEvent::Context {
            model: Some(model.to_owned()),
            tokens: None,
            window: None,
        });
    }

    fn set_effort(&mut self, effort: Option<&str>, out: &mut Vec<CanonicalEvent>) {
        if self.effort.as_deref() != effort {
            self.effort = effort.map(str::to_owned);
            out.push(CanonicalEvent::Effort {
                effort: self.effort.clone(),
            });
        }
    }

    /// The thread's token use: the turn's share of its totals, and how
    /// full the context is after its last model call.
    /// Totals for another turn than the running one, such as those a
    /// resumed thread reports of its last, count before the running one.
    fn usage(&mut self, usage: &Value, for_turn: Option<&str>, out: &mut Vec<CanonicalEvent>) {
        let n = |part: &str, key: &str| usage[part][key].as_u64().unwrap_or(0);
        self.totals = Totals {
            input: n("total", "inputTokens"),
            cached: n("total", "cachedInputTokens"),
            cache_write: n("total", "cacheWriteInputTokens"),
            output: n("total", "outputTokens"),
        };
        if let Some(window) = usage["modelContextWindow"].as_u64() {
            self.window = Some(window);
        }
        let ours = match (for_turn, self.native_turn.as_deref()) {
            (Some(theirs), ours) => ours == Some(theirs),
            (None, _) => true,
        };
        if self.turn.is_some() && !ours {
            self.turn_base = self.totals;
        } else if self.turn.is_some() {
            let (now, base) = (self.totals, self.turn_base);
            let input = now.input.saturating_sub(base.input);
            let cached = now.cached.saturating_sub(base.cached);
            out.push(CanonicalEvent::Usage {
                usage: UsageSnapshot {
                    // Codex counts cached input in its input.
                    input_tokens: input.saturating_sub(cached),
                    output_tokens: now.output.saturating_sub(base.output),
                    cache_read_tokens: cached,
                    cache_creation_tokens: now.cache_write.saturating_sub(base.cache_write),
                    context_window: self.window,
                    cost_usd: None,
                },
            });
        }
        let last = n("last", "totalTokens");
        if last > 0 {
            out.push(CanonicalEvent::Context {
                model: None,
                tokens: Some(last),
                window: self.window,
            });
        }
    }

    /// An error notice of what went wrong, in the running turn if any.
    fn notice(&mut self, message: String, out: &mut Vec<CanonicalEvent>) {
        out.push(CanonicalEvent::AgentError { message });
    }

    /// Starts a turn for output that arrives with none running: Codex went
    /// on by itself.
    fn ensure_turn(&mut self, out: &mut Vec<CanonicalEvent>) {
        if self.turn.is_none() {
            self.start_turn(TurnCause::Resume {}, out);
        }
    }

    fn start_turn(&mut self, cause: TurnCause, out: &mut Vec<CanonicalEvent>) -> TurnId {
        let steer = matches!(cause, TurnCause::Steer { .. });
        if self.turn.is_some() && !steer {
            // Codex queues a turn started while one runs; the one running
            // gives way to it in chasm's view.
            self.end_turn(TurnOutcome::Completed {}, out);
        }
        self.turns += 1;
        let turn = TurnId {
            run: self.run.seq,
            n: self.turns,
        };
        self.turn = Some(turn);
        self.chain.push(turn);
        out.push(CanonicalEvent::TurnStarted { turn, cause });
        if steer {
            // Codex's turn goes on as this one.
            if let Some(native) = self.native_turn.clone() {
                out.push(CanonicalEvent::TurnNamed { turn, native });
            }
        } else {
            self.native_turn = None;
            self.turn_base = self.totals;
            self.failure = None;
            self.saw_retry = false;
        }
        turn
    }

    /// Codex named its running turn `native`.
    fn name_turn(&mut self, native: Option<&str>, out: &mut Vec<CanonicalEvent>) {
        let (Some(turn), Some(native)) = (self.turn, native.filter(|n| !n.is_empty())) else {
            return;
        };
        if self.native_turn.is_none() {
            self.native_turn = Some(native.to_owned());
            out.push(CanonicalEvent::TurnNamed {
                turn,
                native: native.to_owned(),
            });
        }
    }

    /// Ends the running turn as `outcome`. A tool still running won't
    /// report.
    fn end_turn(&mut self, outcome: TurnOutcome, out: &mut Vec<CanonicalEvent>) {
        let status = match outcome {
            TurnOutcome::Interrupted {} => ItemStatus::Interrupted,
            _ => ItemStatus::Complete,
        };
        self.flush_text(status, out);
        self.end_tools(out);
        if let (Some(turn), Some((diff, at_ms))) = (self.turn, self.turn_diff.take())
            && self.chain.len() == 1
        {
            let files = tools::turn_files(&diff, &self.changed, &self.cwd);
            if !files.is_empty() {
                out.push(CanonicalEvent::ItemCompleted {
                    item: Item {
                        id: ItemId::turn_diff(turn),
                        scope: ScopeId::Main {},
                        parent: None,
                        turn: Some(turn),
                        status: ItemStatus::Complete,
                        at_ms,
                        body: ItemBody::TurnDiff { files },
                    },
                });
            }
        }
        self.changed.clear();
        if let (Some(native), Some(turn)) = (self.native_turn.take(), self.turn) {
            self.ended_turns.insert(native, turn);
        }
        self.turn = None;
        for turn in std::mem::take(&mut self.chain) {
            out.push(CanonicalEvent::TurnEnded {
                turn,
                outcome: outcome.clone(),
            });
        }
        self.failure = None;
        self.compacting = false;
    }
}

/// Codex includes progress in messages such as "Reconnecting... 2/5".
/// When waiting for the network it can omit the count altogether.
/// Whether Codex's `error` is a model call refused as unauthorized: its
/// `codexErrorInfo` is `unauthorized`, or names HTTP status 401.
fn unauthorized(error: &Value) -> bool {
    let info = &error["codexErrorInfo"];
    info == "unauthorized"
        || (info.as_object()).is_some_and(|variants| {
            variants
                .values()
                .any(|v| v["httpStatusCode"].as_u64() == Some(401))
        })
}

fn provider_retry(error: &Value) -> chasm_model::ProviderRetry {
    let message = error["message"].as_str().unwrap_or_default().trim();
    let progress = message.match_indices('/').find_map(|(slash, _)| {
        let digits = |c: char| !c.is_ascii_digit();
        let left = message[..slash].trim_end();
        let right = message[slash + 1..].trim_start();
        let a = left.rsplit(digits).next()?;
        let b = right.split(digits).next()?;
        let prefix = left.strip_suffix(a)?.trim_end();
        let suffix = right.strip_prefix(b)?;
        if suffix.starts_with(|c: char| c == '/' || c.is_alphanumeric()) {
            return None;
        }
        let suffix = suffix.trim_start();
        let (a, b) = (a.parse::<u64>().ok()?, b.parse::<u64>().ok()?);
        // A date, quota or fraction in a diagnostic isn't a retry count.
        let wrapped = prefix.ends_with('(') && suffix.starts_with(')');
        let prefix = prefix.trim_end_matches([' ', '(', '.', '…', ':']);
        let (before, word) = prefix.rsplit_once(' ').unwrap_or(("", prefix));
        let reason = match word.to_ascii_lowercase().as_str() {
            "reconnecting" | "retrying" | "attempt" | "" => before.trim_end_matches(':'),
            _ if wrapped => prefix,
            _ => return None,
        };
        let suffix = suffix.trim_start_matches([' ', ')', ':', '-']);
        let reason = match (reason, suffix) {
            ("", s) | (s, "") => s.to_owned(),
            _ => format!("{reason}: {suffix}"),
        };
        (a > 0 && b >= a).then_some((a, b, reason))
    });
    let (attempt, max, fallback) = match progress {
        Some((a, b, reason)) => (Some(a), Some(b), reason),
        None => (None, None, message.to_owned()),
    };
    let reason = error["additionalDetails"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(fallback);
    chasm_model::ProviderRetry::new(attempt, max, None, Some(reason))
}

fn plan_step(step: &Value) -> Option<Todo> {
    Some(Todo {
        content: step["step"].as_str()?.to_owned(),
        status: match step["status"].as_str() {
            Some("completed") => TodoStatus::Completed,
            Some("inProgress") => TodoStatus::InProgress,
            _ => TodoStatus::Pending,
        },
        active_form: None,
    })
}

/// A reasoning item's text: its summary, or its content without one.
fn reasoning_text(item: &Value) -> String {
    let joined = |key: &str| {
        item[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let summary = joined("summary");
    if summary.is_empty() {
        joined("content")
    } else {
        summary
    }
}

/// Completes a streamed text that has an item.
fn complete_text(
    run: RunSeq,
    text: Text,
    status: ItemStatus,
    resume_at: Option<String>,
    out: &mut Vec<CanonicalEvent>,
) {
    if !text.open {
        return;
    }
    let body = match text.kind {
        TextKind::Reasoning => ItemBody::Reasoning { text: text.text },
        TextKind::Plan => ItemBody::Plan {
            markdown: text.text,
        },
        TextKind::Reply => ItemBody::AssistantText {
            text: text.text,
            resume_at,
        },
    };
    out.push(CanonicalEvent::ItemCompleted {
        item: Item {
            id: ItemId::message_block(run, &text.native, 0),
            scope: ScopeId::Main {},
            parent: None,
            turn: text.turn,
            status,
            at_ms: text.at_ms,
            body,
        },
    });
}

/// Codex's report of the account's usage limits as chasm's, if it is of
/// the plan's own limit (`codex`, which a report without an ID is), not
/// one of a model's own. Each window Codex reports goes by how long it
/// lasts, whichever of its two slots holds it, and replaces that one in
/// `plan`; one of a length chasm has no meter for is left out. Requests
/// are rejected once Codex says a limit is reached or a window is used
/// up: a report that says nothing of it may leave out what still holds.
fn rate_limit(report: &Value, plan: &mut Vec<PlanWindow>) -> Option<RateLimitInfo> {
    let id = report["limitId"].as_str().unwrap_or("codex");
    if !id.eq_ignore_ascii_case("codex") {
        return None;
    }
    for slot in ["primary", "secondary"] {
        let w = &report[slot];
        let span = match w["windowDurationMins"].as_i64() {
            Some(300) => PlanSpan::FiveHours,
            Some(10_080) => PlanSpan::SevenDays,
            _ => continue,
        };
        let Some(used) = w["usedPercent"].as_f64().filter(|p| *p >= 0.0) else {
            continue;
        };
        let window = PlanWindow {
            span,
            used_pct: used.round().min(f64::from(u16::MAX)) as u16,
            resets_at_ms: w["resetsAt"].as_i64().and_then(|s| s.checked_mul(1000)),
            group: None,
        };
        plan.retain(|w| w.span != span);
        plan.push(window);
    }
    plan.sort_by_key(|w| w.span);
    let full = || plan.iter().filter(|w| w.used_pct >= 100);
    let rejected = !report["rateLimitReachedType"].is_null()
        || report["spendControlReached"].as_bool() == Some(true)
        || full().next().is_some();
    Some(RateLimitInfo {
        status: if rejected { "rejected" } else { "allowed" }.to_owned(),
        resets_at_ms: full().filter_map(|w| w.resets_at_ms).max(),
        windows: plan.clone(),
    })
}

/// Codex's `ThreadGoal`, unless it lacks an objective or a status chasm
/// knows.
fn goal(goal: &Value) -> Option<Goal> {
    let status = match goal["status"].as_str()? {
        "active" => GoalStatus::Active,
        "paused" => GoalStatus::Paused,
        "blocked" => GoalStatus::Blocked,
        "usageLimited" => GoalStatus::UsageLimited,
        "budgetLimited" => GoalStatus::BudgetLimited,
        "complete" => GoalStatus::Complete,
        _ => return None,
    };
    let count = |key: &str| goal[key].as_u64();
    Some(Goal {
        objective: goal["objective"].as_str()?.to_owned(),
        status,
        tokens_used: count("tokensUsed").unwrap_or(0),
        token_budget: count("tokenBudget"),
        time_used_secs: count("timeUsedSeconds").unwrap_or(0),
    })
}

/// Codex's questions for the user as chasm's, each with Codex's ID, its
/// options picked one at a time. `None` for a secret one, whose answer
/// would stay in the transcript, or one without an ID.
fn questions(asked: &Value) -> Option<Vec<Question>> {
    let asked = asked.as_array().filter(|a| !a.is_empty())?;
    asked
        .iter()
        .map(|q| {
            if q["isSecret"] == true {
                return None;
            }
            let options = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| {
                    Some(QuestionOption {
                        label: o["label"].as_str()?.to_owned(),
                        description: o["description"]
                            .as_str()
                            .filter(|d| !d.is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect();
            Some(Question {
                id: Some(q["id"].as_str().filter(|id| !id.is_empty())?.to_owned()),
                question: q["question"].as_str()?.to_owned(),
                header: q["header"]
                    .as_str()
                    .filter(|h| !h.is_empty())
                    .map(str::to_owned),
                options,
                multi_select: false,
            })
        })
        .collect()
}

fn deserialize_present<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = serde::de::IgnoredAny::deserialize(de)?;
    Ok(true)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Deserialize)]
struct FastDeltaNotification<'a> {
    #[serde(default, deserialize_with = "deserialize_present")]
    id: bool,
    #[serde(default, deserialize_with = "deserialize_present")]
    chasm_withheld: bool,
    #[serde(default, deserialize_with = "deserialize_present")]
    chasm_interaction: bool,
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[serde(borrow, default)]
    params: FastDeltaParams<'a>,
}

#[derive(Default, Deserialize)]
struct FastDeltaParams<'a> {
    #[serde(borrow, rename = "threadId", default)]
    thread_id: Option<Cow<'a, str>>,
    #[serde(borrow, rename = "turnId", default)]
    turn_id: Option<Cow<'a, str>>,
    #[serde(borrow, rename = "itemId", default)]
    item_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    delta: Option<Cow<'a, str>>,
}

impl CodexMapper {
    /// Typed fast path for high-frequency streaming delta notifications.
    /// Falls back to `Value` for requests, subagent notifications, interaction
    /// frames, or any unexpected shape.
    fn try_fast_delta(
        &mut self,
        text: &[u8],
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        if !contains_bytes(text, b"Delta") && !contains_bytes(text, b"/delta") {
            return false;
        }
        let Ok(frame) = serde_json::from_slice::<FastDeltaNotification<'_>>(text) else {
            return false;
        };
        if frame.id || frame.chasm_withheld || frame.chasm_interaction {
            return false;
        }
        let method = frame.method.as_ref();
        if !matches!(
            method,
            "item/agentMessage/delta"
                | "item/plan/delta"
                | "item/reasoning/summaryTextDelta"
                | "item/reasoning/textDelta"
                | "item/commandExecution/outputDelta"
                | "item/fileChange/outputDelta"
        ) {
            return false;
        }
        let params = &frame.params;
        if let (Some(ours), Some(theirs)) = (self.run.session(), params.thread_id.as_deref())
            && ours != theirs
        {
            if self.agents.contains_key(theirs) {
                return false;
            }
            return true;
        }
        if params
            .turn_id
            .as_deref()
            .is_some_and(|id| self.ended_turns.contains_key(id))
        {
            if method == "item/commandExecution/outputDelta" {
                self.tool_output_delta(
                    method,
                    params.item_id.as_deref(),
                    params.delta.as_deref(),
                    true,
                    at,
                    out,
                );
            }
            return true;
        }
        match method {
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                self.tool_output_delta(
                    method,
                    params.item_id.as_deref(),
                    params.delta.as_deref(),
                    true,
                    at,
                    out,
                );
            }
            "item/agentMessage/delta" => {
                self.delta_str(
                    params.item_id.as_deref(),
                    params.delta.as_deref(),
                    TextKind::Reply,
                    at,
                    out,
                );
            }
            "item/plan/delta" => {
                self.delta_str(
                    params.item_id.as_deref(),
                    params.delta.as_deref(),
                    TextKind::Plan,
                    at,
                    out,
                );
            }
            "item/reasoning/summaryTextDelta" => {
                self.delta_str(
                    params.item_id.as_deref(),
                    params.delta.as_deref(),
                    TextKind::Reasoning,
                    at,
                    out,
                );
                let native = params.item_id.as_deref().unwrap_or_default();
                if let Some(ix) = self.text_ix(native) {
                    self.texts[ix].summarized = true;
                }
            }
            "item/reasoning/textDelta" => {
                let native = params.item_id.as_deref().unwrap_or_default();
                if !self
                    .text_ix(native)
                    .is_some_and(|ix| self.texts[ix].summarized)
                {
                    self.delta_str(
                        params.item_id.as_deref(),
                        params.delta.as_deref(),
                        TextKind::Reasoning,
                        at,
                        out,
                    );
                }
            }
            _ => unreachable!(),
        }
        true
    }
}
