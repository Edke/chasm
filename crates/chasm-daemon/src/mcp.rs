//! Run-local provider controls. Only the requesting connection receives a
//! browser URL. Status changes reach Live without becoming transcript events.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use chasm_model::{Harness, RunSeq, RunState, SessionId};
use chasm_protocol::{BrowserAuth, FetchBody, FetchError, McpKey, McpServer, McpStatus};
use chasm_shim_protocol::{PRIVATE_PREFIX, PrivateLine, Request};
use serde_json::{Value, json};

use crate::{Shared, live::Link, sink::RunKey};

mod interactive;

pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) use interactive::interaction;

type Servers = BTreeMap<McpKey, McpServer>;

#[derive(Default)]
pub(crate) struct Controls {
    serial: Mutex<()>,
    pending: Mutex<BTreeMap<String, mpsc::Sender<Value>>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    thread: Option<String>,
    // Startup can precede the response naming the main thread.
    startup: BTreeMap<(String, McpKey), McpServer>,
    servers: Servers,
    // Preserve startup changes arriving between pages of a status query.
    updates: Servers,
    logins: BTreeMap<McpKey, String>,
    // Codex can send completion before the RPC returns its login ID.
    starting: Option<McpKey>,
    callback: Option<McpKey>,
    early: BTreeMap<String, bool>,
    /// A Pi sign-in waiting for the user's pasted callback URL.
    pi_login: Option<PiLogin>,
}

struct PiLogin {
    key: McpKey,
    dialog: String,
}

impl PartialEq for PiLogin {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.dialog == other.dialog
    }
}

fn failed() -> FetchError {
    FetchError::Internal {
        message: "MCP request failed".into(),
    }
}

impl Controls {
    pub fn disconnected(&self, shared: &Shared, key: &RunKey) {
        self.pending.lock().unwrap().clear();
        let mut state = self.state.lock().unwrap();
        state.pi_login = None;
        if !state.servers.is_empty()
            && let Some(run) = crate::source::parse_run(&key.1)
        {
            state.servers.clear();
            state.publish(shared, &key.0, run);
        }
    }

    pub fn receive(&self, shared: &Shared, key: &RunKey, line: PrivateLine) {
        let Ok(frame) = serde_json::from_slice::<Value>(&line.0) else {
            return;
        };
        if let Some(id) = frame["id"]
            .as_str()
            .or_else(|| frame["response"]["request_id"].as_str())
        {
            let mut pending = self.pending.lock().unwrap();
            if let Some(tx) = pending.remove(id) {
                // The socket reader sees responses and notifications in
                // order. Only changes after a server's page can supersede it.
                if let Some(rows) = frame["result"]["data"].as_array() {
                    let mut state = self.state.lock().unwrap();
                    for entry in rows {
                        if let Some(row) = server(entry, true) {
                            state.updates.remove(&row.key);
                        }
                    }
                }
                let _ = tx.send(frame);
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.notify(&frame)
            && let Some(run) = crate::source::parse_run(&key.1)
        {
            state.publish(shared, &key.0, run);
        }
    }

    fn call(&self, link: &Arc<Link>, request: Value) -> Result<Value, FetchError> {
        self.call_while_connected(link, request, || false)
    }

    fn call_while_connected(
        &self,
        link: &Arc<Link>,
        mut request: Value,
        disconnected: impl Fn() -> bool,
    ) -> Result<Value, FetchError> {
        let id = format!("{PRIVATE_PREFIX}{}", ulid::Ulid::generate());
        let claude = request["type"] == "control_request";
        request[if claude { "request_id" } else { "id" }] = json!(id);
        let mut bytes = request.to_string().into_bytes();
        bytes.push(b'\n');
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let sent = link.writer().send(&Request::Private(PrivateLine(bytes)));
        let reply = if !sent {
            None
        } else if let Some(handle) = request["chasm_interaction"]
            .as_str()
            .filter(|_| request.get("reply").is_some())
        {
            // A live shim controller can outlast the client that clicked.
            // Revoke only that client's undelivered RPC, leaving the prompt open.
            let deadline = std::time::Instant::now() + RPC_TIMEOUT;
            loop {
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(frame) => break Some(frame),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if disconnected() || std::time::Instant::now() >= deadline {
                            let revoke = json!({"id":id,"chasm_interaction":handle,"revoke":true});
                            link.writer().send(&Request::Private(PrivateLine(
                                revoke.to_string().into_bytes(),
                            )));
                            break None;
                        }
                    }
                }
            }
        } else {
            rx.recv_timeout(RPC_TIMEOUT).ok()
        };
        self.pending.lock().unwrap().remove(&id);
        let mut frame = reply.ok_or_else(failed)?;
        if claude && frame["response"]["subtype"] == "success" {
            Ok(frame["response"]["response"].take())
        } else if !claude && frame["result"].is_object() {
            Ok(frame["result"].take())
        } else {
            Err(failed())
        }
    }
}

