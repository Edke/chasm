//! One run of `pi --mode rpc` as [`CanonicalEvent`]s.

use chasm_model::{Harness, LiveTail, preview, raw_json, raw_json_or_text};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use chasm_model::{
    AgentCommand, AgentInfo, AtKind, CanonicalEvent, CommandKind, CommandSource, Delta, Handshake,
    Item, ItemBody, ItemId, ItemKind, ItemStatus, ModelOption, Notice, Question, QuestionOption,
    Request, RequestId, Resolution, RunEvidence, RunMapper, RunOutcome, RunSeq, RunTracker,
    ScopeId, StdoutLine, SubagentStats, TaskId, TaskKind, TaskProgress, TaskState, TaskStatus,
    ToolOutcome, ToolResult, TurnCause, TurnId, TurnOutcome, UsageSnapshot,
};
use serde_json::Value;

use crate::tools::{is_subagent, normalise_input, tool_kind};
use crate::wire;

/// Decodes one run of Pi: what chasm wrote to it and what it wrote back,
/// in the order the shim observed them.
///
/// The events depend only on that evidence, its offsets and times, so
/// decoding a run again from its start gives the same events and item IDs.
/// A chasm turn is one prompt's agent run, from the prompt's write until
/// Pi settles (`agent_settled`); a prompt written while it runs steers it
/// and continues it as a turn of its own. Item keys:
///
/// - a prompt is `user:<uuid>` of the chasm action it carries;
/// - a tool call is `tool:<toolCallId>`;
/// - Pi's messages carry no ID, so text and thinking are keyed by the
///   position in `out.bin` of the first line holding their text;
/// - an extension's dialog is `req:` its run, method and ID.
pub struct PiMapper {
    run: RunTracker,
    /// The model last reported, `<provider>/<model ID>`.
    model: Option<String>,
    effort: Option<String>,
    /// The models Pi listed last, if it has in this run.
    models: Option<Vec<ModelOption>>,
    /// Context windows by model, from Pi's model descriptions.
    windows: HashMap<String, u64>,
    turns: u32,
    turn: Option<TurnId>,
    /// The turns of the agent run going on, oldest first: the prompt's
    /// and those of the prompts steering it.
    chain: Vec<TurnId>,
    /// Prompts Pi hasn't answered yet, by their turns.
    unanswered: Vec<TurnId>,
    /// Turns of prompts that were to steer a run which settled before Pi
    /// answered them: each still runs as its own turn, ends as Pi
    /// declines it, or steers the next run.
    held: Vec<TurnId>,
    /// Pi is running the agent: between `agent_start` and
    /// `agent_settled`.
    running: bool,
    /// chasm asked Pi to abort the run going on, so a tool failing now
    /// failed for that.
    aborting: bool,
    /// chasm's commands awaiting Pi's response, by ID.
    calls: HashMap<String, Call>,
    /// Usage of the model calls since the chain's first turn started.
    usage: UsageSnapshot,
    /// What the run's latest model call failed with, if it did.
    failure: Option<String>,
    /// The failed attempt, in case Pi ends the retry without a final error.
    retry_failure: Option<String>,
    /// The text and thinking blocks of the assistant message streaming,
    /// in the order they started. Pi may stream several at once.
    texts: Vec<Text>,
    /// The blocks of the assistant message streaming that are done, as
    /// `(reasoning, index)`: what Pi says of one later changes nothing.
    done_blocks: Vec<(bool, Option<u64>)>,
    tools: HashMap<String, Tool>,
    /// The `subagent` extension's calls, by their tool call ID.
    subagents: HashMap<String, SubagentCall>,
    /// Extensions' dialogs awaiting an answer: their ID, the request chasm
    /// opened for each, and when Pi gives up on it, if it does.
    asks: Vec<(String, RequestId, Option<i64>, bool)>,
    /// Slash commands chasm wrote that Pi hasn't answered yet. What Pi
    /// shows while one runs is that command's output.
    commands: Vec<Command>,
}

/// A slash command Pi is running for a prompt.
struct Command {
    turn: TurnId,
    /// The command as typed, `/name`.
    name: String,
    /// Pi showed something while it ran: a notice or a dialog.
    shown: bool,
    /// The dialogs Pi opened while it ran. Pi has closed them by the
    /// time it answers the command.
    asks: Vec<String>,
}

enum Call {
    State,
    Models,
    Commands,
    Prompt { turn: TurnId },
    SetModel { model: String },
    SetThinking { level: String },
    Other,
}

/// Assistant text or thinking being streamed: one content block of a
/// message. Its item opens with its first text.
struct Text {
    id: Option<ItemId>,
    reasoning: bool,
    /// Its block's index in the message.
    index: Option<u64>,
    text: String,
    at_ms: i64,
    turn: Option<TurnId>,
}

struct Tool {
    done: bool,
    /// Fingerprint of the cumulative provider output before truncation.
    output_hash: Option<u64>,
    /// What it has printed so far, while it runs.
    live: LiveTail,
}

/// A `subagent` extension call: one or more child Pi processes, whose
/// results the extension keeps wholly in its `details.results`.
struct SubagentCall {
    specs: Vec<SubagentSpec>,
    runs: Vec<Option<SubagentRun>>,
    single: bool,
    done: bool,
}

struct SubagentSpec {
    agent: String,
    task: String,
}

struct SubagentRun {
    item: ItemId,
    task: TaskState,
    messages: usize,
    output: String,
    error: Option<String>,
    stderr: Option<String>,
    exit_code: Option<i64>,
    stats: SubagentStats,
    result_sent: bool,
}

impl RunMapper for PiMapper {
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
                    // What chasm wrote is always a command; anything else
                    // never reached Pi as one.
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
        out.push(CanonicalEvent::RunEnded { outcome });
        out
    }
}

impl PiMapper {
    pub fn new(run: RunSeq) -> Self {
        Self {
            run: RunTracker::new(run),
            model: None,
            effort: None,
            models: None,
            windows: HashMap::new(),
            turns: 0,
            turn: None,
            chain: Vec::new(),
            unanswered: Vec::new(),
            held: Vec::new(),
            running: false,
            aborting: false,
            calls: HashMap::new(),
            usage: UsageSnapshot::default(),
            failure: None,
            retry_failure: None,
            texts: Vec::new(),
            done_blocks: Vec::new(),
            tools: HashMap::new(),
            subagents: HashMap::new(),
            asks: Vec::new(),
            commands: Vec::new(),
        }
    }

