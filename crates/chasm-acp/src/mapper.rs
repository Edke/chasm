//! One run's ACP evidence as [`CanonicalEvent`]s.

use chasm_model::{preview, raw_json, raw_json_or_text};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;

use chasm_model::{
    AgentCommand, AlwaysOffer, ApprovalOptions, AtKind, CanonicalEvent, CommandKind, Delta,
    Handshake, Item, ItemBody, ItemId, ItemKind, ItemStatus, Question, Request, RequestId,
    Resolution, RunEvidence, RunMapper, RunOutcome, RunSeq, RunTracker, ScopeId, StdoutLine,
    StepKind, StepState, TaskId, TaskStatus, Todo, TodoOp, TodoStatus, ToolKind, ToolOutcome,
    ToolResult, TurnCause, TurnId, TurnOutcome, UsageSnapshot,
};
use serde_json::Value;

use crate::dialect::{Dialect, Route, permission_kind};
use crate::wire::{self, Id, Message, RpcError};

/// Decodes one run of an ACP agent: what chasm wrote to it and what it
/// wrote back, in the order the shim observed them.
///
/// The events depend only on that evidence, its offsets and times, so
/// decoding a run again from its start gives the same events and item IDs.
/// Item keys:
///
/// - a prompt is `user:<uuid>` of the chasm action its `_meta` names, or
///   `user:<run>-<JSON-RPC id>` for one chasm didn't attribute;
/// - a tool call is `tool:<toolCallId>`;
/// - text and reasoning are keyed by the first chunk's position in
///   `out.bin`, even when the agent supplies a message ID;
/// - an agent's request is `req:` its run and JSON-RPC ID.
pub struct AcpMapper<D> {
    run: RunTracker,
    dialect: D,
    /// The ID of the model last reported: by the ID itself once the
    /// agent listed its models ([`Dialect::models`]), else by its display
    /// name.
    model: Option<String>,
    /// The agent listed its models.
    lists_models: bool,
    /// The `model` config option's value, which may name the model
    /// differently from the session's model list.
    model_option: Option<String>,
    /// The mode and reasoning effort last reported, so a repeat says
    /// nothing.
    mode: Option<String>,
    effort: Option<String>,
    /// The display names the agent listed for its model IDs.
    model_names: HashMap<String, String>,
    /// The context window, from the latest `usage_update`.
    window: Option<u64>,
    /// The context's size last reported.
    tokens: Option<u64>,
    turns: chasm_model::TurnTracker,
    /// The turns of the prompts awaiting the agent's reply, oldest first.
    prompts: Vec<TurnId>,
    /// The turn of the latest prompt that steered nothing: its usage and
    /// that of the prompts steering it is [`Self::usage`].
    chain: Option<TurnId>,
    /// chasm's requests awaiting the agent's reply.
    calls: HashMap<Id, Call>,
    missed_steers: Vec<chasm_model::ActionId>,
    /// Usage of the prompts since [`Self::chain`]: the agent reports each
    /// prompt's share.
    usage: UsageSnapshot,
    /// The failure the turn's latest assistant text reports, if it ends on
    /// it.
    failure: Option<String>,
    /// An agent can end a prompt as cancelled after a permission rejection.
    denied_turn: Option<TurnId>,
    /// A child can be speaking while the parent streams its next turn.
    text: HashMap<ScopeId, Text>,
    launches: HashMap<TaskId, ItemId>,
    background_shell_ms: Option<i64>,
    /// Tool calls by `toolCallId`.
    tools: HashMap<String, Tool>,
    /// The agent's requests awaiting chasm's answer.
    asks: HashMap<Id, Ask>,
}

enum Call {
    Initialize(Value),
    Load(String),
    New,
    /// A new session in place of the open one, for the user's `/clear`
    /// ([`wire::clear_session`]): the turn of the prompt that asked for
    /// it.
    Clear {
        turn: TurnId,
    },
    Resume {
        session: String,
    },
    Fork,
    Prompt {
        turn: TurnId,
    },
    /// `session/set_config_option`: a choice chasm gave the session.
    Choose,
    Steering {
        id: Id,
        params: Value,
        at_ms: i64,
        turn: Option<TurnId>,
    },
    Other,
}

/// Assistant text or reasoning being streamed.
struct Text {
    id: ItemId,
    reasoning: bool,
    message: Option<String>,
    text: String,
    at_ms: i64,
    turn: Option<TurnId>,
}

struct Tool {
    scope: ScopeId,
    state: ToolState,
}

struct ActiveTool {
    /// The call as the agent last described it, updates merged in, until
    /// it ends.
    call: Value,
    body: ItemBody,
    /// The turn the call was made in.
    turn: Option<TurnId>,
    /// chasm cancelled the turn while the call ran.
    cancelled: bool,
}

enum ToolState {
    Active(Box<ActiveTool>),
    Done,
}

enum Ask {
    /// A permission request and the options it offered.
    Permission {
        child: Option<TaskId>,
        options: Value,
    },
    /// A question request and the questions it asked.
    Question {
        questions: Vec<Question>,
    },
    Unsupported,
}

impl<D: Dialect> RunMapper for AcpMapper<D> {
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
                    // What chasm wrote is always a message; anything else
                    // never reached the agent as one.
                    if let Some(msg) = Message::parse(line) {
                        self.run.ensure(None, &mut out);
                        self.written(msg, at_ms, &mut out);
                    }
                }
            }
        }
        out
    }

    fn background_shell_ms(&self) -> Option<i64> {
        self.background_shell_ms
    }

    fn missed_steers(&self) -> &[chasm_model::ActionId] {
        &self.missed_steers
    }

    fn end(&mut self, outcome: RunOutcome) -> Vec<CanonicalEvent> {
        let mut out = Vec::new();
        self.run.ensure(None, &mut out);
        if self.dialect.unbounded_wakes() && !self.turns.is_active() {
            self.flush_text(ItemStatus::Complete, &mut out);
        }
        out.push(CanonicalEvent::RunEnded { outcome });
        out
    }
}

impl<D: Dialect> AcpMapper<D> {
    pub fn new(run: RunSeq, dialect: D) -> Self {
        Self {
            run: RunTracker::new(run),
            dialect,
            model: None,
            lists_models: false,
            model_option: None,
            mode: None,
            effort: None,
            model_names: HashMap::new(),
            window: None,
            tokens: None,
            turns: chasm_model::TurnTracker::new(run),
            prompts: Vec::new(),
            chain: None,
            calls: HashMap::new(),
            missed_steers: Vec::new(),
            usage: UsageSnapshot::default(),
            failure: None,
            denied_turn: None,
            text: HashMap::new(),
            launches: HashMap::new(),
            background_shell_ms: None,
            tools: HashMap::new(),
            asks: HashMap::new(),
        }
    }

