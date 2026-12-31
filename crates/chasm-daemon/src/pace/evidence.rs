//! What each harness's evidence tells of its turns, model calls and tools.

use std::borrow::Cow;

use chasm_model::Harness;
use memchr::memmem;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::{Began, Sought, State};

/// A write of chasm's to the agent that a measure needs.
pub(super) enum Write {
    /// The answer to the agent's request of this ID.
    Answer(String),
    /// A prompt for the agent's session of this ID.
    Prompt(String),
}

fn has(line: &[u8], needle: &str) -> bool {
    memmem::find(line, needle.as_bytes()).is_some()
}

fn any(line: &[u8], needles: &[&str]) -> bool {
    needles.iter().any(|needle| has(line, needle))
}

/// Whether `line` says what `needle` is near its start, where every harness
/// says what a line is.
fn starts(line: &[u8], needle: &str) -> bool {
    has(&line[..line.len().min(200)], needle)
}

fn id(of: &Value) -> Option<String> {
    match of {
        Value::Null => None,
        Value::String(id) => Some(id.clone()),
        id => Some(id.to_string()),
    }
}

/// What `payload`, which chasm wrote to an agent of `harness`, means here.
pub(super) fn write(harness: Harness, payload: &[u8]) -> Option<Write> {
    let needles: &[&str] = match harness {
        Harness::Claude => &["\"control_response\""],
        Harness::Pi => &["\"extension_ui_response\""],
        Harness::Codex => &["\"result\"", "\"error\""],
        Harness::Agy | Harness::OpenCode => &["\"result\"", "\"error\"", "\"session/prompt\""],
    };
    if !any(payload, needles) {
        return None;
    }
    let msg: Value = serde_json::from_slice(payload).ok()?;
    match harness {
        Harness::Claude => id(&msg["response"]["request_id"]).map(Write::Answer),
        Harness::Pi => id(&msg["id"]).map(Write::Answer),
        _ if msg["method"] == "session/prompt" => {
            id(&msg["params"]["sessionId"]).map(Write::Prompt)
        }
        _ if msg["method"].is_null() => id(&msg["id"]).map(Write::Answer),
        _ => None,
    }
}

impl State {
    pub(super) fn wrote(&mut self, harness: Harness, write: Write, at: i64) {
        match write {
            Write::Answer(id) => self.wait_done(&id, at),
            Write::Prompt(of) => {
                if self.turn.busy {
                    self.end_turn(at);
                }
                match harness {
                    Harness::OpenCode => {
                        self.turn.busy = true;
                        self.sought.push(Sought {
                            of: of.clone(),
                            from: at,
                            ..Sought::default()
                        });
                    }
                    _ => self.ask(at),
                }
                self.main = Some(of);
            }
        }
    }

    pub(super) fn line(&mut self, harness: Harness, line: &[u8], at: i64) {
        match harness {
            Harness::Claude => self.claude(line, at),
            Harness::Pi => self.pi(line, at),
            Harness::Codex => self.codex(line, at),
            Harness::Agy | Harness::OpenCode => self.acp(harness, line, at),
        };
    }

