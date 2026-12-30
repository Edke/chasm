//! Whose each call of the logs is: which chat it counts for, and whether a
//! chasm session's run made it, whose own report has it then.
//!
//! A call that several sessions' logs have counts once, at the time of its
//! first copy and with the most tokens any has. A run's own copy says best
//! whose it is: a run made a call if the log is of an agent session the
//! chasm session ran and the call falls in one of its runs. Otherwise it is
//! the original's, whose log was made first: a copy's calls may keep their
//! times or get new ones, but its log is always made later.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use chasm_model::Harness;
use rusqlite::{Connection, Result, Row as SqlRow};

/// A run may start a moment before its process is noted, and what it wrote
/// last may be dated after its end.
const BEFORE_RUN_MS: i64 = 5_000;
const AFTER_RUN_MS: i64 = 60_000;

/// A chasm session.
pub(super) struct Session {
    pub harness: Harness,
    pub profile: String,
    pub cwd: String,
    /// The session that started it, as a worker or side chat.
    pub lead: Option<String>,
    pub side: bool,
    pub deleted: bool,
    created_ms: i64,
    /// When its runs started and ended, where known.
    runs: Vec<(i64, i64)>,
}

/// A session some log is of.
pub(super) struct Logged {
    pub harness: Harness,
    pub native_id: String,
    pub parent: Option<String>,
    pub cwd: String,
    pub title: String,
    pub profile: Option<String>,
    pub deleted: bool,
    pub listed: bool,
    born_ms: i64,
    last_ms: i64,
    /// Its runs as `totals` takes them.
    ran: Ran,
}

/// When chasm sessions' runs ran an agent session: each one's start, with
/// its end and the chasm session.
pub(super) type Ran = BTreeMap<i64, (i64, String)>;

/// What a session's log counts for.
pub(super) struct Place {
    /// The agent session it is of: the one that started it, if it is a
    /// subagent.
    pub harness: Harness,
    pub native_id: String,
    pub ran: Ran,
    /// A run's reports leave out what it used: Antigravity's say nothing of
    /// subagents.
    pub unreported: bool,
    /// The profile of what no run made.
    pub profile: Option<String>,
}

impl Place {
    /// The chasm session whose run made a call at `at_ms`.
    fn run_at(&self, at_ms: i64) -> Option<&str> {
        (self.ran.range(..=at_ms).rev())
            .find(|(_, (to, _))| at_ms <= *to)
            .map(|(_, (_, session))| session.as_str())
    }
}

#[derive(Default)]
pub(super) struct Whose {
    pub sessions: HashMap<String, Session>,
    pub logged: HashMap<i64, Logged>,
    pub places: HashMap<i64, Place>,
    /// The rows of `logged` by what they are of.
    by_native: HashMap<(Harness, String), i64>,
    /// Changes once another connection writes to `usage.sqlite`.
    version: i64,
}

/// One call, or several alike.
#[derive(Clone, Debug)]
pub(super) struct Row {
    /// The first of them, and the last.
    pub at: i64,
    pub last: i64,
    pub model: String,
    pub calls: u64,
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub cost: Option<f64>,
    /// Whether these are known depends on where it is from.
    pub cache_write_1h: Option<u64>,
    pub fast: Option<bool>,
    /// The size a price goes by; `None` where it differs, or isn't known.
    pub context: Option<u64>,
}

impl Row {
    pub fn new_tokens(&self) -> u64 {
        self.input + self.cache_write + self.output
    }

    pub fn whole_input(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    fn read(r: &SqlRow) -> Result<Self> {
        let mut row = Self {
            at: r.get(2)?,
            last: r.get(2)?,
            model: r.get(3)?,
            calls: 1,
            input: r.get(4)?,
            cache_read: r.get(5)?,
            cache_write: r.get(6)?,
            output: r.get(7)?,
            cost: r.get(8)?,
            cache_write_1h: Some(r.get(9)?),
            fast: r.get(10)?,
            context: None,
        };
        row.context = Some(row.whole_input());
        Ok(row)
    }

    /// Takes what another copy of the call has more of.
    fn most(&mut self, o: &Self) {
        self.at = self.at.min(o.at);
        self.last = self.at;
        self.input = self.input.max(o.input);
        self.cache_read = self.cache_read.max(o.cache_read);
        self.cache_write = self.cache_write.max(o.cache_write);
        self.cache_write_1h = self.cache_write_1h.max(o.cache_write_1h);
        self.output = self.output.max(o.output);
        self.context = Some(self.whole_input());
    }
}

impl Whose {
    /// Reads both databases' sessions; `usage` is `usage.sqlite`.
    pub fn read(usage: &Connection, chasm: &Connection) -> Result<Self> {
        let logged = logged(usage)?;
        let mut whose = Self {
            sessions: sessions(usage, chasm)?,
            by_native: (logged.iter())
                .map(|(id, l)| ((l.harness, l.native_id.clone()), *id))
                .collect(),
            logged,
            places: HashMap::new(),
            version: version(usage)?,
        };
        let natives = natives(chasm)?;
        let places = (whose.logged.iter())
            .map(|(id, log)| (*id, whose.place(log, &natives)))
            .collect();
        whose.places = places;
        Ok(whose)
    }

