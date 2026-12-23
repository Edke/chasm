//! Protects private provider messages before they reach the spool.

use std::sync::LazyLock;

use chasm_run::lines::{LineSplitter, Record};
use chasm_run::session_dir::Redaction;
use memchr::memmem;
use serde_json::{Map, Value};

type PrivateReply = (Option<String>, chasm_shim_protocol::PrivateLine);

/// Claude's streaming input error can quote the offending stdin line.
/// Only buffer a JSON candidate following that diagnostic. Ordinary stderr
/// passes through as it arrives, even without a newline or valid UTF-8.
#[derive(Default)]
pub(crate) struct ClaudeInputError {
    matched: usize,
    candidate: Vec<u8>,
    depth: usize,
    quoted: bool,
    escaped: bool,
}

impl ClaudeInputError {
    pub(crate) fn feed(&mut self, bytes: &[u8], eof: bool) -> Vec<u8> {
        const PREFIX: &[u8] = b"Error parsing streaming input line: ";
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            if self.matched == PREFIX.len() {
                if byte != b'\n' && (byte == b'{' || !self.candidate.is_empty()) {
                    self.candidate.push(byte);
                    // Find the closing brace without parsing the whole
                    // buffered object again for every read.
                    match byte {
                        _ if self.escaped => self.escaped = false,
                        b'\\' if self.quoted => self.escaped = true,
                        b'"' => self.quoted = !self.quoted,
                        b'{' if !self.quoted => self.depth += 1,
                        b'}' if !self.quoted => self.depth -= 1,
                        _ => {}
                    }
                    if self.depth == 0 || self.candidate.len() == chasm_shim_protocol::MAX_WRITE {
                        self.flush(&mut out);
                    }
                    continue;
                }
                self.flush(&mut out);
            }
            out.push(byte);
            // Only the first byte of the prefix is an uppercase E.
            if byte == PREFIX[self.matched] {
                self.matched += 1;
            } else {
                self.matched = usize::from(byte == PREFIX[0]);
            }
        }
        if eof {
            self.flush(&mut out);
        }
        out
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        if self.depth == 0
            && !self.candidate.is_empty()
            && let Ok(frame) = serde_json::from_slice(&self.candidate)
            && private_claude_input(&frame)
        {
            out.extend_from_slice(b"[private input]");
        } else {
            out.extend_from_slice(&self.candidate);
        }
        *self = Self::default();
    }
}

fn private_claude_input(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("control_request") => {
            frame["request_id"]
                .as_str()
                .is_some_and(|id| id.starts_with(chasm_shim_protocol::PRIVATE_PREFIX))
                && frame["request"]["subtype"] == "mcp_oauth_callback_url"
                && frame["request"]["callbackUrl"].is_string()
        }
        Some("control_response") => {
            let reply = &frame["response"]["response"];
            frame["response"]["request_id"].is_string()
                && frame["response"]["subtype"] == "success"
                && reply["action"] == "accept"
                && reply["content"].is_object()
        }
        _ => false,
    }
}

/// Takes stdout in pieces and gives back its complete lines, each cut down
/// by the rule it matches. Bytes of a line that isn't complete wait for its
/// end, so nothing of a line is spooled before it can be judged. A line
/// that can't be judged, as it isn't a JSON object or is over
/// [`MAX_LINE`](chasm_run::lines::MAX_LINE), is spooled as a [`withheld`]
/// note instead. A blank one holds nothing and passes.
pub(crate) struct Redactor {
    pub(crate) private: Vec<PrivateReply>,
    pub(crate) interactions: Interactions,
    pub(crate) pi_mcp: PiMcp,
    rules: Vec<Redaction>,
    splitter: LineSplitter,
}

impl Redactor {
    pub(crate) fn new(rules: &[Redaction]) -> Self {
        Self::with_splitter(rules, LineSplitter::default())
    }

    fn with_splitter(rules: &[Redaction], splitter: LineSplitter) -> Self {
        Self {
            private: Vec::new(),
            interactions: Default::default(),
            pi_mcp: PiMcp::default(),
            rules: rules.to_vec(),
            splitter,
        }
    }

    /// Whether any line is held back to be judged.
    pub(crate) fn active(&self) -> bool {
        !self.rules.is_empty()
    }

    /// The complete lines that `bytes` finishes, as they are to be spooled.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let rules = &self.rules;
        self.splitter.push(bytes, |_, record| {
            out.extend(judge(
                rules,
                record,
                &mut self.private,
                &mut self.interactions,
                &mut self.pi_mcp,
            ))
        });
        out
    }

    /// What is left at the end of the output: a last line with no newline.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let out = match self.splitter.tail() {
            Some((_, record)) => judge(
                &self.rules,
                record,
                &mut self.private,
                &mut self.interactions,
                &mut self.pi_mcp,
            ),
            None => Vec::new(),
        };
        self.splitter = LineSplitter::at(self.splitter.next());
        out
    }
}