    /// A line of Pi's stdout.
    fn out(&mut self, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let text = at.payload();
        if text.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        self.run.ensure(None, out);
        self.expire_asks(at.at_ms(), out);
        let known = match serde_json::from_slice::<Value>(text) {
            Ok(msg) if msg["type"] == "response" => self.response(&msg, out),
            Ok(msg) if msg["type"].is_string() => self.event(&msg, at, out),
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

    /// A command chasm wrote to Pi.
    fn written(&mut self, msg: &Value, at_ms: i64, out: &mut Vec<CanonicalEvent>) {
        let id = msg["id"].as_str().unwrap_or_default().to_owned();
        let call = match msg["type"].as_str().unwrap_or_default() {
            "get_state" => Call::State,
            "get_available_models" => Call::Models,
            "get_commands" => Call::Commands,
            "prompt" => self.prompt(&id, msg, at_ms, out),
            "set_model" => Call::SetModel {
                model: format!(
                    "{}/{}",
                    msg["provider"].as_str().unwrap_or_default(),
                    msg["modelId"].as_str().unwrap_or_default()
                ),
            },
            "set_thinking_level" => Call::SetThinking {
                level: msg["level"].as_str().unwrap_or_default().to_owned(),
            },
            "abort" => {
                self.aborting = self.running || self.turn.is_some();
                Call::Other
            }
            "extension_ui_response" => {
                // chasmd cancels a dialog it refuses and one the user
                // denies alike; only a request chasm can't show is known
                // to have been refused.
                let ask = self.asks.iter().find(|(a, ..)| *a == id);
                let unsupported = ask.is_some_and(|(.., unsupported)| *unsupported);
                // The option picked, a confirmation's by the name chasm
                // offered it under, or what the user typed.
                let method = ask.and_then(|(_, req, ..)| req.provider.split_once(':'));
                let picked = match method {
                    Some(("confirm", _)) => msg["confirmed"]
                        .as_bool()
                        .map(|yes| if yes { CONFIRM_YES } else { CONFIRM_NO }),
                    Some(("select" | "input" | "editor", _)) => msg["value"].as_str(),
                    _ => None,
                }
                .filter(|picked| !picked.is_empty());
                let how = if msg["cancelled"] == true && unsupported {
                    Resolution::Refused {}
                } else if msg["cancelled"] == true {
                    Resolution::Denied {
                        action: None,
                        message: None,
                        sent_back: false,
                    }
                } else {
                    Resolution::Answered {
                        action: None,
                        answers: picked.map(str::to_owned).into_iter().collect(),
                    }
                };
                self.resolve(&id, how, out);
                return;
            }
            _ => Call::Other,
        };
        if !id.is_empty() {
            self.calls.insert(id, call);
        }
    }

    /// A prompt chasm wrote: its turn starts, or, with a turn running, it
    /// steers that turn and the turn continues as the prompt's.
    fn prompt(&mut self, id: &str, msg: &Value, at_ms: i64, out: &mut Vec<CanonicalEvent>) -> Call {
        // A steer waits for the model call streaming, which goes on.
        let action = wire::prompt_action(msg);
        let steer = self.turn.is_some();
        let cause = if steer {
            TurnCause::Steer { action }
        } else {
            TurnCause::Prompt {
                action,
                message: Some(id.to_owned()),
            }
        };
        let turn = self.start_turn(cause, out);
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
                    text: msg["message"].as_str().unwrap_or_default().to_owned(),
                    action,
                    source: None,
                    steers: None,
                },
            },
        });
        self.unanswered.push(turn);
        let text = msg["message"].as_str().unwrap_or_default().trim_start();
        if let Some(name) = text
            .split_whitespace()
            .next()
            .filter(|_| text.starts_with('/'))
        {
            self.commands.push(Command {
                turn,
                name: name.to_owned(),
                shown: false,
                asks: Vec::new(),
            });
        }
        Call::Prompt { turn }
    }

    /// Pi's response to one of chasm's commands. Returns `false` for one
    /// chasm didn't send.
    fn response(&mut self, msg: &Value, out: &mut Vec<CanonicalEvent>) -> bool {
        let Some(call) = msg["id"].as_str().and_then(|id| self.calls.remove(id)) else {
            return false;
        };
        let ok = msg["success"] == true;
        let error = || {
            msg["error"]
                .as_str()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or("Pi refused the command")
                .to_owned()
        };
        let data = &msg["data"];
        if let Call::Prompt { turn } = call {
            self.command_answered(turn, ok && data["disposition"] == "handled", out);
        }
        match call {
            Call::State if ok => self.state(data, out),
            Call::State => self.fail(error(), out),
            Call::Models if ok => self.list_models(&data["models"], out),
            Call::Models => self.notice(format!("Pi can't list its models: {}", error()), out),
            Call::Commands if ok => commands(&data["commands"], out),
            Call::Commands => {
                self.notice(format!("Pi can't list its commands: {}", error()), out);
            }
            Call::Prompt { turn } if self.held.contains(&turn) => {
                self.unanswered.retain(|t| *t != turn);
                self.held.retain(|t| *t != turn);
                match data["disposition"].as_str() {
                    _ if !ok => out.push(CanonicalEvent::TurnEnded {
                        turn,
                        outcome: TurnOutcome::Error { message: error() },
                    }),
                    Some("handled") => {
                        out.push(CanonicalEvent::AnsweredLocally { turn });
                        out.push(CanonicalEvent::TurnEnded {
                            turn,
                            outcome: TurnOutcome::Completed {},
                        });
                    }
                    // Its own run, or the next one it steers.
                    _ if self.turn.is_none() => {
                        self.turn = Some(turn);
                        self.chain = vec![turn];
                        self.usage = UsageSnapshot::default();
                        self.failure = None;
                    }
                    _ => self.chain.push(turn),
                }
            }
            Call::Prompt { turn } if ok => {
                self.unanswered.retain(|t| *t != turn);
                // An extension's command took the prompt: no agent run
                // follows.
                if data["disposition"] == "handled" && !self.running && self.turn == Some(turn) {
                    out.push(CanonicalEvent::AnsweredLocally { turn });
                    self.end_turn(TurnOutcome::Completed {}, out);
                }
            }
            Call::Prompt { turn } => {
                self.unanswered.retain(|t| *t != turn);
                if self.chain.first() != Some(&turn) && self.chain.contains(&turn) {
                    // A steer Pi refused: the run goes on as the turn it
                    // steered.
                    self.chain.retain(|t| *t != turn);
                    self.turn = self.chain.last().copied();
                    out.push(CanonicalEvent::TurnEnded {
                        turn,
                        outcome: TurnOutcome::Error { message: error() },
                    });
                } else if !self.running && self.turn == Some(turn) {
                    self.end_turn(TurnOutcome::Error { message: error() }, out);
                } else {
                    self.notice(error(), out);
                }
            }
            Call::SetModel { .. } if ok => {
                self.report_model(data, true, out);
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            Call::SetModel { model } => {
                let message = format!("Pi can't switch to {model}: {}", error());
                self.notice(message, out);
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            Call::SetThinking { level } => {
                if !ok {
                    let message = format!("Pi can't think at {level}: {}", error());
                    self.notice(message, out);
                }
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            Call::Other => {}
        }
        true
    }

    /// The session's state, which readies the run.
    fn state(&mut self, data: &Value, out: &mut Vec<CanonicalEvent>) {
        let Some(session) = data["sessionId"].as_str().filter(|s| !s.is_empty()) else {
            return self.fail("Pi opened a session without naming it".to_owned(), out);
        };
        self.run.ensure(Some(session), out);
        out.push(CanonicalEvent::Handshake {
            stage: Handshake::Ready {
                session: session.to_owned(),
            },
        });
        if data["model"].is_object() {
            self.report_model(&data["model"], false, out);
        }
        if let Some(level) = data["thinkingLevel"].as_str() {
            self.set_effort(level, out);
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

    /// One of Pi's events. Returns `false` for one it doesn't know, which
    /// the caller keeps raw.
    fn event(&mut self, msg: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) -> bool {
        match msg["type"].as_str().unwrap_or_default() {
            "agent_start" => {
                self.running = true;
                self.ensure_turn(out);
            }
            "agent_settled" => {
                self.running = false;
                // Pi's word on whether the run was aborted stands: an abort
                // that reached it after the run finished changed nothing.
                let aborted = msg["aborted"] == true;
                self.aborting = false;
                // A steer Pi hasn't answered missed the run: Pi takes it
                // after.
                let first = self.chain.first().copied();
                let missed: Vec<TurnId> = self
                    .chain
                    .iter()
                    .copied()
                    .filter(|t| Some(*t) != first && self.unanswered.contains(t))
                    .collect();
                self.chain.retain(|t| !missed.contains(t));
                self.held.extend(missed);
                if self.turn.is_some() {
                    let outcome = match self.failure.take() {
                        _ if aborted => TurnOutcome::Interrupted {},
                        Some(message) => TurnOutcome::Error { message },
                        None => TurnOutcome::Completed {},
                    };
                    self.end_turn(outcome, out);
                }
            }
            "message_start" if msg["message"]["role"] == "assistant" => {
                self.done_blocks.clear();
            }
            "message_update" => self.update(&msg["assistantMessageEvent"], at, out),
            "message_end" if msg["message"]["role"] == "assistant" => {
                self.assistant_end(&msg["message"], at, out);
            }
            "tool_execution_start" => self.tool_start(msg, at, out),
            "tool_execution_update" => self.tool_update(msg, at, out),
            "tool_execution_end" => self.tool_end(msg, at, out),
            "extension_ui_request" => return self.ui_request(msg, at, out),
            "thinking_level_changed" => {
                if let Some(level) = msg["level"].as_str() {
                    self.set_effort(level, out);
                }
            }
            "auto_retry_start" => {
                self.retry_failure = self.failure.take();
                out.push(CanonicalEvent::ProviderRetry {
                    retry: Some(chasm_model::ProviderRetry::new(
                        msg["attempt"].as_u64(),
                        msg["maxAttempts"].as_u64(),
                        msg["delayMs"].as_f64(),
                        msg["errorMessage"].as_str().map(str::to_owned),
                    )),
                });
            }
            "auto_retry_end" => {
                out.push(CanonicalEvent::ProviderRetry { retry: None });
                // A successful retry can still hit the output limit.
                let previous = self.retry_failure.take();
                if msg["success"] == false {
                    self.failure = msg["finalError"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .or(self.failure.take())
                        .or(previous)
                        .or_else(|| Some("the model call failed".into()));
                }
            }
            "compaction_start" => out.push(CanonicalEvent::Compacting {}),
            // An aborted compaction is left to the turn the abort ends,
            // which marks it interrupted.
            "compaction_end" if msg["aborted"] == true => {}
            "compaction_end" => {
                let result = &msg["result"];
                out.push(match result.is_object() {
                    true => CanonicalEvent::Compacted {
                        pre_tokens: result["tokensBefore"].as_u64(),
                        post_tokens: result["estimatedTokensAfter"].as_u64(),
                    },
                    false => CanonicalEvent::CompactFailed {
                        message: msg["errorMessage"]
                            .as_str()
                            .filter(|m| !m.trim().is_empty())
                            .map(str::to_owned),
                    },
                });
            }
            "extension_error" => {
                let extension = msg["extensionPath"].as_str().unwrap_or("an extension");
                let error = msg["error"].as_str().unwrap_or("failed");
                self.notice(format!("Pi extension {extension}: {error}"), out);
            }
            // The agent run's inner turns and its messages' echoes: chasm
            // decodes what they hold from the events above. The session's
            // name is what Pi's session file keeps.
            "turn_start"
            | "turn_end"
            | "message_start"
            | "message_end"
            | "agent_end"
            | "queue_update"
            | "entry_appended"
            | "session_info_changed"
            | "summarization_retry_scheduled"
            | "summarization_retry_attempt_start"
            | "summarization_retry_finished" => {}
            _ => return false,
        }
        true
    }

    /// A streamed part of an assistant message.
    fn update(&mut self, ev: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let kind = ev["type"].as_str().unwrap_or_default();
        let (reasoning, step) = match kind.split_once('_') {
            Some(("text", step)) => (false, step),
            Some(("thinking", step)) => (true, step),
            // Tool calls show once they run.
            _ => return,
        };
        let index = ev["contentIndex"].as_u64();
        if self.done_blocks.contains(&(reasoning, index)) {
            return;
        }
        let ix = match self
            .texts
            .iter()
            .position(|t| t.reasoning == reasoning && t.index == index)
        {
            Some(ix) => ix,
            None => {
                self.ensure_turn(out);
                self.texts.push(Text {
                    id: None,
                    reasoning,
                    index,
                    text: String::new(),
                    at_ms: at.at_ms(),
                    turn: self.turn,
                });
                self.texts.len() - 1
            }
        };
        match step {
            "delta" => {
                let delta = ev["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return;
                }
                let id = self.open_text(ix, at, out);
                self.texts[ix].text.push_str(delta);
                out.push(CanonicalEvent::ItemDelta {
                    id,
                    delta: Delta::Text {
                        text: delta.to_owned(),
                    },
                });
            }
            "end" => {
                if let Some(content) = ev["content"].as_str().filter(|c| !c.is_empty()) {
                    self.open_text(ix, at, out);
                    self.texts[ix].text = content.to_owned();
                }
                self.done_blocks.push((reasoning, index));
                let text = self.texts.remove(ix);
                complete_text(text, ItemStatus::Complete, out);
            }
            _ => {}
        }
    }

    /// The item of streaming block `ix`, opened at `at` if it has none
    /// yet.
    fn open_text(
        &mut self,
        ix: usize,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> ItemId {
        let pos = at.position(self.run.seq);
        let open = &mut self.texts[ix];
        if let Some(id) = &open.id {
            return id.clone();
        }
        let (kind, at_kind) = if open.reasoning {
            (ItemKind::Reasoning {}, AtKind::Reasoning)
        } else {
            (ItemKind::AssistantText {}, AtKind::Text)
        };
        let id = ItemId::at(at_kind, &pos);
        out.push(CanonicalEvent::ItemStarted {
            id: id.clone(),
            kind,
            scope: ScopeId::Main {},
            parent: None,
        });
        open.id = Some(id.clone());
        open.at_ms = at.at_ms();
        id
    }

    /// Completes the blocks being streamed.
    fn flush_text(&mut self, status: ItemStatus, out: &mut Vec<CanonicalEvent>) {
        for text in std::mem::take(&mut self.texts) {
            self.done_blocks.push((text.reasoning, text.index));
            complete_text(text, status, out);
        }
    }

    /// An assistant message ended: one model call, with its usage, and
    /// how it stopped.
    fn assistant_end(
        &mut self,
        message: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let stop = message["stopReason"].as_str().unwrap_or_default();
        for ix in 0..self.texts.len() {
            let text = &self.texts[ix];
            let Some(index) = text.index else { continue };
            let key = if text.reasoning { "thinking" } else { "text" };
            if let Some(final_text) = message["content"][index as usize][key]
                .as_str()
                .filter(|t| !t.is_empty())
            {
                self.open_text(ix, at, out);
                self.texts[ix].text = final_text.to_owned();
            }
        }
        let status = match stop {
            "aborted" => ItemStatus::Interrupted,
            _ => ItemStatus::Complete,
        };
        self.flush_text(status, out);
        if let (Some(provider), Some(model)) =
            (message["provider"].as_str(), message["model"].as_str())
        {
            let key = format!("{provider}/{model}");
            if self.model.as_deref() != Some(key.as_str()) {
                self.model = Some(key.clone());
                out.push(CanonicalEvent::Context {
                    model: Some(key.clone()),
                    tokens: None,
                    window: self.windows.get(&key).copied(),
                });
            }
        }
        self.add_usage(&message["usage"], out);
        self.failure = match stop {
            "error" => Some(
                message["errorMessage"]
                    .as_str()
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or("the model call failed")
                    .to_owned(),
            ),
            "length" => Some("the model reached its output limit".to_owned()),
            _ => None,
        };
    }

    /// Adds a model call's usage to its turn's, and reports how full the
    /// context is after it.
    fn add_usage(&mut self, usage: &Value, out: &mut Vec<CanonicalEvent>) {
        if !usage.is_object() {
            return;
        }
        let n = |key: &str| usage[key].as_u64().unwrap_or(0);
        let total = n("totalTokens");
        if total == 0 {
            return;
        }
        let window = self
            .model
            .as_ref()
            .and_then(|m| self.windows.get(m))
            .copied();
        let u = &mut self.usage;
        u.input_tokens += n("input");
        u.output_tokens += n("output");
        u.cache_read_tokens += n("cacheRead");
        u.cache_creation_tokens += n("cacheWrite");
        u.context_window = window;
        if let Some(cost) = usage["cost"]["total"].as_f64() {
            u.cost_usd = Some(u.cost_usd.unwrap_or(0.0) + cost);
        }
        out.push(CanonicalEvent::Usage {
            usage: self.usage.clone(),
        });
        out.push(CanonicalEvent::Context {
            model: None,
            tokens: Some(total),
            window,
        });
    }

    /// The `subagent` extension's tool call starts: one native subagent per
    /// result it will report, a single one immediately and a parallel or
    /// chain run as its results appear.
    fn subagent_start(&mut self, msg: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let Some(call_id) = msg["toolCallId"].as_str() else {
            return;
        };
        let Some((specs, single)) = subagent_specs(&msg["args"]) else {
            return;
        };
        self.flush_text(ItemStatus::Complete, out);
        self.ensure_turn(out);
        let runs = (0..specs.len()).map(|_| None).collect();
        let mut call = SubagentCall {
            specs,
            runs,
            single,
            done: false,
        };
        if single {
            self.subagent_open(call_id, &mut call, 0, None, at, out);
        }
        self.subagents.insert(call_id.to_owned(), call);
    }

    /// A `subagent` call's progress: each result's status, model, usage
    /// and the child messages it has accumulated.
    fn subagent_update(
        &mut self,
        call_id: &str,
        msg: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let Some(mut call) = self.subagents.remove(call_id) else {
            return;
        };
        if call.done {
            self.subagents.insert(call_id.to_owned(), call);
            return;
        }
        let details = &msg["partialResult"]["details"];
        if details["results"].is_array() {
            self.subagent_results(call_id, &mut call, details, at, out);
        }
        self.subagents.insert(call_id.to_owned(), call);
    }

    /// A `subagent` call ends, with its extension result and details.
    fn subagent_end(
        &mut self,
        call_id: &str,
        msg: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if !self.subagents.contains_key(call_id) {
            self.subagent_start(msg, at, out);
            if !self.subagents.contains_key(call_id) {
                return;
            }
        }
        let Some(mut call) = self.subagents.remove(call_id) else {
            return;
        };
        if call.done {
            return;
        }
        let details = &msg["result"]["details"];
        if details["results"].is_array() {
            self.subagent_results(call_id, &mut call, details, at, out);
        }
        let fallback = if self.aborting {
            TaskStatus::Stopped
        } else if msg["isError"] == true {
            TaskStatus::Failed
        } else {
            TaskStatus::Completed
        };
        let overall = content_text_or_string(&msg["result"]["content"]);
        for ix in 0..call.specs.len() {
            if call.runs[ix].is_none() {
                self.subagent_open(call_id, &mut call, ix, Some(fallback), at, out);
            }
            let (status, mut text) = {
                let Some(run) = call.runs[ix].as_ref() else {
                    continue;
                };
                if run.result_sent {
                    continue;
                }
                let status = if run.task.status == TaskStatus::Running {
                    fallback
                } else {
                    run.task.status
                };
                let text =
                    subagent_output(&run.output, run.error.as_deref(), run.stderr.as_deref());
                (status, text)
            };
            if text.trim().is_empty() && call.specs.len() == 1 {
                text = overall.clone();
            }
            if let Some(run) = call.runs[ix].as_mut() {
                self.finish_subagent(run, status, &text, at, out);
            }
        }
    }

    fn subagent_results(
        &mut self,
        call_id: &str,
        call: &mut SubagentCall,
        details: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let results = details["results"].as_array().cloned().unwrap_or_default();
        for (ix, result) in results.iter().enumerate() {
            if ix >= call.specs.len() {
                break;
            }
            let status = subagent_status(result["status"].as_str());
            if call.runs[ix].is_none() {
                if result["status"] == "pending" {
                    continue;
                }
                self.subagent_open(call_id, call, ix, Some(status), at, out);
            }
            let Some(run) = call.runs[ix].as_mut() else {
                continue;
            };
            if run.result_sent {
                continue;
            }
            if let Some(model) = result["model"].as_str().filter(|m| !m.trim().is_empty())
                && run.task.model.as_deref() != Some(model)
            {
                run.task.model = Some(model.to_owned());
                out.push(CanonicalEvent::SubagentInfo {
                    id: run.item.clone(),
                    agent: AgentInfo {
                        model: Some(model.to_owned()),
                        ..AgentInfo::default()
                    },
                });
                out.push(CanonicalEvent::TaskUpdated {
                    task: run.task.clone(),
                });
            }
            self.subagent_messages(run, result, at, out);
            run.stats = subagent_stats(result);
            run.exit_code = result["exitCode"].as_i64();
            let (steps, tokens) = (run.stats.steps, run.stats.tokens);
            if status == TaskStatus::Running && (steps.is_some() || tokens.is_some()) {
                out.push(CanonicalEvent::TaskProgress {
                    task: run.task.id.clone(),
                    progress: TaskProgress {
                        steps,
                        tokens,
                        ..TaskProgress::default()
                    },
                });
            }
            if status != TaskStatus::Running {
                run.task.status = status;
                let text = run.output.clone();
                self.finish_subagent(run, status, &text, at, out);
            }
        }
    }

    /// Creates native subagent `ix` of `call`, its task running or `status`.
    fn subagent_open(
        &mut self,
        call_id: &str,
        call: &mut SubagentCall,
        ix: usize,
        status: Option<TaskStatus>,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let Some(spec) = call.specs.get(ix) else {
            return;
        };
        let task_id = if call.single {
            call_id.to_owned()
        } else {
            format!("{call_id}:{ix}")
        };
        let item = ItemId::tool(self.run.seq, &task_id);
        let title = subagent_title(&spec.task);
        let agent = AgentInfo {
            agent_type: Some(spec.agent.clone()),
            ..AgentInfo::default()
        };
        let body = ItemBody::Subagent {
            task: Some(TaskId(task_id.clone())),
            description: title.clone(),
            prompt: spec.task.clone(),
            result: None,
            ended_ms: None,
            agent,
        };
        out.push(CanonicalEvent::ItemStarted {
            id: item.clone(),
            kind: ItemKind::Subagent {},
            scope: ScopeId::Main {},
            parent: None,
        });
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id: item.clone(),
                scope: ScopeId::Main {},
                parent: None,
                turn: self.turn,
                status: ItemStatus::Complete,
                at_ms: at.at_ms(),
                body,
            },
        });
        let status = status.unwrap_or(TaskStatus::Running);
        let task = TaskState {
            id: TaskId(task_id),
            kind: TaskKind::Subagent,
            description: title,
            status,
            item: Some(item.clone()),
            started_ms: Some(at.at_ms()),
            backgrounded: false,
            parent: None,
            model: None,
            agent_type: Some(spec.agent.clone()),
            progress: TaskProgress::default(),
            tape: Default::default(),
        };
        out.push(CanonicalEvent::TaskUpdated {
            task: task.clone(),
        });
        call.runs[ix] = Some(SubagentRun {
            item,
            task,
            messages: 0,
            output: String::new(),
            error: None,
            stderr: None,
            exit_code: None,
            stats: SubagentStats::default(),
            result_sent: false,
        });
    }

    /// Emits the child messages of `result` not seen before into the
    /// subagent's own scope.
    fn subagent_messages(
        &mut self,
        run: &mut SubagentRun,
        result: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let messages = result["messages"].as_array().cloned().unwrap_or_default();
        if let Some(error) = result["errorMessage"].as_str()
            && !error.trim().is_empty()
        {
            run.error = Some(error.to_owned());
        }
        if let Some(stderr) = result["stderr"].as_str()
            && !stderr.trim().is_empty()
        {
            run.stderr = Some(stderr.to_owned());
        }
        run.exit_code = result["exitCode"].as_i64();
        let scope = ScopeId::Agent {
            task: run.task.id.clone(),
        };
        let parent = Some(run.item.clone());
        let task = run.task.id.0.clone();
        for mi in run.messages..messages.len() {
            let message = &messages[mi];
            let key = format!("{task}:{mi}");
            match message["role"].as_str().unwrap_or_default() {
                "user" => {
                    let text = content_text_or_string(&message["content"]);
                    if text.trim().is_empty() {
                        continue;
                    }
                    out.push(CanonicalEvent::ItemCompleted {
                        item: Item {
                            id: ItemId::message_block(self.run.seq, &key, 0),
                            scope: scope.clone(),
                            parent: parent.clone(),
                            turn: self.turn,
                            status: ItemStatus::Complete,
                            at_ms: at.at_ms(),
                            body: ItemBody::UserMessage {
                                attachments: Vec::new(),
                                text,
                                action: None,
                                source: None,
                                steers: None,
                            },
                        },
                    });
                }
                "assistant" => {
                    let content = message["content"].as_array().cloned().unwrap_or_default();
                    for (bi, block) in content.iter().enumerate() {
                        let block_id = ItemId::message_block(
                            self.run.seq,
                            &key,
                            u32::try_from(bi).unwrap_or(u32::MAX),
                        );
                        match block["type"].as_str().unwrap_or_default() {
                            "text" => {
                                let text = block["text"].as_str().unwrap_or_default();
                                if text.trim().is_empty() {
                                    continue;
                                }
                                out.push(CanonicalEvent::ItemCompleted {
                                    item: Item {
                                        id: block_id,
                                        scope: scope.clone(),
                                        parent: parent.clone(),
                                        turn: self.turn,
                                        status: ItemStatus::Complete,
                                        at_ms: at.at_ms(),
                                        body: ItemBody::AssistantText {
                                            text: text.to_owned(),
                                            resume_at: None,
                                        },
                                    },
                                });
                            }
                            "thinking" => {
                                let text = block["thinking"]
                                    .as_str()
                                    .or_else(|| block["text"].as_str())
                                    .unwrap_or_default();
                                if text.trim().is_empty() {
                                    continue;
                                }
                                out.push(CanonicalEvent::ItemCompleted {
                                    item: Item {
                                        id: block_id,
                                        scope: scope.clone(),
                                        parent: parent.clone(),
                                        turn: self.turn,
                                        status: ItemStatus::Complete,
                                        at_ms: at.at_ms(),
                                        body: ItemBody::Reasoning {
                                            text: text.to_owned(),
                                        },
                                    },
                                });
                            }
                            "toolCall" => {
                                let name = block["name"].as_str().unwrap_or("tool");
                                let call = block["id"]
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("block-{bi}"));
                                let input = normalise_input(name, &block["arguments"]);
                                out.push(CanonicalEvent::ItemCompleted {
                                    item: Item {
                                        id: ItemId::tool(
                                            self.run.seq,
                                            &format!("{task}:{call}"),
                                        ),
                                        scope: scope.clone(),
                                        parent: parent.clone(),
                                        turn: self.turn,
                                        status: ItemStatus::Complete,
                                        at_ms: at.at_ms(),
                                        body: ItemBody::ToolCall {
                                            tool: tool_kind(name),
                                            name: name.to_owned(),
                                            input,
                                            result: None,
                                            ended_ms: None,
                                            live_tail: None,
                                        },
                                    },
                                });
                            }
                            _ => {}
                        }
                    }
                }
                "toolResult" => {
                    let call = message["toolCallId"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("message-{mi}"));
                    let text = content_text_or_string(&message["content"]);
                    let (preview, _) = preview(&text);
                    out.push(CanonicalEvent::ItemResult {
                        id: ItemId::tool(self.run.seq, &format!("{task}:{call}")),
                        result: ToolResult {
                            outcome: if message["isError"] == true {
                                ToolOutcome::Error
                            } else {
                                ToolOutcome::Success
                            },
                            preview: preview.to_owned(),
                            full: None,
                            patch: Vec::new(),
                            exit_code: None,
                        },
                    });
                }
                _ => {}
            }
        }
        run.messages = messages.len();
        run.output = final_assistant_text(&messages);
    }

    /// Emits the launch item's result and stats when `run` ends.
    fn finish_subagent(
        &mut self,
        run: &mut SubagentRun,
        status: TaskStatus,
        text: &str,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let _ = at;
        if run.result_sent {
            return;
        }
        run.result_sent = true;
        run.task.status = status;
        out.push(CanonicalEvent::TaskUpdated {
            task: run.task.clone(),
        });
        if !run.stats.is_empty() {
            out.push(CanonicalEvent::SubagentReported {
                task: run.task.id.clone(),
                text: None,
                stats: run.stats.clone(),
            });
        }
        let outcome = match status {
            TaskStatus::Failed => ToolOutcome::Error,
            TaskStatus::Stopped => ToolOutcome::Interrupted,
            TaskStatus::Completed | TaskStatus::Running => ToolOutcome::Success,
        };
        let (preview, _) = preview(text);
        out.push(CanonicalEvent::ItemResult {
            id: run.item.clone(),
            result: ToolResult {
                outcome,
                preview: preview.to_owned(),
                full: None,
                patch: Vec::new(),
                exit_code: run
                    .exit_code
                    .and_then(|c| i32::try_from(c).ok()),
            },
        });
    }

    /// A tool call starts running.
    fn tool_start(&mut self, msg: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let Some(call_id) = msg["toolCallId"].as_str() else {
            return;
        };
        if self.tools.contains_key(call_id) || self.subagents.contains_key(call_id) {
            return;
        }
        let name = msg["toolName"].as_str().unwrap_or("tool");
        if is_subagent(name) && subagent_specs(&msg["args"]).is_some() {
            self.subagent_start(msg, at, out);
            return;
        }
        self.flush_text(ItemStatus::Complete, out);
        self.ensure_turn(out);
        let body = ItemBody::ToolCall {
            tool: tool_kind(name),
            name: name.to_owned(),
            input: normalise_input(name, &msg["args"]),
            result: None,
            ended_ms: None,
            live_tail: None,
        };
        let id = ItemId::tool(self.run.seq, call_id);
        out.push(CanonicalEvent::ItemStarted {
            id: id.clone(),
            kind: body.kind(),
            scope: ScopeId::Main {},
            parent: None,
        });
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id,
                scope: ScopeId::Main {},
                parent: None,
                turn: self.turn,
                status: ItemStatus::Complete,
                at_ms: at.at_ms(),
                body,
            },
        });
        self.tools.insert(
            call_id.to_owned(),
            Tool {
                done: false,
                output_hash: None,
                live: LiveTail::default(),
            },
        );
    }

    /// A running tool call's output so far.
    fn tool_update(&mut self, msg: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let Some(call_id) = msg["toolCallId"].as_str() else {
            return;
        };
        if self.subagents.contains_key(call_id) {
            self.subagent_update(call_id, msg, at, out);
            return;
        }
        let Some(tool) = self.tools.get_mut(call_id).filter(|t| !t.done) else {
            return;
        };
        let output = content_text(&msg["partialResult"]["content"]);
        let mut hasher = DefaultHasher::new();
        output.hash(&mut hasher);
        let hash = hasher.finish();
        let previous = tool.output_hash.replace(hash);
        let changed = previous != Some(hash) && (previous.is_some() || !output.is_empty());
        tool.live.set(&output);
        if let Some(tail) = tool.live.report(at.at_ms()) {
            out.push(CanonicalEvent::ToolProgress {
                id: ItemId::tool(self.run.seq, call_id),
                tail,
            });
        } else if changed {
            out.push(CanonicalEvent::WorkObserved {});
        }
    }

    /// A tool call ended, with its result.
    fn tool_end(&mut self, msg: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let Some(call_id) = msg["toolCallId"].as_str() else {
            return;
        };
        if self.subagents.contains_key(call_id)
            || msg["toolName"].as_str().is_some_and(is_subagent)
        {
            self.subagent_end(call_id, msg, at, out);
            return;
        }
        if !self.tools.contains_key(call_id) {
            self.tool_start(msg, at, out);
        }
        let tool = self.tools.get_mut(call_id).expect("started above");
        if tool.done {
            return;
        }
        tool.done = true;
        let outcome = match msg["isError"] == true {
            true if self.aborting => ToolOutcome::Interrupted,
            true => ToolOutcome::Error,
            false => ToolOutcome::Success,
        };
        let output = content_text(&msg["result"]["content"]);
        // A failed command without a structured exit code says it last.
        let exit_code = msg["result"]["structuredContent"]["exit_code"]
            .as_i64()
            .and_then(|c| i32::try_from(c).ok())
            .or_else(|| match outcome {
                ToolOutcome::Error => exit_code(&output),
                _ => None,
            });
        let printed = tool.live.take();
        let (preview, cut) = match outcome {
            // What it printed before it was cut short.
            ToolOutcome::Interrupted if output.is_empty() => (printed.as_str(), false),
            _ => preview(&output),
        };
        out.push(CanonicalEvent::ItemResult {
            id: ItemId::tool(self.run.seq, call_id),
            result: ToolResult {
                outcome,
                preview: preview.to_owned(),
                full: cut.then(|| at.position(self.run.seq)),
                patch: Vec::new(),
                exit_code,
            },
        });
    }

    /// An extension's request of the user. Returns `false` for one chasm
    /// doesn't know.
    fn ui_request(
        &mut self,
        msg: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let Some(id) = msg["id"].as_str() else {
            return false;
        };
        let method = msg["method"].as_str().unwrap_or_default();
        let text = |key: &str| msg[key].as_str().unwrap_or_default().to_owned();
        let question = |options: Vec<QuestionOption>, question: String| Request::Question {
            questions: vec![Question {
                id: None,
                question,
                header: None,
                options,
                multi_select: false,
            }],
        };
        let unsupported = !matches!(method, "select" | "confirm" | "input" | "editor");
        let req = match method {
            "select" => {
                let options = msg["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|label| QuestionOption {
                        label: label.to_owned(),
                        description: None,
                    })
                    .collect();
                question(options, text("title"))
            }
            "confirm" => {
                let (title, message) = (text("title"), text("message"));
                let asked = if message.trim().is_empty() {
                    title
                } else {
                    format!("{title}\n\n{message}")
                };
                let option = |label: &str| QuestionOption {
                    label: label.to_owned(),
                    description: None,
                };
                question(vec![option(CONFIRM_YES), option(CONFIRM_NO)], asked)
            }
            "input" | "editor" => question(Vec::new(), text("title")),
            // Outside a command, Pi's info notices are extensions' status
            // chatter. A command's info notices are its output, as `/mcp`
            // reports the MCP servers' state.
            "notify" => {
                let message = text("message");
                match msg["notifyType"].as_str() {
                    _ if message.trim().is_empty() => {}
                    Some("error" | "warning") => self.notice(message, out),
                    _ if !self.commands.is_empty() => self.output(&message, at, out),
                    _ => {}
                }
                return true;
            }
            // What Pi's own terminal UI shows around the editor, which
            // chasm has no place for.
            "setStatus" | "setWidget" | "setTitle" | "set_editor_text" => return true,
            _ => Request::Unsupported {
                subtype: method.to_owned(),
                raw: raw_json(at.bytes()),
            },
        };
        self.flush_text(ItemStatus::Complete, out);
        let req_id = RequestId {
            run: self.run.seq,
            provider: format!("{method}:{id}"),
        };
        out.push(CanonicalEvent::RequestOpened {
            id: req_id.clone(),
            req,
        });
        let deadline = msg["timeout"].as_u64().filter(|t| *t > 0).map(|t| {
            at.at_ms()
                .saturating_add(i64::try_from(t).unwrap_or(i64::MAX))
        });
        self.asks
            .push((id.to_owned(), req_id, deadline, unsupported));
        for command in &mut self.commands {
            command.shown = true;
            command.asks.push(id.to_owned());
        }
        true
    }

    /// Pi answered the prompt of `turn`. A slash command it ran closed its
    /// dialogs, and one it `handled` that showed nothing gets a note saying
    /// so: a command that opens Pi's terminal UI does nothing in RPC mode.
    fn command_answered(&mut self, turn: TurnId, handled: bool, out: &mut Vec<CanonicalEvent>) {
        let Some(ix) = self.commands.iter().position(|c| c.turn == turn) else {
            return;
        };
        let command = self.commands.remove(ix);
        for id in &command.asks {
            self.resolve(id, Resolution::Cancelled {}, out);
        }
        if handled && !command.shown && !self.running {
            let text = format!(
                "{} gave no output. Commands that open Pi's terminal UI don't work in chasm.",
                command.name
            );
            self.note(text, out);
        }
    }

    /// Shows `text`, a command's output, as Pi's reply in the command's
    /// turn.
    fn output(&mut self, text: &str, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let turn = self.commands.last().map(|c| c.turn);
        for command in &mut self.commands {
            command.shown = true;
        }
        self.flush_text(ItemStatus::Complete, out);
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id: ItemId::at(AtKind::Text, &at.position(self.run.seq)),
                scope: ScopeId::Main {},
                parent: None,
                turn,
                status: ItemStatus::Complete,
                at_ms: at.at_ms(),
                body: ItemBody::AssistantText {
                    text: text.trim_end().to_owned(),
                    resume_at: None,
                },
            },
        });
    }

    /// Shows `text` as a note in the transcript.
    fn note(&mut self, text: String, out: &mut Vec<CanonicalEvent>) {
        for command in &mut self.commands {
            command.shown = true;
        }
        self.flush_text(ItemStatus::Complete, out);
        out.push(CanonicalEvent::Noted {
            notice: Notice::Note {
                text,
                warn: false,
                detail: None,
            },
        });
    }

    fn resolve(&mut self, id: &str, how: Resolution, out: &mut Vec<CanonicalEvent>) {
        if let Some(ix) = self.asks.iter().position(|(a, ..)| a == id) {
            let (_, req_id, ..) = self.asks.remove(ix);
            out.push(CanonicalEvent::RequestResolved { id: req_id, how });
        }
    }

    /// Closes the dialogs Pi gave up on by `now`: it answers them itself,
    /// saying nothing.
    fn expire_asks(&mut self, now: i64, out: &mut Vec<CanonicalEvent>) {
        let mut ix = 0;
        while ix < self.asks.len() {
            if self.asks[ix].2.is_some_and(|d| d <= now) {
                let (_, req_id, ..) = self.asks.remove(ix);
                out.push(CanonicalEvent::RequestResolved {
                    id: req_id,
                    how: Resolution::Cancelled {},
                });
            } else {
                ix += 1;
            }
        }
    }

    /// Remembers the models Pi listed, and reports them.
    fn list_models(&mut self, models: &Value, out: &mut Vec<CanonicalEvent>) {
        for m in models.as_array().into_iter().flatten() {
            if let (Some(provider), Some(id), Some(window)) = (
                m["provider"].as_str(),
                m["id"].as_str(),
                m["contextWindow"].as_u64(),
            ) {
                self.windows.insert(format!("{provider}/{id}"), window);
            }
        }
        let listed = model_list(models);
        if self.models.as_ref() != Some(&listed) {
            self.models = Some(listed.clone());
            out.push(CanonicalEvent::Models { models: listed });
        }
    }

    /// Reports the model Pi described as `model`, as one chasm `switched`
    /// it to or as the one the session has, by its `<provider>/<ID>`:
    /// models of different providers may share a name.
    fn report_model(&mut self, model: &Value, switched: bool, out: &mut Vec<CanonicalEvent>) {
        let (Some(provider), Some(id)) = (model["provider"].as_str(), model["id"].as_str()) else {
            return;
        };
        let key = format!("{provider}/{id}");
        let window = model["contextWindow"].as_u64();
        if let Some(window) = window {
            self.windows.insert(key.clone(), window);
        }
        self.model = Some(key.clone());
        if switched {
            out.push(CanonicalEvent::ModelSwitched { model: key });
            out.push(CanonicalEvent::Context {
                model: None,
                tokens: None,
                window,
            });
        } else {
            out.push(CanonicalEvent::Context {
                model: Some(key),
                tokens: None,
                window,
            });
        }
    }

    fn set_effort(&mut self, level: &str, out: &mut Vec<CanonicalEvent>) {
        if self.effort.as_deref() != Some(level) {
            self.effort = Some(level.to_owned());
            out.push(CanonicalEvent::Effort {
                effort: Some(level.to_owned()),
            });
        }
    }

    /// An error notice of what went wrong, in the running turn if any.
    fn notice(&mut self, message: String, out: &mut Vec<CanonicalEvent>) {
        for command in &mut self.commands {
            command.shown = true;
        }
        self.flush_text(ItemStatus::Complete, out);
        out.push(CanonicalEvent::AgentError { message });
    }

    /// Starts a turn for output that arrives with none running: Pi went on
    /// by itself.
    fn ensure_turn(&mut self, out: &mut Vec<CanonicalEvent>) {
        if self.turn.is_none() {
            self.start_turn(TurnCause::Resume {}, out);
        }
    }

    fn start_turn(&mut self, cause: TurnCause, out: &mut Vec<CanonicalEvent>) -> TurnId {
        if !matches!(cause, TurnCause::Steer { .. }) {
            self.chain.clear();
            self.usage = UsageSnapshot::default();
            self.failure = None;
        }
        self.turns += 1;
        let turn = TurnId {
            run: self.run.seq,
            n: self.turns,
        };
        self.turn = Some(turn);
        self.chain.push(turn);
        out.push(CanonicalEvent::TurnStarted { turn, cause });
        turn
    }

    /// Ends the running turn and the turns it continues, as `outcome`. A
    /// tool still running won't report; an extension's dialog may outlive
    /// the run, which an extension's command doesn't need.
    fn end_turn(&mut self, outcome: TurnOutcome, out: &mut Vec<CanonicalEvent>) {
        let status = match outcome {
            TurnOutcome::Interrupted {} => ItemStatus::Interrupted,
            _ => ItemStatus::Complete,
        };
        self.flush_text(status, out);
        let mut open: Vec<(&String, &mut Tool)> =
            self.tools.iter_mut().filter(|(_, t)| !t.done).collect();
        open.sort_by_key(|(id, _)| id.as_str());
        for (call_id, tool) in open {
            tool.done = true;
            out.push(CanonicalEvent::ItemResult {
                id: ItemId::tool(self.run.seq, call_id),
                result: ToolResult {
                    outcome: ToolOutcome::Interrupted,
                    preview: tool.live.take(),
                    full: None,
                    patch: Vec::new(),
                    exit_code: None,
                },
            });
        }
        for call in std::mem::take(&mut self.subagents).into_values() {
            for run in call.runs.into_iter().flatten() {
                if run.result_sent {
                    continue;
                }
                out.push(CanonicalEvent::TaskUpdated {
                    task: TaskState {
                        status: TaskStatus::Stopped,
                        ..run.task
                    },
                });
                out.push(CanonicalEvent::ItemResult {
                    id: run.item,
                    result: ToolResult {
                        outcome: ToolOutcome::Interrupted,
                        preview: String::new(),
                        full: None,
                        patch: Vec::new(),
                        exit_code: None,
                    },
                });
            }
        }
        for turn in std::mem::take(&mut self.chain) {
            out.push(CanonicalEvent::TurnEnded {
                turn,
                outcome: outcome.clone(),
            });
        }
        self.turn = None;
        self.failure = None;
        self.retry_failure = None;
        self.aborting = false;
    }
}