impl State {
    fn publish(&self, shared: &Shared, session: &str, run: RunSeq) {
        shared
            .engine
            .mcp(session, run, self.servers.values().cloned().collect());
    }

    fn notify(&mut self, frame: &Value) -> bool {
        let p = &frame["params"];
        if self.thread.is_none()
            && frame["method"] == "mcpServer/startupStatus/updated"
            && let Some(thread) = p["threadId"].as_str()
            && let Some(row) = server(p, true)
            && self.startup.len() < 512
        {
            self.startup.insert((thread.into(), row.key.clone()), row);
        }
        if self.thread.is_none() || p["threadId"].as_str() != self.thread.as_deref() {
            return false;
        }
        match frame["method"].as_str() {
            Some("mcpServer/startupStatus/updated") => {
                let Some(mut row) = server(p, true) else {
                    return false;
                };
                if let Some(old) = self.servers.get(&row.key) {
                    row.can_sign_in |= old.can_sign_in;
                }
                self.updates.insert(row.key.clone(), row.clone());
                self.servers.insert(row.key.clone(), row);
            }
            Some("mcpServer/oauthLogin/completed") => {
                let Some(id) = p["loginId"].as_str() else {
                    return false;
                };
                let Some((key, _)) = self
                    .logins
                    .iter()
                    .find(|(k, v)| **v == id && p["name"] == k.name)
                else {
                    if self.starting.as_ref().is_some_and(|k| p["name"] == k.name)
                        && self.early.len() < 16
                    {
                        self.early.insert(id.into(), p["success"] == true);
                    }
                    return false;
                };
                let key = key.clone();
                self.complete(key, p["success"] == true);
            }
            _ => return false,
        }
        true
    }

    fn complete(&mut self, key: McpKey, success: bool) {
        self.logins.remove(&key);
        if let Some(row) = self.servers.get_mut(&key)
            && row.status == McpStatus::NeedsSignIn
        {
            row.sign_in_failed = !success;
            if success {
                row.status = McpStatus::Connecting;
            }
            self.updates.insert(key, row.clone());
        }
    }
}

fn server(value: &Value, codex: bool) -> Option<McpServer> {
    use McpStatus::*;
    let name = value["name"].as_str()?.to_owned();
    let environment = value["environmentId"].as_str().map(str::to_owned);
    let auth = value["authStatus"].as_str();
    let status = match value["runtimeStatus"]
        .as_str()
        .or_else(|| value["status"].as_str())
    {
        Some("connected" | "ready") => Connected,
        Some("pending" | "starting") => Connecting,
        Some("disabled") => Disabled,
        Some("needs-auth" | "authenticationRequired") => NeedsSignIn,
        _ if value["failureReason"] == "reauthenticationRequired" => NeedsSignIn,
        Some("failed" | "cancelled") => Failed,
        _ if auth == Some("notLoggedIn") => NeedsSignIn,
        _ if value["toolsError"].is_string() => Failed,
        _ => Unknown,
    };
    let can_sign_in = if codex {
        matches!(auth, Some("notLoggedIn" | "oAuth")) || (auth.is_none() && status == NeedsSignIn)
    } else {
        value["sessionProxied"] != true
            && matches!(
                value["transport"]
                    .as_str()
                    .or_else(|| value["config"]["type"].as_str()),
                Some("sse" | "http" | "claudeai-proxy")
            )
    };
    // Claude Code names where a server's definition came from; a name can
    // look like a connector's without being one.
    let account = !codex && (value["scope"] == "claudeai" || value["source"] == "claudeai");
    Some(McpServer {
        key: McpKey { name, environment },
        status,
        can_sign_in,
        sign_in_failed: false,
        account,
    })
}

