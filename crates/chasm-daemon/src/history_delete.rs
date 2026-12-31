//! Deleting a past session from History ([`Action::DeleteHistory`]).
//!
//! What goes is planned from the history index and chasmd's database
//! ([`plan`]), for the dialog that asks ([`FetchReq::HistoryDeletion`]) and
//! again when the action comes:
//!
//! - the session's transcripts, and what its harness keeps of it alone
//!   beside them ([`chasm_history::Adapter::deleted`]), move to the Trash,
//!   so they can be put back;
//! - the archived chasm sessions that ran it and no other are deleted, with
//!   their rows, directories and checkpoint refs, so Archived offers
//!   nothing that would resume a conversation that's gone;
//! - the index forgets it.
//!
//! The action plans again, and does it, on the indexer thread between
//! syncs ([`crate::history::History::between_syncs`]), so no sync in
//! flight reads the session back, holding chasmd's database from the check
//! of who runs it until those it ran in are deleted, so none resumes it
//! meanwhile. With its files gone, no later sync, or index rebuilt after
//! a restart, finds it again.
//!
//! A session that may still be running is refused: one a chasm session
//! that isn't archived, or hasn't stopped, ran or is about to resume, and
//! one any of whose files was written to in the last [`QUIET`], which may
//! be running outside Chasm.
//!
//! [`Action::DeleteHistory`]: chasm_protocol::Action::DeleteHistory
//! [`FetchReq::HistoryDeletion`]: chasm_protocol::FetchReq::HistoryDeletion

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, UNIX_EPOCH};

use chasm_history::Adapter;
use chasm_history::index::{INDEX_FILE, Index, Searcher};
use chasm_model::{ActionId, Harness, SessionId};
use chasm_protocol::{ActResult, Action, HistoryDeletion, Rejection, ServerMsg};
use rusqlite::{Connection, params};

use crate::devices::with_side_chats;
use crate::publish::global::{Ack, GlobalMsg};
use crate::publish::out::Conn;
use crate::source::RunSource;
use crate::usage::Usage;
use crate::{Shared, now_ms};

/// How long a session must have gone unwritten before it can be deleted:
/// an agent running it outside chasm writes to it as it works.
pub(crate) const QUIET: Duration = Duration::from_secs(120);

/// Names a directory deleted sessions move to instead of the Trash, for
/// tests.
pub(crate) const TRASH_ENV: &str = "CHASM_TEST_TRASH";

/// What deleting a session does.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// What moves to the Trash.
    pub targets: Vec<PathBuf>,
    /// The archived chasm sessions deleted with it.
    pub archived: Vec<SessionId>,
    /// The harness's sessions those left behind as they moved, whose files
    /// are among `targets`.
    pub behind: Vec<String>,
    /// Why it can't be deleted now.
    pub refused: Option<String>,
}

impl Plan {
    pub(crate) fn deletion(&self) -> HistoryDeletion {
        HistoryDeletion {
            paths: (self.targets.iter())
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            archived: self.archived.len() as u32,
            refused: self.refused.clone(),
        }
    }
}

/// A chasm session tied to the harness's session.
struct Owner {
    id: String,
    archived: bool,
    /// Its current run has ended and no stop of it is pending.
    stopped: bool,
    /// It ran the session, rather than only being about to.
    ran: bool,
    /// It ran no other session of its harness, but for those it left
    /// behind as it moved.
    only: bool,
}