    /// A line of the agent's stdout.
    fn out(&mut self, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) {
        let text = at.payload();
        if text.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        self.run.ensure(None, out);
        if self.try_fast_chunk(text, at, out) {
            return;
        }
        let known = match Message::parse(text) {
            Some(Message::Response { id, result }) => match self.calls.remove(&id) {
                Some(call) => {
                    self.reply(call, result, at.at_ms(), out);
                    true
                }
                None => false,
            },
            // A request with the ID of one still open is not one chasm can
            // answer apart from it.
            Some(Message::Request { id, method, params }) if !self.asks.contains_key(&id) => {
                self.ask(id, &method, &params, at, out);
                true
            }
            Some(Message::Request { .. }) => false,
            Some(Message::Notification { method, params }) => match method.as_str() {
                "$/cancel_request" => {
                    if let Some(id) = Id::from_value(&params["requestId"]) {
                        self.resolve(&id, Resolution::Cancelled {}, out);
                    }
                    true
                }
                // A load replays session history before its reply.
                _ if self.calls.values().any(|call| {
                    let Call::Load(session) = call else {
                        return false;
                    };
                    params["sessionId"] == *session || params["rootSessionId"] == *session
                }) =>
                {
                    true
                }
                _ => match self
                    .dialect
                    .notification(&self.run, &method, &params, at.at_ms(), out)
                {
                    Route::Standard if method == "session/update" => {
                        self.update(&params["update"], None, at, out)
                    }
                    Route::Standard => false,
                    Route::Consumed => {
                        // Compaction invalidates the last context measurement,
                        // even if the next model call reports the same size.
                        if let Some(CanonicalEvent::Compacted { post_tokens, .. }) = out.last() {
                            self.tokens = *post_tokens;
                        }
                        true
                    }
                    Route::Child(task) => self.update(&params["update"], Some(task), at, out),
                    Route::Finish(task) => {
                        let scope = ScopeId::Agent {
                            task: task.id.clone(),
                        };
                        if task.status == TaskStatus::Completed
                            && let Some(text) = self.text.get(&scope).filter(|t| !t.reasoning)
                        {
                            out.push(CanonicalEvent::SubagentReported {
                                task: task.id.clone(),
                                text: Some(text.text.clone()),
                                stats: Default::default(),
                            });
                        }
                        let status = if task.status == TaskStatus::Stopped {
                            ItemStatus::Interrupted
                        } else {
                            ItemStatus::Complete
                        };
                        self.finish_text(&scope, status, out);
                        self.launches.remove(&task.id);
                        self.asks.retain(|_, ask| {
                            !matches!(ask, Ask::Permission { child: Some(t), .. } if t == &task.id)
                        });
                        out.push(CanonicalEvent::TaskUpdated { task: *task });
                        true
                    }
                },
            },
            None => false,
        };
        if !known {
            let json = raw_json_or_text(text);
            out.push(CanonicalEvent::Raw {
                at: at.position(self.run.seq),
                json,
            });
        }
    }

    /// A message chasm wrote to the agent.
    fn written(&mut self, msg: Message, at_ms: i64, out: &mut Vec<CanonicalEvent>) {
        match msg {
            Message::Request { id, method, params } => {
                let call = match method.as_str() {
                    "initialize" => Call::Initialize(params["clientCapabilities"].clone()),
                    "session/load" if let Some(session) = params["sessionId"].as_str() => {
                        Call::Load(session.to_owned())
                    }
                    "session/new" => match wire::prompt_action(&params) {
                        Some(action) => self.clear(action, out),
                        None => Call::New,
                    },
                    "session/fork" => Call::Fork,
                    "session/resume" => Call::Resume {
                        session: params["sessionId"].as_str().unwrap_or_default().to_owned(),
                    },
                    "session/prompt" => {
                        if let Some(action) = wire::prompt_action(&params) {
                            self.missed_steers.retain(|a| *a != action);
                        }
                        Call::Prompt {
                            turn: self.prompt(&id, &params, at_ms, out),
                        }
                    }
                    "_session/steering" => Call::Steering {
                        id: id.clone(),
                        params,
                        at_ms,
                        turn: self.turns.current(),
                    },
                    "session/set_config_option" => Call::Choose,
                    _ => Call::Other,
                };
                self.calls.insert(id, call);
            }
            Message::Notification { method, .. } => {
                if method == "session/cancel" {
                    self.denied_turn = None;
                    for tool in self.tools.values_mut() {
                        if matches!(tool.scope, ScopeId::Main {})
                            && let ToolState::Active(active) = &mut tool.state
                        {
                            active.cancelled = true;
                        }
                    }
                }
            }
            Message::Response { id, result } => {
                let Some(ask) = self.asks.get(&id) else {
                    return;
                };
                let how = match (ask, result) {
                    (Ask::Unsupported, Err(_)) => Resolution::Refused {},
                    (_, Err(e)) => Resolution::Denied {
                        action: None,
                        message: Some(e.message),
                        sent_back: false,
                    },
                    (Ask::Permission { options, .. }, Ok(r)) => {
                        let outcome = &r["outcome"];
                        match outcome["outcome"].as_str() {
                            Some("selected") => {
                                let option = outcome["optionId"].as_str().unwrap_or_default();
                                match permission_kind(options, option) {
                                    Some(kind) if kind.starts_with("allow") => {
                                        Resolution::Approved {
                                            action: None,
                                            always: kind == "allow_always",
                                            rules: Vec::new(),
                                            mode: None,
                                        }
                                    }
                                    _ => Resolution::Denied {
                                        action: None,
                                        message: None,
                                        sent_back: false,
                                    },
                                }
                            }
                            _ => Resolution::Cancelled {},
                        }
                    }
                    (_, Ok(r)) => match r["action"].as_str() {
                        Some("decline") => Resolution::Denied {
                            action: None,
                            message: None,
                            sent_back: false,
                        },
                        Some("cancel") => Resolution::Cancelled {},
                        _ => Resolution::Answered {
                            action: None,
                            answers: match ask {
                                Ask::Question { questions } => {
                                    let answers = self.dialect.answers(questions, &r["content"]);
                                    match answers.iter().all(String::is_empty) {
                                        true => Vec::new(),
                                        false => answers,
                                    }
                                }
                                _ => Vec::new(),
                            },
                        },
                    },
                };
                self.resolve(&id, how, out);
            }
        }
    }

