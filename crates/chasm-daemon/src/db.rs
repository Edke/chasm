//! `chasm.sqlite`: opening, migrations and the controller epoch.
//!
//! The schema version is `PRAGMA user_version`. Migrations are embedded and
//! applied in order, each in its own transaction. A database written by a
//! newer chasmd is refused rather than opened.
//!
//! The first migration replaced 54 earlier ones whose version numbers overlap
//! current ones. A database left by those earlier migrations is recognized by
//! the `daemon.layouts_since` column they added and refused without modifying
//! it.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior};

pub const DB_FILE: &str = "chasm.sqlite";

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_schema.sql"),
    include_str!("../migrations/0002_profiles.sql"),
    include_str!("../migrations/0003_profile_views.sql"),
    include_str!("../migrations/0004_session_parent.sql"),
    include_str!("../migrations/0005_folder_projects.sql"),
    include_str!("../migrations/0006_snapshot_bytes.sql"),
    include_str!("../migrations/0007_stop_cleanup.sql"),
    include_str!("../migrations/0008_display_state.sql"),
    include_str!("../migrations/0009_side_chats.sql"),
    include_str!("../migrations/0010_side_chat_context.sql"),
    include_str!("../migrations/0011_session_imports.sql"),
    include_str!("../migrations/0012_sidebar_projects.sql"),
    include_str!("../migrations/0013_reports.sql"),
    include_str!("../migrations/0014_sidebar_closed.sql"),
    include_str!("../migrations/0015_archive.sql"),
    include_str!("../migrations/0016_checkouts.sql"),
    include_str!("../migrations/0017_speed.sql"),
    include_str!("../migrations/0018_global_popups.sql"),
    include_str!("../migrations/0019_stop_prompt.sql"),
    include_str!("../migrations/0020_goal.sql"),
    include_str!("../migrations/0021_ci.sql"),
    include_str!("../migrations/0022_rewind_carry_from.sql"),
    include_str!("../migrations/0023_project_renamed.sql"),
    include_str!("../migrations/0024_agent_answers.sql"),
    include_str!("../migrations/0025_heartbeat_reports.sql"),
    include_str!("../migrations/0026_watches.sql"),
    include_str!("../migrations/0027_told_notes.sql"),
    include_str!("../migrations/0028_project_icon.sql"),
    include_str!("../migrations/0029_github_inbox.sql"),
    include_str!("../migrations/0030_github_issue_worktrees.sql"),
    include_str!("../migrations/0031_early_worktrees.sql"),
    include_str!("../migrations/0032_git_ops.sql"),
    include_str!("../migrations/0033_plan_usage.sql"),
    include_str!("../migrations/0034_snooze_until_woken.sql"),
    include_str!("../migrations/0035_watches_run_at_once.sql"),
    include_str!("../migrations/0036_session_moves.sql"),
    include_str!("../migrations/0037_stop_handshake.sql"),
    include_str!("../migrations/0038_rewind_blocked_detail.sql"),
    include_str!("../migrations/0039_merged_worktrees.sql"),
    include_str!("../migrations/0040_reported_finishes.sql"),
    include_str!("../migrations/0041_last_picks.sql"),
    include_str!("../migrations/0042_archive_holds.sql"),
    include_str!("../migrations/0043_project_muted.sql"),
    include_str!("../migrations/0044_queue_edits.sql"),
    include_str!("../migrations/0045_chat_answers.sql"),
    include_str!("../migrations/0046_env_hint_hidden.sql"),
    include_str!("../migrations/0047_chat_usage.sql"),
    include_str!("../migrations/0048_open_usage.sql"),
    include_str!("../migrations/0049_remote_servers.sql"),
    include_str!("../migrations/0050_pi_usage.sql"),
    include_str!("../migrations/0051_deleted_sessions.sql"),
    include_str!("../migrations/0052_transcript_clones.sql"),
    include_str!("../migrations/0053_packed_output.sql"),
    include_str!("../migrations/0054_devices.sql"),
    include_str!("../migrations/0055_automations.sql"),
    include_str!("../migrations/0056_review_marks.sql"),
    include_str!("../migrations/0057_turn_end_checkpoints.sql"),
    include_str!("../migrations/0058_device_platforms.sql"),
    include_str!("../migrations/0059_prompts_session_index.sql"),
    include_str!("../migrations/0060_chat_pace.sql"),
];