/// The chasm sessions that ran `harness`'s session `native_id`, are about
/// to resume or fork it, or can undo a rewind back to it.
fn owners(db: &Connection, harness: Harness, native_id: &str) -> rusqlite::Result<Vec<Owner>> {
    const RAN: &str = "(EXISTS (SELECT 1 FROM provider_sessions p \
                         WHERE p.session_id = s.session_id AND p.provider_session_id = ?1) \
                       OR EXISTS (SELECT 1 FROM run_jsonl j \
                         WHERE j.session_id = s.session_id AND j.provider_session_id = ?1))";
    let left = crate::moves::LEFT_BEHIND;
    let mut stmt = db.prepare_cached(&format!(
        "SELECT s.session_id, \
           EXISTS (SELECT 1 FROM dispositions d \
             WHERE d.session_id = s.session_id AND d.kind = 'archived'), \
           (s.current_run IS NULL OR EXISTS (SELECT 1 FROM runs r \
             WHERE r.session_id = s.session_id AND r.run_id = s.current_run)) \
           AND NOT EXISTS (SELECT 1 FROM stop_intents i \
             WHERE i.session_id = s.session_id AND i.completed_ms IS NULL), \
           {RAN}, \
           NOT EXISTS (SELECT 1 FROM provider_sessions p \
             WHERE p.session_id = s.session_id AND p.provider_session_id != ?1 AND NOT {left}) \
           AND NOT EXISTS (SELECT 1 FROM run_jsonl j \
             WHERE j.session_id = s.session_id AND j.provider_session_id != ?1 \
             AND NOT EXISTS (SELECT 1 FROM provider_sessions p \
               WHERE p.session_id = s.session_id \
               AND p.provider_session_id = j.provider_session_id AND {left})) \
         FROM sessions s WHERE s.harness = ?2 AND ({RAN} OR s.resume_from = ?1 \
           OR EXISTS (SELECT 1 FROM session_rewinds w \
             WHERE w.session_id = s.session_id AND w.provider = ?1))"
    ))?;
    stmt.query_map(params![native_id, harness.as_str()], |r| {
        Ok(Owner {
            id: r.get(0)?,
            archived: r.get(1)?,
            stopped: r.get(2)?,
            ran: r.get(3)?,
            only: r.get(4)?,
        })
    })?
    .collect()
}

/// What deleting `harness`'s session `native_id` would do; `None` if the
/// index doesn't hold it.
pub(crate) fn plan(
    searcher: &Searcher,
    db: &Connection,
    adapters: &[Box<dyn Adapter>],
    harness: Harness,
    native_id: &str,
) -> rusqlite::Result<Option<Plan>> {
    let Some(hit) = searcher.session(harness, native_id)? else {
        return Ok(None);
    };
    let owners = owners(db, harness, native_id)?;
    let mut behind = Vec::new();
    for owner in owners.iter().filter(|o| o.ran && o.only) {
        behind.extend(crate::moves::left_behind(db, &owner.id)?);
    }
    behind.retain(|native| native != native_id);
    let mut transcripts = Vec::new();
    let mut targets = Vec::new();
    for native in std::iter::once(native_id).chain(behind.iter().map(String::as_str)) {
        let files = searcher.files(harness, native)?;
        match adapters.iter().find(|a| a.harness() == harness) {
            Some(adapter) => targets.extend(adapter.deleted(native, &files)),
            None => targets.extend(files.iter().cloned()),
        }
        transcripts.extend(files);
    }
    targets.retain(|t| t.symlink_metadata().is_ok());
    let mut entries = WRITTEN_ENTRIES;
    let written = (transcripts.iter().chain(&targets))
        .filter_map(|t| written_ms(t, &mut entries))
        .chain([hit.last_ms])
        .max()
        .unwrap_or(0);
    let refused = if harness == Harness::OpenCode {
        Some(
            "OpenCode keeps all sessions in a shared database. Delete this session in OpenCode."
                .into(),
        )
    } else if owners.iter().any(|o| !o.archived) {
        Some("it's open in chasm; archive it first".to_owned())
    } else if owners.iter().any(|o| !o.stopped) {
        Some("its chasm session is still stopping".to_owned())
    } else if now_ms() - written < QUIET.as_millis() as i64 {
        Some(format!(
            "it was written to in the last {} minutes, so its agent may still be running",
            QUIET.as_secs() / 60
        ))
    } else {
        None
    };
    let archived = (owners.iter())
        .filter(|o| o.ran && o.only)
        .filter_map(|o| o.id.parse().ok())
        .collect();
    Ok(Some(Plan {
        targets,
        archived,
        behind,
        refused,
    }))
}