    /// A prompt chasm wrote: its turn starts, or, with a turn running, it
    /// steers that turn and the turn continues as the prompt's. Returns
    /// the prompt's turn, which its reply ends.
    fn prompt(
        &mut self,
        id: &Id,
        params: &Value,
        at_ms: i64,
        out: &mut Vec<CanonicalEvent>,
    ) -> TurnId {
        self.flush_text(ItemStatus::Complete, out);
        let action = wire::prompt_action(params);
        let steer = self.turns.is_active();
        let cause = if steer {
            TurnCause::Steer { action }
        } else {
            TurnCause::Prompt {
                action,
                message: Some(id.text()),
            }
        };
        let turn = self.start_turn(cause, out);
        if !steer {
            self.chain = Some(turn);
            self.usage = UsageSnapshot::default();
        }
        self.prompts.push(turn);
        self.user_message(id, params, at_ms, Some(turn), None, out);
        turn
    }

    fn user_message(
        &self,
        id: &Id,
        params: &Value,
        at_ms: i64,
        turn: Option<TurnId>,
        steers: Option<TurnId>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let action = wire::prompt_action(params);
        let item_id = match action {
            Some(action) => ItemId::for_action(action),
            None => ItemId::user(&format!("{}-{}", self.run.seq, id.text())),
        };
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id: item_id,
                scope: ScopeId::Main {},
                parent: None,
                turn,
                status: ItemStatus::Complete,
                at_ms,
                body: ItemBody::UserMessage {
                    attachments: Vec::new(),
                    text: wire::prompt_text(params),
                    action,
                    source: None,
                    steers,
                },
            },
        });
    }

    /// The agent's reply to one of chasm's requests.
    fn reply(
        &mut self,
        call: Call,
        result: Result<Value, RpcError>,
        at_ms: i64,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if matches!(call, Call::Prompt { .. }) {
            self.dialect.prompt_finished(result.as_ref(), at_ms, out);
        }
        match (call, result) {
            (Call::Initialize(client), Ok(r)) => match self.dialect.check_initialize(&r) {
                Ok(()) => {
                    self.dialect.negotiated(&client, &r);
                    out.push(CanonicalEvent::Handshake {
                        stage: Handshake::Initialized {
                            appends_system_prompt: self.dialect.appends_system_prompt(&r),
                        },
                    })
                }
                Err(message) => self.fail(TurnOutcome::Error { message }, out),
            },
            (Call::Initialize(_), Err(e)) => {
                let outcome = self.failure("initialize", &e);
                self.fail(outcome, out);
            }
            (Call::New | Call::Fork, Ok(r)) => self.session_started(&r, None, out),
            (Call::Resume { session }, Ok(r)) => self.session_started(&r, Some(&session), out),
            (Call::Clear { turn }, Ok(r)) => self.cleared(turn, &r, out),
            (Call::Clear { turn }, Err(e)) => {
                let message = self.dialect.error_message("session/new", &e);
                let message = format!("Can't start a new session: {message}");
                self.end_turn(turn, TurnOutcome::Error { message }, out);
            }
            (Call::New, Err(e)) => {
                let outcome = self.failure("session/new", &e);
                self.fail(outcome, out);
            }
            (Call::Resume { .. }, Err(e)) => {
                let outcome = self.failure("session/resume", &e);
                self.fail(outcome, out);
            }
            (Call::Fork, Err(e)) => {
                let outcome = self.failure("session/fork", &e);
                self.fail(outcome, out);
            }
            (Call::Prompt { turn }, Ok(r)) => {
                self.prompts.retain(|t| *t != turn);
                if self.chain.is_some_and(|c| turn >= c) {
                    self.add_usage(&r["usage"], out);
                }
                let current = self.turns.current() == Some(turn);
                let stop = r["stopReason"].as_str().unwrap_or_default();
                // The turn's last text can say it failed.
                if current && stop != "cancelled" {
                    self.flush_text(ItemStatus::Complete, out);
                }
                let outcome = match stop {
                    "cancelled" if self.denied_turn == Some(turn) => TurnOutcome::Completed {},
                    "cancelled" => TurnOutcome::Interrupted {},
                    "end_turn" => match current.then(|| self.failure.take()).flatten() {
                        Some(message) => TurnOutcome::Error { message },
                        None => TurnOutcome::Completed {},
                    },
                    "max_tokens" => error("the model reached its output limit"),
                    "max_turn_requests" => error("the turn reached its request limit"),
                    "refusal" => error("the model refused to continue"),
                    other => error(&format!("the turn stopped: {other}")),
                };
                self.end_turn(turn, outcome, out);
            }
            (Call::Prompt { turn }, Err(e)) => {
                self.prompts.retain(|t| *t != turn);
                let outcome = self.failure("session/prompt", &e);
                self.end_turn(turn, outcome, out);
            }
            // A `session/set_config_option` answers with every option.
            (Call::Choose, Ok(r)) => {
                self.config_options(&r["configOptions"], out);
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            (Call::Choose, Err(e)) => {
                let message = self.dialect.error_message("session/set_config_option", &e);
                out.push(CanonicalEvent::AgentError { message });
                out.push(CanonicalEvent::ChoiceAnswered {});
            }
            (Call::Steering { params, .. }, Ok(r))
                if r["outcome"] == "promptRequired" && r["reason"] == "noRunningTurn" =>
            {
                if let Some(action) = wire::prompt_action(&params) {
                    self.missed_steers.push(action);
                }
            }
            (
                Call::Steering {
                    id,
                    params,
                    at_ms,
                    turn,
                },
                result,
            ) => {
                if matches!(&result, Ok(r) if r["outcome"] == "injected") {
                    self.flush_text(ItemStatus::Complete, out);
                    self.user_message(&id, &params, at_ms, turn, turn, out);
                } else {
                    let reason = result
                        .err()
                        .map_or_else(|| "unexpected response".to_owned(), |e| e.message);
                    out.push(CanonicalEvent::AgentError {
                        message: format!("Steering failed: {reason}. Send the message again."),
                    });
                }
            }
            (Call::Load(_) | Call::Other, _) => {}
        }
    }

    /// A new session chasm opened in place of the run's, for the `/clear`
    /// `action` sent: its turn, which shows as the notice it gives rather
    /// than as a message.
    fn clear(&mut self, action: chasm_model::ActionId, out: &mut Vec<CanonicalEvent>) -> Call {
        self.flush_text(ItemStatus::Complete, out);
        let cause = TurnCause::Prompt {
            action: Some(action),
            message: None,
        };
        Call::Clear {
            turn: self.start_turn(cause, out),
        }
    }

    /// The agent's answer to a [`Call::Clear`]: the run goes on in the new
    /// session, with none of the old one's usage.
    fn cleared(&mut self, turn: TurnId, r: &Value, out: &mut Vec<CanonicalEvent>) {
        if r["sessionId"].as_str().is_none_or(str::is_empty) {
            let message = "the agent opened a session without naming it".to_owned();
            return self.end_turn(turn, TurnOutcome::Error { message }, out);
        }
        out.push(CanonicalEvent::ContextReset {
            cause: chasm_model::ResetCause::Clear,
        });
        self.chain = None;
        self.usage = UsageSnapshot::default();
        self.tokens = None;
        self.session_started(r, None, out);
        self.end_turn(turn, TurnOutcome::Completed {}, out);
    }

    /// `session/new`, `session/resume` or `session/fork` succeeded.
    fn session_started(&mut self, r: &Value, resumed: Option<&str>, out: &mut Vec<CanonicalEvent>) {
        let Some(session) = r["sessionId"]
            .as_str()
            .or(resumed)
            .filter(|s| !s.is_empty())
        else {
            return self.fail(
                TurnOutcome::Error {
                    message: "the agent opened a session without naming it".to_owned(),
                },
                out,
            );
        };
        self.run.ensure(Some(session), out);
        out.push(CanonicalEvent::Handshake {
            stage: Handshake::Ready {
                session: session.to_owned(),
            },
        });
        self.learn_model_names(&r["configOptions"], &r["models"]["availableModels"]);
        let mut models = self.dialect.models(&r["models"]);
        if models.is_empty() {
            models = self.dialect.config_models(&r["configOptions"]);
        }
        self.lists_models = !models.is_empty();
        if self.lists_models {
            out.push(CanonicalEvent::Models { models });
        }
        let option = model_option(&r["configOptions"]);
        self.model_option = option.map(str::to_owned);
        // The model option names the model apart from its thinking level,
        // which the list's model may include.
        let model = option.or(r["models"]["currentModelId"].as_str());
        if let Some(model) = model {
            self.set_model(model, false, out);
        }
        self.mode_and_effort(&r["configOptions"], false, out);
    }

    /// Reports the model, mode and thinking level `options` set, where
    /// they changed.
    fn config_options(&mut self, options: &Value, out: &mut Vec<CanonicalEvent>) {
        self.learn_model_names(options, &Value::Null);
        let models = self.dialect.config_models(options);
        if !models.is_empty() {
            self.lists_models = true;
            out.push(CanonicalEvent::Models { models });
        }
        let option = model_option(options);
        let complete = option.is_some();
        if let Some(model) = option.filter(|o| self.model_option.as_deref() != Some(*o)) {
            self.model_option = Some(model.to_owned());
            self.set_model(model, true, out);
        }
        self.mode_and_effort(options, complete, out);
    }

    /// Reports the `mode` and `thought_level` config options' values
    /// where they changed, the mode in chasm's words
    /// ([`chasm_model::AgentMode`]). `complete` options, which name the
    /// model, lack an effort only if that model takes none.
    fn mode_and_effort(&mut self, options: &Value, complete: bool, out: &mut Vec<CanonicalEvent>) {
        if let Some(mode) = option_value(options, "mode") {
            self.set_mode(mode, out);
        }
        let effort = option_value(options, self.dialect.effort_id());
        if (effort.is_some() || complete) && self.effort.as_deref() != effort {
            self.effort = effort.map(str::to_owned);
            out.push(CanonicalEvent::Effort {
                effort: self.effort.clone(),
            });
        }
    }

    fn set_mode(&mut self, mode: &str, out: &mut Vec<CanonicalEvent>) {
        let mode = self.dialect.mode(mode);
        if self.mode.as_deref() != Some(mode) {
            self.mode = Some(mode.to_owned());
            out.push(CanonicalEvent::Mode {
                mode: mode.to_owned(),
            });
        }
    }

    /// How an error reply to chasm's `method` request ends its turn.
    fn failure(&self, method: &str, error: &RpcError) -> TurnOutcome {
        if self.dialect.signed_out(error) {
            TurnOutcome::SignedOut {}
        } else {
            TurnOutcome::Error {
                message: self.dialect.error_message(method, error),
            }
        }
    }

    /// The handshake failed: `outcome` ends a turn of its own, so it shows
    /// and stays with the live state.
    fn fail(&mut self, outcome: TurnOutcome, out: &mut Vec<CanonicalEvent>) {
        out.push(CanonicalEvent::Handshake {
            stage: Handshake::Failed {},
        });
        let turn = match self.turns.current() {
            Some(turn) => turn,
            None => self.start_turn(TurnCause::Resume {}, out),
        };
        self.end_turn(turn, outcome, out);
    }

    /// A request from the agent.
    fn ask(
        &mut self,
        id: Id,
        method: &str,
        params: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let scope = self.dialect.request_scope(&self.run, params);
        if let Some(scope) = &scope {
            self.finish_text(scope, ItemStatus::Complete, out);
            if matches!(scope, ScopeId::Main {}) {
                self.ensure_turn(out);
            }
        }
        let (ask, req) = match method {
            "session/request_permission" if let Some(scope) = scope => {
                let child = match &scope {
                    ScopeId::Main {} => None,
                    ScopeId::Agent { task } => Some(task.clone()),
                };
                let call = &params["toolCall"];
                let item = self.tool(call, &scope, at, false, out);
                let body = self
                    .tool_body(call, &scope)
                    .unwrap_or_else(|| self.dialect.tool(call));
                let (tool, input) = match body {
                    ItemBody::ToolCall { name, input, .. } => (name, input),
                    ItemBody::Subagent {
                        description,
                        prompt,
                        ..
                    } => (
                        call["title"].as_str().unwrap_or("Agent").to_owned(),
                        serde_json::json!({"description": description, "prompt": prompt}),
                    ),
                    _ => (
                        call["title"].as_str().unwrap_or("tool").to_owned(),
                        call.get("rawInput").cloned().unwrap_or(Value::Null),
                    ),
                };
                let options = params["options"].clone();
                let always = options
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|o| o["kind"] == "allow_always")
                    .and_then(|o| {
                        Some(AlwaysOffer::Option {
                            option_id: o["optionId"].as_str()?.to_owned(),
                            label: o["name"].as_str().unwrap_or("Always allow").to_owned(),
                            warning: self.dialect.always_warning(o),
                        })
                    });
                let once = |kind: &str| {
                    options
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|o| o["kind"] == kind)
                        .and_then(|o| o["optionId"].as_str())
                        .map(str::to_owned)
                };
                let choices = ApprovalOptions {
                    allow: once("allow_once"),
                    reject: once("reject_once"),
                };
                (
                    Ask::Permission {
                        options,
                        child: child.clone(),
                    },
                    Request::Approval {
                        tool,
                        input,
                        item,
                        always,
                        options: Some(choices),
                        subagent: child,
                        flagged: None,
                    },
                )
            }
            "elicitation/create"
                if scope.is_some()
                    && let Some(questions) = self.dialect.questions(params) =>
            {
                (
                    Ask::Question {
                        questions: questions.clone(),
                    },
                    Request::Question { questions },
                )
            }
            _ => (
                Ask::Unsupported,
                Request::Unsupported {
                    subtype: method.to_owned(),
                    raw: raw_json(at.bytes()),
                },
            ),
        };
        out.push(CanonicalEvent::RequestOpened {
            id: self.request_id(&id),
            req,
        });
        self.asks.insert(id, ask);
    }

    fn resolve(&mut self, id: &Id, how: Resolution, out: &mut Vec<CanonicalEvent>) {
        if self.asks.remove(id).is_some() {
            out.push(CanonicalEvent::RequestResolved {
                id: self.request_id(id),
                how,
            });
        }
    }

    /// A `session/update`. Returns `false` for one it doesn't know, which
    /// the caller keeps raw.
    fn update(
        &mut self,
        u: &Value,
        child: Option<TaskId>,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let scope = scope_of(child.as_ref());
        match u["sessionUpdate"].as_str().unwrap_or_default() {
            kind @ ("agent_message_chunk" | "agent_thought_chunk") => {
                let content = &u["content"];
                let Some(text) = content["text"]
                    .as_str()
                    .filter(|_| content["type"] == "text")
                else {
                    return false;
                };
                self.chunk(
                    &scope,
                    kind == "agent_thought_chunk",
                    u["messageId"].as_str(),
                    text,
                    at,
                    out,
                );
            }
            "tool_call" | "tool_call_update" => {
                if u["toolCallId"].as_str().is_none() {
                    return false;
                }
                // An update of a call already made belongs to the call's
                // turn; a new call is new work.
                let id = u["toolCallId"].as_str().unwrap_or_default();
                if !self.tools.contains_key(id) {
                    self.finish_text(&scope, ItemStatus::Complete, out);
                    if child.is_none() {
                        self.ensure_turn(out);
                    }
                }
                self.tool(u, &scope, at, true, out);
            }
            _ if child.is_some() => {}
            "plan" => {
                let Some(entries) = u["entries"].as_array() else {
                    return false;
                };
                let todos = entries
                    .iter()
                    .map(|e| Todo {
                        content: e["content"].as_str().unwrap_or_default().to_owned(),
                        status: match e["status"].as_str() {
                            Some("completed") => TodoStatus::Completed,
                            Some("in_progress") => TodoStatus::InProgress,
                            _ => TodoStatus::Pending,
                        },
                        active_form: None,
                    })
                    .collect();
                out.push(CanonicalEvent::Todos {
                    op: TodoOp::Replace { todos },
                });
            }
            "usage_update" => {
                let (tokens, window) = (u["used"].as_u64(), u["size"].as_u64());
                let tokens_changed = tokens.is_some() && tokens != self.tokens;
                let window_changed = window.is_some() && window != self.window;
                if !tokens_changed && !window_changed {
                    return true;
                }
                if self.turns.is_active() && tokens_changed && tokens != Some(0) {
                    out.push(CanonicalEvent::WorkObserved {});
                }
                self.tokens = tokens.or(self.tokens);
                self.window = window.or(self.window);
                out.push(CanonicalEvent::Context {
                    model: None,
                    tokens,
                    window,
                });
            }
            "config_option_update" => self.config_options(&u["configOptions"], out),
            "current_mode_update" => {
                if let Some(mode) = u["currentModeId"].as_str() {
                    self.set_mode(mode, out);
                }
            }
            "available_commands_update" => {
                let Some(commands) = commands(u) else {
                    return false;
                };
                out.push(CanonicalEvent::Commands { commands });
            }
            // chasm runs agents with its own prompts and title; the user's
            // own echo and the agent's title aren't items.
            "user_message_chunk" | "session_info_update" => {}
            _ => return false,
        }
        true
    }

    fn chunk(
        &mut self,
        scope: &ScopeId,
        reasoning: bool,
        message: Option<&str>,
        text: &str,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if text.is_empty() {
            return;
        }
        if self
            .text
            .get(scope)
            .is_some_and(|t| t.reasoning != reasoning || t.message.as_deref() != message)
        {
            self.finish_text(scope, ItemStatus::Complete, out);
        }
        if matches!(scope, ScopeId::Main {}) {
            self.ensure_turn(out);
        }
        if !self.text.contains_key(scope) {
            let (kind, at_kind) = if reasoning {
                (ItemKind::Reasoning {}, AtKind::Reasoning)
            } else {
                (ItemKind::AssistantText {}, AtKind::Text)
            };
            let id = ItemId::at(at_kind, &at.position(self.run.seq));
            out.push(CanonicalEvent::ItemStarted {
                id: id.clone(),
                kind,
                scope: scope.clone(),
                parent: self.parent(scope),
            });
            self.text.insert(
                scope.clone(),
                Text {
                    id,
                    reasoning,
                    message: message.map(str::to_owned),
                    text: String::new(),
                    at_ms: at.at_ms(),
                    turn: self.turns.current(),
                },
            );
        }
        let open = self.text.get_mut(scope).expect("opened above");
        open.text.push_str(text);
        out.push(CanonicalEvent::ItemDelta {
            id: open.id.clone(),
            delta: Delta::Text {
                text: text.to_owned(),
            },
        });
    }

    /// Completes the text being streamed, which the next item or the
    /// turn's end ends. Assistant text says whether the turn failed.
    fn flush_text(&mut self, status: ItemStatus, out: &mut Vec<CanonicalEvent>) {
        self.finish_text(&ScopeId::Main {}, status, out);
    }

    fn parent(&self, scope: &ScopeId) -> Option<ItemId> {
        match scope {
            ScopeId::Agent { task } => self.launches.get(task).cloned(),
            ScopeId::Main {} => None,
        }
    }

    fn finish_text(&mut self, scope: &ScopeId, status: ItemStatus, out: &mut Vec<CanonicalEvent>) {
        let Some(t) = self.text.remove(scope) else {
            return;
        };
        let body = if t.reasoning {
            ItemBody::Reasoning { text: t.text }
        } else {
            if matches!(scope, ScopeId::Main {}) {
                self.failure = self.dialect.turn_failure(&t.text);
            }
            ItemBody::AssistantText {
                text: t.text,
                resume_at: None,
            }
        };
        out.push(CanonicalEvent::ItemCompleted {
            item: Item {
                id: t.id,
                scope: scope.clone(),
                parent: self.parent(scope),
                turn: t.turn,
                status,
                at_ms: t.at_ms,
                body,
            },
        });
    }

    /// A tool call or an update of one: its item, revised as the call
    /// changes, and its result once it ends. Returns its item.
    fn tool(
        &mut self,
        update: &Value,
        scope: &ScopeId,
        at: &StdoutLine<'_>,
        report_progress: bool,
        out: &mut Vec<CanonicalEvent>,
    ) -> Option<ItemId> {
        let call_id = update["toolCallId"].as_str()?;
        let id = ItemId::tool(self.run.seq, call_id);
        let parent = self.parent(scope);
        let child = match scope {
            ScopeId::Agent { task } => Some(task),
            _ => None,
        };
        let item = |body, turn| tool_item(&id, body, turn, at, scope, parent.clone());
        match self.tools.get_mut(call_id) {
            None => {
                // A new tool call means the turn went on past any failure.
                if child.is_none() {
                    self.failure = None;
                    self.denied_turn = None;
                }
                let body = self.dialect.tool(update);
                out.push(CanonicalEvent::ItemStarted {
                    id: id.clone(),
                    kind: body.kind(),
                    scope: scope.clone(),
                    parent: self.parent(scope),
                });
                out.push(item(body.clone(), self.turns.current()));
                if let Some(task) = child {
                    let kind = match &body {
                        ItemBody::ToolCall { tool, .. } => match tool {
                            ToolKind::Bash => StepKind::Command,
                            ToolKind::Read | ToolKind::WebFetch => StepKind::Read,
                            ToolKind::Edit | ToolKind::Write => StepKind::Edit,
                            ToolKind::Glob | ToolKind::Grep | ToolKind::WebSearch => {
                                StepKind::Search
                            }
                            _ => StepKind::Other,
                        },
                        _ => StepKind::Other,
                    };
                    out.push(CanonicalEvent::TaskStep {
                        task: task.clone(),
                        step: id.clone(),
                        kind: Some(kind),
                        state: StepState::Running,
                    });
                }
                self.tools.insert(
                    call_id.to_owned(),
                    Tool {
                        scope: scope.clone(),
                        state: ToolState::Active(Box::new(ActiveTool {
                            call: update.clone(),
                            body,
                            turn: self.turns.current(),
                            cancelled: false,
                        })),
                    },
                );
            }
            Some(tool) if tool.scope != *scope => return None,
            // An ended call's item is final.
            Some(Tool {
                state: ToolState::Done,
                ..
            }) => return Some(id),
            Some(Tool {
                state: ToolState::Active(active),
                ..
            }) => {
                let is_subagent = matches!(active.body, ItemBody::Subagent { .. });
                let diff = merge_in_place(&mut active.call, update, is_subagent);
                // Output can arrive without a status. Results and
                // permission requests report their own activity.
                let progress = report_progress
                    && match active.call["status"].as_str() {
                        Some("completed" | "failed") => false,
                        Some("in_progress") if diff.status_became_in_progress => true,
                        _ => diff.output_or_content_changed,
                    };
                let body_changed = if diff.body_inputs_changed {
                    let next = self.dialect.tool(&active.call);
                    if active.body != next {
                        active.body = next.clone();
                        out.push(item(next, active.turn));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !body_changed && progress && child.is_none() {
                    out.push(CanonicalEvent::WorkObserved {});
                }
            }
        }
        let tool = self.tools.get_mut(call_id).expect("inserted above");
        let ToolState::Active(active) = &tool.state else {
            return Some(id);
        };
        let exit_code = self.dialect.exit_code(&active.call);
        let outcome = match active.call["status"].as_str() {
            Some("completed") if exit_code.is_some_and(|code| code != 0) => ToolOutcome::Error,
            Some("completed") => ToolOutcome::Success,
            Some("failed") if active.cancelled => ToolOutcome::Interrupted,
            Some("failed") => ToolOutcome::Error,
            _ => return Some(id),
        };
        if child.is_none() && !active.cancelled && self.dialect.permission_denied(&active.call) {
            self.denied_turn = active.turn;
        }
        // Release both `call` and `body` from `self.tools` once the tool ends.
        let ToolState::Active(active) = std::mem::replace(&mut tool.state, ToolState::Done) else {
            unreachable!()
        };
        let ActiveTool { call, body, .. } = *active;
        if outcome == ToolOutcome::Success && self.dialect.background_shell(&call) {
            self.background_shell_ms = Some(at.at_ms());
        }
        if let Some(task) = child {
            out.push(CanonicalEvent::TaskStep {
                task: task.clone(),
                step: id.clone(),
                kind: None,
                state: if outcome == ToolOutcome::Success {
                    StepState::Done
                } else {
                    StepState::Failed
                },
            });
        }
        if let Some(task) = self
            .dialect
            .background_launch(self.run.seq, &call, &id, child, out)
        {
            self.launches.insert(task, id.clone());
            return Some(id);
        }
        let own = tool_output(update);
        // Only the final update's own output can be read back from its line.
        let readable = !own.is_empty();
        let output = if readable { own } else { tool_output(&call) };
        let (preview, cut) = preview(&output);
        let mut images = chasm_model::output_images(
            &chasm_model::encoded_images(&update["content"]),
            &at.position(self.run.seq),
        );
        // agy names the file it showed the model and sends no image.
        if images.is_empty()
            && let ItemBody::ToolCall { tool, input, .. } = &body
        {
            images = chasm_model::read_image(*tool, input, outcome);
        }
        out.push(CanonicalEvent::ItemResult {
            id: id.clone(),
            result: ToolResult {
                outcome,
                preview: preview.to_owned(),
                full: (cut && readable).then(|| at.position(self.run.seq)),
                patch: Vec::new(),
                exit_code,
                images,
            },
        });
        Some(id)
    }

    /// The item of a tool call the agent hasn't announced, as its
    /// permission request describes it.
    fn tool_body(&self, call: &Value, scope: &ScopeId) -> Option<ItemBody> {
        let id = call["toolCallId"].as_str()?;
        let tool = self.tools.get(id)?;
        if tool.scope != *scope {
            return None;
        }
        match &tool.state {
            ToolState::Active(active) => Some(active.body.clone()),
            ToolState::Done => None,
        }
    }

    /// Adds a prompt's share to the usage of its turn and the prompts it
    /// steered, and reports the sum.
    fn add_usage(&mut self, usage: &Value, out: &mut Vec<CanonicalEvent>) {
        if !usage.is_object() {
            return;
        }
        let n = |key: &str| usage[key].as_u64().unwrap_or(0);
        let u = &mut self.usage;
        u.input_tokens += n("inputTokens");
        u.output_tokens += n("outputTokens");
        u.cache_read_tokens += n("cachedReadTokens");
        u.cache_creation_tokens += n("cachedWriteTokens");
        u.context_window = self.window;
        out.push(CanonicalEvent::Usage {
            usage: self.usage.clone(),
        });
    }

    /// Remembers the display names of the models a session's model list
    /// (`available`) and its `model` config option (in `options`) name.
    fn learn_model_names(&mut self, options: &Value, available: &Value) {
        let listed = available
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| (&m["modelId"], &m["name"]));
        let option = options
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["id"] == "model" || o["category"] == "model")
            .flat_map(|o| o["options"].as_array().into_iter().flatten())
            .map(|o| (&o["value"], &o["name"]));
        for (id, name) in listed.chain(option) {
            if let (Some(id), Some(name)) = (id.as_str(), name.as_str())
                && !name.trim().is_empty()
            {
                self.model_names
                    .entry(id.to_owned())
                    .or_insert_with(|| name.to_owned());
            }
        }
    }

    /// Reports model `id`: by the ID if the agent listed its models,
    /// which name it, else by the name the agent gave it, else by its ID.
    /// `switched` when it changed during the session rather than being the
    /// one it opened with.
    fn set_model(&mut self, id: &str, switched: bool, out: &mut Vec<CanonicalEvent>) {
        if self.model.as_deref() == Some(id) {
            return;
        }
        self.model = Some(id.to_owned());
        let model = match self.lists_models {
            true => id,
            false => self.model_names.get(id).map_or(id, String::as_str),
        };
        // The reducer forgets the context of the model before.
        self.window = None;
        self.tokens = None;
        out.push(match switched {
            true => CanonicalEvent::ModelSwitched {
                model: model.to_owned(),
            },
            false => CanonicalEvent::Context {
                model: Some(model.to_owned()),
                tokens: None,
                window: None,
            },
        });
    }

    /// Starts a turn for output that arrives with none running: the agent
    /// went on by itself.
    fn ensure_turn(&mut self, out: &mut Vec<CanonicalEvent>) {
        if !self.turns.is_active() && !self.dialect.unbounded_wakes() {
            self.start_turn(TurnCause::Resume {}, out);
        }
    }

    fn start_turn(&mut self, cause: TurnCause, out: &mut Vec<CanonicalEvent>) -> TurnId {
        if !matches!(cause, TurnCause::Steer { .. }) {
            self.failure = None;
        }
        self.turns.start(cause, out)
    }

    /// Ends `turn`. A turn a later prompt steered ends on its own: its
    /// prompt is answered, and the steered turn goes on, unless no prompt
    /// is left to end it.
    fn end_turn(&mut self, turn: TurnId, outcome: TurnOutcome, out: &mut Vec<CanonicalEvent>) {
        if let Some(current) = self.turns.current().filter(|t| *t != turn) {
            out.push(CanonicalEvent::TurnEnded {
                turn,
                outcome: outcome.clone(),
            });
            if !self.prompts.is_empty() {
                return;
            }
            // The running turn has no prompt of its own (it started with
            // output, or its prompt failed), so the agent is done with it.
            return self.end_turn(current, outcome, out);
        }
        let status = match outcome {
            TurnOutcome::Interrupted {} => ItemStatus::Interrupted,
            _ => ItemStatus::Complete,
        };
        self.flush_text(status, out);
        self.turns.clear();
        self.failure = None;
        out.push(CanonicalEvent::TurnEnded { turn, outcome });
        if self.prompts.is_empty() {
            // A child can keep working and waiting for approval after
            // its parent's prompt returns.
            let mut open: Vec<Id> = self
                .asks
                .iter()
                .filter(|(_, ask)| !matches!(ask, Ask::Permission { child: Some(_), .. }))
                .map(|(id, _)| id.clone())
                .collect();
            open.sort_by_key(Id::text);
            for id in open {
                self.resolve(&id, Resolution::Cancelled {}, out);
            }
        }
    }

    /// A request's ID: a string ID as it is, a numeric one as `#<n>`, so
    /// the two kinds stay apart.
    fn request_id(&self, id: &Id) -> RequestId {
        RequestId {
            run: self.run.seq,
            provider: id.provider(),
        }
    }
}