/// The `subagent` extension's calls: single (`agent` and `task`) or one
/// result per `tasks`/`chain` entry, and whether it is single.
fn subagent_specs(args: &Value) -> Option<(Vec<SubagentSpec>, bool)> {
    let has_chain = args["chain"].as_array().is_some_and(|a| !a.is_empty());
    let has_tasks = args["tasks"].as_array().is_some_and(|a| !a.is_empty());
    let has_single = args["agent"].as_str().is_some() && args["task"].as_str().is_some();
    if usize::from(has_chain) + usize::from(has_tasks) + usize::from(has_single) != 1 {
        return None;
    }
    let entry = |v: &Value| {
        Some(SubagentSpec {
            agent: v["agent"].as_str()?.to_owned(),
            task: v["task"].as_str()?.to_owned(),
        })
    };
    if has_chain {
        let specs: Option<Vec<_>> = args["chain"].as_array()?.iter().map(entry).collect();
        Some((specs?, false))
    } else if has_tasks {
        let specs: Option<Vec<_>> = args["tasks"].as_array()?.iter().map(entry).collect();
        Some((specs?, false))
    } else {
        Some((vec![entry(args)?], true))
    }
}

fn subagent_title(task: &str) -> String {
    let line = task
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("subagent");
    line.chars().take(120).collect()
}