/// The shim outlives controller connections. Only an opaque handle is
/// spooled, so reconnecting can recover the question but never replay consent.
#[derive(Default)]
pub(crate) struct Interactions {
    pub pending: std::collections::BTreeMap<String, Value>,
    pub refusals: Vec<u8>,
    pub delivering: std::collections::BTreeMap<String, String>,
    user_message: Option<String>,
}

pub(crate) fn marker(handle: &str, outcome: &str) -> Vec<u8> {
    format!(
        "{}\n",
        serde_json::json!({"chasm_interaction":handle,"outcome":outcome})
    )
    .into_bytes()
}

use chasm_run::interaction::{Cancellation, cancel};

impl Interactions {
    fn retire(&mut self, matches: impl FnMut(&Value) -> bool) -> Vec<u8> {
        self.resolve("cancel", matches)
    }

    fn resolve(&mut self, outcome: &str, mut matches: impl FnMut(&Value) -> bool) -> Vec<u8> {
        let mut out = Vec::new();
        self.pending.retain(|handle, msg| {
            if !matches(msg) {
                return true;
            }
            out.extend(marker(handle, outcome));
            false
        });
        out
    }

    /// Codex can wait for answers before processing turn/interrupt.
    /// Keep provider IDs out of the outbox and the durable stdin log.
    pub(crate) fn interrupt(&mut self, payload: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut replies = Vec::new();
        let mut markers = Vec::new();
        static USER: LazyLock<memmem::Finder<'static>> =
            LazyLock::new(|| memmem::Finder::new(br#""user""#));
        if !self.pending.is_empty() || USER.find(payload).is_some() {
            for line in payload.split(|b| *b == b'\n') {
                let Ok(msg) = serde_json::from_slice::<Value>(line) else {
                    continue;
                };
                if msg["type"] == "user" {
                    self.user_message = msg["uuid"].as_str().map(str::to_owned);
                }
                if msg["type"] == "control_request" && msg["request"]["subtype"] == "interrupt" {
                    let targets = &msg["request"]["for_user_message_uuids"];
                    if targets.is_null()
                        || targets.as_array().is_some_and(|ids| {
                            ids.iter().any(|id| {
                                id.is_string() && id.as_str() == self.user_message.as_deref()
                            })
                        })
                    {
                        markers.extend(self.retire(|old| old.get("request_id").is_some()));
                    }
                }
                if msg["method"] != "turn/interrupt" {
                    continue;
                }
                let p = &msg["params"];
                markers.extend(self.retire(|old| {
                    let target = &old["params"];
                    if old.get("id").is_some()
                        && target["threadId"] == p["threadId"]
                        && (target["turnId"].is_null() || target["turnId"] == p["turnId"])
                    {
                        replies.extend(
                            format!("{}\n", cancel(old, Cancellation::Interrupted)).as_bytes(),
                        );
                        return true;
                    }
                    false
                }));
            }
        }
        (replies, markers)
    }

    pub(crate) fn disconnect(&mut self) -> Vec<u8> {
        self.retire(|_| true)
    }

    fn capture(&mut self, msg: &Value, line: &[u8], supported: bool) -> Option<Vec<u8>> {
        let method = msg["method"].as_str();
        let kind = msg["type"].as_str();
        let req = &msg["request"];
        let response = &msg["response"]["response"];
        // Providers can echo private requests or answers. Only the shim emits markers.
        if msg.get("chasm_interaction").is_some()
            || (kind == Some("control_request")
                && (req["subtype"] == "mcp_oauth_callback_url"
                    || msg["request_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with(chasm_shim_protocol::PRIVATE_PREFIX))))
            || (msg.get("id").is_some()
                && (matches!(
                    msg["result"]["action"].as_str(),
                    Some("accept" | "decline" | "cancel")
                ) || (msg["result"]["permissions"].is_object()
                    && msg["result"]["scope"].is_string())))
        {
            return Some(vec![]);
        }
        if kind == Some("control_response")
            && (response.get("action").is_some()
                || matches!(
                    response["behavior"].as_str(),
                    Some("completed" | "cancelled")
                ))
        {
            let outcome = match response["action"].as_str() {
                Some("accept") => "accept",
                Some("decline") => "decline",
                _ if response["behavior"] == "completed" => "accept",
                _ => "cancel",
            };
            return Some(self.resolve(outcome, |old| {
                old.get("request_id").is_some()
                    && old["request_id"] == msg["response"]["request_id"]
            }));
        }
        // Other attached clients can declare their own dialogs. Even a
        // cancellation from us would settle one of their requests.
        if kind == Some("control_request")
            && req["subtype"] == "request_user_dialog"
            && !req["dialog_kind"]
                .as_str()
                .is_some_and(|k| chasm_shim_protocol::CLAUDE_DIALOGS.contains(&k))
        {
            return Some(vec![]);
        }
        let claude = kind == Some("control_request")
            && matches!(
                req["subtype"].as_str(),
                Some("elicitation" | "request_user_dialog")
            );
        if claude
            || matches!(
                method,
                Some("mcpServer/elicitation/request" | "item/permissions/requestApproval")
            )
        {
            let field = if claude { "request_id" } else { "id" };
            let id = &msg[field];
            if !(id.is_string() || (!claude && id.is_i64())) {
                return Some(vec![]);
            }
            let mut out = self.retire(|old| old[field] == *id);
            if !supported || self.pending.len() >= 64 {
                self.refusals
                    .extend(format!("{}\n", cancel(msg, Cancellation::NonInteractive)).as_bytes());
                return Some(out);
            }
            // Keep only enough of an oversized request to allow cancellation.
            let request = if line.len() <= 1024 * 1024 {
                msg.clone()
            } else if claude {
                serde_json::json!({"type":kind,"request_id":id,"request":{"subtype":req["subtype"]}})
            } else {
                serde_json::json!({"method":method,"id":id,"params":{"threadId":msg["params"]["threadId"],"turnId":msg["params"]["turnId"]}})
            };
            let handle = format!(
                "interaction-{}",
                chasm_run::session_dir::new_run_token().expect("random interaction id")
            );
            out.extend(marker(&handle, "open"));
            self.pending.insert(handle, request);
            return Some(out);
        }
        let params = &msg["params"];
        if kind == Some("system") && msg["subtype"] == "elicitation_complete" {
            return Some(self.retire(|old| {
                msg["elicitation_id"].is_string()
                    && msg["mcp_server_name"].is_string()
                    && old["request"]["mode"] == "url"
                    && old["request"]["elicitation_id"] == msg["elicitation_id"]
                    && old["request"]["mcp_server_name"] == msg["mcp_server_name"]
            }));
        }
        let mut closed = match (kind, method) {
            (Some("control_cancel_request"), _) => self
                .retire(|v| v.get("request_id").is_some() && v["request_id"] == msg["request_id"]),
            (_, Some("serverRequest/resolved")) => {
                self.retire(|v| v.get("id").is_some() && v["id"] == params["requestId"])
            }
            (Some("result"), _) => {
                self.user_message = None;
                self.retire(|v| v.get("request_id").is_some())
            }
            (_, Some("turn/completed")) => self.retire(|v| {
                v["params"]["threadId"] == params["threadId"]
                    && v["params"]["turnId"].is_string()
                    && v["params"]["turnId"] == params["turn"]["id"]
            }),
            _ => return None,
        };
        if closed.is_empty() {
            return None;
        }
        if kind != Some("control_cancel_request") && method != Some("serverRequest/resolved") {
            closed.extend(line);
        }
        Some(closed)
    }
}

/// Private RPC state for Pi's built-in `/mcp` command. A private prompt
/// to `/mcp` answers with ordinary `extension_ui_request` lines whose IDs
/// are not private; these are routed to the controller instead of the
/// spool, and the shim answers the controller's private call in their place.
#[derive(Default)]
pub(crate) struct PiMcp {
    commands: std::collections::BTreeMap<String, PiCommand>,
}

struct PiCommand {
    kind: PiKind,
    /// Status: informational notifications seen while the command runs.
    buffered: Vec<Value>,
    /// Login: the notify carrying the authorization URL.
    url_message: Option<String>,
    /// Login: the input dialog's Pi ID, once it asked for the redirect URL.
    dialog: Option<String>,
    /// Login: whether the initial private call has been answered.
    result_sent: bool,
    /// Login: the private callback call waiting for Pi's completion notice.
    callback_id: Option<String>,
    last_error: Option<String>,
}

enum PiKind {
    Status,
    Login { name: String },
}

fn valid_pi_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn push_line(out: &mut Vec<u8>, msg: &Value) {
    out.extend(serde_json::to_vec(msg).expect("a JSON value encodes"));
    out.push(b'\n');
}

fn private_reply(private: &mut Vec<PrivateReply>, id: &str, result: Value) {
    let frame = serde_json::json!({"id": id, "result": result});
    private.push((
        Some(id.to_owned()),
        chasm_shim_protocol::PrivateLine(
            serde_json::to_vec(&frame).expect("a JSON value encodes"),
        ),
    ));
}

fn mcp_login_error(message: &str) -> bool {
    message == "Sign-in cancelled."
        || message.starts_with("Sign-in failed:")
        || message.starts_with("Signed in, but ")
        || message
            == "No enabled MCP server uses OAuth. Only HTTP servers without an Authorization header do."
}

impl PiMcp {
    /// Starts tracking private Pi command `id`, as the private frame asks.
    pub(crate) fn start(&mut self, id: &str, frame: &Value) -> bool {
        if self.commands.len() >= 32 {
            return false;
        }
        let kind = match frame["chasm"]["mcp"].as_str() {
            Some("status") => PiKind::Status,
            Some("login") => match frame["chasm"]["server"].as_str() {
                Some(name) if valid_pi_server_name(name) => PiKind::Login {
                    name: name.to_owned(),
                },
                _ => return false,
            },
            _ => return false,
        };
        // A new command supersedes stale bookkeeping of its own kind.
        match &kind {
            PiKind::Status => {
                self.commands
                    .retain(|_, c| !matches!(c.kind, PiKind::Status));
            }
            PiKind::Login { name } => {
                self.commands.retain(|_, c| {
                    !matches!(&c.kind, PiKind::Login { name: old } if old == name)
                });
            }
        }
        self.commands.insert(
            id.to_owned(),
            PiCommand {
                kind,
                buffered: Vec::new(),
                url_message: None,
                dialog: None,
                result_sent: false,
                callback_id: None,
                last_error: None,
            },
        );
        true
    }

    /// Translates a private paste of the redirect URL into Pi's answer to
    /// its login dialog, if `dialog` is one this shim is tracking.
    pub(crate) fn callback_line(
        &mut self,
        request_id: &str,
        dialog: &str,
        value: Option<&str>,
    ) -> Option<Vec<u8>> {
        let value = value?;
        let cmd = self.commands.values_mut().find(|c| {
            matches!(c.kind, PiKind::Login { .. })
                && c.dialog.as_deref() == Some(dialog)
                && c.result_sent
                && c.callback_id.is_none()
        })?;
        cmd.callback_id = Some(request_id.to_owned());
        let line = serde_json::json!({
            "type": "extension_ui_response",
            "id": dialog,
            "value": value,
        });
        Some(format!("{line}\n").into_bytes())
    }

    /// Handles a line of Pi's output. Returns the bytes to spool, or `None`
    /// when the line is to be judged normally.
    pub(crate) fn handle(
        &mut self,
        msg: &Value,
        private: &mut Vec<PrivateReply>,
    ) -> Option<Vec<u8>> {
        match msg["type"].as_str() {
            Some("extension_ui_request") => self.ui(msg, private),
            Some("response") => self.response(msg, private),
            _ => None,
        }
    }

    fn response(&mut self, msg: &Value, private: &mut Vec<PrivateReply>) -> Option<Vec<u8>> {
        let id = msg["id"].as_str()?;
        if !self.commands.contains_key(id) {
            return None;
        }
        let mut cmd = self.commands.remove(id)?;
        let mut out = Vec::new();
        let ok = msg["success"] == true;
        match cmd.kind {
            PiKind::Status => {
                if ok {
                    let status = cmd.buffered.pop();
                    for notify in cmd.buffered {
                        push_line(&mut out, &notify);
                    }
                    let result = match status {
                        Some(notify) => serde_json::json!({"notify": notify}),
                        None => {
                            serde_json::json!({"error": "Pi gave no MCP status"})
                        }
                    };
                    private_reply(private, id, result);
                } else {
                    for notify in cmd.buffered {
                        push_line(&mut out, &notify);
                    }
                    let error = msg["error"]
                        .as_str()
                        .filter(|e| !e.trim().is_empty())
                        .unwrap_or("Pi refused /mcp")
                        .to_owned();
                    private_reply(private, id, serde_json::json!({"error": error}));
                }
                Some(out)
            }
            PiKind::Login { .. } => {
                for notify in cmd.buffered {
                    push_line(&mut out, &notify);
                }
                if !cmd.result_sent {
                    let error = cmd
                        .last_error
                        .or_else(|| msg["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| "Pi gave no MCP sign-in URL".into());
                    private_reply(private, id, serde_json::json!({"error": error}));
                } else if let Some(callback) = cmd.callback_id.take() {
                    let error = cmd
                        .last_error
                        .or_else(|| msg["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| "Pi sign-in did not complete".into());
                    private_reply(
                        private,
                        &callback,
                        serde_json::json!({"signed_in": false, "message": error}),
                    );
                }
                Some(out)
            }
        }
    }

    fn ui(
        &mut self,
        msg: &Value,
        private: &mut Vec<PrivateReply>,
    ) -> Option<Vec<u8>> {
        let method = msg["method"].as_str().unwrap_or_default();
        let message = msg["message"].as_str().unwrap_or_default();
        let login_key = self.commands.iter().find_map(|(key, cmd)| {
            let PiKind::Login { name } = &cmd.kind else {
                return None;
            };
            let matching = match method {
                "input" => msg["title"].as_str().is_some_and(|title| {
                    title.starts_with(&format!("Waiting for sign-in to \"{name}\""))
                }),
                "notify" => {
                    message.starts_with(&format!(
                        "Sign in to MCP server \"{name}\" in your browser:\n"
                    )) || message
                        .starts_with(&format!("Signed in to MCP server \"{name}\""))
                        || message
                            .starts_with(&format!("Signing in to MCP server \"{name}\""))
                        || message.starts_with(&format!("No MCP server named \"{name}\""))
                        || message.starts_with(&format!("Sign-in to MCP server \"{name}\""))
                        || mcp_login_error(message)
                }
                _ => false,
            };
            matching.then(|| key.clone())
        });
        if let Some(key) = login_key {
            let cmd = self.commands.get_mut(&key)?;
            let PiKind::Login { name } = &cmd.kind else {
                return None;
            };
            let name = name.clone();
            match method {
                "notify" => {
                    if message.starts_with(&format!(
                        "Sign in to MCP server \"{name}\" in your browser:\n"
                    )) {
                        cmd.url_message = Some(message.to_owned());
                        return Some(Vec::new());
                    }
                    let signed_in = msg["notifyType"].as_str() == Some("info")
                        && message.starts_with(&format!("Signed in to MCP server \"{name}\""));
                    if signed_in {
                        if let Some(callback) = cmd.callback_id.take() {
                            private_reply(
                                private,
                                &callback,
                                serde_json::json!({"signed_in": true, "message": message}),
                            );
                        }
                        return Some(Vec::new());
                    }
                    cmd.last_error = Some(message.to_owned());
                    if cmd.result_sent
                        && let Some(callback) = cmd.callback_id.take()
                    {
                        private_reply(
                            private,
                            &callback,
                            serde_json::json!({"signed_in": false, "message": message}),
                        );
                    }
                    return Some(Vec::new());
                }
                "input" => {
                    let dialog = msg["id"].as_str()?.to_owned();
                    cmd.dialog = Some(dialog.clone());
                    if !cmd.result_sent {
                        cmd.result_sent = true;
                        let result = serde_json::json!({
                            "url_message": cmd.url_message.clone(),
                            "dialog": dialog,
                        });
                        private_reply(private, &key, result);
                    }
                    return Some(Vec::new());
                }
                _ => {}
            }
        }
        if method == "notify" && msg["notifyType"].as_str() == Some("info")
            && let Some(cmd) = self
                .commands
                .values_mut()
                .find(|c| matches!(c.kind, PiKind::Status))
        {
            cmd.buffered.push(msg.clone());
            return Some(Vec::new());
        }
        None
    }
}

/// `record` as it is to be spooled.
fn judge(
    rules: &[Redaction],
    record: Record<'_>,
    private: &mut Vec<PrivateReply>,
    interactions: &mut Interactions,
    pi_mcp: &mut PiMcp,
) -> Vec<u8> {
    let line = match record {
        Record::Line(line) => line,
        Record::Oversized { len, terminated } => {
            // No request ID is available to correlate this line.
            return withheld(len, "too long", terminated);
        }
    };
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    let newline = line.ends_with(b"\n");
    if body.trim_ascii().is_empty() {
        return line.to_vec();
    }
    let msg = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(msg)) => Value::Object(msg),
        Ok(_) => return withheld(line.len() as u64, "not an object", newline),
        Err(e) => {
            let kind = match e.classify() {
                serde_json::error::Category::Eof => "truncated",
                serde_json::error::Category::Syntax => "syntax",
                serde_json::error::Category::Data | serde_json::error::Category::Io => "data",
            };
            return withheld(line.len() as u64, kind, newline);
        }
    };
    if let Some(out) = pi_mcp.handle(&msg, private) {
        return out;
    }
    // Never let a delayed control reply fall through to the spool, even
    // after timeout or controller replacement. Notifications may carry
    // sensitive error details as well.
    let id = if msg["type"] == "control_response" {
        msg["response"]["request_id"].as_str()
    } else {
        msg["id"].as_str()
    };
    if id.is_some_and(|s| s.starts_with(chasm_shim_protocol::PRIVATE_PREFIX))
        || matches!(
            msg["method"].as_str(),
            Some("mcpServer/startupStatus/updated" | "mcpServer/oauthLogin/completed")
        )
    {
        private.push((
            id.map(str::to_owned),
            chasm_shim_protocol::PrivateLine(body.to_vec()),
        ));
        return Vec::new();
    }
    if let Some(replacement) = interactions.capture(&msg, line, !rules.is_empty()) {
        return replacement;
    }
    let Some(rule) = rules.iter().find(|r| msg.pointer(&r.when).is_some()) else {
        return line.to_vec();
    };
    let mut kept = Map::new();
    for key in ["jsonrpc", "id"] {
        if let Some(v) = msg.get(key) {
            kept.insert(key.to_owned(), v.clone());
        }
    }
    let mut kept = Value::Object(kept);
    for pointer in &rule.keep {
        keep(&mut kept, &msg, pointer);
    }
    let mut out = serde_json::to_vec(&kept).expect("a JSON value encodes");
    if newline {
        out.push(b'\n');
    }
    out
}

/// What is spooled for a line that couldn't be judged: its length and why,
/// none of its bytes.
fn withheld(len: u64, error: &str, newline: bool) -> Vec<u8> {
    let note = serde_json::json!({"chasm_withheld": {"bytes": len, "error": error}});
    let mut out = serde_json::to_vec(&note).expect("a JSON value encodes");
    if newline {
        out.push(b'\n');
    }
    out
}

/// Copies the value at `pointer` from `from` to `to`, making the objects on
/// the way even where there is no value.
fn keep(to: &mut Value, from: &Value, pointer: &str) {
    let mut at = to;
    let mut src = Some(from);
    let keys: Vec<String> = pointer
        .split('/')
        .skip(1)
        .map(|k| k.replace("~1", "/").replace("~0", "~"))
        .collect();
    for (n, key) in keys.iter().enumerate() {
        src = src.and_then(|v| v.get(key.as_str()));
        let last = n + 1 == keys.len();
        let slot = at
            .as_object_mut()
            .expect("kept values nest in objects")
            .entry(key.clone())
            .or_insert(Value::Null);
        if last {
            if let Some(v) = src {
                *slot = v.clone();
            } else {
                // No value: the key stays out.
                at.as_object_mut().unwrap().remove(key);
            }
            return;
        }
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        at = at.get_mut(key.as_str()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interaction_claude_interrupt_respects_the_user_message() {
        let mut r = Redactor::new(&rules());
        let state = &mut r.interactions;
        state.interrupt(br#"{"type":"user","uuid":"turn"}"#);
        r.feed(b"{\"type\":\"control_request\",\"request_id\":\"r\",\"request\":{\"subtype\":\"elicitation\"}}\n");
        let state = &mut r.interactions;
        state.interrupt(br#"{"type":"control_request","request":{"subtype":"interrupt","for_user_message_uuids":["other"]}}"#);
        assert_eq!(state.pending.len(), 1);
        state.interrupt(br#"{"type":"control_request","request":{"subtype":"interrupt","for_user_message_uuids":["turn"]}}"#);
        assert!(state.pending.is_empty());
    }

    #[test]
    fn interaction_without_negotiable_feature_does_not_open_an_unanswerable_card() {
        let mut r = Redactor::new(&[]);
        let out=r.feed(b"{\"type\":\"control_request\",\"request_id\":\"r\",\"request\":{\"subtype\":\"elicitation\",\"url\":\"SECRET\"}}\n");
        assert!(out.is_empty(), "{out:?}");
        assert!(!r.interactions.refusals.is_empty());
    }

    #[test]
    fn stderr_preserves_other_control_messages() {
        let ordinary = concat!(
            r#"Error parsing streaming input line: {"type":"control_response","response":{"request_id":"r","subtype":"error","response":{"action":"accept","content":{}}}}"#,
            "\n",
            r#"Error parsing streaming input line: {"type":"control_request","request_id":"other","request":{"subtype":"mcp_oauth_callback_url","callbackUrl":"unrelated"}}"#,
            "\n",
        );
        assert_eq!(
            ClaudeInputError::default().feed(ordinary.as_bytes(), true),
            ordinary.as_bytes()
        );
    }

    #[test]
    fn stderr_exposes_complete_ordinary_input_without_waiting_for_newline() {
        let line = br#"Error parsing streaming input line: {"type":"user"}"#;
        assert_eq!(ClaudeInputError::default().feed(line, false), line);
    }

    #[test]
    fn stderr_preserves_diagnostics_across_every_read_boundary() {
        let ordinary = concat!(
            "startup warning\nFailed to deserialize JSONRPCMessage: expected value at line 1 column 1\n",
            "Error parsing streaming input line: {\"type\":\"user\"}: TypeError\n",
            "Error parsing streaming input line: {bad json\n",
            "Error parsing streaming input line (type=control_response, 71 chars): Error\n",
            "Error parsing streaming input line: "
        );
        let form = r#"{"type":"control_response","response":{"request_id":"r","subtype":"success","response":{"action":"accept","content":{"name":"private-}\"fixture{"}}}}"#;
        let input = format!("{ordinary}{form}: TypeError: unexpected response");
        let expected = format!("{ordinary}[private input]: TypeError: unexpected response");
        for split in 0..=input.len() {
            let mut err = ClaudeInputError::default();
            let mut out = err.feed(&input.as_bytes()[..split], false);
            out.extend(err.feed(&input.as_bytes()[split..], true));
            assert_eq!(out, expected.as_bytes(), "split at {split}");
        }
        let mut err = ClaudeInputError::default();
        let raw = b"\xff warning: https://example.invalid/?state=unrelated";
        assert_eq!(err.feed(raw, false), raw);
    }

    fn rules() -> Vec<Redaction> {
        vec![Redaction {
            when: "/result/config".into(),
            keep: vec!["/result/config/developer_instructions".into()],
        }]
    }

    const SECRET: &str = "sk-live-SECRET";

    fn config(instructions: Option<&str>) -> String {
        let mut config = serde_json::json!({
            "mcp_servers": {"x": {"env": {"TOKEN": SECRET}, "http_headers": {"Authorization": SECRET}}},
        });
        if let Some(i) = instructions {
            config["developer_instructions"] = i.into();
        }
        format!(
            "{}\n",
            serde_json::json!({"id": "c", "result": {"config": config, "origins": {"/home/u": 1}}})
        )
    }

    #[test]
    fn private_handles_expire_on_replacement_withdrawal_and_turn_end() {
        let mut r = Redactor::new(&rules());
        let input = concat!(
            r#"{"type":"control_request","request_id":"a","request":{"subtype":"elicitation","message":"SECRET"}}"#,
            "\n",
            r#"{"method":"item/permissions/requestApproval","id":7,"params":{"threadId":"t","turnId":"u","reason":"SECRET"}}"#,
            "\n",
            r#"{"method":"mcpServer/elicitation/request","id":7,"params":{"threadId":"t","turnId":"u","url":"SECRET"}}"#,
            "\n",
            r#"{"type":"control_cancel_request","request_id":"a"}"#,
            "\n",
            r#"{"type":"control_response","response":{"request_id":"a","response":{"action":"accept","content":{"value":"SECRET"}}}}"#,
            "\n",
            r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u"}}}"#,
            "\n"
        );
        let out: Vec<_> = input.as_bytes().chunks(4).flat_map(|b| r.feed(b)).collect();
        let data = String::from_utf8(out).unwrap();
        assert!(!data.contains("SECRET"));
        let lines: Vec<Value> = data
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for (start, end) in [(0, 4), (1, 2), (3, 5)] {
            assert_eq!(lines[start]["outcome"], "open");
            assert_eq!(lines[end]["outcome"], "cancel");
            assert_eq!(
                lines[start]["chasm_interaction"],
                lines[end]["chasm_interaction"]
            );
        }
        assert_ne!(lines[1]["chasm_interaction"], lines[3]["chasm_interaction"]);
        assert!(r.interactions.pending.is_empty());
    }

    #[test]
    fn private_echoes_are_never_spooled() {
        let mut r = Redactor::new(&rules());
        let out=r.feed(br#"{"type":"control_request","request_id":"chasm-private-1","request":{"subtype":"mcp_oauth_callback_url","callbackUrl":"http://localhost/cb?code=SECRET"}}
{"id":7,"result":{"action":"accept","content":{"token":"SECRET"}}}
{"type":"control_response","response":{"request_id":"chasm-private-2","response":{"action":"accept"}}}
"#);
        assert!(out.is_empty(), "{:?}", String::from_utf8_lossy(&out));
        assert_eq!(r.private.len(), 1);
    }

    #[test]
    fn interaction_echo_retires_the_private_request() {
        let mut r = Redactor::new(&rules());
        r.feed(
            br#"{"type":"control_request","request_id":"a","request":{"subtype":"elicitation"}}
"#,
        );
        let out=r.feed(br#"{"type":"control_response","response":{"request_id":"a","subtype":"success","response":{"action":"accept","content":{"secret":"private"}}}}
"#);
        assert!(r.interactions.pending.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap()["outcome"],
            "accept"
        );
        assert!(!String::from_utf8_lossy(&out).contains("private"));
    }

    #[test]
    fn unrelated_completions_leave_private_requests_open() {
        let mut r = Redactor::new(&rules());
        r.feed(br#"{"method":"mcpServer/elicitation/request","id":7,"params":{"threadId":"t","turnId":null}}
{"type":"control_request","request_id":"a","request":{"subtype":"elicitation","mcp_server_name":"docs","mode":"url"}}
{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"other"}}}
{"type":"system","subtype":"elicitation_complete","mcp_server_name":"docs"}
"#);
        assert_eq!(r.interactions.pending.len(), 2);
    }

    #[test]
    fn large_interactions_can_still_be_cancelled() {
        let mut r = Redactor::new(&rules());
        let mut count = 0;
        for id in 0..66 {
            let message = if id == 0 {
                "x".repeat(1024 * 1024)
            } else {
                String::new()
            };
            let msg = serde_json::json!({"method":"mcpServer/elicitation/request","id":id,"params":{"message":message}});
            let line = r.feed(format!("{msg}\n").as_bytes());
            if !line.is_empty() {
                count += 1;
            }
        }
        assert!(r.interactions.pending.len() <= 64);
        assert_eq!(count, 64);
        assert_eq!(
            r.interactions
                .refusals
                .iter()
                .filter(|&&b| b == b'\n')
                .count(),
            2
        );
    }

    #[test]
    fn uninspectable_private_output_is_withheld() {
        let mut r = Redactor::with_splitter(&[], LineSplitter::with_max(0, 32));
        let out = r.feed(b"{\"id\":\"chasm-private-1\",\"result\":\"secret\"}\n");
        assert!(!String::from_utf8_lossy(&out).contains("secret"));
        assert!(r.private.is_empty());
    }

    #[test]
    fn private_lines_and_late_errors_never_reach_the_spool() {
        let mut r = Redactor::new(&[]);
        let input = concat!(
            r#"{"type":"control_response","response":{"request_id":"chasm-private-a","error":"secret"}}"#,
            "\n",
            r#"{"id":"chasm-private-b","result":{"authorizationUrl":"secret"}}"#,
            "\n",
            r#"{"method":"mcpServer/oauthLogin/completed","params":{"error":"secret"}}"#,
            "\n",
            r#"{"id":"normal","result":{"text":"chasm-private-b"}}"#,
            "\n"
        );
        let out: Vec<_> = input.as_bytes().chunks(3).flat_map(|b| r.feed(b)).collect();
        assert_eq!(r.private.len(), 3);
        assert!(!format!("{:?}", r.private).contains("secret"));
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            input.lines().last().unwrap()
        );
    }

    #[test]
    fn a_configuration_keeps_only_the_instructions() {
        let mut r = Redactor::new(&rules());
        let out = String::from_utf8(r.feed(config(Some("Be brief.")).as_bytes())).unwrap();
        assert!(!out.contains(SECRET) && !out.contains("origins"), "{out}");
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            serde_json::json!({"id": "c", "result": {"config": {"developer_instructions": "Be brief."}}})
        );
    }

    #[test]
    fn a_configuration_without_instructions_keeps_its_place() {
        let mut r = Redactor::new(&rules());
        let out = String::from_utf8(r.feed(config(None).as_bytes())).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            serde_json::json!({"id": "c", "result": {"config": {}}})
        );
    }

    #[test]
    fn a_line_in_pieces_is_judged_whole_and_other_lines_pass_as_they_are() {
        let mut r = Redactor::new(&rules());
        let line = config(Some("x"));
        let (a, b) = line.as_bytes().split_at(30);
        assert!(r.feed(a).is_empty());
        let other = "{\"method\":\"turn/started\"}\n\n \n";
        let out = String::from_utf8([r.feed(b), r.feed(other.as_bytes())].concat()).unwrap();
        assert!(!out.contains(SECRET));
        assert!(out.ends_with(other), "{out}");
        assert!(r.finish().is_empty());
        // A last line with no newline is judged too.
        let mut r = Redactor::new(&rules());
        assert!(r.feed(line.trim_end().as_bytes()).is_empty());
        assert!(!String::from_utf8(r.finish()).unwrap().contains(SECRET));
    }

    fn withheld_note(out: &[u8]) -> Value {
        serde_json::from_slice::<Value>(out).unwrap()["chasm_withheld"].clone()
    }

    #[test]
    fn a_line_that_is_not_a_json_object_is_withheld() {
        let mut r = Redactor::new(&rules());
        let line = format!("not json {SECRET}\n");
        let out = r.feed(line.as_bytes());
        assert!(out.ends_with(b"\n"));
        assert_eq!(
            withheld_note(&out),
            serde_json::json!({"bytes": line.len(), "error": "syntax"})
        );
        let batch = format!("[{}]\n", config(None).trim_end());
        assert_eq!(
            withheld_note(&r.feed(batch.as_bytes())),
            serde_json::json!({"bytes": batch.len(), "error": "not an object"})
        );
    }

    #[test]
    fn a_line_over_the_limit_at_the_end_is_withheld() {
        let mut r = Redactor::with_splitter(&rules(), LineSplitter::with_max(0, 8));
        assert!(r.feed(SECRET.as_bytes()).is_empty());
        let out = r.finish();
        assert!(!out.ends_with(b"\n"));
        assert_eq!(
            withheld_note(&out),
            serde_json::json!({"bytes": SECRET.len(), "error": "too long"})
        );
    }

    #[test]
    fn a_configuration_cut_off_at_the_end_is_withheld() {
        let mut r = Redactor::new(&rules());
        let line = config(Some("x"));
        let cut = &line.as_bytes()[..line.find(SECRET).unwrap() + 4];
        assert!(r.feed(cut).is_empty());
        let out = r.finish();
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(
            !text.contains(&SECRET[..4]) && !text.contains("mcp_servers"),
            "{text}"
        );
        assert!(!out.ends_with(b"\n"));
        assert_eq!(
            withheld_note(&out),
            serde_json::json!({"bytes": cut.len(), "error": "truncated"})
        );
        // An empty end stays empty.
        assert!(r.finish().is_empty());
    }

    #[test]
    fn a_line_over_the_limit_is_withheld_and_the_next_judged() {
        let line = config(Some("x"));
        let next = "{\"method\":\"turn/started\"}\n";
        let input = format!("{line}{next}");
        let max = line.len() - 1;
        for chunk in 1..input.len() {
            let mut r = Redactor::with_splitter(&rules(), LineSplitter::with_max(0, max));
            let mut out = Vec::new();
            for part in input.as_bytes().chunks(chunk) {
                out.extend(r.feed(part));
            }
            out.extend(r.finish());
            let text = String::from_utf8(out).unwrap();
            assert!(!text.contains(SECRET), "{text}");
            let (note, rest) = text.split_once('\n').unwrap();
            assert_eq!(
                withheld_note(note.as_bytes()),
                serde_json::json!({"bytes": line.len(), "error": "too long"})
            );
            assert_eq!(rest, next, "chunk {chunk}");
        }
    }
}
