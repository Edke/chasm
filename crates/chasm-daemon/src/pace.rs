//! How a session's agent worked over all its turns: how many model calls it
//! made, how long the model and the tools took, how soon the model began to
//! answer and how fast it wrote. Kept in `chat_pace`.
//!
//! As [`crate::spent`] does, [`count`] reads each run's evidence once and
//! goes on from there, so a session from before this was measured is
//! measured from its first run when it is opened. Turns a rewind took back
//! stay counted.
//!
//! # What is measured
//!
//! Only the main conversation. A subagent's work is part of the tool call
//! that waits for it, or of nothing if it runs in the background.
//!
//! - **Model time**: from a request to the end of its answer.
//! - **Tool time**: while any tool ran, the model didn't work and nothing
//!   waited for the user. So tools that ran at once count once, and model
//!   and tool time never overlap.
//! - **First token**: from a request to the start of what the model wrote,
//!   thoughts included.
//! - **Speed**: the tokens of an answer over the time from its first token to
//!   its end.
//!
//! The last two are of the calls that show when the model began to write.
//! One doesn't if the answer has thoughts that weren't streamed, or came all
//! at once, held back on its way.
//!
//! # Where it is from
//!
//! - **Claude, Pi** stream their model calls, so a run's stdout has it all,
//!   by the times the shim read the lines at.
//! - **Antigravity** tells of a call only once it is over. Its request went
//!   out with the prompt or when the last tool was done. When the first token
//!   came isn't known: the thoughts it shows come late.
//! - **Codex, OpenCode** say too little on stdout, but keep the times in
//!   files of their own ([`own`]), of which only the turns that the
//!   evidence has are read. Those files can be gone: such turns are counted,
//!   and their times said to be missing.

use std::collections::BTreeMap;

use chasm_model::{Harness, RunSeq};
use chasm_protocol::ChatPace;
use chasm_run::lines::{LineSplitter, Record};
use chasm_run::session_dir::{IdxRecord, InRecord};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::source::RunSource;
use crate::spool::Follower;

mod evidence;
mod own;

/// Bumped when sessions are to be measured again from their first run.
const VERSION: u32 = 1;

/// An answer of more tokens a second than any model writes was held back.
const HELD_BACK: u64 = 5000;

/// From and to, in Unix milliseconds.
type Span = (i64, i64);

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    version: u32,
    /// How far the runs are read: the run, and the ends of what was read of
    /// its `out.bin`, `out.idx` and `in.log`.
    run: u32,
    out: u64,
    idx: u64,
    input: u64,
    /// When the last line read was written.
    at: i64,
    turns: u32,
    calls: u32,
    model_ms: u64,
    tool_ms: u64,
    /// Some calls took longer than `model_ms` has.
    short: bool,
    /// The first tokens' delays, and how many there are.
    first_ms: u64,
    firsts: u32,
    /// Tokens written, and how long that took.
    written: u64,
    writing_ms: u64,
    turn: Turn,
    /// What isn't added to the times yet, as more may overlap it.
    spans: Spans,
    /// The agent's ID of the main conversation, where lines tell of others.
    main: Option<String>,
    /// Codex's total of tokens at the last call.
    total: u64,
    /// Turns to find in the agent's own files.
    sought: Vec<Sought>,
    rollouts: BTreeMap<String, own::Rollout>,
}

/// The turn under way.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Turn {
    busy: bool,
    /// The model was called.
    called: bool,
    /// When the next request goes out at the earliest.
    ready: Option<i64>,
    /// An extension worked since, maybe while the model was asked.
    unclear: bool,
    call: Option<Call>,
    compacting: Option<i64>,
    /// Since when each tool runs, and each request waits for the user.
    tools: BTreeMap<String, i64>,
    waits: BTreeMap<String, i64>,
}

/// A model call under way.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Call {
    since: i64,
    first: Option<i64>,
    /// Whether there was a call at all shows only later.
    #[serde(default)]
    unsure: bool,
    /// It was asked before `since`, but not known when.
    #[serde(default)]
    late: bool,
    /// What it began with.
    #[serde(default)]
    began: Began,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
enum Began {
    #[default]
    Unknown,
    Thought,
    Text,
    /// Some providers send a tool call only once it is whole.
    Tool,
    /// When it was asked isn't certain.
    Unclear,
}

impl Call {
    fn new(since: i64) -> Self {
        Self {
            since,
            first: None,
            unsure: false,
            late: false,
            began: Began::Unknown,
        }
    }

    /// Forgets the first token if the answer, with this many tokens of
    /// `thoughts`, doesn't show it.
    fn check(&mut self, thoughts: u64) {
        let hidden = match self.began {
            Began::Tool | Began::Unclear => true,
            Began::Text => thoughts > 0,
            Began::Thought | Began::Unknown => false,
        };
        if hidden {
            self.first = None;
        }
    }
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Spans {
    calls: Vec<Span>,
    tools: Vec<Span>,
    waits: Vec<Span>,
}

/// A turn of the evidence whose times the agent's own files have.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Sought {
    /// The agent's session it is in.
    of: String,
    /// Codex's ID of it.
    turn: String,
    from: i64,
    to: Option<i64>,
    called: bool,
    /// Some of its calls were found.
    found: bool,
    /// All that Codex wrote of it was read.
    over: bool,
}