fn subagent_status(status: Option<&str>) -> TaskStatus {
    match status {
        Some("completed") => TaskStatus::Completed,
        Some("failed") => TaskStatus::Failed,
        Some("aborted") => TaskStatus::Stopped,
        _ => TaskStatus::Running,
    }
}

fn content_text_or_string(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(_) => content_text(content),
        _ => String::new(),
    }
}

fn final_assistant_text(messages: &[Value]) -> String {
    for message in messages.iter().rev() {
        if message["role"] != "assistant" {
            continue;
        }
        if let Some(content) = message["content"].as_array() {
            for part in content.iter().rev() {
                if part["type"] == "text"
                    && let Some(text) = part["text"].as_str()
                    && !text.is_empty()
                {
                    return text.to_owned();
                }
            }
        }
    }
    String::new()
}

fn subagent_output(output: &str, error: Option<&str>, stderr: Option<&str>) -> String {
    let text = output.trim();
    if !text.is_empty() {
        return text.to_owned();
    }
    for part in [error, stderr] {
        if let Some(part) = part.map(str::trim).filter(|p| !p.is_empty()) {
            return part.to_owned();
        }
    }
    String::new()
}

fn subagent_counts(result: &Value) -> (Option<u32>, Option<u64>) {
    let usage = &result["usage"];
    let n = |key: &str| usage[key].as_u64().unwrap_or(0);
    let tokens = n("input") + n("output") + n("cacheRead") + n("cacheWrite");
    let steps = result["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|m| m["role"] == "assistant")
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .filter(|part| part["type"] == "toolCall")
                .count() as u32
        })
        .unwrap_or(0);
    (
        (steps > 0).then_some(steps),
        (tokens > 0).then_some(tokens),
    )
}