/// Entries of the directories deleted with a session [`plan`] looks at
/// for when they were written, at most.
const WRITTEN_ENTRIES: usize = 10_000;

/// When `path`, or anything under it, was last written, in ms since the
/// epoch, looking at no more than `entries` more entries.
fn written_ms(path: &Path, entries: &mut usize) -> Option<i64> {
    let meta = path.symlink_metadata().ok()?;
    let mut latest = (meta.modified().ok())
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            if *entries == 0 {
                break;
            }
            *entries -= 1;
            latest = latest.max(written_ms(&entry.path(), entries));
        }
    }
    latest
}

/// Moves `path` to the Trash, or into [`TRASH_ENV`]'s directory when that
/// is set. One already gone is done.
pub(crate) fn trash(path: &Path) -> Result<(), String> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    if let Some(dir) = std::env::var_os(TRASH_ENV).filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut to = dir.join(&*name);
        let mut n = 1;
        while to.symlink_metadata().is_ok() {
            n += 1;
            to = dir.join(format!("{name} {n}"));
        }
        return std::fs::rename(path, &to).map_err(|e| format!("{}: {e}", path.display()));
    }
    trash_native(path)
}

#[cfg(target_os = "macos")]
fn trash_native(path: &Path) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|e| format!("{}: {}", path.display(), e.localizedDescription()))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn trash_native(path: &Path) -> Result<(), String> {
    crate::freedesktop_trash::trash(path)
}

#[cfg(not(unix))]
fn trash_native(path: &Path) -> Result<(), String> {
    Err(format!(
        "{}: moving files to the Trash isn't supported here",
        path.display()
    ))
}

/// The tables holding a session's rows, beside `sessions`. Those of
/// `chat_usage` stay, with what `deleted_sessions` says of them: what
/// a deleted session used still counts.
const ROWS: &[&str] = &[
    // Before "prompts", whose deletion would stash an open edit.
    "queue_edits",
    "agent_answers",
    "chat_answers",
    "chat_pace",
    "chat_usage_read",
    "checkout_origins",
    "auto_continues",
    "automation_cards",
    "claude_configs",
    "dispositions",
    "draft_stash",
    "drafts",
    "outbox",
    "prompt_history",
    "prompts",
    "provider_sessions",
    "removed_prompts",
    "reported_finishes",
    "reports",
    "resume_attempts",
    "rewind_files",
    "run_jsonl",
    "runs",
    "seen_marks",
    "session_forks",
    "session_handovers",
    "session_imports",
    "session_moves",
    "session_rewinds",
    "stop_intents",
    "stopped_jobs",
    "turn_checkpoints",
];

/// Whether `session` is archived, its stops have completed and its run's
/// end is recorded: whether [`purge`] deletes it.
fn purgeable(tx: &Connection, session: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM dispositions d \
           WHERE d.session_id = ?1 AND d.kind = 'archived') \
         AND NOT EXISTS (SELECT 1 FROM stop_intents i \
           WHERE i.session_id = ?1 AND i.completed_ms IS NULL) \
         AND EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = ?1 \
           AND (s.current_run IS NULL OR EXISTS (SELECT 1 FROM runs r \
             WHERE r.session_id = s.session_id AND r.run_id = s.current_run)))",
        [session],
        |r| r.get(0),
    )
}

