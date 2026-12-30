//! Sessions other tools started, kept out of lists and search.
//!
//! A tool that runs a harness for its own ends (consult-llm asking Codex
//! for a review) leaves a session like any other. Such a tool's log, or
//! its directory of runs still going, names each session it started
//! ([`HiddenSource`]); [`Index::sync_hidden`] reads the logs on from where
//! it left them, as transcripts are read ([`cursor`]), and the directories
//! again whenever a file in them changed, into `hidden`, without touching
//! the sessions themselves. A log rewritten or replaced is read again from
//! its start; what a source named before stays hidden, after its line or
//! file is gone; a source no longer configured hides nothing.
//!
//! Sessions chasm runs are `kept` ([`Index::keep`]) and never hidden, but
//! for those a chasm side chat runs ([`Index::set_side_chats`]), which a
//! side chat's pane shows and History never does, and those a chasm session
//! went on from in a copy as it moved, which count as side chats' here. Lists and search leave
//! out the rest of `hidden` with [`VISIBLE`], and the side chats' even
//! when they list the hidden ones ([`NOT_SIDE_CHAT`]); a lookup of one
//! session still finds it.

use std::collections::HashSet;
use std::path::Path;

use chasm_config::HiddenSource;
use rusqlite::{OptionalExtension, params};

use super::{Index, Result};
use crate::Harness;
use crate::cursor::{self, Cursor, Lines, Stat};

macro_rules! not_side_chat {
    () => {
        "NOT EXISTS (SELECT 1 FROM side_chats c \
         WHERE c.harness = s.harness AND c.native_id = s.native_id)"
    };
}

/// A condition on session `s`: no side chat's, so listed even with the
/// hidden sessions.
pub(crate) const NOT_SIDE_CHAT: &str = not_side_chat!();

/// A condition on session `s`: it is listed, not hidden or kept, and no
/// side chat's.
pub(crate) const VISIBLE: &str = concat!(
    "((NOT EXISTS (SELECT 1 FROM hidden h \
     WHERE h.harness = s.harness AND h.native_id = s.native_id) \
     OR EXISTS (SELECT 1 FROM kept k WHERE k.harness = s.harness AND k.native_id = s.native_id)) \
     AND ",
    not_side_chat!(),
    ")"
);

/// What one [`Index::sync_hidden`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HiddenStats {
    /// Logs read, in part or whole.
    pub read: usize,
    /// Sessions newly hidden.
    pub hidden: usize,
}

