use super::*;
use crate::queue_edit::EDITABLE;

/// A session's durable state beside its evidence.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Control {
    pub speed: chasm_protocol::SpeedSelection,
    pub draft: Option<Draft>,
    /// Prompts not yet written, in the order they go out.
    pub queued: Vec<QueuedPrompt>,
    /// The texts of prompts in the outbox not written, oldest first: on
    /// their way, or needing the user to send them again.
    pub unwritten: Vec<String>,
    /// The latest prompt sent while no turn ran, while it is pending or
    /// written: it is on its way to start a turn until one starts after
    /// the turn it waits behind ([`crate::scheduler::in_flight`]).
    pub sent: Option<Sent>,
    /// When its latest prompt was queued, whoever sent it.
    pub prompted_ms: Option<i64>,
    /// The scheduler holds its queued prompts, as while a merge rewrites
    /// its checkout ([`crate::scheduler`]). Not durable: chasmd's own
    /// scheduler says so, not the database.
    pub held: bool,
    /// The queued prompt being edited.
    pub edit: Option<chasm_protocol::QueuedEdit>,
    /// Drafts set aside, newest first.
    pub stash: Vec<StashedDraft>,
    /// The latest turn the user has seen.
    pub seen: Option<TurnId>,
    /// What became of its latest finish that was other agents' to act on
    /// ([`crate::finish`]).
    pub finish: Option<(TurnId, crate::finish::Finish)>,
    /// The completed turn whose report to the agents that prompted it is
    /// still to be sent. Not durable: the session's actor works it out.
    pub finish_due: Option<TurnId>,
    /// The runs the user asked to stop ([`crate::stop`]).
    pub stopped: Vec<chasm_model::RunSeq>,
    /// Why the last resume from the current run was blocked, while no
    /// resume from it has started since.
    pub resume_blocked: Option<String>,
    /// The session's wake-ups ([`crate::schedule::recent`]).
    pub wakeups: Vec<crate::schedule::TrackedWakeup>,
    pub ci_notices: Vec<(i64, i64, String)>,
    /// It watches CI, and that isn't paused ([`crate::ci::watching`]).
    pub ci: bool,
    /// The session's watches, as its live snapshot lists them.
    pub watches: Vec<chasm_protocol::WatchSummary>,
    /// The automations made in it ([`crate::automation::cards`]).
    pub automations: Vec<chasm_protocol::AutomationCard>,
    /// The session's latest findings, oldest first, each cut to its first
    /// few items ([`LIVE_FINDINGS`], [`LIVE_FINDING_ITEMS`]).
    pub findings: Vec<chasm_protocol::WatchFinding>,
    /// Older findings than those in `findings` remain.
    pub findings_older: bool,
    /// The ended runs queued prompts ask to resume from.
    pub resuming: Vec<chasm_model::RunSeq>,
    /// The session's current run (`sessions.current_run`): the run chasmd
    /// last launched for it, which may not have shown any evidence yet.
    pub current_run: Option<chasm_model::RunSeq>,
    /// What chasm calls the session besides its agent ([`Titles`]).
    pub titles: Titles,
    /// It was never sent a prompt and continues no other conversation
    /// ([`UNPROMPTED`]).
    pub unprompted: bool,
    /// The setup of the new worktree it was made in, once that stopped
    /// short and holds its prompts.
    pub setup_stopped: Option<SetupStopped>,
}

impl Control {
    /// Whether the completed `turn` is other agents' to act on, not the
    /// user's.
    pub fn quiet(&self, turn: TurnId) -> bool {
        match self.finish {
            Some((at, finish)) if at == turn => finish.quiet(),
            _ => self.finish_due == Some(turn),
        }
    }

    /// Whether the user marked the finish of `turn` unread.
    pub fn marked_unread(&self, turn: TurnId) -> bool {
        self.finish == Some((turn, crate::finish::Finish::Unread))
    }