fn scope_of(child: Option<&TaskId>) -> ScopeId {
    child.map_or(ScopeId::Main {}, |task| ScopeId::Agent {
        task: task.clone(),
    })
}

fn tool_item(
    id: &ItemId,
    body: ItemBody,
    turn: Option<TurnId>,
    at: &StdoutLine<'_>,
    scope: &ScopeId,
    parent: Option<ItemId>,
) -> CanonicalEvent {
    CanonicalEvent::ItemCompleted {
        item: Item {
            id: id.clone(),
            scope: scope.clone(),
            parent,
            turn,
            status: ItemStatus::Complete,
            at_ms: at.at_ms(),
            body,
        },
    }
}

fn error(message: &str) -> TurnOutcome {
    TurnOutcome::Error {
        message: message.to_owned(),
    }
}

/// The current value of the config option `id`.
fn option_value<'a>(options: &'a Value, id: &str) -> Option<&'a str> {
    options.as_array()?.iter().find(|o| o["id"] == id)?["currentValue"].as_str()
}

/// Commands sent during live sessions and short-lived discovery probes.
pub fn commands(update: &Value) -> Option<Vec<AgentCommand>> {
    if update["sessionUpdate"] != "available_commands_update" {
        return None;
    }
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    Some(
        update["availableCommands"]
            .as_array()?
            .iter()
            .filter_map(|c| {
                Some(AgentCommand {
                    kind: CommandKind::Command,
                    name: text(&c["name"])?,
                    description: text(&c["description"]),
                    argument_hint: text(&c["input"]["hint"]),
                    source: None,
                })
            })
            .collect(),
    )
}