fn claude(request: Value) -> Value {
    json!({"type":"control_request", "request":request})
}

/// The servers Pi's `/mcp` status text lists, or `None` when the text
/// isn't that status. A server's indented error lines and config notes are
/// not rows.
fn pi_status(text: &str) -> Option<Vec<McpServer>> {
    use McpStatus::*;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("No MCP servers configured.") {
        return Some(Vec::new());
    }
    let mut rows = Vec::new();
    let mut unknown = 0;
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let line = line.trim_end();
        if line.is_empty()
            || line.starts_with("config error:")
            || line.starts_with("overridden:")
        {
            continue;
        }
        let Some((name, rest)) = line.split_once(": ") else {
            unknown += 1;
            continue;
        };
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            unknown += 1;
            continue;
        }
        let Some((state, exposure)) = rest.rsplit_once(" (") else {
            unknown += 1;
            continue;
        };
        if !exposure.ends_with(')')
            || !matches!(
                exposure.trim_end_matches(')'),
                "codemode" | "deferred" | "direct" | "hidden"
            )
        {
            unknown += 1;
            continue;
        }
        let (status, can_sign_in) = if state.starts_with("needs sign-in") {
            (NeedsSignIn, true)
        } else if state == "disabled" {
            (Disabled, false)
        } else if state == "starting" || state.starts_with("connecting") {
            (Connecting, false)
        } else if state.starts_with("connected") {
            (Connected, false)
        } else if state.starts_with("failed") {
            (Failed, false)
        } else if state.starts_with("disconnected") {
            (Unknown, false)
        } else {
            unknown += 1;
            continue;
        };
        rows.push(McpServer {
            key: McpKey {
                name: name.to_owned(),
                environment: None,
            },
            status,
            can_sign_in,
            sign_in_failed: false,
            account: false,
        });
    }
    (unknown == 0).then_some(rows)
}

enum Target {
    Claude,
    Codex(String),
    Pi,
}