/// Deletes archived, stopped `session` and every row of it, queueing its
/// checkpoint refs for deletion; whether it did. One restored or running
/// again since it was planned is kept. What it used stays, with what its
/// runs in `source` reported last.
pub(crate) fn purge(tx: &Connection, source: &RunSource, session: &str) -> rusqlite::Result<bool> {
    if !purgeable(tx, session)? {
        return Ok(false);
    }
    if let Err(e) = crate::spent::count_last(tx, source, session) {
        eprintln!("chasmd: session {session}: cannot count its usage: {e}");
    }
    tx.execute(
        "INSERT OR IGNORE INTO dropped_refs (top, ref) \
         SELECT top, ?2 || action_id FROM turn_checkpoints \
         WHERE session_id = ?1 AND top IS NOT NULL",
        params![session, crate::checkpoints::prefix(session)],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO dropped_refs (top, ref) \
         SELECT end_top, ?2 || 'end-' || action_id FROM turn_checkpoints \
         WHERE session_id = ?1 AND end_top IS NOT NULL",
        params![session, crate::checkpoints::prefix(session)],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO dropped_refs (top, ref) \
         SELECT top, undo_ref FROM session_rewinds \
         WHERE session_id = ?1 AND top IS NOT NULL AND undo_ref IS NOT NULL",
        [session],
    )?;
    tx.execute(
        "UPDATE worktree_ops SET session_id = NULL WHERE session_id = ?1",
        [session],
    )?;
    crate::layout::unbind_agent(tx, session.parse().expect("a session ID"))?;
    let natives = serde_json::to_string(&natives(tx, session)?).expect("IDs serialize");
    tx.execute(
        "INSERT INTO deleted_sessions (session_id, harness, profile_id, cwd, created_at, \
         parent_session, side, ended, natives, automation_run) \
         SELECT session_id, harness, profile_id, cwd, created_at, \
           coalesce(side_chat_of, parent_session), side_chat_of IS NOT NULL, \
           (SELECT json_group_object(run_id, ended_at) FROM runs r \
            WHERE r.session_id = s.session_id), ?2, \
           ?3 \
         FROM sessions s WHERE session_id = ?1",
        params![session, natives, of_run(tx, session)?],
    )?;
    for table in ROWS {
        tx.execute(
            &format!("DELETE FROM {table} WHERE session_id = ?1"),
            [session],
        )?;
    }
    crate::watches::store::delete_session(tx, session)?;
    tx.execute("DELETE FROM sessions WHERE session_id = ?1", [session])?;
    Ok(true)
}

/// The agent sessions that chasm session `session` ran.
pub(crate) fn natives(db: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    db.prepare_cached(
        "SELECT provider_session_id FROM provider_sessions WHERE session_id = ?1 \
         UNION SELECT provider_session_id FROM run_jsonl \
         WHERE session_id = ?1 AND provider_session_id IS NOT NULL",
    )?
    .query_map([session], |r| r.get(0))?
    .collect()
}

/// The files of one agent session a side chat ran that no other chasm
/// session ran, is to resume or can undo a rewind back to.
struct Doomed {
    harness: Harness,
    native: String,
    targets: Vec<PathBuf>,
}

/// What deleting side chat `session` takes with it besides its rows: for
/// each agent session it ran that no other chasm session has a claim on
/// (never its parent's), the files its harness keeps of it, as the index
/// finds them.
fn side_chat_doomed(
    tx: &Connection,
    searcher: &Searcher,
    index: &Index,
    session: &str,
) -> Result<Vec<Doomed>, Rejection> {
    let internal = |message: String| Rejection::Internal { message };
    let sql = |e: rusqlite::Error| internal(e.to_string());
    let harness = crate::harness::session_harness(tx, session).map_err(sql)?;
    if harness == Harness::OpenCode {
        return Ok(Vec::new());
    }
    let natives = natives(tx, session).map_err(sql)?;
    let mut doomed = Vec::new();
    for native in natives {
        if (owners(tx, harness, &native).map_err(sql)?)
            .iter()
            .any(|o| o.id != session)
        {
            continue;
        }
        let transcripts = (searcher.files(harness, &native))
            .map_err(|e| internal(format!("cannot read the history: {e}")))?;
        let mut targets = match index.adapters().iter().find(|a| a.harness() == harness) {
            Some(adapter) => adapter.deleted(&native, &transcripts),
            None => transcripts,
        };
        targets.retain(|t| t.symlink_metadata().is_ok());
        doomed.push(Doomed {
            harness,
            native,
            targets,
        });
    }
    Ok(doomed)
}