    fn claude(&mut self, line: &[u8], at: i64) -> Option<()> {
        #[derive(Deserialize)]
        struct Line<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(borrow, default)]
            subtype: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            status: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            parent_tool_use_id: Option<Cow<'a, str>>,
            #[serde(default)]
            ttft_ms: Option<f64>,
            #[serde(borrow, default)]
            request_id: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            request: Option<Request<'a>>,
            #[serde(borrow, default)]
            event: Option<Event<'a>>,
            #[serde(borrow, default)]
            message: Option<Message<'a>>,
        }
        #[derive(Deserialize)]
        struct Request<'a> {
            #[serde(borrow)]
            subtype: Cow<'a, str>,
        }
        #[derive(Deserialize)]
        struct Event<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(default)]
            usage: Option<Usage>,
        }
        #[derive(Deserialize)]
        struct Usage {
            #[serde(default)]
            output_tokens: Option<u64>,
        }
        #[derive(Deserialize)]
        struct Message<'a> {
            #[serde(borrow, default)]
            content: Option<&'a RawValue>,
        }
        #[derive(Deserialize)]
        struct Block<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(borrow, default)]
            id: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            tool_use_id: Option<Cow<'a, str>>,
        }
        const TELLS: &[&str] = &[
            "\"message_start\"",
            "\"content_block_start\"",
            "\"message_delta\"",
            "\"tool_use\"",
            "\"tool_result\"",
            "\"status\"",
            "\"can_use_tool\"",
            "\"control_cancel_request\"",
            "\"result\"",
        ];
        if starts(line, "\"content_block_delta\"") || !any(line, TELLS) {
            return None;
        }
        let msg: Line = serde_json::from_slice(line).ok()?;
        if msg.parent_tool_use_id.is_some() {
            return None;
        }
        match &*msg.kind {
            "system" if msg.subtype.as_deref() == Some("status") => match msg.status.as_deref() {
                Some("compacting") => {
                    self.turn.busy = true;
                    self.turn.compacting.get_or_insert(at);
                }
                status => {
                    self.compacted(at);
                    if status == Some("requesting") {
                        self.ask(at);
                    }
                }
            },
            "stream_event" => {
                let event = msg.event?;
                match &*event.kind {
                    // Claude says how long the request that was answered
                    // took, without those tried before it.
                    "message_start" => match msg.ttft_ms {
                        Some(ms) => self.ask(at - ms as i64),
                        None if self.turn.call.is_none() => self.asked_before(at),
                        None => {}
                    },
                    "content_block_start" => self.first(at),
                    "message_delta" => {
                        self.answered(at, event.usage.and_then(|usage| usage.output_tokens));
                    }
                    _ => {}
                }
            }
            "assistant" | "user" => {
                let content = msg.message?.content?.get();
                for block in serde_json::from_str::<Vec<Block>>(content).ok()? {
                    match (&*block.kind, block.id, block.tool_use_id) {
                        ("tool_use", Some(id), _) => self.tool(&id, at),
                        ("tool_result", _, Some(id)) => self.tool_done(&id, at),
                        _ => {}
                    }
                }
            }
            "control_request" if msg.request?.subtype == "can_use_tool" => {
                self.wait(msg.request_id?.into_owned(), at);
            }
            "control_cancel_request" => self.wait_done(&msg.request_id?, at),
            "result" => self.end_turn(at),
            _ => {}
        }
        Some(())
    }

    fn pi(&mut self, line: &[u8], at: i64) -> Option<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Line<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(borrow, default)]
            id: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            method: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            tool_call_id: Option<Cow<'a, str>>,
            #[serde(borrow, default)]
            message: Option<Message<'a>>,
        }
        #[derive(Deserialize)]
        struct Message<'a> {
            #[serde(borrow, default)]
            role: Cow<'a, str>,
            #[serde(default)]
            usage: Option<Usage>,
        }
        #[derive(Deserialize)]
        struct Usage {
            #[serde(default)]
            output: u64,
            #[serde(default)]
            reasoning: u64,
        }
        if starts(line, "\"type\":\"message_update\"") {
            let call = self
                .turn
                .call
                .as_mut()
                .filter(|call| call.first.is_none())?;
            call.first = Some(at);
            if call.began == Began::Unclear {
                return Some(());
            }
            call.began = if has(line, "\"type\":\"thinking_") {
                Began::Thought
            } else if has(line, "\"type\":\"toolcall_") {
                Began::Tool
            } else {
                Began::Text
            };
            return Some(());
        }
        if starts(line, "\"type\":\"tool_execution_update\"") {
            return None;
        }
        let msg: Line = serde_json::from_slice(line).ok()?;
        let assistant = |m: &Message| m.role == "assistant";
        match &*msg.kind {
            // What goes into a request comes before it.
            "agent_start" | "turn_start" if self.turn.call.is_none() => {
                self.turn.busy = true;
                (self.turn.ready, self.turn.unclear) = (Some(at), false);
            }
            "entry_appended" if self.turn.busy && self.turn.call.is_none() => {
                (self.turn.ready, self.turn.unclear) = (Some(at), true);
            }
            "message_start" if msg.message.as_ref().is_some_and(assistant) => {
                let ready = self.turn.ready.take();
                self.ask(ready.unwrap_or(at));
                if let Some(call) = self.turn.call.as_mut().filter(|_| self.turn.unclear) {
                    call.began = Began::Unclear;
                }
            }
            "message_end" => match msg.message {
                Some(m) if assistant(&m) => {
                    if let (Some(call), Some(usage)) = (&mut self.turn.call, &m.usage) {
                        call.check(usage.reasoning);
                    }
                    self.answered(at, m.usage.map(|usage| usage.output));
                }
                _ if self.turn.call.is_none() => {
                    (self.turn.ready, self.turn.unclear) = (Some(at), false);
                }
                _ => {}
            },
            "tool_execution_start" => self.tool(&msg.tool_call_id?, at),
            "tool_execution_end" => self.tool_done(&msg.tool_call_id?, at),
            "compaction_start" => {
                self.turn.compacting.get_or_insert(at);
            }
            "compaction_end" => self.compacted(at),
            "extension_ui_request" => {
                let asks = ["select", "confirm", "input", "editor"];
                if msg.method.is_some_and(|m| asks.contains(&&*m)) {
                    self.wait(msg.id?.into_owned(), at);
                }
            }
            "agent_end" => self.end_turn(at),
            _ => {}
        }
        Some(())
    }

    fn codex(&mut self, line: &[u8], at: i64) -> Option<()> {
        const TELLS: &[&str] = &[
            "\"turn/started\"",
            "\"turn/completed\"",
            "\"thread/tokenUsage/updated\"",
            "/requestApproval\"",
            "/requestUserInput\"",
            "\"model\":",
        ];
        if starts(line, "elta\"") || !any(line, TELLS) {
            return None;
        }
        let msg: Value = serde_json::from_slice(line).ok()?;
        let params = &msg["params"];
        let Some(method) = msg["method"].as_str() else {
            // The answer that opens a thread names its model.
            let result = &msg["result"];
            if result["model"].is_string() {
                let thread = id(&result["thread"]["id"])?;
                if let Some(path) = result["thread"]["path"].as_str() {
                    (self.rollouts.entry(thread.clone()))
                        .or_insert_with(|| super::own::Rollout::at(path.into()));
                }
                self.main = Some(thread);
                self.total = 0;
            }
            return Some(());
        };
        if params["threadId"].as_str() != self.main.as_deref() {
            return None;
        }
        match method {
            "turn/started" => {
                self.turn.busy = true;
                self.sought.push(Sought {
                    of: self.main.clone()?,
                    turn: id(&params["turn"]["id"])?,
                    from: at,
                    ..Sought::default()
                });
            }
            "turn/completed" => self.end_turn(at),
            "thread/tokenUsage/updated" => {
                let total = params["tokenUsage"]["total"]["totalTokens"].as_u64()?;
                let turn = self.sought.last().filter(|s| s.to.is_none())?;
                // A resumed thread first repeats where it stood.
                if params["turnId"] == *turn.turn && total != self.total {
                    self.answered(at, None);
                }
                self.total = total;
            }
            _ if method.ends_with("/requestApproval") || method.ends_with("/requestUserInput") => {
                self.wait(id(&msg["id"])?, at);
            }
            _ => {}
        }
        Some(())
    }

    fn acp(&mut self, harness: Harness, line: &[u8], at: i64) -> Option<()> {
        const TELLS: &[&str] = &[
            "_chunk\"",
            "\"tool_call",
            "\"turnUsage\"",
            "\"stopReason\"",
            "\"session/request_permission\"",
            "\"elicitation/create\"",
        ];
        if !any(line, TELLS) {
            return None;
        }
        let msg: Value = serde_json::from_slice(line).ok()?;
        if msg["result"]["stopReason"].is_string() {
            self.end_turn(at);
            return Some(());
        }
        let params = &msg["params"];
        match msg["method"].as_str()? {
            "session/request_permission" | "elicitation/create" => {
                self.wait(id(&msg["id"])?, at);
                return Some(());
            }
            "session/update" if params["sessionId"].as_str() == self.main.as_deref() => {}
            _ => return None,
        }
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str()?;
        if harness == Harness::OpenCode {
            // Its own files have the rest.
            self.turn.called |= self.turn.busy;
            return Some(());
        }
        match kind {
            "tool_call" | "tool_call_update" => {
                let tool = update["toolCallId"].as_str()?;
                match update["status"].as_str() {
                    Some("completed" | "failed") => {
                        self.tool_done(tool, at);
                        self.maybe_ask(at);
                    }
                    Some(_) if !self.turn.tools.contains_key(tool) => {
                        // The last call's answer had this one too, or the one
                        // under way ends here.
                        self.cut(at);
                        self.tool(tool, at);
                    }
                    _ => {}
                }
            }
            "agent_message_chunk" | "agent_thought_chunk" => {
                if let Some(call) = &mut self.turn.call {
                    call.unsure = false;
                }
            }
            "usage_update" if update["_meta"]["antigravity"]["turnUsage"].is_object() => {
                self.answered(at, None);
                self.maybe_ask(at);
            }
            _ => {}
        }
        Some(())
    }

    /// The model is asked again at `at`, if the turn goes on and no more
    /// tools of its last answer start.
    fn maybe_ask(&mut self, at: i64) {
        let sure = self.turn.call.is_some_and(|call| !call.unsure);
        if self.turn.busy && self.turn.tools.is_empty() && !sure {
            self.ask(at);
            if let Some(call) = &mut self.turn.call {
                call.unsure = true;
            }
        }
    }
}