pub(crate) fn fetch(
    shared: &Shared,
    session: SessionId,
    run: RunSeq,
    sign_in: Option<McpKey>,
    callback: Option<BrowserAuth>,
) -> Result<FetchBody, FetchError> {
    let done = FetchBody::Mcp {
        browser: None,
        callback_expected: false,
    };
    let session = session.to_string();
    let key = (session.clone(), run.0.to_string());
    let link = shared
        .state()
        .conns
        .get(&key)
        .cloned()
        .ok_or(FetchError::NotFound {})?;
    if !link
        .features
        .contains(chasm_shim_protocol::Features::PRIVATE_RPC)
    {
        return Err(FetchError::NotFound {});
    }
    let controls = &link.mcp;
    let _guard = controls.serial.lock().unwrap();
    let live = shared.engine.live(&session).map_err(|_| failed())?;
    if live.run != (RunState::Running { run }) {
        return Err(FetchError::NotFound {});
    }
    let target =
        match crate::harness::session_harness(&shared.db(), &session).map_err(|_| failed())? {
            Harness::Codex => Target::Codex(live.ready_session(run).ok_or_else(failed)?.to_owned()),
            Harness::Claude => Target::Claude,
            Harness::Pi => {
                if !link
                    .features
                    .contains(chasm_shim_protocol::Features::PI_MCP)
                    || !live.commands.iter().any(|c| c.name == "mcp")
                {
                    return Err(FetchError::NotFound {});
                }
                Target::Pi
            }
            _ => return Err(FetchError::NotFound {}),
        };
    let thread = match &target {
        Target::Codex(thread) => Some(thread.as_str()),
        Target::Claude | Target::Pi => None,
    };
    let call = |request| controls.call(&link, request);
    let mut state = controls.state.lock().unwrap();
    state.thread = thread.map(str::to_owned);
    if !state.startup.is_empty() {
        for ((source, key), row) in std::mem::take(&mut state.startup) {
            if Some(source.as_str()) == thread {
                state.servers.insert(key, row);
            }
        }
        state.publish(shared, &session, run);
    }
    if let Some(url) = callback {
        let key = sign_in.ok_or_else(failed)?;
        if matches!(target, Target::Pi) {
            if !url.is_callback() {
                return Err(failed());
            }
            let dialog = {
                let login = state.pi_login.as_ref().filter(|l| l.key == key).ok_or_else(failed)?;
                login.dialog.clone()
            };
            state.pi_login = None;
            drop(state);
            let result = call(json!({
                "type": "extension_ui_response",
                "chasm_dialog": dialog,
                "value": url.as_str(),
            }))?;
            let signed_in = result["signed_in"] == true;
            let mut state = controls.state.lock().unwrap();
            let updated = if let Some(row) = state.servers.get_mut(&key)
                && row.status == McpStatus::NeedsSignIn
            {
                row.sign_in_failed = !signed_in;
                if signed_in {
                    row.status = McpStatus::Connecting;
                }
                Some(row.clone())
            } else {
                None
            };
            if let Some(row) = updated {
                state.updates.insert(key.clone(), row);
            }
            state.publish(shared, &session, run);
            return if signed_in { Ok(done) } else { Err(failed()) };
        }
        if thread.is_some() || state.callback.as_ref() != Some(&key) || !url.is_callback() {
            return Err(failed());
        }
        state.callback = None;
        drop(state);
        call(claude(
            json!({"subtype":"mcp_oauth_callback_url","serverName":key.name,"callbackUrl":url.as_str()}),
        ))?;
        call(claude(
            json!({"subtype":"mcp_reconnect","serverName":key.name}),
        ))?;
        return Ok(done);
    }
    if let Some(key) = sign_in {
        let row = state
            .servers
            .get_mut(&key)
            .filter(|s| s.can_sign_in && s.status == McpStatus::NeedsSignIn)
            .ok_or_else(failed)?;
        row.sign_in_failed = false;
        state.callback = None;
        state.logins.remove(&key);
        if matches!(target, Target::Pi) {
            state.pi_login = None;
        } else {
            state.starting = thread.map(|_| key.clone());
        }
        state.publish(shared, &session, run);
        drop(state);
        if matches!(target, Target::Pi) {
            let result = call(json!({
                "type": "prompt",
                "message": format!("/mcp login {}", key.name),
                "chasm": {"mcp": "login", "server": key.name},
            }))?;
            if let Some(error) = result["error"].as_str() {
                return Err(FetchError::Internal {
                    message: if error.trim().is_empty() {
                        "MCP request failed".into()
                    } else {
                        format!("MCP sign-in failed: {error}")
                    },
                });
            }
            let message = result["url_message"].as_str().ok_or_else(failed)?;
            let dialog = result["dialog"].as_str().ok_or_else(failed)?;
            let url = message
                .split('\n')
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .last()
                .ok_or_else(failed)?;
            let browser = BrowserAuth::try_from(url.to_owned()).map_err(|_| failed())?;
            let mut state = controls.state.lock().unwrap();
            state.pi_login = Some(PiLogin {
                key,
                dialog: dialog.to_owned(),
            });
            state.publish(shared, &session, run);
            return Ok(FetchBody::Mcp {
                callback_expected: true,
                browser: Some(browser),
            });
        }
        let mut callback_expected = false;
        let url = if let Some(thread) = thread {
            let response = call(json!({"method":"mcpServer/oauth/login","params":{
                "name":key.name,"environmentId":key.environment,"threadId":thread
            }}));
            let mut state = controls.state.lock().unwrap();
            state.starting = None;
            let early = std::mem::take(&mut state.early);
            let response = response?;
            if let Some(id) = response["loginId"].as_str() {
                if let Some(&success) = early.get(id) {
                    state.complete(key, success);
                    state.publish(shared, &session, run);
                    return if success { Ok(done) } else { Err(failed()) };
                }
                state.logins.insert(key, id.into());
            }
            response["authorizationUrl"].clone()
        } else {
            let response = call(claude(
                json!({"subtype":"mcp_authenticate","serverName":key.name,"liveReply":true}),
            ))?;
            if response["requiresUserAction"] == false {
                let mut state = controls.state.lock().unwrap();
                state.complete(key, true);
                state.publish(shared, &session, run);
                return Ok(done);
            }
            if response["requiresUserAction"] != true {
                return Err(failed());
            }
            if response["callbackExpected"] != false {
                callback_expected = true;
                controls.state.lock().unwrap().callback = Some(key);
            }
            response["authUrl"].clone()
        };
        return Ok(FetchBody::Mcp {
            callback_expected,
            browser: Some(
                BrowserAuth::try_from(url.as_str().ok_or_else(failed)?.to_owned())
                    .map_err(|_| failed())?,
            ),
        });
    }
    state.updates.clear();
    drop(state);
    let mut servers = Servers::new();
    if matches!(target, Target::Pi) {
        let result = call(json!({
            "type": "prompt",
            "message": "/mcp",
            "chasm": {"mcp": "status"},
        }))?;
        if let Some(error) = result["error"].as_str() {
            return Err(FetchError::Internal {
                message: if error.trim().is_empty() {
                    "MCP request failed".into()
                } else {
                    format!("MCP status failed: {error}")
                },
            });
        }
        let text = result["notify"]["message"].as_str().ok_or_else(failed)?;
        for row in pi_status(text).ok_or_else(failed)? {
            servers.insert(row.key.clone(), row);
        }
    } else {
        let mut cursor = None::<String>;
        let mut seen = BTreeSet::new();
        loop {
            let (page, field) = if let Some(thread) = thread {
                (
                    call(json!({"method":"mcpServerStatus/list","params":{
                        "threadId":thread,"detail":"toolsAndAuthOnly","limit":10,"cursor":cursor
                    }}))?,
                    "data",
                )
            } else {
                (
                    call(claude(json!({"subtype":"mcp_status","liveReply":true})))?,
                    "mcpServers",
                )
            };
            for entry in page[field].as_array().ok_or_else(failed)? {
                if let Some(row) = server(entry, thread.is_some()) {
                    servers.insert(row.key.clone(), row);
                }
            }
            cursor = page["nextCursor"].as_str().map(str::to_owned);
            let Some(next) = &cursor else { break };
            if !seen.insert(next.clone()) || seen.len() >= 1024 {
                return Err(failed());
            }
        }
    }
    let mut state = controls.state.lock().unwrap();
    if let Some(login) = &state.pi_login {
        let still_waiting = servers
            .get(&login.key)
            .is_some_and(|r| r.status == McpStatus::NeedsSignIn);
        if !still_waiting {
            state.pi_login = None;
        }
    }
    for row in servers.values_mut() {
        row.sign_in_failed = row.status == McpStatus::NeedsSignIn
            && state
                .servers
                .get(&row.key)
                .is_some_and(|s| s.sign_in_failed);
    }
    for (key, mut update) in std::mem::take(&mut state.updates) {
        if let Some(base) = servers.get(&key) {
            update.can_sign_in |= base.can_sign_in;
        }
        servers.insert(key, update);
    }
    state.servers = servers;
    state.publish(shared, &session, run);
    Ok(done)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_account_connectors_by_scope_not_name() {
        let row = |v| server(&v, false).unwrap().account;
        assert!(row(json!({"name":"claude.ai Gmail","status":"needs-auth",
            "transport":"claudeai-proxy","scope":"claudeai","source":"claudeai"})));
        assert!(row(
            json!({"name":"Gmail","status":"needs-auth","source":"claudeai"})
        ));
        assert!(!row(json!({"name":"claude.ai Gmail","status":"needs-auth",
            "transport":"http","scope":"user","source":"user"})));
        assert!(
            !server(&json!({"name":"docs","scope":"claudeai"}), true)
                .unwrap()
                .account
        );
    }
}
