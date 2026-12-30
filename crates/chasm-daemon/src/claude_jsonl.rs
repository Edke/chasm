//! Claude's own session transcript (`<config>/projects/<dir>/<sid>.jsonl`):
//! copied into a run's directory when the run ends, and checked against
//! that copy before a resume continues the provider session.
//!
//! chasm never renders a session from this file; the copy is what a resume
//! compares the live file with, and what restores it if Claude's cleanup
//! removed it.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use chasm_config::Config;
use chasm_model::RunSeq;
use memchr::memmem;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::now_ms;
use crate::source::RunSource;
use crate::transcripts::is_recorded;

/// Where a run's copy goes, under its directory.
pub const COPY_DIR: &str = "claude";

/// A run's recorded transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub run: String,
    pub provider_session: String,
    /// Where Claude keeps it.
    pub source_path: PathBuf,
    pub copy_path: PathBuf,
    pub len: u64,
    pub sha256: Vec<u8>,
}

/// Copies the transcript of `provider_session` as it is now into the
/// directory of `run`, which has ended, and records it. A run recorded
/// already is left alone, so the copy is always what the run left.
pub fn capture(
    db: &Connection,
    source: &RunSource,
    config: &Config,
    session: &str,
    run: RunSeq,
    provider_session: Option<&str>,
) -> Result<(), String> {
    let run_id = run.to_string();
    if is_recorded(db, session, &run_id).map_err(|e| e.to_string())? {
        return Ok(());
    }
    let record = |state: &str, found: Option<(&Path, &Path, u64, &[u8])>| {
        db.execute(
            "INSERT OR IGNORE INTO run_jsonl (session_id, run_id, provider_session_id, state, \
             source_path, copy_path, len, sha256, recorded_at, clone_tried) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
            params![
                session,
                run_id,
                provider_session,
                state,
                found.map(|f| f.0.to_string_lossy().into_owned()),
                found.map(|f| f.1.to_string_lossy().into_owned()),
                found.map(|f| f.2 as i64),
                found.map(|f| f.3),
                now_ms()
            ],
        )
        .map(drop)
        .map_err(|e| format!("cannot record the transcript of run {run}: {e}"))
    };
    let Some(sid) = provider_session else {
        return record("none", None);
    };
    // It names files: one path component, as Claude's session UUIDs are.
    if !is_file_name(sid) {
        return record("missing", None);
    }
    // Where this run's Claude kept it, or, for a run that ended before
    // Claude reported where, an earlier run's.
    let own = crate::profile::of_session(db, config, session)?.claude_dir();
    let Some(found) = locate(source, Some(session), sid, &own)
        .map_err(|e| format!("cannot look for the transcript of run {run}: {e}"))?
    else {
        return record("missing", None);
    };
    let dir = source.dir(session, run).join(COPY_DIR);
    let copy = dir.join(format!("{sid}.jsonl"));
    let (len, sha) = copy_file(&found, &copy)
        .map_err(|e| format!("cannot copy {} to {}: {e}", found.display(), copy.display()))?;
    record("copied", Some((&found, &copy, len, &sha)))
}

/// The copy of `provider_session`'s transcript the session's last run
/// with it left, if that run's was copied. An earlier run's copy lacks what
/// the later run added, so it never stands in.
pub fn latest(
    db: &Connection,
    session: &str,
    provider_session: &str,
) -> rusqlite::Result<Option<Recorded>> {
    db.query_row(
        "SELECT run_id, state, source_path, copy_path, len, sha256 FROM run_jsonl \
         WHERE session_id = ?1 AND provider_session_id = ?2 \
         ORDER BY CAST(run_id AS INTEGER) DESC LIMIT 1",
        [session, provider_session],
        |r| {
            if r.get::<_, String>(1)? != "copied" {
                return Ok(None);
            }
            Ok(Some(Recorded {
                run: r.get(0)?,
                provider_session: provider_session.to_owned(),
                source_path: PathBuf::from(r.get::<_, String>(2)?),
                copy_path: PathBuf::from(r.get::<_, String>(3)?),
                len: r.get::<_, i64>(4)? as u64,
                sha256: r.get(5)?,
            }))
        },
    )
    .optional()
    .map(Option::flatten)
}