impl Index {
    /// Reads what `sources` logged since the last call: the sessions they
    /// name are hidden from then on. Forgets what sources no longer among
    /// `sources` named. A source that is missing or can't be read is left
    /// as it was.
    pub fn sync_hidden(&mut self, sources: &[HiddenSource]) -> Result<HiddenStats> {
        let mut stats = HiddenStats::default();
        // What tells one log, and how its lines read, from another.
        let keys: Vec<String> = sources.iter().map(|s| format!("{s:?}")).collect();
        let gone: Vec<String> = {
            let mut stmt = self.conn.prepare_cached("SELECT log FROM hidden_logs")?;
            let logs = stmt.query_map([], |r| r.get::<_, String>(0))?;
            logs.filter(|log| log.as_ref().map_or(true, |l| !keys.contains(l)))
                .collect::<Result<_>>()?
        };
        if !gone.is_empty() {
            let tx = self.conn.transaction()?;
            for log in gone {
                tx.execute("DELETE FROM hidden WHERE log = ?1", [&log])?;
                tx.execute("DELETE FROM hidden_logs WHERE log = ?1", [&log])?;
            }
            tx.commit()?;
        }
        for (source, key) in sources.iter().zip(&keys) {
            let prev: Option<String> = self
                .conn
                .query_row(
                    "SELECT cursor FROM hidden_logs WHERE log = ?1",
                    [key],
                    |r| r.get(0),
                )
                .optional()?;
            let read = match source.dir {
                true => read_dir(source, prev.as_deref()),
                false => read_log(source, prev.as_deref()),
            };
            let Ok(Some((cursor, sessions))) = read else {
                continue;
            };
            let tx = self.conn.transaction()?;
            {
                let mut insert = tx.prepare_cached(
                    "INSERT OR IGNORE INTO hidden (harness, native_id, log) VALUES (?1, ?2, ?3)",
                )?;
                for (harness, id) in &sessions {
                    stats.hidden += insert.execute(params![harness.as_str(), id, key])?;
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO hidden_logs (log, cursor) VALUES (?1, ?2)",
                params![key, cursor],
            )?;
            tx.commit()?;
            stats.read += 1;
        }
        Ok(stats)
    }

    /// Keeps `sessions`, ones chasm runs, from ever being hidden. Returns
    /// how many weren't kept already.
    pub fn keep(&mut self, sessions: &[(Harness, String)]) -> Result<usize> {
        if sessions.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut added = 0;
        {
            let mut insert =
                tx.prepare("INSERT OR IGNORE INTO kept (harness, native_id) VALUES (?1, ?2)")?;
            for (harness, id) in sessions {
                added += insert.execute(params![harness.as_str(), id])?;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    /// Hides `sessions`, those chasm side chats run, in place of those it
    /// hid as side chats' before. OpenCode's shared store retains a side
    /// chat after Chasm purges its owner. Keep its exclusion while indexed.
    pub fn set_side_chats(&mut self, sessions: &HashSet<(Harness, String)>) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM side_chats WHERE harness != 'opencode' OR NOT EXISTS (
                 SELECT 1 FROM sessions s WHERE s.harness=side_chats.harness AND s.native_id=side_chats.native_id)", [])?;
        {
            let mut insert = tx
                .prepare("INSERT OR IGNORE INTO side_chats (harness, native_id) VALUES (?1, ?2)")?;
            for (harness, id) in sessions {
                insert.execute(params![harness.as_str(), id])?;
            }
        }
        tx.commit()
    }
}

/// What one source newly names, and its cursor after: `None` when it is
/// unchanged, missing or can't be read.
type Read = std::io::Result<Option<(String, Vec<(Harness, String)>)>>;

/// The session `value`, a line or file of `source`, names, if it names one.
fn session_of(source: &HiddenSource, value: &[u8]) -> Option<(Harness, String)> {
    let value = serde_json::from_slice::<serde_json::Value>(value).ok()?;
    source
        .session_of(&value)
        .filter(|(_, id)| crate::native_id_ok(id))
}

/// The sessions newly logged in the JSON Lines log `source`, read on from
/// `prev`, the [`Cursor`] after the last read.
fn read_log(source: &HiddenSource, prev: Option<&str>) -> Read {
    // Only a regular file: opening a pipe would wait for a writer.
    if !source.path.is_file() {
        return Ok(None);
    }
    let stat = Stat::of(&source.path)?;
    let prev: Option<Cursor> = prev.and_then(|c| serde_json::from_str(c).ok());
    let lines = Lines {
        path: Path::new(&source.path),
        compressed: false,
        // Every byte read is checked again: a log rewritten in place, even
        // to the same size, is read again from its start.
        rewrites_in_place: true,
    };
    let mut sessions = Vec::new();
    let (_, cursor) = cursor::plan_and_read_lines(&lines, &stat, prev.as_ref(), &mut |line, _| {
        sessions.extend(session_of(source, line));
    })?;
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let cursor = serde_json::to_string(&cursor).expect("a cursor serializes");
    Ok(Some((cursor, sessions)))
}

/// The sessions the `*.json` files in the directory `source` name, unless
/// none of them changed since `prev`, the files' names and stats when last
/// read. A file named once stays hidden after it is gone, and one being
/// written that doesn't parse yet is read again once it changes.
fn read_dir(source: &HiddenSource, prev: Option<&str>) -> Read {
    if !source.path.is_dir() {
        return Ok(None);
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&source.path)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") || !path.is_file() {
            continue;
        }
        if let Ok(stat) = Stat::of(&path) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let seen = (
                name.into_owned(),
                stat.dev,
                stat.ino,
                stat.size,
                stat.mtime_ns,
            );
            files.push((seen, path));
        }
    }
    files.sort();
    let cursor = |files: &[_]| {
        let seen: Vec<_> = files.iter().map(|(seen, _)| seen).collect();
        serde_json::to_string(&seen).expect("file stats serialize")
    };
    if prev == Some(cursor(&files).as_str()) {
        return Ok(None);
    }
    let mut sessions = Vec::new();
    // A file that can't be read now is left out, so it is tried again.
    files.retain(|(_, path)| match std::fs::read(path) {
        Ok(bytes) => {
            sessions.extend(session_of(source, &bytes));
            true
        }
        Err(_) => false,
    });
    let cursor = cursor(&files);
    Ok(Some((cursor, sessions)))
}