    /// Nothing but `usage` itself wrote to `usage.sqlite` since it was read
    /// through that.
    pub fn stands(&self, usage: &Connection) -> Result<bool> {
        Ok(version(usage)? == self.version)
    }

    /// The log's row of an agent session.
    pub fn log(&self, harness: Harness, native_id: &str) -> Option<&Logged> {
        let id = self.by_native.get(&(harness, native_id.to_owned()))?;
        self.logged.get(id)
    }

    fn place(&self, log: &Logged, natives: &HashMap<String, Vec<String>>) -> Place {
        let mut root = log;
        let mut native_id = &log.native_id;
        for _ in 0..16 {
            let Some(parent) = &root.parent else { break };
            native_id = parent;
            match self.log(log.harness, parent) {
                Some(log) => root = log,
                None => break,
            }
        }
        let mut ran = Ran::new();
        let mut owner: Option<&Session> = None;
        for id in natives.get(native_id).into_iter().flatten() {
            let Some(session) = self.sessions.get(id).filter(|s| s.harness == log.harness) else {
                continue;
            };
            if owner.is_none_or(|o| o.created_ms <= session.created_ms) {
                owner = Some(session);
            }
            if session.runs.is_empty() {
                ran.insert(session.created_ms, (i64::MAX, id.clone()));
            }
            for (from, to) in &session.runs {
                let to = to.saturating_add(AFTER_RUN_MS);
                ran.insert(from - BEFORE_RUN_MS, (to, id.clone()));
            }
        }
        let known = || (self.log(log.harness, native_id)).and_then(|l| l.profile.clone());
        Place {
            harness: log.harness,
            unreported: log.harness == Harness::Agy && *native_id != log.native_id,
            native_id: native_id.clone(),
            ran,
            profile: (owner.map(|s| s.profile.clone()))
                .or_else(known)
                .or_else(|| log.profile.clone()),
        }
    }

    /// The sessions whose runs aren't as `totals` takes them, with the times
    /// from the first to the last at which that may matter to their calls.
    pub fn changed(&self) -> Vec<(i64, i64, i64)> {
        (self.logged.iter())
            .filter_map(|(id, log)| {
                let from = differ(&log.ran, &self.places[id].ran)?;
                Some((*id, from, log.last_ms))
            })
            .collect()
    }

    /// Gives `each` every call made from `from` on and before `to`, with the
    /// session whose copy counts and the chasm session whose run made it.
    pub fn calls(
        &self,
        usage: &Connection,
        from: i64,
        to: i64,
        each: &mut dyn FnMut(i64, Option<&str>, Row),
    ) -> Result<()> {
        // A copy in the time may be of a call before it.
        let mut stmt = usage.prepare_cached(
            "SELECT key, session, at_ms, model, input, cache_read, cache_write, output, cost_usd, \
             cache_write_1h, fast FROM calls \
             WHERE key IN (SELECT key FROM calls WHERE at_ms >= ?1 AND at_ms < ?2) ORDER BY key",
        )?;
        let mut rows = stmt.query([from, to])?;
        let mut copies: Vec<(i64, Row)> = Vec::new();
        let mut key = None;
        loop {
            let row = rows.next()?;
            let next: Option<i64> = row.map(|r| r.get(0)).transpose()?;
            if next != key {
                if let Some((session, run, call)) = self.original(&mut copies)
                    && (from..to).contains(&call.at)
                {
                    each(session, run, call);
                }
                key = next;
            }
            let Some(row) = row else { return Ok(()) };
            let session = row.get(1)?;
            if self.places.contains_key(&session) {
                copies.push((session, Row::read(row)?));
            }
        }
    }