/// Moves what `doomed` names to the Trash and drops it from the index. A
/// session whose files can't all be moved stays indexed, and the rest go
/// on; the first reason is the error.
fn trash_doomed(shared: &Shared, index: &mut Index, doomed: Vec<Doomed>) -> Result<(), Rejection> {
    let mut failed = None;
    for d in doomed {
        match d.targets.iter().try_for_each(|t| trash(t)) {
            Ok(()) => {
                index
                    .forget(d.harness, &d.native)
                    .map_err(|e| Rejection::Internal {
                        message: format!("cannot update the history index: {e}"),
                    })?;
                Usage::forget(shared, d.harness, &d.native);
            }
            Err(reason) => {
                failed.get_or_insert(reason);
            }
        }
    }
    match failed {
        Some(reason) => Err(Rejection::CannotDelete { reason }),
        None => Ok(()),
    }
}

/// Whether `session` is the chat of an automation's run or a side chat of
/// one.
fn of_run(db: &Connection, session: &str) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT 1 FROM sessions s JOIN sessions r \
           ON r.session_id IN (s.session_id, s.side_chat_of) AND r.automation_run = 1 \
         WHERE s.session_id = ?1",
    )?
    .exists([session])
}

/// Deletes side chat `session`, archived and stopped, for good, on the
/// indexer thread between syncs: its rows go in one short transaction,
/// then what its harness keeps of each agent session it ran that no
/// other chasm session ran, is to resume or can undo a rewind back to,
/// never its parent's, goes to the Trash and leaves the index. Whether
/// there was one to delete; `CannotDelete` once it runs again or is
/// restored, with nothing gone. Files that can't be moved leave the
/// rows gone and the files in History, to delete there; those of an
/// automation's run go first, and it stays whole if they can't.
pub(crate) fn purge_side_chat(
    shared: &Shared,
    index: &mut Index,
    session: &str,
) -> Result<bool, Rejection> {
    let internal = |message: String| Rejection::Internal { message };
    // What its last run wrote, indexed, is found to go.
    let stop = std::sync::atomic::AtomicBool::new(false);
    let synced = index.sync(chasm_history::index::SyncOptions {
        readers: 1,
        stop: &stop,
        progress: &mut |_, _| {},
    });
    if let Err(e) = synced {
        return Err(Rejection::CannotDelete {
            reason: format!("cannot read the history: {e}"),
        });
    }
    let searcher = Searcher::open(&shared.paths.data_dir.join(INDEX_FILE))
        .map_err(|e| internal(format!("cannot open the history index: {e}")))?;
    Usage::keep(shared, &[], &[session.to_owned()]);
    let doomed = {
        let mut db = shared.db();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| internal(e.to_string()))?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sessions WHERE session_id = ?1)",
                [session],
                |r| r.get(0),
            )
            .map_err(|e| internal(e.to_string()))?;
        if !exists {
            return Ok(false);
        }
        // Checked before anything goes: it may have been restored, or a
        // run of it started, since it stopped.
        if shared.resuming(session)
            || !purgeable(&tx, session).map_err(|e| internal(e.to_string()))?
        {
            return Err(Rejection::CannotDelete {
                reason: "the side chat was restored or is running again".into(),
            });
        }
        let mut doomed = side_chat_doomed(&tx, &searcher, index, session)?;
        // Nothing but this deletes its files: History doesn't list them. So
        // they go first, and it is tried again if chasmd dies in between.
        if of_run(&tx, session).map_err(|e| internal(e.to_string()))? {
            trash_doomed(shared, index, std::mem::take(&mut doomed))?;
            crate::kill_point("run-chat-trashed");
        }
        purge(&tx, shared.engine().source(), session).map_err(|e| internal(e.to_string()))?;
        tx.commit().map_err(|e| internal(e.to_string()))?;
        doomed
    };
    trash_doomed(shared, index, doomed)?;
    Ok(true)
}