fn subagent_stats(result: &Value) -> SubagentStats {
    let (steps, tokens) = subagent_counts(result);
    SubagentStats {
        steps,
        tokens,
        ..SubagentStats::default()
    }
}

/// Completes a streamed block that has an item.
fn complete_text(text: Text, status: ItemStatus, out: &mut Vec<CanonicalEvent>) {
    let Text {
        id: Some(id),
        reasoning,
        text,
        at_ms,
        turn,
        ..
    } = text
    else {
        return;
    };
    let body = if reasoning {
        ItemBody::Reasoning { text }
    } else {
        ItemBody::AssistantText {
            text,
            resume_at: None,
        }
    };
    out.push(CanonicalEvent::ItemCompleted {
        item: Item {
            id,
            scope: ScopeId::Main {},
            parent: None,
            turn,
            status,
            at_ms,
            body,
        },
    });
}

/// The options a confirmation offers, in order.
pub const CONFIRM_YES: &str = "Yes";
pub const CONFIRM_NO: &str = "No";

/// Whether `level` is one of Pi's thinking levels.
pub fn is_thinking_level(level: &str) -> bool {
    Harness::Pi.efforts().contains(&level)
}

/// The thinking levels a model Pi describes as `model` takes, lowest
/// first; none for a model that doesn't reason. As Pi's own
/// `getSupportedThinkingLevels`: a level its `thinkingLevelMap` maps to
/// `null` is unsupported, and `xhigh` and `max` only where it maps them.
pub fn efforts(model: &Value) -> Vec<String> {
    if model["reasoning"] != true {
        return Vec::new();
    }
    let map = &model["thinkingLevelMap"];
    Harness::Pi
        .efforts()
        .iter()
        .filter(|level| match map.get(**level) {
            Some(Value::Null) => false,
            Some(_) => true,
            None => !matches!(**level, "xhigh" | "max"),
        })
        .map(|l| (*l).to_owned())
        .collect()
}