    /// What can wake the session's agent without the user, if anything can.
    pub fn armed(&self) -> Option<chasm_protocol::Armed> {
        use chasm_protocol::{Armed, WakeupCadence, WatchState};
        let mut armed = Armed {
            ci: self.ci,
            watches: (self.watches.iter())
                .filter(|w| matches!(w.state, WatchState::Active {}))
                .count() as u32,
            ..Armed::default()
        };
        for beat in self
            .wakeups
            .iter()
            .map(|t| &t.wakeup)
            .filter(|b| b.ended.is_none())
        {
            let once = match beat.cadence {
                WakeupCadence::At { at_ms } => Some(at_ms),
                _ => None,
            };
            let next = beat.next_ms.or(once);
            armed.next_ms = armed.next_ms.into_iter().chain(next).min();
            if let Some(at_ms) = once {
                armed.wake_ups += 1;
                armed.wake_at_ms = Some(armed.wake_at_ms.map_or(at_ms, |at| at.min(at_ms)));
            } else {
                armed.repeating += 1;
                armed.repeat = (armed.repeating == 1).then(|| beat.cadence.clone());
            }
        }
        (armed != Armed::default()).then_some(armed)
    }
}

/// The sessions never sent a prompt that continue no other conversation. A
/// run starts only for a prompt, and pruning may leave no prompt of a
/// session that ran, so one with a run was sent some.
const UNPROMPTED: &str = "SELECT s.session_id FROM sessions s \
     WHERE s.current_run IS NULL AND s.resume_from IS NULL \
       AND NOT EXISTS (SELECT 1 FROM prompts p WHERE p.session_id = s.session_id) \
       AND NOT EXISTS (SELECT 1 FROM session_forks f WHERE f.session_id = s.session_id) \
       AND NOT EXISTS (SELECT 1 FROM session_handovers h WHERE h.session_id = s.session_id)";

/// How many of a session's latest findings its live snapshot carries.
pub const LIVE_FINDINGS: u32 = 20;

/// How many items of each finding its live snapshot carries.
pub const LIVE_FINDING_ITEMS: usize = 3;

/// The session's latest [`LIVE_FINDINGS`] findings, oldest first, each
/// cut to [`LIVE_FINDING_ITEMS`] items, and whether older ones remain.
fn live_findings(
    db: &Connection,
    session: &str,
) -> rusqlite::Result<(Vec<chasm_protocol::WatchFinding>, bool)> {
    let Ok(session) = session.parse::<SessionId>() else {
        return Ok((Vec::new(), false));
    };
    let mut findings = crate::watches::view::findings(db, session, None, None, LIVE_FINDINGS + 1)?;
    let older = findings.len() > LIVE_FINDINGS as usize;
    findings.truncate(LIVE_FINDINGS as usize);
    for f in &mut findings {
        if f.items.len() > LIVE_FINDING_ITEMS {
            f.more = (f.items.len() - LIVE_FINDING_ITEMS) as u32;
            f.items.truncate(LIVE_FINDING_ITEMS);
        }
    }
    findings.reverse();
    Ok((findings, older))
}

/// A prompt sent to start a turn ([`Control::sent`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    pub run: chasm_model::RunSeq,
    /// The turn it waits behind ([`turn_key`]).
    pub wait_turn: String,
    pub queued_ms: i64,
    /// The prompt as a title ([`chasm_model::prompt_title_with`]).
    pub title: Option<String>,
}

/// Each session's latest prompt sent to start a turn, by its outbox row,
/// with whether that row is pending or written.
const SENT: &str = "SELECT p.session_id, p.run, p.wait_turn, p.queued_at, \
     o.status IN ('pending', 'written'), p.text, p.attachments FROM prompts p JOIN outbox o ON o.intent_id = p.intent_id \
     WHERE p.status = 'dispatched' AND p.wait_turn IS NOT NULL";

