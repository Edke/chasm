//! Discarding blank tabs: a session made as a new agent tab
//! (`PlaceResource::Agent`) that was never sent anything and holds no
//! draft leaves no trace once its pane is closed or it is archived.
//!
//! Such a session is marked `discardable` when it is made. One made any
//! other way, by `NewSession` (`chasm agent new`, a resume or fork from
//! history), a fork, a handover or a new worktree, is a session the user
//! asked for, and is kept as any other.
//!
//! A side chat is discardable too: closing one never sent anything, as
//! one opened without a question is until its first prompt, deletes it.
//!
//! A discardable session is [untouched](untouched) while it has no run
//! and no prompt, stands for no other conversation (a resume, fork,
//! handover or worktree setup), has no name the user gave it, and its
//! draft has no text but whitespace and no attachment. Closing its pane ([`crate::layout`]), archiving it
//! ([`crate::command`]), removing its worktree ([`crate::removal`]) or
//! `DiscardUntouched`, which the app sends as its window closes, deletes
//! its rows in the transaction that decides the action, so a `Send` or
//! `SetDraft` that commits first keeps it, and one that commits after
//! finds no session. Automatic cleanup on window close or startup keeps
//! snoozed sessions. Once the transaction commits
//! [`forget`] removes its directory, stops its actor and drops its Index
//! row, before the action's `Ack`.
//!
//! On start, [`sweep`] discards the untouched sessions no pane shows and
//! the untouched archived ones: what a window closed while chasmd was away,
//! or a crash, left.

use std::collections::HashSet;

use chasm_model::SessionId;
use chasm_protocol::layout::Binding;
use rusqlite::{Connection, OptionalExtension};

use crate::Shared;
use crate::publish::global::GlobalMsg;

/// Marks `session`, just made as a new agent tab, as discardable.
pub(crate) fn mark(tx: &Connection, session: SessionId) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE sessions SET discardable = 1 WHERE session_id = ?1",
        [session.to_string()],
    )
    .map(drop)
}