/// The current model among ACP config options: the `model` option's value.
fn model_option(options: &Value) -> Option<&str> {
    options
        .as_array()?
        .iter()
        .find(|o| o["id"] == "model" || o["category"] == "model")?["currentValue"]
        .as_str()
}

struct MergeDiff {
    status_became_in_progress: bool,
    output_or_content_changed: bool,
    body_inputs_changed: bool,
}

/// Replaces the fields `update` sets in `call`, reporting what changed.
fn merge_in_place(call: &mut Value, update: &Value, is_subagent: bool) -> MergeDiff {
    let mut diff = MergeDiff {
        status_became_in_progress: false,
        output_or_content_changed: false,
        body_inputs_changed: false,
    };
    let (Value::Object(m), Value::Object(u)) = (call, update) else {
        return diff;
    };
    for (k, v) in u {
        if v.is_null() {
            continue;
        }
        let prev = m.get(k);
        if prev == Some(v) {
            continue;
        }
        match k.as_str() {
            "sessionUpdate" | "toolCallId" => {}
            "status" => {
                if v == "in_progress" {
                    diff.status_became_in_progress = true;
                }
                if is_subagent {
                    diff.body_inputs_changed = true;
                }
            }
            "rawOutput" => {
                diff.output_or_content_changed = true;
                if is_subagent
                    || v.get("metadata").is_some()
                    || prev.and_then(|o| o.get("metadata")).is_some()
                {
                    diff.body_inputs_changed = true;
                }
            }
            "content" => {
                diff.output_or_content_changed = true;
                if is_subagent {
                    diff.body_inputs_changed = true;
                }
            }
            _ => {
                diff.body_inputs_changed = true;
            }
        }
        if let Some(slot) = m.get_mut(k) {
            *slot = v.clone();
        } else {
            m.insert(k.clone(), v.clone());
        }
    }
    diff
}