/// The [`Sent`] of a row of [`SENT`], if its prompt is on its way.
fn sent_at(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Sent>> {
    let run: String = row.get(1)?;
    let (Some(run), true) = (crate::source::parse_run(&run), row.get::<_, bool>(4)?) else {
        return Ok(None);
    };
    Ok(Some(Sent {
        run,
        wait_turn: row.get(2)?,
        queued_ms: row.get(3)?,
        title: chasm_model::prompt_title_with(
            &row.get::<_, String>(5)?,
            &crate::attach::from_json(&row.get::<_, String>(6)?),
        ),
    }))
}

/// A worktree setup that stopped short of its end.
#[derive(Clone, Debug, PartialEq)]
pub struct SetupStopped {
    /// The run of it that stopped (`worktree_ops.attempt`).
    pub attempt: String,
    pub at_ms: i64,
    /// Why its step failed; none when chasmd stopped while it ran.
    pub message: Option<String>,
}

fn setup_stopped(db: &Connection, session: &str) -> rusqlite::Result<Option<SetupStopped>> {
    db.query_row(
        "SELECT COALESCE(attempt, op_id), updated_at, failure FROM worktree_ops \
         WHERE session_id = ?1 AND state NOT IN ('running', 'waiting')",
        [session],
        |r| {
            let failure: Option<String> = r.get(2)?;
            Ok(SetupStopped {
                attempt: r.get(0)?,
                at_ms: r.get(1)?,
                message: failure
                    .and_then(|f| {
                        chasm_protocol::wire::from_json_str::<chasm_protocol::WorktreeFailure>(&f)
                            .ok()
                    })
                    .map(|f| f.message),
            })
        },
    )
    .optional()
}

/// The session's names chasm keeps (`sessions.renamed`,
/// `generated_title` and `title_claimed`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Titles {
    /// The name the user gave it, over every other.
    pub renamed: Option<String>,
    /// The title chasm generated for it ([`crate::titles`]).
    pub generated: Option<String>,
    /// A generation was started for it.
    pub claimed: bool,
}

/// The title a session shows: the user's name for it, else its agent's
/// (`agent`), else the one chasm generated, else its first prompt read as
/// a title (`first`). One with no text but whitespace counts as none.
pub fn title_over(
    renamed: Option<&str>,
    agent: Option<&str>,
    generated: Option<&str>,
    first: Option<&str>,
) -> Option<String> {
    [renamed, agent, generated, first]
        .into_iter()
        .flatten()
        .find(|t| !t.trim().is_empty())
        .map(str::to_owned)
}

impl Titles {
    /// The title shown over `live`'s own (see [`title_over`]).
    pub fn over(&self, live: &LiveState) -> Option<String> {
        title_over(
            self.renamed.as_deref(),
            live.title.as_deref(),
            self.generated.as_deref(),
            live.first_prompt.as_deref(),
        )
    }
}

/// What a side chat is called, whatever its agent or first prompt says.
const SIDE_CHAT_TITLE: &str = "Side chat";

/// The title `session`, whose live state is `live`, shows; its own, if
/// its stored titles can't be read.
pub(crate) fn shown_title(db: &Connection, session: &str, live: &LiveState) -> Option<String> {
    let role = crate::role::read(db, session)
        .inspect_err(|e| eprintln!("chasmd: cannot read session {session}: {e}"))
        .unwrap_or_default();
    if role.is_some_and(SessionRole::is_side_chat) {
        return Some(SIDE_CHAT_TITLE.to_owned());
    }
    titles(db, session)
        .inspect_err(|e| eprintln!("chasmd: cannot read session {session}'s titles: {e}"))
        .unwrap_or_default()
        .over(live)
}

/// The session's [`Titles`]; the default for a session without a row.
pub fn titles(db: &Connection, session: &str) -> rusqlite::Result<Titles> {
    db.query_row(
        "SELECT renamed, generated_title, title_claimed FROM sessions WHERE session_id = ?1",
        [session],
        |r| titles_at(r, 0),
    )
    .optional()
    .map(Option::unwrap_or_default)
}