#[derive(Debug)]
pub enum DbError {
    Sqlite(rusqlite::Error),
    /// The database's schema is newer than this build knows.
    TooNew {
        version: u32,
        known: u32,
    },
    /// The database was left by chasm's pre-squash migrations (identified by
    /// `daemon.layouts_since`), which this build no longer opens.
    PreSquash {
        version: u32,
    },
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "{e}"),
            Self::TooNew { version, known } => write!(
                f,
                "{DB_FILE} has schema version {version}, from a newer chasmd; this one \
                 knows up to {known}. It was left unchanged: run a chasm at least as new \
                 as the one that last opened it"
            ),
            Self::PreSquash { version } => write!(
                f,
                "{DB_FILE} has schema version {version} of chasm's earlier migrations, \
                 which this chasmd no longer opens. It was left unchanged; moving it \
                 aside starts afresh"
            ),
        }
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// Conservative page cache size (KiB) for low-traffic `chasm.sqlite` connections.
pub(crate) const CACHE_KIB: i32 = 512;
/// Conservative page cache size (KiB) for read-only `chasm.sqlite` connections.
const READER_CACHE_KIB: i32 = 256;
/// Upper bound on retained WAL/journal size after checkpointing `chasm.sqlite`.
pub(crate) const JOURNAL_SIZE_LIMIT: i64 = 4 << 20;

/// Applies conservative memory and WAL retention pragmas to a connection.
pub(crate) fn tune(
    conn: &Connection,
    cache_kib: i32,
    journal_limit: Option<i64>,
) -> rusqlite::Result<()> {
    conn.pragma_update(None, "cache_size", -cache_kib)?;
    if let Some(limit) = journal_limit {
        conn.pragma_update(None, "journal_size_limit", limit)?;
    }
    Ok(())
}

/// Opens a read-only connection to an already-migrated `chasm.sqlite` without
/// taking any write lock (`migrate` / `ensure_store_id`).
pub fn open_reader(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    tune(&conn, READER_CACHE_KIB, None)?;
    Ok(conn)
}

/// Opens and migrates the database at `path`, creating it if missing.
pub fn open(path: &Path) -> Result<Connection, DbError> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // Refuse legacy or newer databases before changing persistent pragmas
    // (such as journal_mode=WAL) so an incompatible file stays untouched.
    check_compatible(&conn)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // A committed epoch must never go backwards after a power loss.
    conn.pragma_update(None, "synchronous", "FULL")?;
    tune(&conn, CACHE_KIB, Some(JOURNAL_SIZE_LIMIT))?;
    migrate(&mut conn)?;
    ensure_store_id(&conn)?;
    Ok(conn)
}

fn check_compatible(conn: &Connection) -> Result<(), DbError> {
    let known = MIGRATIONS.len() as u32;
    let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if pre_squash(conn)? {
        return Err(DbError::PreSquash { version });
    }
    if version > known {
        return Err(DbError::TooNew { version, known });
    }
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<(), DbError> {
    let known = MIGRATIONS.len() as u32;
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if pre_squash(&tx)? {
            return Err(DbError::PreSquash { version });
        } else if version > known {
            return Err(DbError::TooNew { version, known });
        } else if version == known {
            return Ok(());
        } else {
            tx.execute_batch(MIGRATIONS[version as usize])?;
            if version == 15 {
                for layout in crate::layout::layouts(&tx)? {
                    crate::layout::remember_origins(&tx, &layout)?;
                }
            }
            tx.pragma_update(None, "user_version", version + 1)?;
        }
        tx.commit()?;
    }
}

/// Whether the migrations the first one replaced left the database.
fn pre_squash(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('daemon') \
         WHERE name = 'layouts_since')",
        [],
        |r| r.get(0),
    )
}

/// Raises the controller epoch by one and returns the new value.
pub fn bump_epoch(conn: &Connection) -> rusqlite::Result<u64> {
    conn.query_row(
        "UPDATE daemon SET epoch = epoch + 1 WHERE id = 1 RETURNING epoch",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|e| e as u64)
}

/// The current controller epoch.
pub fn epoch(conn: &Connection) -> rusqlite::Result<u64> {
    conn.query_row("SELECT epoch FROM daemon WHERE id = 1", [], |r| {
        r.get::<_, i64>(0)
    })
    .map(|e| e as u64)
}

/// Ensures the singleton `daemon` row has a non-empty random store identity,
/// generating one if missing.
fn ensure_store_id(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE daemon SET store_id = lower(hex(randomblob(16))) \
         WHERE id = 1 AND store_id = ''",
        [],
    )?;
    Ok(())
}

/// The persistent random identity of this store.
pub fn store_id(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row("SELECT store_id FROM daemon WHERE id = 1", [], |r| r.get(0))
}