/// `spans` without overlaps, in order.
fn joined(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|(from, to)| to > from);
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::new();
    for (from, to) in spans {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

fn length(spans: Vec<Span>) -> u64 {
    joined(spans)
        .iter()
        .map(|(from, to)| (to - from) as u64)
        .sum()
}

impl Spans {
    /// The model's time, and that of tools alone.
    fn times(&self) -> (u64, u64) {
        let taken = [&self.calls[..], &self.waits].concat();
        let all = [&taken[..], &self.tools].concat();
        (length(self.calls.clone()), length(all) - length(taken))
    }
}

impl State {
    fn new() -> Self {
        Self {
            version: VERSION,
            ..Self::default()
        }
    }

    /// The model is asked at `at`; what an earlier request without an answer
    /// took is left out.
    fn ask(&mut self, at: i64) {
        self.turn.busy = true;
        self.turn.call = Some(Call::new(at));
    }

    /// The model answers from `at` a request whose time isn't known.
    fn asked_before(&mut self, at: i64) {
        self.ask(at);
        self.short = true;
        if let Some(call) = &mut self.turn.call {
            call.late = true;
        }
    }

    /// The model began to write.
    fn first(&mut self, at: i64) {
        if let Some(call) = &mut self.turn.call {
            call.first.get_or_insert(at);
        }
    }

    /// The model's answer, of `tokens` if that is known, ended.
    fn answered(&mut self, at: i64, tokens: Option<u64>) {
        self.calls += 1;
        self.turn.busy = true;
        self.turn.called = true;
        if let Some(call) = self.turn.call.take() {
            self.timed(call, at, tokens);
        }
    }

    /// Adds the times of `call`, which ended at `to`.
    fn timed(&mut self, call: Call, to: i64, tokens: Option<u64>) {
        self.spans.calls.push((call.since, to));
        let Some(first) = call.first.filter(|first| *first >= call.since) else {
            return;
        };
        let writing = (to - first).max(0) as u64;
        if tokens.is_some_and(|tokens| tokens * 1000 > HELD_BACK * writing) {
            return;
        }
        if !call.late {
            self.first_ms += (first - call.since) as u64;
            self.firsts += 1;
        }
        if let Some(tokens) = tokens {
            self.written += tokens;
            self.writing_ms += writing;
        }
    }

    /// The call under way ended, by its answer's end or otherwise.
    fn cut(&mut self, at: i64) {
        if let Some(call) = self.turn.call.take().filter(|call| !call.unsure) {
            self.spans.calls.push((call.since, at));
        }
    }

    fn tool(&mut self, id: &str, at: i64) {
        self.turn.busy = true;
        self.turn.tools.entry(id.to_owned()).or_insert(at);
    }

    fn tool_done(&mut self, id: &str, at: i64) {
        if let Some(since) = self.turn.tools.remove(id) {
            self.spans.tools.push((since, at));
        }
    }

    fn wait(&mut self, id: String, at: i64) {
        self.turn.waits.entry(id).or_insert(at);
    }

    fn wait_done(&mut self, id: &str, at: i64) {
        if let Some(since) = self.turn.waits.remove(id) {
            self.spans.waits.push((since, at));
        }
    }

    fn compacted(&mut self, at: i64) {
        if let Some(since) = self.turn.compacting.take() {
            self.calls += 1;
            self.spans.calls.push((since, at));
        }
    }

    fn end_turn(&mut self, at: i64) {
        self.cut(at);
        let turn = std::mem::take(&mut self.turn);
        self.spans
            .calls
            .extend(turn.compacting.map(|since| (since, at)));
        (self.spans.tools).extend(turn.tools.into_values().map(|since| (since, at)));
        (self.spans.waits).extend(turn.waits.into_values().map(|since| (since, at)));
        self.turns += u32::from(turn.called);
        if let Some(sought) = self.sought.last_mut().filter(|s| s.to.is_none()) {
            sought.to = Some(at);
            sought.called |= turn.called;
        }
    }

    /// Adds up what nothing can overlap any more.
    fn settle(&mut self) {
        if self.turn.busy || self.missing() {
            return;
        }
        let (model, tools) = std::mem::take(&mut self.spans).times();
        self.model_ms += model;
        self.tool_ms += tools;
    }

    /// Whether the agent's own files lack a turn that ended, so far or for
    /// good.
    fn missing(&self) -> bool {
        (self.sought.iter()).any(|s| s.to.is_some() && s.called && !s.found)
    }

    fn pace(&self) -> Option<ChatPace> {
        let turns = self.turns + u32::from(self.turn.called);
        if turns == 0 {
            return None;
        }
        let (model, tools) = self.spans.times();
        let (model_ms, tool_ms) = (self.model_ms + model, self.tool_ms + tools);
        Some(ChatPace {
            turns,
            calls: self.calls,
            model_ms,
            tool_ms,
            partial: self.short || self.missing(),
            first_token_ms: (self.firsts > 0).then(|| self.first_ms / u64::from(self.firsts)),
            tokens_per_s: (self.writing_ms > 0)
                .then(|| self.written as f64 * 1000. / self.writing_ms as f64),
        })
    }

    /// Reads what run `run` has beyond what was read of it.
    fn read(
        &mut self,
        source: &RunSource,
        session: &str,
        run: RunSeq,
        harness: Harness,
    ) -> std::io::Result<()> {
        let mut idx: Vec<IdxRecord> = Vec::new();
        let read = source.visit_idx(
            session,
            run,
            &mut Follower::default(),
            self.idx,
            usize::MAX,
            &mut |record| idx.push(record),
        )?;
        let Some(end) = idx.last().map(|r| r.out_offset) else {
            return Ok(());
        };
        let mut writes = Vec::new();
        let input = source.visit_in(
            session,
            run,
            &mut Follower::default(),
            self.input,
            &mut |record| {
                if let InRecord::Accepted {
                    obs_seq,
                    wall_ms,
                    payload,
                    ..
                } = record
                    && let Some(write) = evidence::write(harness, &payload)
                {
                    writes.push((obs_seq, wall_ms as i64, write));
                }
            },
        )?;
        let mut writes = writes.into_iter().peekable();
        let mut idx = idx.into_iter().peekable();
        let mut lines = LineSplitter::at(self.out);
        source.read_out(session, run, self.out, Some(end), &mut |_, chunk| {
            lines.push(chunk, |at, record| {
                let end = at + record.len();
                while idx.next_if(|r| r.out_offset < end).is_some() {}
                let Some(told) = idx.next_if(|r| r.out_offset == end) else {
                    return;
                };
                while let Some((_, at, write)) = writes.next_if(|w| w.0 < told.obs_seq) {
                    self.wrote(harness, write, at);
                }
                self.at = told.wall_ms as i64;
                if let Record::Line(line) = record {
                    self.line(harness, line, self.at);
                }
            });
            Ok(())
        })?;
        for (_, at, write) in writes {
            self.wrote(harness, write, at);
        }
        self.out = end;
        self.idx = read.valid_len;
        self.input = input.valid_len;
        Ok(())
    }
}

/// Whether `line` ends a turn without being a report of usage, after which
/// [`count`] is worth calling.
pub(crate) fn ends_turn(line: &[u8]) -> bool {
    [&b"\"turn/completed\""[..], b"\"agent_end\""]
        .iter()
        .any(|needle| memchr::memmem::find(line, needle).is_some())
}

fn stored(db: &Connection, session: &str) -> rusqlite::Result<Option<State>> {
    let state: Option<String> = db
        .query_row(
            "SELECT state FROM chat_pace WHERE session_id = ?1",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    Ok(state
        .and_then(|state| serde_json::from_str(&state).ok())
        .filter(|state: &State| state.version == VERSION))
}

/// How `session`'s agent worked, as measured so far.
pub(crate) fn so_far(db: &Connection, session: &str) -> rusqlite::Result<Option<ChatPace>> {
    Ok(stored(db, session)?.and_then(|state| state.pace()))
}

/// Measures what `session`'s runs did since they were last read, and returns
/// how its agent worked over all of them.
pub(crate) fn count(
    db: &Connection,
    source: &RunSource,
    session: &str,
) -> Result<Option<ChatPace>, String> {
    let text = |e: rusqlite::Error| e.to_string();
    let harness = crate::harness::session_harness(db, session).map_err(text)?;
    let before = stored(db, session).map_err(text)?;
    let mut state = stored(db, session)
        .map_err(text)?
        .unwrap_or_else(State::new);
    let runs = source.runs(session).map_err(|e| e.to_string())?;
    let stood_in = state.run;
    for run in runs.into_iter().filter(|r| r.0 >= stood_in) {
        if run.0 > state.run {
            // Nothing of the last run's process goes on.
            state.end_turn(state.at);
            (state.run, state.out, state.idx, state.input) = (run.0, 0, 0, 0);
        }
        (state.read(source, session, run, harness))
            .map_err(|e| format!("cannot read run {run}: {e}"))?;
    }
    match harness {
        Harness::Codex => own::codex(&mut state),
        Harness::OpenCode => own::opencode(&mut state),
        Harness::Claude | Harness::Pi | Harness::Agy => {}
    }
    state.settle();
    if before.as_ref() != Some(&state) {
        let json = serde_json::to_string(&state).expect("the state serializes");
        // Unless the session was deleted meanwhile.
        db.execute(
            "INSERT OR REPLACE INTO chat_pace (session_id, state) \
             SELECT session_id, ?2 FROM sessions WHERE session_id = ?1",
            params![session, json],
        )
        .map_err(text)?;
    }
    Ok(state.pace())
}

#[cfg(test)]
mod tests;