fn is_file_name(sid: &str) -> bool {
    !sid.is_empty() && sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Claude's configuration directory: `CLAUDE_CONFIG_DIR`, or `~/.claude`.
pub(crate) fn config_dir(config: Option<&String>, home: Option<&String>) -> Option<PathBuf> {
    chasm_model::Harness::Claude.resolve_config_dir(config.map(String::as_str), home.map(Path::new))
}

/// How far into a run's output Claude's report of its configuration
/// directory is looked for. Its answer to chasm's `initialize`, which every
/// run is sent once it runs, comes early: after its hooks' frames.
const REPORT_SCAN: u64 = 8 << 20;

/// The configuration directory run `run` of `session` ran Claude with:
/// the one Claude reported ([`reported_config`]), else the one its
/// intent's environment names. Claude's own reading counts what chasm
/// can't see, such as a `claude` wrapper script exporting
/// `CLAUDE_CONFIG_DIR`, or the variable set in Claude's settings.
pub(crate) fn run_config(
    source: &RunSource,
    session: &str,
    run: RunSeq,
) -> io::Result<Option<PathBuf>> {
    if let Some(config) = reported_config(source, session, run)? {
        return Ok(Some(config));
    }
    let env = source
        .intent(session, run)?
        .map(|i| i.env)
        .unwrap_or_default();
    Ok(config_dir(
        env.get(chasm_model::Harness::CLAUDE_CONFIG_ENV),
        env.get("HOME"),
    ))
}

/// The configuration directory Claude reported in the run's output: the
/// parent of the `user_output_styles_dir` its `initialize` answer has,
/// the `output-styles` of the configuration directory as Claude resolves
/// it. `None` before the answer is written, or from a Claude that doesn't
/// report it.
fn reported_config(source: &RunSource, session: &str, run: RunSeq) -> io::Result<Option<PathBuf>> {
    let key = source.dir(session, run);
    if let Some(config) = source.reported.lock().unwrap().get(&key) {
        return Ok(Some(config.clone()));
    }
    let config = scan_report(source, session, run)?;
    if let Some(config) = &config {
        source.reported.lock().unwrap().insert(key, config.clone());
    }
    Ok(config)
}

/// [`reported_config`] read from the run's output.
fn scan_report(source: &RunSource, session: &str, run: RunSeq) -> io::Result<Option<PathBuf>> {
    static KEY: LazyLock<memmem::Finder<'static>> =
        LazyLock::new(|| memmem::Finder::new(br#""user_output_styles_dir""#));
    let id = crate::harness::claude::request_id(&crate::outbox::IntentId::commands(
        session,
        &run.to_string(),
    ));
    let mut line = Vec::new();
    let mut found = None;
    let read = source.read_out(session, run, 0, None, &mut |offset, bytes| {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            line.extend_from_slice(part);
            if line.last() != Some(&b'\n') {
                continue;
            }
            if KEY.find(&line).is_some() {
                let frame: serde_json::Value = serde_json::from_slice(&line).unwrap_or_default();
                let response = &frame["response"];
                if frame["type"] == "control_response"
                    && response["request_id"] == id.as_str()
                    && response["subtype"] == "success"
                {
                    found = answered_config(&response["response"]);
                    return Err(io::Error::other(Stop));
                }
            }
            line.clear();
        }
        if offset + bytes.len() as u64 >= REPORT_SCAN {
            return Err(io::Error::other(Stop));
        }
        Ok(())
    });
    match read {
        Err(e) if !e.get_ref().is_some_and(|e| e.is::<Stop>()) => return Err(e),
        _ => {}
    }
    Ok(found)
}

/// The configuration directory in Claude's answer to `initialize`: the
/// parent of its `user_output_styles_dir`, the `output-styles` of the
/// configuration directory as Claude resolves it.
pub(crate) fn answered_config(answer: &serde_json::Value) -> Option<PathBuf> {
    answer["user_output_styles_dir"]
        .as_str()
        .map(Path::new)
        .filter(|styles| {
            styles.is_absolute() && styles.file_name() == Some("output-styles".as_ref())
        })
        .and_then(Path::parent)
        .map(Path::to_owned)
}

/// Ends a read of a run's output early.
#[derive(Debug)]
struct Stop;

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for Stop {}

/// Where Claude keeps the transcript of `sid`: under the configuration
/// directory of the latest run of `session` that has it ([`run_config`]),
/// else under `own`, the one of the session's profile
/// ([`Profile::claude_dir`](crate::profile::Profile::claude_dir)), where
/// a session chasm never ran is.
pub(crate) fn locate(
    source: &RunSource,
    session: Option<&str>,
    sid: &str,
    own: &Path,
) -> io::Result<Option<PathBuf>> {
    let mut looked = HashSet::new();
    let mut look = |config: Option<PathBuf>| {
        config
            .filter(|config| looked.insert(config.clone()))
            .and_then(|config| find(&config, sid))
    };
    if let Some(session) = session {
        for run in source.runs(session)?.into_iter().rev() {
            if let Some(found) = look(run_config(source, session, run)?) {
                return Ok(Some(found));
            }
        }
    }
    Ok(look(Some(own.to_owned())))
}

/// Remembers when [`record_reports_cached`] saw no unrecorded Claude runs so
/// subsequent ticks skip re-scanning `sessions` and `runs` until the database
/// changes.
#[derive(Default)]
pub(crate) struct ReportsCache {
    clean: Option<(i64, i64)>,
}

fn db_mark(db: &Connection) -> rusqlite::Result<(i64, i64)> {
    let changes: i64 = db.query_row("SELECT total_changes()", [], |r| r.get(0))?;
    let version: i64 = db.pragma_query_value(None, "data_version", |r| r.get(0))?;
    Ok((changes, version))
}

/// Records the configuration directory of each run of a Claude session
/// not recorded yet ([`reported_config`]): an ended run's whether it
/// reported one or not, a running run's once it did, each at the time
/// the run ended, or now. A run whose output can't be read is left for
/// the next time. `db` is taken only while it is read or written, not
/// while the runs' output is.
#[cfg(test)]
pub(crate) fn record_reports(
    db: &Mutex<Connection>,
    source: &RunSource,
    settings: &crate::config::Settings,
) -> Result<(), String> {
    record_reports_cached(db, source, settings, &mut ReportsCache::default())
}

pub(crate) fn record_reports_cached(
    db: &Mutex<Connection>,
    source: &RunSource,
    settings: &crate::config::Settings,
    cache: &mut ReportsCache,
) -> Result<(), String> {
    let todo: Vec<(String, String, Option<i64>)> = {
        let db = db.lock().unwrap();
        let mark = db_mark(&db).ok();
        if mark.is_some() && cache.clean == mark {
            return Ok(());
        }
        let mut stmt = db
            .prepare_cached(
                "SELECT r.session_id, r.run_id, COALESCE(r.ended_at, 0) FROM runs r \
                   JOIN sessions s ON s.session_id = r.session_id \
                 WHERE s.harness = 'claude' AND NOT EXISTS (SELECT 1 FROM claude_configs c \
                   WHERE c.session_id = r.session_id AND c.run_id = r.run_id) \
                 UNION ALL \
                 SELECT s.session_id, s.current_run, NULL FROM sessions s \
                 WHERE s.harness = 'claude' AND s.current_run IS NOT NULL \
                   AND NOT EXISTS (SELECT 1 FROM runs r \
                     WHERE r.session_id = s.session_id AND r.run_id = s.current_run) \
                   AND NOT EXISTS (SELECT 1 FROM claude_configs c \
                     WHERE c.session_id = s.session_id AND c.run_id = s.current_run)",
            )
            .map_err(|e| e.to_string())?;
        let todo: Vec<_> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .and_then(|rows| rows.collect())
            .map_err(|e| e.to_string())?;
        if todo.is_empty() {
            cache.clean = mark;
            return Ok(());
        }
        cache.clean = None;
        todo
    };
    let mut found = Vec::new();
    for (session, run, ended_at) in todo {
        let Some(seq) = crate::source::parse_run(&run) else {
            continue;
        };
        let config = match reported_config(source, &session, seq) {
            Ok(config) => config,
            Err(e) => {
                eprintln!("chasmd: cannot read the output of run {run} of {session}: {e}");
                continue;
            }
        };
        if config.is_some() || ended_at.is_some() {
            found.push((session, run, config, ended_at.unwrap_or_else(now_ms)));
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let mut db = db.lock().unwrap();
    let tx = db.transaction().map_err(|e| e.to_string())?;
    // As in force now, after the scan above, as when each is recorded.
    let profiles = settings.config();
    for (session, run, config, at) in found {
        if let Some(config) = &config {
            warn_unlike_profile(&tx, &profiles, &session, &run, config);
        }
        tx.execute(
            "INSERT OR IGNORE INTO claude_configs (session_id, run_id, config_dir, recorded_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                session,
                run,
                config.map(|c| c.to_string_lossy().into_owned()),
                at
            ],
        )
        .map_err(|e| format!("cannot record the config of run {run} of {session}: {e}"))?;
    }
    tx.commit().map_err(|e| e.to_string())
}

/// Says so if run `run` of `session` reported a configuration directory
/// other than its profile's: a wrapper set its own, so the run's account
/// may not be the profile's. Its transcript is still found there.
fn warn_unlike_profile(
    db: &Connection,
    config: &chasm_config::Config,
    session: &str,
    run: &str,
    reported: &Path,
) {
    let Ok(profile) = crate::profile::of_session(db, config, session) else {
        return;
    };
    if !profile.is_configured() {
        return;
    }
    let own = profile.claude_dir();
    let canonical = |p: &Path| chasm_core::os::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    if canonical(&own) != canonical(reported) {
        eprintln!(
            "chasmd: warning: run {run} of {session}, in profile {}, used Claude's {} instead of {}",
            profile.id,
            reported.display(),
            own.display()
        );
    }
}

/// Every configuration directory a Claude run reported, the latest
/// reported first.
pub(crate) fn reported_dirs(db: &Connection) -> rusqlite::Result<Vec<PathBuf>> {
    db.prepare(
        "SELECT config_dir FROM claude_configs WHERE config_dir IS NOT NULL \
         GROUP BY config_dir ORDER BY MAX(recorded_at) DESC",
    )?
    .query_map([], |r| r.get::<_, String>(0).map(PathBuf::from))?
    .collect()
}

/// Each directory a Claude session ran in with the configuration
/// directory its latest run reported, the latest first: what
/// [`reported_in`] picks from.
pub(crate) fn reported_by_cwd(db: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    // SQLite takes the bare columns from the row of the MAX.
    db.prepare_cached(
        "SELECT s.cwd, c.config_dir, MAX(c.recorded_at) AS at FROM claude_configs c \
           JOIN sessions s ON s.session_id = c.session_id \
         WHERE c.config_dir IS NOT NULL GROUP BY s.cwd ORDER BY at DESC",
    )?
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

/// The configuration directory a Claude run reported last of a session
/// in `cwd`, else of one in the same repository as `cwd` (its main
/// worktree or another): what Claude started there is likely to use
/// again, as a `claude` wrapper choosing it by directory would. `rows`
/// are [`reported_by_cwd`]'s.
pub(crate) fn reported_in(rows: &[(String, String)], cwd: &Path) -> Option<PathBuf> {
    let cwd = chasm_core::os::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    if let Some((_, config)) = rows.iter().find(|(dir, _)| Path::new(dir) == cwd) {
        return Some(PathBuf::from(config));
    }
    let repo = repository(&cwd)?;
    rows.iter()
        .find(|(dir, _)| repository(Path::new(dir)).as_ref() == Some(&repo))
        .map(|(_, config)| PathBuf::from(config))
}

/// [`reported_in`] `cwd`, read from `db`.
pub(crate) fn reported_for(db: &Connection, cwd: &Path) -> rusqlite::Result<Option<PathBuf>> {
    Ok(reported_in(&reported_by_cwd(db)?, cwd))
}

/// The git directory every worktree of the repository holding `dir`
/// shares, read from the `.git` the nearest worktree has, without git.
fn repository(dir: &Path) -> Option<PathBuf> {
    let git = dir
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|g| g.exists())?;
    if git.is_dir() {
        return chasm_core::os::canonicalize(git).ok();
    }
    // A linked worktree: `gitdir: <its own git dir>`, which names the
    // shared one in its `commondir`.
    let text = fs::read_to_string(&git).ok()?;
    let own = git
        .parent()?
        .join(text.lines().next()?.strip_prefix("gitdir:")?.trim());
    let common = match fs::read_to_string(own.join("commondir")) {
        Ok(common) => own.join(common.trim()),
        Err(_) => own,
    };
    chasm_core::os::canonicalize(common).ok()
}

/// The configuration directories History lists Claude sessions of: with
/// profiles, each profile's; else the implicit profile's, then those runs
/// reported.
/// Each once, as first named, though named by another path too.
pub(crate) fn history_roots(db: &Connection, config: &chasm_config::Config) -> Vec<PathBuf> {
    if let Some(profiles) = &config.profiles {
        let mut seen = HashSet::new();
        return (profiles.iter())
            .map(|p| p.claude_dir.clone())
            .filter(|root| {
                seen.insert(chasm_core::os::canonicalize(root).unwrap_or_else(|_| root.clone()))
            })
            .collect();
    }
    let reported = reported_dirs(db).unwrap_or_else(|e| {
        eprintln!("chasmd: cannot read the Claude config dirs runs reported: {e}");
        Vec::new()
    });
    let mut seen = HashSet::new();
    std::iter::once(crate::profile::Profile::implicit().claude_dir())
        .chain(reported)
        .filter(|root| {
            seen.insert(chasm_core::os::canonicalize(root).unwrap_or_else(|_| root.clone()))
        })
        .collect()
}

/// The transcript of `sid` under `config`. Found by its name, a UUID,
/// rather than by rebuilding the project directory's name from the cwd.
pub(crate) fn find(config: &Path, sid: &str) -> Option<PathBuf> {
    if !is_file_name(sid) {
        return None;
    }
    let name = format!("{sid}.jsonl");
    fs::read_dir(config.join("projects"))
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&name))
        .find(|path| path.is_file())
}

/// Length and SHA-256 of the file at `path`, `None` if there is none.
pub fn digest(path: &Path) -> io::Result<Option<(u64, Vec<u8>)>> {
    match File::open(path) {
        Ok(file) => copy_bytes(file, io::sink()).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Copies the rest of `src` to `to`; the length and SHA-256 of what it
/// copied.
fn copy_bytes(mut src: impl Read, mut to: impl Write) -> io::Result<(u64, Vec<u8>)> {
    let mut hash = Sha256::new();
    let mut len = 0;
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            return Ok((len, hash.finalize().to_vec()));
        }
        hash.update(&buf[..n]);
        to.write_all(&buf[..n])?;
        len += n as u64;
    }
}

/// Copies `from` to `to` through a temporary file, synced and renamed into
/// place over whatever is there, and returns the length and SHA-256 of the
/// copy, whatever is appended to `from` meanwhile. Where the file system can,
/// the copy shares its blocks with `from` ([`chasm_core::os::clone_file`]).
/// It is readable by its owner alone.
pub fn copy_file(from: &Path, to: &Path) -> io::Result<(u64, Vec<u8>)> {
    let (tmp, len, sha) = stage(File::open(from)?, to)?;
    tmp.persist(to).map_err(|e| e.error)?;
    sync_parent(to)?;
    Ok((len, sha))
}

/// What [`restore`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Restore {
    /// The copy is back where Claude keeps the transcript.
    Restored,
    /// A file was there already, which is left as it is: Claude wrote the
    /// transcript again meanwhile.
    Present,
    /// The copy is gone or isn't what its run recorded, so nothing is put
    /// back.
    Mismatch,
}