/// Carries out a `DeleteHistory` and queues its `Ack`.
pub(crate) fn act(shared: &Arc<Shared>, conn: &Arc<Conn>, action_id: ActionId, action: &Action) {
    let Action::DeleteHistory {
        harness,
        native_id,
        paths,
        archived,
    } = action
    else {
        return;
    };
    let confirmed = HistoryDeletion {
        paths: paths.clone(),
        archived: *archived,
        refused: None,
    };
    let rejection = shared.state().rejection();
    let deleted = match rejection {
        Some(reason) => Err(reason),
        None => delete(shared, *harness, native_id.clone(), confirmed),
    };
    let result = match deleted {
        Ok(()) => ActResult::Done {
            created: None,
            draft_rev: None,
        },
        Err(reason) => ActResult::Rejected { reason },
    };
    let (done, queued) = mpsc::channel();
    shared.publish(GlobalMsg::Ack(Ack {
        conn: conn.clone(),
        msg: ServerMsg::Ack { action_id, result },
        done,
        disposition: None,
    }));
    let _ = queued.recv();
}

fn delete(
    shared: &Arc<Shared>,
    harness: Harness,
    native_id: String,
    confirmed: HistoryDeletion,
) -> Result<(), Rejection> {
    let on_index = shared.clone();
    let purged = shared
        .history
        .between_syncs(move |index| delete_now(&on_index, index, harness, &native_id, &confirmed))
        .map_err(|reason| Rejection::CannotDelete { reason })??;
    if !purged.is_empty() {
        crate::discard::forget(shared, &purged, false);
        for session in &purged {
            shared.reviews().tell(crate::review::Msg::Session(*session));
        }
        crate::rewind::delete_dropped(shared);
        shared.publish(GlobalMsg::Workspace);
    }
    Ok(())
}