fn deserialize_present<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = serde::de::IgnoredAny::deserialize(de)?;
    Ok(true)
}

#[derive(Deserialize)]
struct FastChunkFrame<'a> {
    #[serde(borrow)]
    jsonrpc: Cow<'a, str>,
    #[serde(default, deserialize_with = "deserialize_present")]
    id: bool,
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[serde(borrow)]
    params: FastChunkParams<'a>,
}

#[derive(Deserialize)]
struct FastChunkParams<'a> {
    #[serde(borrow, rename = "sessionId", default)]
    session_id: Option<Cow<'a, str>>,
    #[serde(rename = "_meta", default, deserialize_with = "deserialize_present")]
    has_meta: bool,
    #[serde(borrow)]
    update: FastChunkUpdate<'a>,
}

#[derive(Deserialize)]
struct FastChunkUpdate<'a> {
    #[serde(borrow, rename = "sessionUpdate")]
    session_update: Cow<'a, str>,
    #[serde(borrow, rename = "messageId", default)]
    message_id: Option<Cow<'a, str>>,
    #[serde(rename = "_meta", default, deserialize_with = "deserialize_present")]
    has_meta: bool,
    #[serde(borrow)]
    content: FastChunkContent<'a>,
}

#[derive(Deserialize)]
struct FastChunkContent<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    text: Cow<'a, str>,
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