/// Puts `copy` back where Claude keeps its transcript, if no file is there,
/// through a temporary file checked against the length and SHA-256 its run
/// recorded. The file is readable by its owner alone.
pub fn restore(copy: &Recorded) -> io::Result<Restore> {
    let src = match File::open(&copy.copy_path) {
        Ok(src) => src,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Restore::Mismatch),
        Err(e) => return Err(e),
    };
    let (tmp, len, sha) = stage(src, &copy.source_path)?;
    if len != copy.len || sha != copy.sha256 {
        return Ok(Restore::Mismatch);
    }
    match tmp.persist_noclobber(&copy.source_path) {
        Ok(_) => {
            sync_parent(&copy.source_path)?;
            Ok(Restore::Restored)
        }
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(Restore::Present),
        Err(e) => Err(e.error),
    }
}

/// `src` cloned or else copied, synced, into a new temporary file of its own
/// in `to`'s directory, which is made if missing; with the length and SHA-256
/// of the new file. The file goes when dropped unless persisted.
fn stage(src: File, to: &Path) -> io::Result<(tempfile::NamedTempFile, u64, Vec<u8>)> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dir = to.parent().ok_or_else(|| io::Error::other("no parent"))?;
    chasm_core::os::private_dir().recursive(true).create(dir)?;
    let mut builder = tempfile::Builder::new();
    builder.suffix(".tmp");
    // The clone is read, not `src`, which its writer may have appended to.
    if let Ok(tmp) = builder.make_in(dir, |tmp| chasm_core::os::clone_file(&src, tmp)) {
        let (len, sha) = copy_bytes(tmp.as_file(), io::sink())?;
        // A clone may keep the time of its source. Claude's cleanup deletes
        // the transcripts not written for long, so one put back is new.
        tmp.as_file().set_modified(std::time::SystemTime::now())?;
        tmp.as_file().sync_all()?;
        return Ok((tmp, len, sha));
    }
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o600));
    let mut tmp = builder.tempfile_in(dir)?;
    let (len, sha) = copy_bytes(src, &mut tmp)?;
    tmp.as_file().sync_all()?;
    Ok((tmp, len, sha))
}