/// Deletes `harness`'s session `native_id` as planned now, if that is
/// what was `confirmed`; the chasm sessions it deleted with it.
fn delete_now(
    shared: &Shared,
    index: &mut Index,
    harness: Harness,
    native_id: &str,
    confirmed: &HistoryDeletion,
) -> Result<Vec<SessionId>, Rejection> {
    let internal = |message: String| Rejection::Internal { message };
    let searcher = Searcher::open(&shared.paths.data_dir.join(INDEX_FILE))
        .map_err(|e| internal(format!("cannot open the history index: {e}")))?;
    // Read first, as nothing else gets at the database while it is deleted.
    let used = shared.with_db(|db| -> rusqlite::Result<_> {
        let plan = plan(&searcher, db, index.adapters(), harness, native_id)?;
        let Some(plan) = plan.filter(|p| p.refused.is_none()) else {
            return Ok(None);
        };
        let mut sessions = Vec::new();
        for session in &plan.archived {
            let id = session.to_string();
            sessions.extend(with_side_chats(db, &id)?);
        }
        Ok(Some((plan.behind, sessions)))
    });
    if let Some((mut natives, sessions)) =
        used.map_err(|e| internal(format!("cannot read the history: {e}")))?
    {
        natives.push(native_id.to_owned());
        Usage::keep(shared, &natives, &sessions);
    }
    let mut db = shared.db();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| internal(e.to_string()))?;
    let planned = plan(&searcher, &tx, index.adapters(), harness, native_id)
        .map_err(|e| internal(format!("cannot read the history: {e}")))?;
    // Already gone.
    let Some(plan) = planned else {
        return Ok(Vec::new());
    };
    if let Some(reason) = plan.refused {
        return Err(Rejection::CannotDelete { reason });
    }
    let deletion = plan.deletion();
    if (deletion.paths, deletion.archived) != (confirmed.paths.clone(), confirmed.archived) {
        return Err(Rejection::CannotDelete {
            reason: "what it would delete has changed; look again".into(),
        });
    }
    for (n, target) in plan.targets.iter().enumerate() {
        trash(target).map_err(|e| Rejection::CannotDelete {
            reason: match n {
                0 => e,
                _ => format!("{e}, after moving {n} of its files to the Trash"),
            },
        })?;
    }
    for native in std::iter::once(native_id).chain(plan.behind.iter().map(String::as_str)) {
        index
            .forget(harness, native)
            .map_err(|e| internal(format!("cannot update the history index: {e}")))?;
        Usage::forget(shared, harness, native);
    }
    let mut purged = Vec::new();
    let mut doomed = Vec::new();
    for session in plan.archived {
        let id = session.to_string();
        // Found before its rows go: its side chats are deleted with it,
        // as DeleteSideChat would.
        let mut sides = with_side_chats(&tx, &id).map_err(|e| internal(e.to_string()))?;
        // The session itself, which is last.
        sides.pop();
        if !purge(&tx, shared.engine().source(), &id).map_err(|e| internal(e.to_string()))? {
            continue;
        }
        purged.push(session);
        for side in sides {
            let sql = |e: rusqlite::Error| internal(e.to_string());
            if !purgeable(&tx, &side).map_err(sql)? {
                continue;
            }
            doomed.extend(side_chat_doomed(&tx, &searcher, index, &side)?);
            if purge(&tx, shared.engine().source(), &side).map_err(sql)? {
                purged.extend(side.parse::<SessionId>());
            }
        }
    }
    tx.commit().map_err(|e| internal(e.to_string()))?;
    // Their rows are gone; files that stay can be deleted from History.
    if let Err(e) = trash_doomed(shared, index, doomed) {
        eprintln!("chasmd: cannot delete a side chat's transcripts: {e:?}");
    }
    Ok(purged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_runs(dir: &tempfile::TempDir) -> RunSource {
        let channel = chasm_core::channel::Channel::parse("test-purge").unwrap();
        RunSource::new(chasm_core::channel::ChannelPaths::new(
            channel,
            dir.path(),
            501,
        ))
    }

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::open(&dir.path().join(crate::db::DB_FILE)).unwrap();
        (dir, db)
    }

    fn session(db: &Connection, id: &str, current_run: Option<&str>, archived: bool) {
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at, harness) \
             VALUES (?1, 'p', '/w', ?2, 0, 'claude')",
            params![id, current_run],
        )
        .unwrap();
        if archived {
            db.execute(
                "INSERT INTO dispositions (session_id, generation, kind, since_ms, action_id) \
                 VALUES (?1, 1, 'archived', 0, 'a')",
                [id],
            )
            .unwrap();
        }
    }

    const A: &str = "01JEB6Q8Z3M4N5P6Q7R8S9T001";
    const B: &str = "01JEB6Q8Z3M4N5P6Q7R8S9T002";

    #[test]
    fn a_session_is_owned_by_the_chasm_sessions_that_ran_or_will_resume_it_and_maybe_others() {
        let (_dir, db) = db();
        session(&db, A, Some("r1"), true);
        db.execute("INSERT INTO provider_sessions VALUES ('native', ?1)", [A])
            .unwrap();
        db.execute(
            "INSERT INTO runs (session_id, run_id, end_reason, ended_at) \
             VALUES (?1, 'r1', 'exited', 0)",
            [A],
        )
        .unwrap();
        session(&db, B, None, false);
        let owned = |db: &Connection| {
            owners(db, Harness::Claude, "native")
                .unwrap()
                .into_iter()
                .map(|o| (o.id, o.archived, o.stopped, o.ran))
                .collect::<Vec<_>>()
        };
        assert_eq!(owned(&db), [(A.to_owned(), true, true, true)]);
        assert!(owners(&db, Harness::Codex, "native").unwrap().is_empty());

        db.execute(
            "UPDATE sessions SET resume_from = 'native' WHERE session_id = ?1",
            [B],
        )
        .unwrap();
        let mut got = owned(&db);
        got.sort();
        assert_eq!(
            got,
            [
                (A.to_owned(), true, true, true),
                (B.to_owned(), false, true, false)
            ]
        );
        // Rewound to another conversation, it holds more than this one.
        assert!(owners(&db, Harness::Claude, "native").unwrap()[0].only);
        db.execute("INSERT INTO provider_sessions VALUES ('after', ?1)", [A])
            .unwrap();
        assert!(!owners(&db, Harness::Claude, "native").unwrap()[0].only);
        // One it went on from in a copy as it moved is no other.
        db.execute_batch(&format!(
            "UPDATE sessions SET harness = 'pi' WHERE session_id = '{A}'; \
             INSERT INTO session_moves (action_id, session_id, after_run, from_name, from_path, \
               to_name, to_path, created_at) VALUES ('m', '{A}', 'r1', 'a', '/a', 'b', '/b', 0)"
        ))
        .unwrap();
        assert!(owners(&db, Harness::Pi, "after").unwrap()[0].only);
        db.execute_batch(&format!(
            "DELETE FROM session_moves; \
             UPDATE sessions SET harness = 'claude' WHERE session_id = '{A}'"
        ))
        .unwrap();
        // A stop not done yet.
        db.execute(
            "INSERT INTO stop_intents (session_id, run_id, requested_ms) VALUES (?1, 'r1', 0)",
            [A],
        )
        .unwrap();
        assert!(!owners(&db, Harness::Claude, "native").unwrap()[0].stopped);
    }

    #[test]
    fn a_purge_deletes_an_archived_session_s_rows_and_queues_its_refs() {
        let (dir, db) = db();
        session(&db, A, Some("r1"), true);
        db.execute(
            "INSERT INTO runs (session_id, run_id, end_reason, ended_at) \
             VALUES (?1, 'r1', 'exited', 0)",
            [A],
        )
        .unwrap();
        db.execute("INSERT INTO provider_sessions VALUES ('native', ?1)", [A])
            .unwrap();
        db.execute(
            "INSERT INTO turn_checkpoints (session_id, action_id, status, top, created_at) \
             VALUES (?1, 'p1', 'taken', '/w', 0)",
            [A],
        )
        .unwrap();
        session(&db, B, None, false);
        db.execute("INSERT INTO checkout_origins VALUES (?1,'p','/gone')", [A])
            .unwrap();
        db.execute_batch(&format!(
            "INSERT INTO watches (id, session, spec, state, created_ms) \
               VALUES ('w', '{A}', '{{}}', 'ended', 0); \
             INSERT INTO watch_items (watch, item_key) VALUES ('w', 'k'); \
             INSERT INTO watch_runs (watch, generation, started_ms) VALUES ('w', 1, 0); \
             INSERT INTO watch_findings (watch, run_id, at_ms, body) VALUES ('w', 1, 0, '{{}}');"
        ))
        .unwrap();
        assert!(purge(&db, &no_runs(&dir), A).unwrap());
        for table in ["watches", "watch_items", "watch_runs", "watch_findings"] {
            let n: i64 = db
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table}");
        }
        for table in ROWS.iter().chain(&["sessions"]) {
            let n: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?1"),
                    [A],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 0, "{table}");
        }
        let refs: Vec<(String, String)> = db
            .prepare("SELECT top, ref FROM dropped_refs")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            refs,
            [("/w".to_owned(), crate::checkpoints::reference(A, "p1"))]
        );
        // One not archived stays.
        assert!(!purge(&db, &no_runs(&dir), B).unwrap());
        let left: i64 = db
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
    }
}
