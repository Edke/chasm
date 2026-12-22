//! OpenCode 2.x's local SQLite projection. See packages/core/src/session/
//! {sql,history,projector}.ts. The event log and inbox contain copies of
//! the messages, including synthetic prompts that wake background jobs.

use crate::{
    Adapter, Changes, Harness, Parsed, SessionRef, Source,
    adapters::{LineState, Watched},
};
use rusqlite::{Connection, OpenFlags, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub fn database() -> Option<PathBuf> {
    let path = std::env::var_os("OPENCODE_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| "opencode.db".into());
    if path == Path::new(":memory:") {
        return None;
    }
    if path.is_absolute() {
        return Some(path);
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(crate::home()?.join(".local/share")))?;
    Some(data.join("opencode").join(path))
}

pub(crate) struct OpenCode(pub Option<PathBuf>);
impl Default for OpenCode {
    fn default() -> Self {
        Self(database())
    }
}

impl Adapter for OpenCode {
    fn harness(&self) -> Harness {
        Harness::OpenCode
    }
    fn database(&self) -> Option<&Path> {
        self.0.as_deref()
    }
    fn discover(&self, _: &mut Vec<Source>) {}
    fn line(&self, _: &Source, _: &[u8], _: &mut LineState, _: &mut Parsed) {}
    fn watched(&self) -> Vec<Watched> {
        (self.database().and_then(Path::parent))
            .map(|dir| Watched::shallow(dir.to_owned()))
            .into_iter()
            .collect()
    }
    fn changed(&self, path: &Path, changes: &mut Changes) {
        let Some(db) = self.database() else { return };
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        if path == db || path.as_os_str() == wal {
            changes.opencode = true;
        }
    }
    fn deleted(&self, _: &str, _: &[PathBuf]) -> Vec<PathBuf> {
        Vec::new()
    }
    fn resume(&self, session: &SessionRef<'_>) -> Vec<String> {
        let bin = std::env::var("CHASM_OPENCODE_BIN").unwrap_or_else(|_| {
            if std::env::var_os("PATH").is_some_and(|p| {
                std::env::split_paths(&p)
                    .any(|dir| dir.join(chasm_core::os::binary("opencode2")).is_file())
            }) {
                "opencode2".into()
            } else {
                "opencode".into()
            }
        });
        vec![bin, "--session".into(), session.native_id.into()]
    }
}

pub fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_millis(100))?;
    Ok(db)
}

/// A user message or one assistant content block, as stored.
pub struct Block {
    pub at: i64,
    pub kind: String,
    pub data: Value,
}

/// Read newest first to bound the snapshot taken on resume. The index
/// consumes the same rows without a tail limit. Only tools with an outcome
/// belong in either snapshot, even if a completed shell left a job running.
pub fn blocks(
    db: &Connection,
    id: &str,
    mut bytes: u64,
    max_row: usize,
    mut emit: impl FnMut(Block),
) -> Result<()> {
    let mut messages = db.prepare_cached(
        "SELECT id,type,time_created,data FROM session_message
         WHERE session_id=?1 AND type IN ('user','assistant') ORDER BY seq DESC",
    )?;
    let mut parts = db.prepare_cached(
        "SELECT data FROM session_part WHERE session_id=?1 AND message_id=?2 ORDER BY ordinal DESC",
    )?;
    let mut rows = messages.query([id])?;

    let mut decode = |raw: &str| {
        bytes = bytes.checked_sub(raw.len() as u64).ok_or(())?;
        Ok((raw.len() <= max_row)
            .then(|| serde_json::from_str::<Value>(raw).ok())
            .flatten())
    };
    'messages: while let Some(row) = rows.next()? {
        let at = row.get(2)?;
        let Ok(data) = decode(row.get_ref(3)?.as_str().unwrap_or_default()) else {
            break;
        };
        if row.get_ref(1)?.as_str() == Ok("user") {
            if let Some(data) = data {
                emit(Block {
                    at,
                    kind: "user".into(),
                    data,
                })
            }
            continue;
        }
        let mut push = |data: Value| {
            if let Some(kind) = data["type"].as_str() {
                if kind == "tool"
                    && !matches!(
                        data["state"]["status"].as_str(),
                        Some("completed" | "error")
                    )
                {
                    return;
                }
                emit(Block {
                    at,
                    kind: kind.into(),
                    data,
                });
            }
        };
        // OpenCode appends legacy inline content after the split parts.
        if let Some(Value::Array(inline)) =
            data.and_then(|mut v| v.get_mut("content").map(Value::take))
        {
            inline.into_iter().rev().for_each(&mut push);
        }
        let mut split = parts.query(rusqlite::params![id, row.get::<_, String>(0)?])?;
        while let Some(part) = split.next()? {
            match decode(part.get_ref(0)?.as_str().unwrap_or_default()) {
                Ok(Some(data)) => push(data),
                Ok(None) => {}
                Err(()) => break 'messages,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_is_watched_in_its_own_directory_only() {
        let adapter = OpenCode(Some(PathBuf::from("/data/opencode/opencode.db")));
        assert_eq!(
            adapter.watched(),
            vec![Watched::shallow(PathBuf::from("/data/opencode"))]
        );
    }
}