/// Commits a write to the database at `path` from a connection of its own,
/// as chasmd's other threads do, after holding the write lock for `hold`.
/// Returns once the lock is held, with the thread that commits.
#[cfg(test)]
pub(crate) fn commit_after(path: &Path, hold: std::time::Duration) -> std::thread::JoinHandle<()> {
    let conn = open(path).unwrap();
    let (held, wait) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        conn.execute_batch("BEGIN IMMEDIATE; UPDATE daemon SET epoch = epoch + 1;")
            .unwrap();
        held.send(()).unwrap();
        std::thread::sleep(hold);
        conn.execute_batch("COMMIT").unwrap();
    });
    wait.recv().unwrap();
    writer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_platforms_preserve_v57_ownership_and_costs() {
        let mut db = Connection::open_in_memory().unwrap();
        for migration in &MIGRATIONS[..57] {
            db.execute_batch(migration).unwrap();
        }
        db.execute_batch(
            "
            PRAGMA user_version=57;
            INSERT INTO device_bases(base_id,model,model_id,system,system_id,used_ms,udid)
                VALUES ('b','m','M','s','S',1,'base');
            INSERT INTO devices(device_id,project_id,worktree,base_id,model,system,used_ms,udid)
                VALUES ('d','p','/tree','b','m','s',2,'clone');
            INSERT INTO device_leases VALUES ('d',1,2,'agent','stock');
            INSERT INTO device_trash VALUES (1,'old','u','old-id',1);
            INSERT INTO device_copies VALUES ('copy','base','boot');
            INSERT INTO device_costs VALUES ('host','s','stock',123);
        ",
        )
        .unwrap();
        migrate(&mut db).unwrap();
        assert!(
            db.prepare(
                "
            SELECT 1 FROM devices d JOIN device_bases b USING(base_id,platform)
            JOIN device_leases l USING(device_id)
            JOIN device_copies c ON c.source=b.udid AND c.platform=d.platform
            JOIN device_trash t ON t.platform=d.platform
            WHERE d.platform='ios' AND d.device_id='d' AND d.udid='clone'
            AND d.worktree='/tree' AND l.session_id='agent' AND t.udid='u'
            AND t.device_id='old-id' AND c.sim_name='copy'
        "
            )
            .unwrap()
            .exists([])
            .unwrap()
        );
        db.execute_batch(
            "INSERT INTO device_costs(host,system,profile,bytes,platform)
            VALUES ('host','s','stock',456,'android')",
        )
        .unwrap();
        assert!(
            db.prepare("SELECT 1 FROM device_costs WHERE platform='ios' AND bytes=123")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }

    fn version(path: &Path) -> u32 {
        Connection::open(path)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn populated_current_database_reopens_with_its_data() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let conn = open(&path).unwrap();
        assert_eq!(bump_epoch(&conn).unwrap(), 1);
        conn.execute_batch(
            "INSERT INTO projects (project_id, common_git_dir, root, name, created_at) \
             VALUES ('01JPROJECT0000000000000000', '/src/app/.git', '/src/app', 'app', 1); \
             INSERT INTO sessions (session_id, profile_id, cwd, created_at, harness, renamed) \
             VALUES ('01JSESSIONA000000000000000', 'default', '/src/app', 1, 'claude', 'first'), \
                    ('01JSESSIONB000000000000000', 'default', '/src/app', 2, 'codex', NULL);",
        )
        .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(version(&path), MIGRATIONS.len() as u32);
        assert_eq!(epoch(&conn).unwrap(), 1);
        let project: String = conn
            .query_row("SELECT name FROM projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(project, "app");
        let sessions: Vec<(String, String, Option<String>)> = conn
            .prepare("SELECT session_id, harness, renamed FROM sessions ORDER BY session_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            sessions,
            [
                (
                    "01JSESSIONA000000000000000".into(),
                    "claude".into(),
                    Some("first".into())
                ),
                ("01JSESSIONB000000000000000".into(), "codex".into(), None),
            ]
        );
    }

    #[test]
    fn legacy_database_with_layouts_since_is_refused_without_mutation() {
        for legacy_version in [13, 17, 19, 53] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(DB_FILE);
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
            conn.execute_batch(
                "CREATE TABLE daemon (id INTEGER PRIMARY KEY CHECK (id = 1), \
                 epoch INTEGER NOT NULL, layouts_since INTEGER); \
                 INSERT INTO daemon (id, epoch, layouts_since) VALUES (1, 7, 42);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", legacy_version)
                .unwrap();
            drop(conn);
            let before = std::fs::read(&path).unwrap();

            let err = open(&path).unwrap_err();
            assert!(
                matches!(err, DbError::PreSquash { version } if version == legacy_version),
                "v{legacy_version}: {err}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before, "v{legacy_version}");
            assert_eq!(version(&path), legacy_version);
            let conn = Connection::open(&path).unwrap();
            let journal_mode: String = conn
                .pragma_query_value(None, "journal_mode", |r| r.get(0))
                .unwrap();
            assert_eq!(journal_mode, "delete", "v{legacy_version}");
            assert!(pre_squash(&conn).unwrap());
            let row: (i64, i64) = conn
                .query_row(
                    "SELECT epoch, layouts_since FROM daemon WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(row, (7, 42));
            let tables: Vec<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(tables, ["daemon"]);
        }
    }

    #[test]
    fn archive_keeps_dispositions_undo_ids_wakeup_ends_and_receipts() {
        use crate::{command, disposition, schedule};
        use chasm_model::ActionId;
        use chasm_protocol::{ActResult, Rejection, SnoozeUntil, WakeupEnd};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let conn = Connection::open(&path).unwrap();
        for migration in &MIGRATIONS[..14] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 14).unwrap();
        let snooze = ActionId(ulid::Ulid(1));
        let archive = ActionId(ulid::Ulid(2));
        let rejected = ActionId(ulid::Ulid(3));
        conn.execute(
            r#"INSERT INTO dispositions VALUES
               ('a', 2, 'awake', NULL, NULL, NULL, NULL),
               ('b', 3, 'snoozed', 10, 100, '["req:x"]', ?1),
               ('c', 5, 'settled', 20, NULL, NULL, ?2),
               ('d', 1, 'snoozed', 10, NULL, '[]', ?1)"#,
            [snooze.to_string(), archive.to_string()],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO schedules
               (id, kind, session_id, prompt, cadence, created_ms, anchor_ms, ended, ended_ms)
               VALUES ('h', 'heartbeat', 'c', 'settled', '{"At":{"at_ms":50}}',
                       1, 1, 'settled', 20)"#,
            [],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO receipts VALUES
               (?1, zeroblob(32), '{"Done":{}}', 20),
               (?2, zeroblob(32), '{"Rejected":{"reason":{"Settled":{}}}}', 21)"#,
            [archive.to_string(), rejected.to_string()],
        )
        .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();
        let rows = disposition::all(&conn).unwrap();
        assert_eq!(
            rows["a"],
            disposition::Stored {
                generation: 2,
                ..Default::default()
            }
        );
        assert_eq!(rows["b"].generation, 3);
        assert_eq!(
            rows["b"].snooze,
            Some(disposition::Snooze {
                since_ms: 10,
                until: SnoozeUntil::Deadline { at_ms: 100 },
                baseline: vec!["req:x".into()],
            })
        );
        assert!(disposition::undo(&conn, "b", snooze, 30).unwrap());
        assert_eq!(
            rows["d"].snooze.as_ref().map(|s| s.until),
            Some(SnoozeUntil::UntilNeeded {})
        );
        assert_eq!(rows["c"].generation, 5);
        assert_eq!(rows["c"].archived_ms, Some(20));
        assert!(command::has_receipt(&conn, archive).unwrap());
        assert!(disposition::archived_by(&conn, "c", archive).unwrap());
        let beats = schedule::list(&conn, "c").unwrap();
        assert_eq!(beats[0].prompt, "settled");
        assert_eq!(beats[0].ended, Some((WakeupEnd::Archived {}, 20)));
        assert_eq!(
            command::receipt(&conn, rejected, &[0; 32]).unwrap(),
            Some(ActResult::Rejected {
                reason: Rejection::Archived {}
            })
        );
        for invalid in [
            "kind = 'settled'",
            "action_id = NULL",
            "until_ms = 30",
            "until_woken = 1",
        ] {
            assert!(
                conn.execute(
                    &format!("UPDATE dispositions SET {invalid} WHERE session_id = 'c'"),
                    []
                )
                .is_err()
            );
        }
        assert!(disposition::restore(&conn, "c", 30).unwrap().is_some());
        // What an archive before then ended has nothing to bring back.
        let beats = schedule::list(&conn, "c").unwrap();
        assert_eq!(beats[0].ended, Some((WakeupEnd::Archived {}, 20)));
        drop(conn);
        let conn = open(&path).unwrap();
        assert_eq!(
            disposition::read(&conn, "c").unwrap(),
            disposition::Stored {
                generation: 6,
                ..Default::default()
            }
        );
    }

    #[test]
    fn projects_keep_their_profiles_through_later_migrations() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let conn = Connection::open(&path).unwrap();
        for migration in &MIGRATIONS[..4] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 4).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (project_id, common_git_dir, root, name, created_at, \
             profile_id) VALUES \
             ('01JPROJECTWORK000000000000', '/src/work/.git', '/src/work', 'work', 1, 'work'), \
             ('01JPROJECTNONE000000000000', '/src/none/.git', '/src/none', 'none', 2, NULL);",
        )
        .unwrap();
        drop(conn);
        let conn = open(&path).unwrap();
        assert_eq!(version(&path), MIGRATIONS.len() as u32);
        let profile = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT profile_id FROM projects WHERE project_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            profile("01JPROJECTWORK000000000000").as_deref(),
            Some("work")
        );
        assert_eq!(profile("01JPROJECTNONE000000000000"), None);
    }

    /// The sizes the migration stores are those chasmd computes.
    #[test]
    fn stored_snapshot_bytes_match_the_encoding() {
        use chasm_protocol::layout::{LayoutRev, WorkspaceSelection};
        use chasm_protocol::{ProjectId, WorktreeRef};
        let mut conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..5] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 5).unwrap();
        let blob = "{\"a\":\"é\\n\u{1}\t/\"}";
        let selection = WorkspaceSelection {
            rev: LayoutRev(42),
            worktree: Some(WorktreeRef {
                project: ProjectId("01J\"x".into()),
                path: "/src/ä \\b".into(),
            }),
        };
        conn.execute(
            "INSERT INTO ui_state (profile_id, blob) VALUES ('default', ?1)",
            [blob],
        )
        .unwrap();
        let worktree = selection.worktree.as_ref().unwrap();
        conn.execute(
            "INSERT INTO workspace_selection (profile_id, rev, project_id, worktree) \
             VALUES ('default', 42, ?1, ?2)",
            [&worktree.project.0, &worktree.path],
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let bytes = |table: &str| -> usize {
            conn.query_row(&format!("SELECT bytes FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap() as usize
        };
        assert_eq!(bytes("ui_state"), crate::layout::ui_state_bytes(Some(blob)));
        assert_eq!(
            bytes("workspace_selection"),
            crate::layout::selection_bytes(&selection)
        );
    }

    /// The sizes each profile kept become the one shared pair of the
    /// active profile, else the default's; the profiles' copies go.
    #[test]
    fn the_sizes_move_out_of_the_profiles_ui_state() {
        let mut conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..7] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 7).unwrap();
        let blobs = [
            ("default", r#"{"v":3,"text_size_offset":1}"#),
            (
                "work",
                r#"{"v":3,"focus":{"a":1},"text_size_offset":4,"terminal_size_offset":-2}"#,
            ),
            ("other", "not json"),
        ];
        for (profile, blob) in blobs {
            conn.execute(
                "INSERT INTO ui_state (profile_id, blob) VALUES (?1, ?2)",
                [profile, blob],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO active_profile (id, profile_id) VALUES (1, 'work')",
            [],
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let display: String = conn
            .query_row("SELECT blob FROM display_state", [], |r| r.get(0))
            .unwrap();
        let display: serde_json::Value = serde_json::from_str(&display).unwrap();
        assert_eq!(
            display,
            serde_json::json!({"text_size_offset": 4, "terminal_size_offset": -2})
        );
        let kept = |profile: &str| -> String {
            conn.query_row(
                "SELECT blob FROM ui_state WHERE profile_id = ?1",
                [profile],
                |r| r.get(0),
            )
            .unwrap()
        };
        let work: serde_json::Value = serde_json::from_str(&kept("work")).unwrap();
        assert_eq!(work, serde_json::json!({"v": 3, "focus": {"a": 1}}));
        let default: serde_json::Value = serde_json::from_str(&kept("default")).unwrap();
        assert_eq!(default, serde_json::json!({"v": 3}));
        assert_eq!(kept("other"), "not json");
        let bytes: i64 = conn
            .query_row(
                "SELECT bytes FROM ui_state WHERE profile_id = 'default'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            bytes as usize,
            crate::layout::ui_state_bytes(Some(&kept("default")))
        );
    }

    #[test]
    fn a_v54_database_upgrades_with_its_side_chats_and_no_automation_runs() {
        use chasm_protocol::SessionRole;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let mut conn = Connection::open(&path).unwrap();
        for (version, migration) in MIGRATIONS.iter().enumerate().take(54) {
            let tx = conn.transaction().unwrap();
            tx.execute_batch(migration).unwrap();
            tx.pragma_update(None, "user_version", version + 1).unwrap();
            tx.commit().unwrap();
        }
        let (chat, side) = ("01JEB6Q8Z3M4N5P6Q7R8S9T001", "01JEB6Q8Z3M4N5P6Q7R8S9T002");
        for (id, of) in [(chat, None), (side, Some(chat))] {
            conn.execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, created_at, side_chat_of) \
                 VALUES (?1, 'default', '/', 1, ?2)",
                [Some(id), of],
            )
            .unwrap();
        }
        drop(conn);
        let conn = open(&path).unwrap();
        assert_eq!(version(&path), MIGRATIONS.len() as u32);
        let role = |id: &str| crate::role::read(&conn, id).unwrap();
        assert_eq!(role(chat), Some(SessionRole::Ordinary {}));
        let of = chat.parse().unwrap();
        assert_eq!(role(side), Some(SessionRole::SideChat { of }));
        assert_eq!(role("none"), None);
        let run = |id: &str| {
            conn.execute(
                "UPDATE sessions SET automation_run = 1 WHERE session_id = ?1",
                [id],
            )
        };
        run(side).expect_err("one session has one role");
        run(chat).unwrap();
        assert_eq!(role(chat), Some(SessionRole::AutomationRun {}));
    }

    #[test]
    fn newer_schema_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let conn = open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            open(&path),
            Err(DbError::TooNew { version: 99, .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_v35_database_upgrades_with_its_worktree_operations() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let conn = Connection::open(&path).unwrap();
        for migration in &MIGRATIONS[..35] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 35).unwrap();
        conn.execute(
            "INSERT INTO worktree_ops (op_id, kind, project_id, state, plan, request, step, log, \
             log_truncated, failure, pending_action, pending_hash, hook_pid, hook_start_us, \
             started_at, updated_at, session_id, path, attempt, placed) \
             VALUES ('op', 'create', 'p', 'failed', '{}', '{\"a\":1}', 2, '[\"x\"]', 1, '{}', \
             'act', zeroblob(32), 7, 8, 9, 10, 's', '/w', 'try', 1)",
            [],
        )
        .unwrap();
        drop(conn);
        let conn = open(&path).unwrap();
        let row: Vec<rusqlite::types::Value> = conn
            .query_row(
                "SELECT op_id, kind, state, request, step, log, log_truncated, pending_action, \
                 hook_pid, hook_start_us, started_at, updated_at, session_id, path, attempt, \
                 placed, moves FROM worktree_ops",
                [],
                |r| (0..17).map(|n| r.get(n)).collect(),
            )
            .unwrap();
        use rusqlite::types::Value::{Integer, Null, Text};
        let text = |s: &str| Text(s.to_owned());
        assert_eq!(
            row,
            [
                text("op"),
                text("create"),
                text("failed"),
                text("{\"a\":1}"),
                Integer(2),
                text("[\"x\"]"),
                Integer(1),
                text("act"),
                Integer(7),
                Integer(8),
                Integer(9),
                Integer(10),
                text("s"),
                text("/w"),
                text("try"),
                Integer(1),
                Null,
            ]
        );
    }

    /// Watches from when the user started each: those never started go,
    /// those paused for a changed program run on, the others stay.
    #[test]
    fn a_v34_database_upgrades_without_drafts_or_pauses_for_a_changed_program() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let conn = Connection::open(&path).unwrap();
        for migration in &MIGRATIONS[..34] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 34).unwrap();
        conn.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, created_at) \
             VALUES ('01JEB6Q8Z3M4N5P6Q7R8S9T001', 'default', '/w', 0)",
            [],
        )
        .unwrap();
        let spec = serde_json::json!({
            "rev": 2, "profile": "default", "problems": [],
            "executables": [{ "path": "/bin/gh", "sha256": "0" }],
            "proposal": {
                "title": "Crash", "trigger": { "Changed": {} }, "lifetime": { "Ongoing": {} },
                "every_ms": 60_000, "sources": [],
            },
        })
        .to_string();
        for (id, state, reason) in [
            ("active", "active", None),
            ("blocked", "paused", Some(r#"{"Blocked":{"detail":"x"}}"#)),
            (
                "changed",
                "paused",
                Some(r#"{"ExecutableChanged":{"path":"/bin/gh"}}"#),
            ),
            ("discarded", "ended", Some(r#"{"Discarded":{}}"#)),
            ("draft", "draft", None),
            ("stopped", "ended", Some(r#"{"Stopped":{}}"#)),
            (
                "unsupported",
                "paused",
                Some(r#"{"Unsupported":{"detail":"x"}}"#),
            ),
        ] {
            conn.execute(
                "INSERT INTO watches (id, session, spec, state, created_ms, state_ms, reason) \
                 VALUES (?1, '01JEB6Q8Z3M4N5P6Q7R8S9T001', ?2, ?3, 1, 1, ?4)",
                rusqlite::params![id, spec, state, reason],
            )
            .unwrap();
        }
        drop(conn);
        let mut conn = open(&path).unwrap();
        let session = chasm_protocol::WatchScope::Profile {
            profile: "default".into(),
        };
        let states: Vec<(String, chasm_protocol::WatchState)> =
            crate::watches::view::summaries(&conn, &session)
                .unwrap()
                .into_iter()
                .map(|w| (w.id.0, w.state))
                .collect();
        let state = |id: &str| states.iter().find(|(w, _)| w == id).map(|(_, s)| s);
        use chasm_protocol::{WatchPause, WatchState};
        assert_eq!(state("active"), Some(&WatchState::Active {}));
        assert_eq!(state("changed"), Some(&WatchState::Active {}));
        assert!(matches!(
            state("blocked"),
            Some(WatchState::Paused {
                reason: WatchPause::Blocked { .. },
                ..
            })
        ));
        assert!(matches!(
            state("unsupported"),
            Some(WatchState::Paused { reason: WatchPause::Other { detail }, .. }) if detail == "x"
        ));
        let ended: Vec<String> = conn
            .prepare("SELECT id FROM watches WHERE state NOT IN ('active', 'paused')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(ended, ["stopped"]);
        // Only the one that was paused is due.
        let due = crate::watches::store::claim(&mut conn, 1, &[], &|_, _| {}).unwrap();
        assert_eq!(due.claim.expect("due").watch, "changed");
    }

    fn is_store_id_hex(id: &str) -> bool {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn upgrading_to_v36_persists_stable_store_id_and_empty_remote_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let mut conn = Connection::open(&path).unwrap();
        for (version, migration) in MIGRATIONS.iter().enumerate().take(35) {
            let tx = conn.transaction().unwrap();
            tx.execute_batch(migration).unwrap();
            tx.pragma_update(None, "user_version", version + 1).unwrap();
            tx.commit().unwrap();
        }
        conn.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, parent_session, created_at) \
             VALUES ('s-parent', 'default', '/repo', NULL, 100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, parent_session, created_at) \
             VALUES ('s-worker', 'default', '/wt', 's-parent', 101)",
            [],
        )
        .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(version(&path), MIGRATIONS.len() as u32);
        let id1 = store_id(&conn).unwrap();
        assert!(is_store_id_hex(&id1), "unexpected store_id: {id1:?}");
        let sessions: Vec<(String, String, String, Option<String>, i64)> = conn
            .prepare(
                "SELECT session_id, profile_id, cwd, parent_session, created_at \
                 FROM sessions ORDER BY session_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            sessions,
            vec![
                (
                    "s-parent".into(),
                    "default".into(),
                    "/repo".into(),
                    None,
                    100
                ),
                (
                    "s-worker".into(),
                    "default".into(),
                    "/wt".into(),
                    Some("s-parent".into()),
                    101
                ),
            ]
        );
        for table in [
            "launch_requests",
            "remote_activity",
            "repo_pairings",
            "report_obligations",
            "transfers",
        ] {
            let count: usize = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "{table} should start empty after migration");
        }
        drop(conn);

        let conn = open(&path).unwrap();
        let id2 = store_id(&conn).unwrap();
        drop(conn);
        let conn = open(&path).unwrap();
        let id3 = store_id(&conn).unwrap();
        assert_eq!(id1, id2);
        assert_eq!(id2, id3);

        let fresh_conn = open(&tmp.path().join("fresh.sqlite")).unwrap();
        let fresh_id = store_id(&fresh_conn).unwrap();
        assert!(is_store_id_hex(&fresh_id));
        assert_ne!(id1, fresh_id);
    }

    #[test]
    fn launch_requests_and_remote_activity_enforce_constraints() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open(&tmp.path().join(DB_FILE)).unwrap();

        // Pre-submission cancellation tombstone may have NULL digest.
        conn.execute(
            "INSERT INTO launch_requests (request_id, digest, state, created_at, updated_at) \
             VALUES ('r-cancel', NULL, 'canceled', 1, 1)",
            [],
        )
        .unwrap();
        // Non-canceled row requires digest.
        assert!(
            conn.execute(
                "INSERT INTO launch_requests \
                 (request_id, digest, state, request_json, created_at, updated_at) \
                 VALUES ('r-nodigest', NULL, 'preparing', '{}', 1, 1)",
                [],
            )
            .is_err()
        );
        // Active reservation enforces branch and path uniqueness.
        conn.execute(
            "INSERT INTO launch_requests \
             (request_id, digest, state, project_id, branch, worktree_path, \
              request_json, created_at, updated_at) \
             VALUES ('r-1', 'abc', 'preparing', 'p1', 'feat', '/wt/1', '{}', 1, 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO launch_requests \
                 (request_id, digest, state, project_id, branch, worktree_path, \
                  request_json, created_at, updated_at) \
                 VALUES ('r-dup-branch', 'abc', 'preparing', 'p1', 'feat', '/wt/2', '{}', 1, 1)",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO launch_requests \
                 (request_id, digest, state, project_id, branch, worktree_path, \
                  request_json, created_at, updated_at) \
                 VALUES ('r-dup-path', 'abc', 'setting_up', 'p2', 'other', '/wt/1', '{}', 1, 1)",
                [],
            )
            .is_err()
        );
        // Settling releases the partial unique indexes.
        conn.execute(
            "UPDATE launch_requests SET state = 'refused', error = 'failed' \
             WHERE request_id = 'r-1'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO launch_requests \
             (request_id, digest, state, project_id, branch, worktree_path, \
              request_json, created_at, updated_at) \
             VALUES ('r-2', 'abc', 'preparing', 'p1', 'feat', '/wt/1', '{}', 2, 2)",
            [],
        )
        .unwrap();
        // Duplicate activity cause is rejected.
        conn.execute(
            "INSERT INTO remote_activity (cause, kind, session_id, created_at) \
             VALUES ('start:s1', 'worker_started', 's1', 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO remote_activity (cause, kind, session_id, created_at) \
                 VALUES ('start:s1', 'worker_started', 's1', 2)",
                [],
            )
            .is_err()
        );
    }

    /// A database of v0.1.11 (schema 39) opens with its runs and transcript
    /// copies still to be made smaller, also after a stop between the two
    /// migrations that note it.
    #[test]
    fn runs_of_the_last_release_wait_to_be_compressed() {
        for stopped_at in [39, 52] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(DB_FILE);
            let mut conn = Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..39] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch(
                "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at) \
                 VALUES ('s', 'default', '/', '1', 0);
                 INSERT INTO runs (session_id, run_id, end_reason, ended_at) \
                 VALUES ('s', '1', 'exited', 7);
                 INSERT INTO run_jsonl (session_id, run_id, provider_session_id, state, \
                 source_path, copy_path, len, sha256, recorded_at) \
                 VALUES ('s', '1', 'p', 'copied', '/a', '/b', 1, x'00', 0);",
            )
            .unwrap();
            for sql in &MIGRATIONS[39..stopped_at] {
                let tx = conn.transaction().unwrap();
                tx.execute_batch(sql).unwrap();
                tx.commit().unwrap();
            }
            conn.pragma_update(None, "user_version", stopped_at as u32)
                .unwrap();
            drop(conn);
            let conn = open(&path).unwrap();
            let row = conn
                .query_row(
                    "SELECT r.packed, r.ended_at, j.clone_tried, j.copy_path \
                     FROM runs r JOIN run_jsonl j USING (session_id, run_id)",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(row, (0, 7, 0, "/b".to_owned()), "from {stopped_at}");
        }
    }

    #[test]
    fn open_reader_is_read_only_and_tuned() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        let rw = open(&path).unwrap();
        assert_eq!(bump_epoch(&rw).unwrap(), 1);
        let cache_size: i64 = rw
            .pragma_query_value(None, "cache_size", |r| r.get(0))
            .unwrap();
        assert_eq!(cache_size, -i64::from(CACHE_KIB));
        let journal_limit: i64 = rw
            .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
            .unwrap();
        assert_eq!(journal_limit, JOURNAL_SIZE_LIMIT);

        let ro = open_reader(&path).unwrap();
        assert_eq!(epoch(&ro).unwrap(), 1);
        let ro_cache: i64 = ro
            .pragma_query_value(None, "cache_size", |r| r.get(0))
            .unwrap();
        assert_eq!(ro_cache, -i64::from(READER_CACHE_KIB));
        // Writes must fail on the read-only connection.
        assert!(bump_epoch(&ro).is_err());
    }
}