/// [`Titles`] from `renamed`, `generated_title` and `title_claimed` of
/// `row`, from column `at` on.
pub(super) fn titles_at(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Titles> {
    Ok(Titles {
        renamed: row.get(at)?,
        generated: row.get(at + 1)?,
        claimed: row.get(at + 2)?,
    })
}

pub(super) fn speed_selection(
    db: &Connection,
    session: &str,
) -> rusqlite::Result<chasm_protocol::SpeedSelection> {
    Ok(db
        .query_row(
            "SELECT speed, confirmed_speeds FROM sessions WHERE session_id = ?1",
            [session],
            |r| {
                let json: String = r.get(1)?;
                Ok(chasm_protocol::SpeedSelection {
                    tier: r.get(0)?,
                    confirmed: serde_json::from_str(&json).unwrap_or_default(),
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

impl Control {
    pub fn draft(&self) -> Draft {
        self.draft.clone().unwrap_or(empty_draft())
    }
}

pub fn control(db: &Connection, session: &str) -> rusqlite::Result<Control> {
    let draft = draft(db, session)?.map(editable);
    let mut stmt = db.prepare_cached(&format!(
        "SELECT action_id, text, mode, queued_at, attachments, source, {EDITABLE} \
         FROM prompts WHERE session_id = ?1 AND status = 'queued' ORDER BY seq"
    ))?;
    let queued = stmt
        .query_map([session], |r| queued_at(r, 0))?
        .filter_map(Result::transpose)
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt =
        db.prepare_cached(&format!("{UNWRITTEN} AND o.session_id = ?1 ORDER BY o.seq"))?;
    let unwritten = stmt
        .query_map([session], |r| r.get(1))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = db.prepare_cached(&format!(
        "{SENT} AND p.session_id = ?1 ORDER BY o.seq DESC LIMIT 1"
    ))?;
    let sent = stmt.query_row([session], sent_at).optional()?.flatten();
    let (findings, findings_older) = live_findings(db, session)?;
    Ok(Control {
        speed: speed_selection(db, session)?,
        draft,
        queued,
        unwritten,
        sent,
        prompted_ms: db
            .prepare_cached("SELECT MAX(queued_at) FROM prompts WHERE session_id = ?1")?
            .query_row([session], |r| r.get(0))?,
        held: false,
        edit: crate::queue_edit::open(db, session)?,
        stash: stash(db, session)?,
        seen: seen(db, session)?,
        finish: crate::finish::read(db, session)?,
        finish_due: None,
        stopped: crate::stop::stopped_runs(db, session)?,
        resume_blocked: resume_blocked(db, session)?,
        wakeups: crate::schedule::recent(db, session)?,
        ci: crate::ci::watching(db, session)?,
        ci_notices: db
            .prepare_cached(
                "SELECT id,at_ms,text FROM (SELECT rowid AS id,at_ms,text FROM ci_notices
 WHERE session=? ORDER BY at_ms DESC,rowid DESC LIMIT 64) ORDER BY at_ms,id",
            )?
            .query_map([session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?,
        watches: match session.parse::<SessionId>() {
            Ok(id) => crate::watches::view::summaries(
                db,
                &chasm_protocol::WatchScope::Session { session: id },
            )?,
            Err(_) => Vec::new(),
        },
        automations: crate::automation::cards(db, session)?,
        findings,
        findings_older,
        resuming: resuming(db, session)?,
        current_run: current_run(db, session)?,
        titles: titles(db, session)?,
        unprompted: db
            .prepare_cached(&format!("{UNPROMPTED} AND s.session_id = ?1"))?
            .exists([session])?,
        setup_stopped: setup_stopped(db, session)?,
    })
}

/// The session and text of each prompt in the outbox not written.
const UNWRITTEN: &str = "SELECT o.session_id, p.text FROM outbox o \
     JOIN prompts p ON p.intent_id = o.intent_id \
     WHERE o.retired_by IS NULL AND o.status <> 'written'";

/// The inline questions of `live` still unanswered once queued prompts and
/// in-flight prompt writes in `db` are accounted for.
pub(crate) fn open_pending_questions(
    db: &Connection,
    session: &str,
    live: &LiveState,
) -> rusqlite::Result<Vec<chasm_model::PendingQuestion>> {
    let mut open = live.pending_questions.clone();
    if open.is_empty() {
        return Ok(open);
    }
    let mut stmt = db.prepare_cached(
        "SELECT text FROM prompts WHERE session_id = ?1 AND status = 'queued' \
         UNION ALL \
         SELECT p.text FROM outbox o JOIN prompts p ON p.intent_id = o.intent_id \
         WHERE o.session_id = ?1 AND o.retired_by IS NULL AND o.status <> 'written'",
    )?;
    for text in stmt.query_map([session], |r| r.get::<_, String>(0))? {
        let text = text?;
        if chasm_model::Harness::Codex.context_command(&text).is_none() {
            chasm_model::async_questions::settle(&mut open, &text);
            if open.is_empty() {
                return Ok(open);
            }
        }
    }
    // A structured reply already written to stdin may not yet have been
    // projected back into `live.pending_questions`. Question IDs are unique
    // per question, so matching structured replies directly cannot falsely
    // settle newer questions from older turns.
    let prefix = format!("{}%", chasm_model::async_questions::START);
    let mut stmt = db.prepare_cached(
        "SELECT p.text FROM outbox o JOIN prompts p ON p.intent_id = o.intent_id \
         WHERE o.session_id = ?1 AND o.retired_by IS NULL AND o.status = 'written' \
           AND ltrim(p.text) LIKE ?2",
    )?;
    for text in stmt.query_map(params![session, prefix], |r| r.get::<_, String>(0))? {
        let text = text?;
        if let Some(batch) = chasm_model::async_questions::replies(&text) {
            open.retain(|q| !batch.iter().any(|r| r.id == q.id));
            if open.is_empty() {
                return Ok(open);
            }
        }
    }
    Ok(open)
}

/// A queued prompt from `action_id`, `text`, `mode`, `queued_at`,
/// `attachments`, `source` and [`EDITABLE`] of `row`, from column `at` on;
/// none if its action ID can't be read.
pub(super) fn queued_at(
    row: &rusqlite::Row<'_>,
    at: usize,
) -> rusqlite::Result<Option<QueuedPrompt>> {
    let action: String = row.get(at)?;
    let text = row.get(at + 1)?;
    let mode: String = row.get(at + 2)?;
    let queued_ms = row.get(at + 3)?;
    let attachments: String = row.get(at + 4)?;
    let source: Option<String> = row.get(at + 5)?;
    let editable = row.get(at + 6)?;
    Ok(action.parse().ok().map(|action| QueuedPrompt {
        action,
        text,
        attachments: attach::from_json(&attachments),
        mode: parse_mode(&mode),
        queued_ms,
        source: source.as_deref().and_then(crate::prompts::source),
        editable,
    }))
}

/// Every stored session's [`control`] as the Index reads it, each table
/// read once: without the stash, wake-ups, CI notices, watches and
/// findings, which only a session's own topics show. Read in a transaction, they are of one state.
pub fn index_controls(db: &Connection) -> rusqlite::Result<HashMap<String, Control>> {
    let mut controls: HashMap<String, Control> = HashMap::new();
    let mut stmt = db.prepare(
        "SELECT session_id, renamed, generated_title, title_claimed, current_run \
         FROM sessions",
    )?;
    for row in stmt.query_map([], |r| {
        let current_run: Option<String> = r.get(4)?;
        Ok((
            r.get::<_, String>(0)?,
            titles_at(r, 1)?,
            current_run.as_deref().and_then(crate::source::parse_run),
        ))
    })? {
        let (session, titles, current_run) = row?;
        controls.insert(
            session,
            Control {
                titles,
                current_run,
                ..Control::default()
            },
        );
    }
    // Rows of sessions no longer stored are left out.
    let mut each =
        |sql: &str,
         fold: &mut dyn FnMut(&mut Control, &rusqlite::Row<'_>) -> rusqlite::Result<()>|
         -> rusqlite::Result<()> {
            let mut stmt = db.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(control) = controls.get_mut(&row.get::<_, String>(0)?) {
                    fold(control, row)?;
                }
            }
            Ok(())
        };
    each(UNPROMPTED, &mut |c, _| {
        c.unprompted = true;
        Ok(())
    })?;
    each(
        "SELECT session_id, rev, text, attachments FROM drafts",
        &mut |c, r| {
            c.draft = Some(editable(draft_at(r, 1)?));
            Ok(())
        },
    )?;
    each(
        &format!(
            "SELECT session_id, action_id, text, mode, queued_at, attachments, source, \
             {EDITABLE}, resume_from FROM prompts WHERE status = 'queued' ORDER BY seq"
        ),
        &mut |c, r| {
            c.queued.extend(queued_at(r, 1)?);
            let from: Option<String> = r.get(8)?;
            if let Some(run) = from.as_deref().and_then(crate::source::parse_run)
                && !c.resuming.contains(&run)
            {
                c.resuming.push(run);
            }
            Ok(())
        },
    )?;
    each(&format!("{UNWRITTEN} ORDER BY o.seq"), &mut |c, r| {
        c.unwritten.push(r.get(1)?);
        Ok(())
    })?;
    // The latest wins.
    each(&format!("{SENT} ORDER BY o.seq"), &mut |c, r| {
        c.sent = sent_at(r)?;
        Ok(())
    })?;
    each(
        "SELECT session_id, MAX(queued_at) FROM prompts GROUP BY session_id",
        &mut |c, r| {
            c.prompted_ms = r.get(1)?;
            Ok(())
        },
    )?;
    each(
        "SELECT session_id, run, turn FROM seen_marks",
        &mut |c, r| {
            c.seen = Some(turn_at(r, 1)?);
            Ok(())
        },
    )?;
    each(
        "SELECT session_id, run, turn, state FROM reported_finishes",
        &mut |c, r| {
            c.finish = Some(crate::finish::finish_at(r, 1)?);
            Ok(())
        },
    )?;
    each(
        &format!(
            "SELECT session_id, run_id FROM stop_intents WHERE {}",
            crate::stop::QUIET
        ),
        &mut |c, r| {
            c.stopped
                .extend(crate::source::parse_run(&r.get::<_, String>(1)?));
            Ok(())
        },
    )?;
    // As [`resume_blocked`] reads it: the latest attempt from the current
    // run wins.
    each(
        "SELECT a.session_id, a.new_run, a.detail FROM resume_attempts a JOIN sessions s \
         ON s.session_id = a.session_id AND s.current_run = a.from_run ORDER BY a.attempt_id",
        &mut |c, r| {
            let new_run: Option<String> = r.get(1)?;
            c.resume_blocked = new_run.is_none().then(|| r.get(2)).transpose()?;
            Ok(())
        },
    )?;
    Ok(controls)
}

/// The latest turn the user has seen of the session, if any.
pub fn seen(db: &Connection, session: &str) -> rusqlite::Result<Option<TurnId>> {
    db.query_row(
        "SELECT run, turn FROM seen_marks WHERE session_id = ?1",
        [session],
        |r| turn_at(r, 0),
    )
    .optional()
}

/// A [`TurnId`] from `run` and `turn` of `row`, from column `at` on.
pub(super) fn turn_at(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<TurnId> {
    Ok(TurnId {
        run: chasm_model::RunSeq(row.get(at)?),
        n: row.get(at + 1)?,
    })
}

/// The actions that queued the session's queued prompts.
pub fn queued_actions(db: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT action_id FROM prompts WHERE session_id = ?1 AND status = 'queued' ORDER BY seq",
    )?;
    stmt.query_map([session], |r| r.get(0))?.collect()
}

pub(super) fn resuming(
    db: &Connection,
    session: &str,
) -> rusqlite::Result<Vec<chasm_model::RunSeq>> {
    let mut stmt = db.prepare_cached(
        "SELECT DISTINCT resume_from FROM prompts WHERE session_id = ?1 AND status = 'queued' \
         AND resume_from IS NOT NULL",
    )?;
    stmt.query_map([session], |r| r.get::<_, String>(0))?
        .filter_map(|run| run.map(|run| crate::source::parse_run(&run)).transpose())
        .collect()
}

pub(super) fn current_run(
    db: &Connection,
    session: &str,
) -> rusqlite::Result<Option<chasm_model::RunSeq>> {
    let run: Option<Option<String>> = crate::session_row::current_run(db, session).optional()?;
    Ok(run.flatten().as_deref().and_then(crate::source::parse_run))
}

/// The detail of the session's last resume attempt from its current run,
/// if that attempt was blocked: a resume that starts moves the current run
/// on.
pub(crate) fn resume_blocked(db: &Connection, session: &str) -> rusqlite::Result<Option<String>> {
    let last: Option<(Option<String>, String)> = db
        .prepare_cached(
            "SELECT a.new_run, a.detail FROM resume_attempts a JOIN sessions s \
             ON s.session_id = a.session_id AND s.current_run = a.from_run \
             WHERE a.session_id = ?1 ORDER BY a.attempt_id DESC LIMIT 1",
        )?
        .query_row([session], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(last.and_then(|(new_run, detail)| new_run.is_none().then_some(detail)))
}

pub(crate) fn draft(db: &Connection, session: &str) -> rusqlite::Result<Option<Draft>> {
    db.query_row(
        "SELECT rev, text, attachments FROM drafts WHERE session_id = ?1",
        [session],
        |r| draft_at(r, 0),
    )
    .optional()
}

/// Whether something typed in `session` waits to be sent, set aside or not.
pub(crate) fn unsent(db: &Connection, session: &str) -> rusqlite::Result<bool> {
    let typed =
        draft(db, session)?.is_some_and(|d| !d.text.trim().is_empty() || !d.attachments.is_empty());
    Ok(typed
        || db
            .prepare_cached("SELECT 1 FROM draft_stash WHERE session_id = ?1")?
            .exists([session])?)
}

/// A [`Draft`] from `rev`, `text` and `attachments` of `row`, from column
/// `at` on.
pub(super) fn draft_at(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Draft> {
    Ok(Draft {
        rev: DraftRev(row.get::<_, i64>(at)? as u64),
        text: row.get(at + 1)?,
        attachments: attach::from_json(&row.get::<_, String>(at + 2)?),
    })
}

/// `draft` as the composer takes it back ([`attach::editable`]); stored,
/// it stays as it was until the composer saves it.
pub(super) fn editable(draft: Draft) -> Draft {
    let (text, attachments) = attach::editable(draft.text, draft.attachments);
    Draft {
        text,
        attachments,
        ..draft
    }
}

pub(super) fn empty_draft() -> Draft {
    Draft {
        rev: DraftRev(0),
        text: String::new(),
        attachments: Vec::new(),
    }
}

pub(super) fn parse_mode(mode: &str) -> SendMode {
    match mode {
        "steer" => SendMode::Steer,
        _ => SendMode::Queue,
    }
}

pub(super) fn mode_str(mode: SendMode) -> &'static str {
    match mode {
        SendMode::Queue => "queue",
        SendMode::Steer => "steer",
    }
}

/// A turn as a prompt's `wait_turn` records it.
pub fn turn_key(turn: Option<TurnId>) -> String {
    turn.map_or_else(String::new, |t| format!("{}.{}", t.run, t.n))
}