    /// The one call that `copies` are of, which it empties.
    fn original(&self, copies: &mut Vec<(i64, Row)>) -> Option<(i64, Option<&str>, Row)> {
        let (first, mut call) = copies.pop()?;
        if copies.is_empty() {
            return Some((first, self.places[&first].run_at(call.at), call));
        }
        copies.push((first, call.clone()));
        for (_, copy) in &*copies {
            call.most(copy);
        }
        let (session, copy) = (copies.drain(..))
            .max_by_key(|(id, _)| {
                let log = &self.logged[id];
                let run = self.places[id].run_at(call.at).is_some();
                (run, Reverse(log.born_ms), Reverse(&log.native_id))
            })
            .expect("there is one");
        call.model = copy.model;
        call.fast = copy.fast;
        call.cost = copy.cost;
        Some((session, self.places[&session].run_at(call.at), call))
    }
}

fn version(usage: &Connection) -> Result<i64> {
    usage.pragma_query_value(None, "data_version", |r| r.get(0))
}

/// The first time from which `a` and `b` don't say the same.
fn differ(a: &Ran, b: &Ran) -> Option<i64> {
    (a.keys().chain(b.keys()))
        .filter_map(|from| match (a.get(from), b.get(from)) {
            (Some(a), Some(b)) if a == b => None,
            (Some((a, of)), Some((b, to))) if of == to => Some(*a.min(b)),
            _ => Some(*from),
        })
        .min()
}

fn sessions(usage: &Connection, chasm: &Connection) -> Result<HashMap<String, Session>> {
    let mut out = HashMap::new();
    let mut stmt = chasm.prepare_cached(
        "SELECT session_id, harness, profile_id, cwd, created_at, \
         coalesce(side_chat_of, parent_session), side_chat_of IS NOT NULL, 0 FROM sessions \
         UNION ALL SELECT session_id, harness, profile_id, cwd, created_at, \
         parent_session, side, 1 FROM deleted_sessions",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let Some(harness) = Harness::parse(&r.get::<_, String>(1)?) else {
            continue;
        };
        out.insert(
            r.get(0)?,
            Session {
                harness,
                profile: r.get(2)?,
                cwd: r.get(3)?,
                created_ms: r.get(4)?,
                lead: r.get(5)?,
                side: r.get(6)?,
                deleted: r.get(7)?,
                runs: Vec::new(),
            },
        );
    }
    let ended: HashMap<(String, String), i64> = chasm
        .prepare_cached(
            "SELECT session_id, run_id, ended_at FROM runs \
             UNION ALL SELECT session_id, key, value FROM deleted_sessions, json_each(ended)",
        )?
        .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
        .collect::<Result<_>>()?;
    let mut stmt = usage
        .prepare_cached("SELECT session_id, run, started_ms FROM runs ORDER BY session_id, run")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (id, run, started): (String, u32, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        if let Some(session) = out.get_mut(&id) {
            let end = ended.get(&(id, run.to_string())).copied();
            session.runs.push((started, end.unwrap_or(i64::MAX)));
        }
    }
    Ok(out)
}

/// The chasm sessions that ran each agent session.
fn natives(chasm: &Connection) -> Result<HashMap<String, Vec<String>>> {
    let mut stmt = chasm.prepare_cached(
        "SELECT provider_session_id, session_id FROM run_jsonl \
         WHERE provider_session_id IS NOT NULL \
         UNION SELECT provider_session_id, session_id FROM provider_sessions \
         UNION SELECT value, session_id FROM deleted_sessions, json_each(natives)",
    )?;
    let mut rows = stmt.query([])?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?).or_default().push(r.get(1)?);
    }
    Ok(out)
}

fn logged(usage: &Connection) -> Result<HashMap<i64, Logged>> {
    let mut stmt = usage.prepare_cached(
        "SELECT id, harness, native_id, parent, cwd, title, profile_id, deleted, listed, \
         born_ms, last_ms, ran FROM sessions",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = HashMap::new();
    while let Some(r) = rows.next()? {
        if let Some(harness) = Harness::parse(&r.get::<_, String>(1)?) {
            out.insert(
                r.get(0)?,
                Logged {
                    harness,
                    native_id: r.get(2)?,
                    parent: r.get(3)?,
                    cwd: r.get(4)?,
                    title: r.get(5)?,
                    profile: r.get(6)?,
                    deleted: r.get(7)?,
                    listed: r.get(8)?,
                    born_ms: r.get(9)?,
                    last_ms: r.get(10)?,
                    ran: serde_json::from_str(r.get_ref(11)?.as_str()?).unwrap_or_default(),
                },
            );
        }
    }
    Ok(out)
}