/// Whether `session` is discardable and untouched. A side chat is
/// discardable, and its fork seed and the parent's conversation it
/// resumes from are where it starts, not a conversation of its own. A
/// session with a side chat is used.
pub(crate) fn untouched(tx: &Connection, session: &str) -> rusqlite::Result<bool> {
    let blank: Option<bool> = tx
        .query_row(
            "SELECT s.current_run IS NULL AND s.renamed IS NULL \
             AND iif(s.side_chat_of IS NULL, \
               s.discardable = 1 AND s.resume_from IS NULL \
               AND NOT EXISTS (SELECT 1 FROM session_forks WHERE session_id = ?1), 1) \
             AND NOT EXISTS (SELECT 1 FROM runs WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM prompts WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM draft_stash WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM outbox WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM provider_sessions WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM session_handovers WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM worktree_ops WHERE session_id = ?1) \
             AND NOT EXISTS (SELECT 1 FROM sessions c WHERE c.side_chat_of = ?1) \
             AND NOT EXISTS (SELECT 1 FROM watches WHERE session = ?1) \
             FROM sessions s WHERE s.session_id = ?1",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    if blank != Some(true) {
        return Ok(false);
    }
    let draft = crate::command::draft(tx, session)?;
    Ok(draft.is_none_or(|d| d.text.trim().is_empty() && d.attachments.is_empty()))
}

/// The tables holding rows of an untouched session, beside `sessions`.
const ROWS: &[&str] = &[
    "chat_usage",
    "chat_pace",
    "chat_usage_read",
    "checkout_origins",
    "drafts",
    "draft_stash",
    "dispositions",
    "seen_marks",
    "stop_intents",
    "prompt_history",
    "session_forks",
];

/// Deletes `session` if it is discardable and untouched; whether it did.
/// A pane showing it stays: the caller removes it.
pub(crate) fn discard(tx: &Connection, session: SessionId) -> rusqlite::Result<bool> {
    let id = session.to_string();
    if !untouched(tx, &id)? {
        return Ok(false);
    }
    delete(tx, &id)?;
    Ok(true)
}

fn delete(tx: &Connection, session: &str) -> rusqlite::Result<()> {
    for table in ROWS {
        tx.execute(
            &format!("DELETE FROM {table} WHERE session_id = ?1"),
            [session],
        )?;
    }
    tx.execute("DELETE FROM sessions WHERE session_id = ?1", [session])
        .map(drop)
}

/// Discards each untouched session `pick` picks, with the pane showing
/// it; the sessions discarded.
fn discard_picked(
    tx: &Connection,
    mut pick: impl FnMut(SessionId) -> rusqlite::Result<bool>,
) -> rusqlite::Result<Vec<SessionId>> {
    let ids = tx
        .prepare(
            // Side chats first: a blank session is used while it has one.
            "SELECT s.session_id FROM sessions s
             WHERE (s.discardable = 1 OR s.side_chat_of IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM dispositions d
                               WHERE d.session_id = s.session_id AND d.kind = 'snoozed')
             ORDER BY s.side_chat_of IS NULL",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut gone = Vec::new();
    for session in ids.iter().filter_map(|id| id.parse::<SessionId>().ok()) {
        let id = session.to_string();
        if pick(session)? && untouched(tx, &id)? {
            crate::layout::unbind_agent(tx, session)?;
            delete(tx, &id)?;
            gone.push(session);
        }
    }
    Ok(gone)
}

/// Discards every untouched session.
pub(crate) fn discard_all(tx: &Connection) -> rusqlite::Result<Vec<SessionId>> {
    discard_picked(tx, |_| Ok(true))
}

/// Discards the untouched sessions no pane shows, or that are archived.
pub(crate) fn sweep(tx: &Connection) -> rusqlite::Result<Vec<SessionId>> {
    let shown: HashSet<SessionId> = crate::layout::layouts(tx)?
        .iter()
        .flat_map(|l| l.bindings().into_iter().cloned().collect::<Vec<_>>())
        .filter_map(|b| match b {
            Binding::Agent { session } => Some(session),
            Binding::Terminal { .. } => None,
        })
        .collect();
    discard_picked(tx, |session| {
        Ok(!shown.contains(&session) || crate::disposition::is_archived(tx, &session.to_string())?)
    })
}

/// Once the transaction that discarded `sessions` committed: their
/// directories go, their actors stop and the global actor drops their
/// rows, ahead of anything published after. With `recheck` it drops the
/// rows of any session gone, for a replay, which knows of none.
pub(crate) fn forget(shared: &Shared, sessions: &[SessionId], recheck: bool) {
    for session in sessions {
        shared.engine().discarded(&session.to_string());
    }
    if recheck || !sessions.is_empty() {
        shared.publish(GlobalMsg::Discarded);
    }
}

/// Discards what [`sweep`] finds, on start.
pub(crate) fn sweep_on_start(shared: &Shared) -> rusqlite::Result<usize> {
    let gone = {
        let mut db = shared.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let gone = sweep(&tx)?;
        tx.commit()?;
        gone
    };
    forget(shared, &gone, false);
    if !gone.is_empty() {
        shared.publish(GlobalMsg::Workspace);
    }
    Ok(gone.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "01HZX0000000000000000000P1";
    const SIDE: &str = "01HZX0000000000000000000S2";

    /// A parent and its side chat, seeded with the parent's conversation
    /// to continue from, as starting one leaves it.
    fn seeded() -> (tempfile::TempDir, Connection) {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        for (session, side_chat_of) in [(PARENT, None), (SIDE, Some(PARENT))] {
            db.execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at, \
                 side_chat_of) VALUES (?1, 'p', '/w', NULL, 0, ?2)",
                rusqlite::params![session, side_chat_of],
            )
            .unwrap();
        }
        db.execute(
            "UPDATE sessions SET resume_from = 'native' WHERE session_id = ?1",
            [SIDE],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_forks (session_id, source_session, resume_at, items) \
             VALUES (?1, ?2, 'reply', '[]')",
            [SIDE, PARENT],
        )
        .unwrap();
        (tmp, db)
    }

    fn sessions(db: &Connection) -> Vec<String> {
        db.prepare("SELECT session_id FROM sessions ORDER BY session_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// A side chat never sent anything is untouched, though it continues
    /// its parent's conversation, and discarding it takes its fork seed.
    #[test]
    fn a_side_chat_never_sent_anything_is_discarded_with_its_fork_seed() {
        let (_tmp, mut db) = seeded();
        db.execute(
            "INSERT INTO drafts (session_id, rev, text) VALUES (?1, 1, '  ')",
            [SIDE],
        )
        .unwrap();
        db.execute(
            "INSERT INTO checkout_origins VALUES (?1,'p','/gone')",
            [SIDE],
        )
        .unwrap();
        assert!(untouched(&db, SIDE).unwrap());
        // Not discardable itself, the parent stays.
        assert!(!untouched(&db, PARENT).unwrap());
        let tx = db.transaction().unwrap();
        assert_eq!(discard_all(&tx).unwrap(), [SIDE.parse().unwrap()]);
        tx.commit().unwrap();
        assert_eq!(sessions(&db), [PARENT]);
        let seeds: i64 = db
            .query_row("SELECT count(*) FROM session_forks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeds, 0);
        assert_eq!(
            db.query_row("SELECT count(*) FROM checkout_origins", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    /// A blank tab whose side chat was never used either goes with it.
    #[test]
    fn a_blank_parent_goes_with_its_blank_side_chat() {
        let (_tmp, mut db) = seeded();
        mark(&db, PARENT.parse().unwrap()).unwrap();
        assert!(!untouched(&db, PARENT).unwrap(), "it has a side chat");
        let tx = db.transaction().unwrap();
        assert_eq!(
            discard_all(&tx).unwrap(),
            [SIDE.parse().unwrap(), PARENT.parse().unwrap()]
        );
        tx.commit().unwrap();
        assert!(sessions(&db).is_empty());
    }

    /// A draft, a prompt or a run makes a side chat used.
    #[test]
    fn a_side_chat_with_a_draft_prompt_or_run_is_kept() {
        let used = [
            "INSERT INTO drafts (session_id, rev, text) VALUES (?1, 1, 'and?')",
            "INSERT INTO prompts (action_id, session_id, text, mode, status, queued_at) \
             VALUES ('a', ?1, 'why?', 'queue', 'queued', 0)",
            "UPDATE sessions SET current_run = '1' WHERE session_id = ?1",
            "UPDATE sessions SET side_chat_of = NULL, discardable = 1 WHERE session_id = ?1",
            "INSERT INTO watches (id, session, spec, state, created_ms) \
             VALUES ('w', ?1, '{}', 'active', 0)",
        ];
        for sql in used {
            let (_tmp, mut db) = seeded();
            db.execute(sql, [SIDE]).unwrap();
            assert!(!untouched(&db, SIDE).unwrap(), "{sql}");
            let tx = db.transaction().unwrap();
            assert_eq!(discard_all(&tx).unwrap(), [], "{sql}");
            tx.commit().unwrap();
            assert_eq!(sessions(&db), [PARENT, SIDE], "{sql}");
        }
    }
}
