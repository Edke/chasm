//! The times that Codex and OpenCode keep in files of their own.
//!
//! - **Codex** writes a line to a thread's rollout as each thing happens. A
//!   call's request goes out once what goes into it is written, its first
//!   token is the start of its first reasoning or message, and
//!   `token_usage_record` is written when its answer ended. An answer that
//!   is only a tool call shows no start. A fork's rollout repeats its
//!   source's turns, with their IDs but new times, so a turn is only read
//!   from the thread that the evidence has it in.
//! - **OpenCode** keeps a message for each call in its database, with the
//!   times of the request, the first token and the answer's end, and each
//!   tool's in its part.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chasm_model::parse_time;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Began, Call, State};

/// How far a thread's rollout is read, and what is under way there.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Rollout {
    path: PathBuf,
    offset: u64,
    turn: String,
    /// The turn has called the model.
    called: bool,
    /// When what goes into the next request was last added to.
    ready: Option<i64>,
    call: Option<Call>,
    /// The call's request isn't known, only that it was under way.
    late: bool,
    /// Since when each tool runs.
    tools: BTreeMap<String, i64>,
}

/// Adds the times of the turns sought in the rollouts of Codex's threads.
pub(super) fn codex(state: &mut State) {
    let mut threads: Vec<String> = state.sought.iter().map(|s| s.of.clone()).collect();
    threads.dedup();
    for thread in threads {
        let mut rollout = state.rollouts.remove(&thread).unwrap_or_default();
        if let Err(e) = read(state, &thread, &mut rollout)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("chasmd: cannot read the times of Codex's thread {thread}: {e}");
        }
        state.rollouts.insert(thread, rollout);
    }
    state.sought.retain(|s| !s.over || s.to.is_none());
}

fn read(state: &mut State, thread: &str, rollout: &mut Rollout) -> io::Result<()> {
    // Codex moves the rollouts of archived threads and compresses old ones.
    if !rollout.path.exists() {
        rollout.path = (rollout.path.ancestors().nth(5))
            .and_then(|home| chasm_history::codex_rollout(home, thread))
            .ok_or(io::ErrorKind::NotFound)?;
    }
    let mut file = File::open(&rollout.path)?;
    let mut lines: Box<dyn BufRead> = if rollout.path.extension().is_some_and(|e| e == "zst") {
        let mut lines = BufReader::new(zstd::Decoder::new(file)?);
        io::copy(&mut (&mut lines).take(rollout.offset), &mut io::sink())?;
        Box::new(lines)
    } else {
        file.seek(SeekFrom::Start(rollout.offset))?;
        Box::new(BufReader::new(file))
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        lines.read_until(b'\n', &mut line)?;
        // One still being written is read the next time.
        if line.last() != Some(&b'\n') {
            return Ok(());
        }
        rollout.offset += line.len() as u64;
        rollout.line(state, thread, &line);
    }
}

impl Rollout {
    pub(super) fn at(path: PathBuf) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }

    fn line(&mut self, state: &mut State, thread: &str, line: &[u8]) -> Option<()> {
        #[derive(Deserialize)]
        struct Line {
            timestamp: String,
            #[serde(rename = "type")]
            kind: String,
            #[serde(default)]
            payload: Payload,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Payload {
            #[serde(rename = "type")]
            kind: Option<String>,
            role: Option<String>,
            turn_id: Option<String>,
            call_id: Option<String>,
            started_at_ms: Option<i64>,
            item: Option<Item>,
            usage: Option<Usage>,
        }
        #[derive(Deserialize)]
        struct Item {
            #[serde(rename = "type", default)]
            kind: String,
        }
        #[derive(Deserialize)]
        struct Usage {
            #[serde(default)]
            output_tokens: u64,
        }
        let Line {
            timestamp,
            kind,
            payload: p,
        } = serde_json::from_slice(line).ok()?;
        let at = parse_time(&timestamp)?;
        let of = p.kind.as_deref().unwrap_or_default();
        if (kind == "turn_context" || of == "task_started")
            && let Some(turn) = p.turn_id.as_ref().filter(|turn| **turn != self.turn)
        {
            *self = Self {
                turn: turn.clone(),
                path: std::mem::take(&mut self.path),
                offset: self.offset,
                ..Self::default()
            };
        }
        let sought = (state.sought.iter()).position(|s| s.of == thread && s.turn == self.turn)?;
        match (&*kind, of) {
            ("token_usage_record", _) => {
                let call = self.begin(at, None);
                self.call = None;
                self.called = true;
                state.sought[sought].found = true;
                if self.late {
                    state.spans.calls.push((call.since, at));
                } else {
                    state.timed(call, at, p.usage.map(|usage| usage.output_tokens));
                }
            }
            ("event_msg", "item_completed") => match &*p.item?.kind {
                "Reasoning" | "AgentMessage" => {
                    self.begin(at, p.started_at_ms);
                }
                "UserMessage" if !self.called => self.ready = Some(at),
                _ => {}
            },
            ("response_item", "custom_tool_call" | "function_call" | "local_shell_call") => {
                self.begin(at, None);
                self.tools.insert(p.call_id?, at);
            }
            ("response_item", "reasoning" | "web_search_call") => {
                self.begin(at, None);
            }
            ("response_item", "message") => match p.role.as_deref() {
                Some("assistant") => {
                    self.begin(at, None);
                }
                // The user's may steer the answer under way.
                Some("user") if self.called => {}
                _ => self.ready = Some(at),
            },
            ("response_item", "custom_tool_call_output" | "function_call_output") => {
                self.ready = Some(at);
                let since = self.tools.remove(&p.call_id?)?;
                state.spans.tools.push((since, at));
            }
            ("event_msg", "task_complete" | "turn_aborted") => {
                if let Some(call) = self.call.take() {
                    state.spans.calls.push((call.since, at));
                }
                let tools = std::mem::take(&mut self.tools).into_values();
                state.spans.tools.extend(tools.map(|since| (since, at)));
                state.sought[sought].over = state.sought[sought].found;
            }
            ("turn_context" | "world_state", _) | ("event_msg", "task_started" | "token_count") => {
                self.ready = Some(at);
            }
            _ => {}
        }
        Some(())
    }

    /// The call under way, or one that is by now: its first token came at
    /// `first`, if that is known.
    fn begin(&mut self, at: i64, first: Option<i64>) -> Call {
        *self.call.get_or_insert_with(|| {
            let ready = self.ready.filter(|ready| *ready <= first.unwrap_or(at));
            self.late = ready.is_none();
            Call {
                first,
                ..Call::new(ready.or(first).unwrap_or(at))
            }
        })
    }
}