/// Syncs the directory holding `path`, so a rename into it lasts.
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    chasm_core::os::sync_dir(dir)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_provider_session_names_one_file() {
        assert!(is_file_name("3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915"));
        for bad in ["", "..", "a/b", "/abs", "a.b"] {
            assert!(!is_file_name(bad), "{bad}");
        }
    }

    #[test]
    fn only_the_last_run_with_the_provider_session_is_checked_against() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::open(&tmp.path().join("chasm.sqlite")).unwrap();
        let row = |run: &str, state: &str| {
            let copied = state == "copied";
            db.execute(
                "INSERT INTO run_jsonl (session_id, run_id, provider_session_id, state, \
                 source_path, copy_path, len, sha256, recorded_at) \
                 VALUES ('S', ?1, 'p', ?2, ?3, ?3, ?4, ?5, 0)",
                params![
                    run,
                    state,
                    copied.then_some("/x"),
                    copied.then_some(1),
                    copied.then_some(vec![0u8])
                ],
            )
            .unwrap();
        };
        row("1", "copied");
        assert_eq!(latest(&db, "S", "p").unwrap().unwrap().run, "1");
        row("2", "missing");
        assert_eq!(latest(&db, "S", "p").unwrap(), None);
        row("10", "copied");
        assert_eq!(latest(&db, "S", "p").unwrap().unwrap().run, "10");
        assert_eq!(latest(&db, "S", "other").unwrap(), None);
    }

    const SID: &str = "0b9c1d7e-1111-4222-8333-444455556666";

    /// A channel whose session `S` has runs, under `home`.
    fn source(home: &Path) -> crate::source::RunSource {
        let channel = chasm_core::channel::Channel::parse("test-jsonl").unwrap();
        crate::source::RunSource::new(chasm_core::channel::ChannelPaths::new(channel, home, 501))
    }

    /// Run `run` of `S`, started with `env` and writing `out`.
    fn run(source: &crate::source::RunSource, run: u32, env: Value, out: &str) {
        run_of(source, "S", run, env, out);
    }

    /// Run `run` of `session`, started with `env` and writing `out`.
    fn run_of(source: &crate::source::RunSource, session: &str, run: u32, env: Value, out: &str) {
        let dir = source.dir(session, RunSeq(run));
        fs::create_dir_all(&dir).unwrap();
        let intent = json!({"session_id": session, "run_id": run.to_string(),
            "channel": "test-jsonl", "argv": ["claude"], "env": env});
        fs::write(dir.join(chasm_run::session_dir::INTENT), intent.to_string()).unwrap();
        fs::write(dir.join(chasm_run::session_dir::OUT), out).unwrap();
    }

    /// A transcript of [`SID`] under configuration directory `config`.
    fn transcript(config: &Path) -> PathBuf {
        let project = config.join("projects/-work-app");
        fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{SID}.jsonl"));
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        path
    }

    /// Claude's output reporting `config` in its `initialize` answer, as
    /// run 1 of `S`.
    fn initialized(config: &Path) -> String {
        initialized_at("S", 1, config)
    }

    /// Claude's output reporting `config` in its `initialize` answer, as
    /// run `run` of `session`.
    fn initialized_at(session: &str, run: u32, config: &Path) -> String {
        let hook = json!({"type": "system", "subtype": "hook_started", "hook_id": "h"});
        let answer = |id: &str, config: &Path| {
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": id, "response": {"commands": [],
                "user_output_styles_dir": config.join("output-styles")}}})
        };
        // Another request's answer doesn't count.
        let other = answer("chasm-other", Path::new("/elsewhere"));
        let id = crate::harness::claude::request_id(&crate::outbox::IntentId::commands(
            session,
            &run.to_string(),
        ));
        let answer = answer(&id, config);
        let init = json!({"type": "system", "subtype": "init", "session_id": SID});
        format!("{hook}\n{other}\n{answer}\n{init}\n")
    }

    #[test]
    fn reports_are_recorded_and_found_by_directory_and_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let source = source(tmp.path());
        let db = Mutex::new(crate::db::open(&tmp.path().join("chasm.sqlite")).unwrap());
        // A repository with a linked worktree, and a directory apart.
        let repo = tmp.path().join("repo");
        let linked = tmp.path().join("repo-wt");
        let own = repo.join(".git/worktrees/wt");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(&linked).unwrap();
        fs::write(own.join("commondir"), "../..\n").unwrap();
        fs::write(linked.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
        let apart = tmp.path().join("apart");
        fs::create_dir_all(&apart).unwrap();
        let (work, other) = (tmp.path().join("work"), tmp.path().join("other"));
        let session = |id: &str, cwd: &Path, current: u32| {
            let cwd = chasm_core::os::canonicalize(cwd).unwrap();
            db.lock()
                .unwrap()
                .execute(
                    "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at, \
                     harness) VALUES (?1, 'default', ?2, ?3, 0, 'claude')",
                    params![id, cwd.to_str().unwrap(), current.to_string()],
                )
                .unwrap();
        };
        let ended = |id: &str, run: u32| {
            db.lock()
                .unwrap()
                .execute(
                    "INSERT INTO runs (session_id, run_id, end_reason, ended_at) \
                     VALUES (?1, ?2, 'exited', 0)",
                    params![id, run.to_string()],
                )
                .unwrap();
        };
        // A: in the repository, run 1 ended reporting `work`, run 2 ended
        // without a report, run 3 running without one yet.
        session("A", &repo, 3);
        run_of(&source, "A", 1, json!({}), &initialized_at("A", 1, &work));
        ended("A", 1);
        run_of(&source, "A", 2, json!({}), "");
        ended("A", 2);
        run_of(&source, "A", 3, json!({}), "");
        // B: apart, running, reported `other`.
        session("B", &apart, 1);
        run_of(&source, "B", 1, json!({}), &initialized_at("B", 1, &other));
        // C: an ended run whose output can't be read, left for later.
        session("C", &apart, 1);
        run_of(&source, "C", 1, json!({}), "");
        let out = source.dir("C", RunSeq(1)).join(chasm_run::session_dir::OUT);
        fs::remove_file(&out).unwrap();
        fs::create_dir(&out).unwrap();
        ended("C", 1);
        record_reports(&db, &source, &crate::config::Settings::default()).unwrap();
        let rows = |db: &Connection| -> Vec<(String, String, Option<String>)> {
            db.prepare("SELECT session_id, run_id, config_dir FROM claude_configs ORDER BY 1, 2")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let path = |p: &Path| Some(p.to_string_lossy().into_owned());
        let recorded = vec![
            ("A".to_owned(), "1".to_owned(), path(&work)),
            ("A".to_owned(), "2".to_owned(), None),
            ("B".to_owned(), "1".to_owned(), path(&other)),
        ];
        assert_eq!(rows(&db.lock().unwrap()), recorded);
        // A running run's report is recorded once it is written.
        run_of(&source, "A", 3, json!({}), &initialized_at("A", 3, &work));
        record_reports(&db, &source, &crate::config::Settings::default()).unwrap();
        assert_eq!(rows(&db.lock().unwrap()).len(), 4);

        // Once no unrecorded runs remain, ReportsCache records the clean mark
        // and resets when a new Claude run is inserted.
        {
            let mut cache = ReportsCache::default();
            let clean_db = Mutex::new(crate::db::open(&tmp.path().join("clean.sqlite")).unwrap());
            record_reports_cached(
                &clean_db,
                &source,
                &crate::config::Settings::default(),
                &mut cache,
            )
            .unwrap();
            let mark = cache.clean.expect("clean mark recorded");
            record_reports_cached(
                &clean_db,
                &source,
                &crate::config::Settings::default(),
                &mut cache,
            )
            .unwrap();
            assert_eq!(cache.clean, Some(mark));
            clean_db
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at, \
                     harness) VALUES ('D', 'default', '/tmp', '1', 0, 'claude')",
                    [],
                )
                .unwrap();
            run_of(&source, "D", 1, json!({}), &initialized_at("D", 1, &work));
            record_reports_cached(
                &clean_db,
                &source,
                &crate::config::Settings::default(),
                &mut cache,
            )
            .unwrap();
            assert_eq!(rows(&clean_db.lock().unwrap()).len(), 1);
            assert!(cache.clean.is_none());
            record_reports_cached(
                &clean_db,
                &source,
                &crate::config::Settings::default(),
                &mut cache,
            )
            .unwrap();
            assert!(cache.clean.is_some());
        }

        let db = db.lock().unwrap();
        let mut dirs = reported_dirs(&db).unwrap();
        dirs.sort();
        assert_eq!(dirs, [other.clone(), work.clone()]);
        assert_eq!(reported_for(&db, &apart).unwrap(), Some(other.clone()));
        assert_eq!(reported_for(&db, &repo).unwrap(), Some(work.clone()));
        // Another worktree of the repository, never run in.
        assert_eq!(reported_for(&db, &linked).unwrap(), Some(work.clone()));
        assert_eq!(reported_for(&db, tmp.path()).unwrap(), None);

        let roots = history_roots(&db, &chasm_config::Config::default());
        assert_eq!(
            roots.first(),
            Some(&crate::profile::Profile::implicit().claude_dir())
        );
        assert!(roots.contains(&work) && roots.contains(&other));
        // With profiles, only theirs: what a run reported is evidence of
        // where its transcript is, not a place History lists.
        let personal = crate::profile::tests::profile("personal", tmp.path(), false);
        let config = chasm_config::Config {
            profiles: Some(vec![personal.clone()]),
            ..chasm_config::Config::default()
        };
        assert_eq!(history_roots(&db, &config), [personal.claude_dir]);
    }

    #[test]
    fn a_run_is_where_claude_reported_its_config() {
        let tmp = tempfile::tempdir().unwrap();
        let source = source(tmp.path());
        // A wrapper chose the directory: the intent names none.
        let (home, wrapped) = (tmp.path().join("home"), tmp.path().join("wrapped"));
        let env = json!({"HOME": home});
        run(&source, 1, env.clone(), &initialized(&wrapped));
        assert_eq!(
            run_config(&source, "S", RunSeq(1)).unwrap(),
            Some(wrapped.clone())
        );
        let path = transcript(&wrapped);
        let own = tmp.path().join("own");
        assert_eq!(
            locate(&source, Some("S"), SID, &own).unwrap(),
            Some(path.clone())
        );
        // A session chasm never ran is in its profile's directory.
        let mine = transcript(&own);
        assert_eq!(locate(&source, None, SID, &own).unwrap(), Some(mine));

        // What it left is copied from there.
        let db = crate::db::open(&tmp.path().join("chasm.sqlite")).unwrap();
        capture(&db, &source, &Config::default(), "S", RunSeq(1), Some(SID)).unwrap();
        let copy = latest(&db, "S", SID).unwrap().unwrap();
        assert_eq!(copy.source_path, path);
        assert_eq!(
            digest(&copy.copy_path).unwrap(),
            Some((copy.len, copy.sha256))
        );

        // Before its answer, or from a Claude that doesn't report it: the
        // intent's.
        run(
            &source,
            2,
            env,
            "{\"type\":\"system\",\"subtype\":\"hook_started\"}\n",
        );
        assert_eq!(
            run_config(&source, "S", RunSeq(2)).unwrap(),
            Some(home.join(".claude"))
        );
        // A run that ended before Claude reported where still has its
        // transcript copied, from where an earlier run's Claude kept it.
        capture(&db, &source, &Config::default(), "S", RunSeq(2), Some(SID)).unwrap();
        assert_eq!(latest(&db, "S", SID).unwrap().unwrap().run, "2");
        let named = tmp.path().join("named");
        run(&source, 3, json!({"CLAUDE_CONFIG_DIR": named}), "");
        assert_eq!(run_config(&source, "S", RunSeq(3)).unwrap(), Some(named));
        // An earlier run's directory still finds it.
        assert_eq!(locate(&source, Some("S"), SID, &own).unwrap(), Some(path));
    }

    #[test]
    fn found_by_name_copied_and_digested() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("projects/-private-tmp-p");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("sid.jsonl"), b"{\"a\":1}\n").unwrap();
        assert_eq!(find(tmp.path(), "other"), None);
        let found = find(tmp.path(), "sid").unwrap();
        let to = tmp.path().join("run/claude/sid.jsonl");
        let (len, sha) = copy_file(&found, &to).unwrap();
        assert_eq!(len, 8);
        assert_eq!(digest(&to).unwrap(), Some((len, sha)));
        assert_eq!(digest(&tmp.path().join("none")).unwrap(), None);
        #[cfg(unix)]
        assert_eq!(mode(&to), 0o600);
        // Over a file there, the copy replaces it.
        fs::write(&found, b"{}\n").unwrap();
        copy_file(&found, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"{}\n");
        assert_eq!(names(&to), ["sid.jsonl"]);
    }

    /// What is recorded of a copy is the copy's, though Claude appends to the
    /// transcript all the while.
    #[test]
    fn a_copy_is_what_was_recorded_while_the_transcript_grows() {
        use std::sync::atomic::{AtomicBool, Ordering};
        /// Ends the writer when dropped, so a failed assertion doesn't wait
        /// for it.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let exe = std::env::current_exe().unwrap();
        // Where a clone is likely, and where it isn't.
        for tmp in [
            tempfile::tempdir().unwrap(),
            tempfile::tempdir_in(exe.parent().unwrap()).unwrap(),
        ] {
            let from = tmp.path().join("live.jsonl");
            fs::write(&from, "{\"line\":0}\n".repeat(50_000)).unwrap();
            let stop = AtomicBool::new(false);
            std::thread::scope(|threads| {
                let _stop = Stop(&stop);
                threads.spawn(|| {
                    let mut live = File::options().append(true).open(&from).unwrap();
                    while !stop.load(Ordering::Relaxed) {
                        live.write_all(b"{\"line\":1}\n").unwrap();
                    }
                });
                for i in 0..20 {
                    let to = tmp.path().join(format!("run/{i}/sid.jsonl"));
                    let recorded = copy_file(&from, &to).unwrap();
                    assert_eq!(digest(&to).unwrap(), Some(recorded));
                    let copy = fs::read(&to).unwrap();
                    assert!(fs::read(&from).unwrap().starts_with(&copy));
                }
            });
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The names in `path`'s directory.
    fn names(path: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Claude's cleanup deletes the transcripts not modified for thirty days,
    /// so one put back must count as modified now, or the next Claude to
    /// start deletes it again.
    #[test]
    fn a_restore_puts_back_only_what_its_run_recorded_and_never_over_a_file() {
        use std::time::{Duration, SystemTime};
        // Beside the test program, where a modification time can be set.
        let exe = std::env::current_exe().unwrap();
        let tmp = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let kept = tmp.path().join("run/claude/sid.jsonl");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, b"{\"a\":1}\n").unwrap();
        let (len, sha256) = digest(&kept).unwrap().unwrap();
        let old = SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
        let file = File::options().write(true).open(&kept).unwrap();
        file.set_modified(old).unwrap();
        let copy = Recorded {
            run: "1".into(),
            provider_session: "sid".into(),
            source_path: tmp.path().join("projects/p/sid.jsonl"),
            copy_path: kept.clone(),
            len,
            sha256,
        };
        let live = &copy.source_path;

        assert_eq!(restore(&copy).unwrap(), Restore::Restored);
        assert_eq!(fs::read(live).unwrap(), b"{\"a\":1}\n");
        // Not old enough for Claude's cleanup.
        let modified = live.metadata().unwrap().modified().unwrap();
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        assert!(age < Duration::from_secs(60 * 60), "restored {age:?} old");
        #[cfg(unix)]
        assert_eq!(mode(live), 0o600);

        // Claude wrote it again: it stays as Claude left it.
        fs::write(live, b"newer\n").unwrap();
        assert_eq!(restore(&copy).unwrap(), Restore::Present);
        assert_eq!(fs::read(live).unwrap(), b"newer\n");

        // A copy that changed since its run isn't put back.
        fs::remove_file(live).unwrap();
        fs::write(&kept, b"{\"a\":2}\n").unwrap();
        assert_eq!(restore(&copy).unwrap(), Restore::Mismatch);
        assert!(!live.exists());
        // Nothing of the attempts is left beside it.
        assert_eq!(names(&kept), ["sid.jsonl"]);
        assert!(
            fs::read_dir(live.parent().unwrap())
                .unwrap()
                .next()
                .is_none()
        );
        // Nor is a copy that's gone.
        fs::remove_file(&kept).unwrap();
        assert_eq!(restore(&copy).unwrap(), Restore::Mismatch);
        assert!(!live.exists());
    }
}