impl<D: Dialect> AcpMapper<D> {
    /// Typed fast path for high-frequency `session/update` text/thought chunks.
    /// Falls back to the full `Value` path whenever metadata, session mismatch,
    /// active `session/load`, or any unexpected shape is present.
    fn try_fast_chunk(
        &mut self,
        text: &[u8],
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        if !contains_bytes(text, b"_chunk")
            || self.calls.values().any(|c| matches!(c, Call::Load(_)))
        {
            return false;
        }
        let Ok(frame) = serde_json::from_slice::<FastChunkFrame<'_>>(text) else {
            return false;
        };
        if frame.id
            || frame.jsonrpc != "2.0"
            || frame.method != "session/update"
            || frame.params.has_meta
            || frame.params.update.has_meta
            || frame.params.update.content.kind != "text"
        {
            return false;
        }
        if let Some(session) = self.run.session()
            && frame.params.session_id.as_deref() != Some(session)
        {
            return false;
        }
        let reasoning = match frame.params.update.session_update.as_ref() {
            "agent_message_chunk" => false,
            "agent_thought_chunk" => true,
            _ => return false,
        };
        self.chunk(
            &ScopeId::Main {},
            reasoning,
            frame.params.update.message_id.as_deref(),
            &frame.params.update.content.text,
            at,
            out,
        );
        true
    }
}