/// The models in `get_available_models`' list, each by its
/// `<provider>/<ID>`: models of different providers may share a name.
pub fn model_list(models: &Value) -> Vec<ModelOption> {
    models
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let (provider, id) = (m["provider"].as_str()?, m["id"].as_str()?);
            Some(ModelOption {
                description: None,
                resolved: None,
                name: m["name"]
                    .as_str()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or(id)
                    .to_owned(),
                id: format!("{provider}/{id}"),
                provider: Some(provider.to_owned()),
                efforts: efforts(m),
                default: false,
                default_effort: None,
                speeds: Vec::new(),
            })
        })
        .collect()
}

/// The commands a prompt can name, as `get_commands` lists them.
fn commands(list: &Value, out: &mut Vec<CanonicalEvent>) {
    if let Some(commands) = command_list(list) {
        out.push(CanonicalEvent::Commands { commands });
    }
}

/// Pi's built-in extensions whose commands work only in its terminal UI,
/// by the path `get_commands` gives as their source. In RPC mode they
/// only warn that they need it.
const TUI_ONLY: &[&str] = &["builtin:llama.cpp"];

/// The commands in `get_commands`' list: an extension's command, a prompt
/// template or a skill, each typed as `/name`, without the built-in ones
/// that work only in Pi's terminal UI. `None` for no list.
pub fn command_list(list: &Value) -> Option<Vec<AgentCommand>> {
    let list = list.as_array()?;
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let commands = list
        .iter()
        .filter(|c| (c["sourceInfo"]["path"].as_str()).is_none_or(|path| !TUI_ONLY.contains(&path)))
        .filter_map(|c| {
            Some(AgentCommand {
                kind: match c["source"].as_str() {
                    Some("skill") => CommandKind::Skill,
                    _ => CommandKind::Command,
                },
                name: text(&c["name"])?,
                description: text(&c["description"]),
                argument_hint: None,
                source: match c["sourceInfo"]["scope"].as_str() {
                    Some("project") => Some(CommandSource::Project),
                    Some("user") => Some(CommandSource::User),
                    _ => None,
                },
            })
        })
        .collect();
    Some(commands)
}

/// The exit status at the end of a failed bash command's output.
fn exit_code(output: &str) -> Option<i32> {
    let last = output.lines().rev().find(|l| !l.trim().is_empty())?;
    last.trim()
        .strip_prefix("Command exited with code ")?
        .parse()
        .ok()
}

/// The text blocks of a tool result's `content`, joined.
pub(crate) fn content_text(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["type"] == "text")
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests;