/// Adds the times of the turns sought that ended, from OpenCode's database.
pub(super) fn opencode(state: &mut State) {
    if !state.sought.iter().any(|s| s.to.is_some()) {
        return;
    }
    let Some(path) = chasm_history::opencode::database().filter(|path| path.exists()) else {
        return;
    };
    if let Err(e) = messages(state, &path) {
        eprintln!("chasmd: cannot read the times OpenCode keeps: {e}");
    }
}

pub(super) fn messages(state: &mut State, path: &Path) -> rusqlite::Result<()> {
    let db: Connection = chasm_history::opencode::open(path)?;
    let mut messages = db.prepare(
        "SELECT id, data FROM session_message WHERE session_id = ?1 AND type = 'assistant' \
         AND time_created BETWEEN ?2 AND ?3",
    )?;
    let mut parts = db.prepare(
        "SELECT data FROM session_part WHERE session_id = ?1 AND message_id = ?2 \
             ORDER BY ordinal",
    )?;
    for at in 0..state.sought.len() {
        let sought = &state.sought[at];
        let Some(to) = sought.to else {
            continue;
        };
        let of = sought.of.clone();
        let mut rows = messages.query((&of, sought.from, to))?;
        while let Some(row) = rows.next()? {
            let (id, data): (String, String) = (row.get(0)?, row.get(1)?);
            let Ok(message) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            let time = |of: &Value, key: &str| of["time"][key].as_i64();
            let Some(since) = time(&message, "created") else {
                continue;
            };
            state.calls += 1;
            state.sought[at].found = true;
            let mut call = Call {
                first: time(&message, "firstToken"),
                ..Call::new(since)
            };
            let kept = parts
                .query_map((&of, &id), |r| r.get::<_, String>(0))?
                .filter_map(|part| serde_json::from_str(&part.ok()?).ok());
            let inline = message["content"].as_array().cloned().unwrap_or_default();
            for part in kept.chain(inline) {
                let part: Value = part;
                let began = match part["type"].as_str() {
                    Some("reasoning") => Began::Thought,
                    Some("tool") => Began::Tool,
                    _ => Began::Text,
                };
                if call.began == Began::Unknown {
                    call.began = began;
                }
                if began == Began::Tool
                    && let Some(ran) = time(&part, "ran")
                {
                    let end = time(&part, "completed").unwrap_or(to);
                    state.spans.tools.push((ran, end));
                }
            }
            let used = &message["tokens"];
            let thoughts = used["reasoning"].as_u64().unwrap_or(0);
            call.check(thoughts);
            match time(&message, "streamed") {
                Some(end) => {
                    let tokens = used["output"].as_u64().map(|output| output + thoughts);
                    state.timed(call, end, tokens);
                }
                None => {
                    let end = time(&message, "completed").unwrap_or(to);
                    state.spans.calls.push((since, end));
                }
            }
        }
    }
    state.sought.retain(|s| !s.found);
    Ok(())
}