/// What a tool's final update says it output: its text content, else its
/// raw output as text, else the files it changed.
pub fn tool_output(update: &Value) -> String {
    let content = update["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|c| c["content"]["text"].as_str())
        .collect();
    if !texts.is_empty() {
        return texts.join("\n");
    }
    let raw = &update["rawOutput"];
    if let Some(text) = raw.as_str().or_else(|| {
        ["output", "combinedOutput", "stdout"]
            .iter()
            .find_map(|k| raw[k].as_str())
    }) {
        return text.to_owned();
    }
    content
        .iter()
        .filter(|c| c["type"] == "diff")
        .filter_map(|c| c["path"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Image `index` of those in the update `line` ending tool call `call_id`.
pub fn tool_image(line: &[u8], call_id: &str, index: usize) -> Option<Vec<u8>> {
    let msg: Value = serde_json::from_slice(line.trim_ascii_end()).ok()?;
    let update = &msg["params"]["update"];
    if update["toolCallId"] != call_id {
        return None;
    }
    chasm_model::encoded_images(&update["content"])
        .get(index)?
        .bytes()
}

/// The whole output of tool call `call_id`, if `line` is the update
/// ending it. A tool's result item points at that line when its preview
/// is cut short.
pub fn line_tool_output(line: &[u8], call_id: &str) -> Option<String> {
    let msg: Value = serde_json::from_slice(line.trim_ascii_end()).ok()?;
    let update = &msg["params"]["update"];
    (msg["method"] == "session/update"
        && update["toolCallId"] == call_id
        && matches!(update["status"].as_str(), Some("completed" | "failed")))
    .then(|| tool_output(update))
}

#[cfg(test)]
mod tests;
