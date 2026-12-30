//! Recovery: what chasmd does with every run on every start.
//!
//! A run lives in `<data>/sessions/<session_id>/runs/<run_id>/` (see
//! [`chasm_run::session_dir`] for its files). Its state is decided by its
//! lock and files, never by a pid check or a timeout:
//!
//! | Lock | `child.json` | `exit.json` | Action |
//! | --- | --- | --- | --- |
//! | Held | — | — | Attach as controller with the new epoch |
//! | Free | Absent | — | Spawn failed: write `abandoned` so no shim starts it later, end leftovers by run ID, pause the session |
//! | Free | Present | Absent | Shim crashed or host rebooted: on this boot, SIGTERM the identity-checked group; append `Interrupted` to `life.log` |
//! | Free | Present | Present | The child exited |
//!
//! A run whose lock is free is sealed ([`crate::seal`]) once handled, and
//! recorded so the next start doesn't handle it again. Its files are never
//! deleted. A run is identified by `(session_id, run_id)`.
//!
//! Each run is then folded ([`crate::fold`]) and its pending outbox rows
//! reconciled ([`outbox::reconcile`]). For a live shim the fold reads
//! `in.log` only after the shim's `HelloAck`: the shim takes its `in.log`
//! lock to switch controllers, so no write sent by an earlier chasmd can
//! still be on its way into `in.log`, and every later outcome is
//! acknowledged to this connection. If that connection closes while the
//! shim lives on, chasmd attaches again; if another controller fences it,
//! chasmd leaves the run blocked.

use chasm_core::ipc::IpcStream;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use chasm_core::channel::ChannelPaths;
use chasm_run::session_dir::{
    self, ABANDONED, CHILD, ChildInfo, EXIT, ExitInfo, IN_LOG, INTENT, IdxRecord, InRecord, Intent,
    OUT, OUT_IDX, SPOOL_BROKEN, SessionLock, SpoolBroken,
};
use chasm_run::{RUNS_DIR, SESSIONS_DIR, procs};
use chasm_shim_protocol::{
    Effect, Event, Features, Meta, PROTOCOL, Refusal, Request, Role, ShimKind, WriteState,
    encode_msg, read_msg, write_msg,
};
use serde::{Deserialize, Serialize};

use crate::ctl::{RunState, RunStatus};
use crate::fold::ControlState;
use crate::launch::Launched;
use crate::live::{self, Link};
use crate::outbox::{self, Action, Run};
use crate::publish::global::GlobalMsg;
use crate::seal::{self, End};
use crate::{Shared, now_ms, spool};

/// Framed [`LifeRecord`]s: facts about the run that chasmd observed.
pub const LIFE_LOG: &str = "life.log";

/// Longest wait between background attach attempts.
const MAX_RETRY: Duration = Duration::from_secs(2);
/// How long a shim may take to answer a `Hello`.
fn hello_timeout() -> Duration {
    crate::test_time::or_env("CHASM_TEST_HELLO_TIMEOUT_MS", Duration::from_secs(5))
}
/// How long a shim may take to release its lock after closing its
/// controller connection: it gives clients time to read `Exited`.
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_millis(50);

pub use chasm_protocol::ctl::InterruptReason;

/// A record in `life.log`. Fields are only added, as optional fields with
/// defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifeRecord {
    /// The run ended without the shim recording its exit.
    Interrupted {
        reason: InterruptReason,
        /// Epoch of the chasmd that found it.
        epoch: u64,
        /// Continues the order of `out.idx` and `in.log`.
        obs_seq: u64,
        wall_ms: u64,
        /// Pids sent SIGTERM.
        #[serde(default)]
        signaled: Vec<i32>,
    },
}

impl chasm_shim_protocol::framing::WireCbor for LifeRecord {
    #[inline(never)]
    fn encode_cbor(&self) -> Result<Vec<u8>, chasm_shim_protocol::Error> {
        chasm_shim_protocol::framing::encode_cbor_generic(self)
    }

    #[inline(never)]
    fn decode_cbor(payload: &[u8]) -> Result<Self, chasm_shim_protocol::Error> {
        chasm_shim_protocol::framing::decode_cbor_generic(payload)
    }
}

impl LifeRecord {
    fn obs_seq(&self) -> u64 {
        match self {
            Self::Interrupted { obs_seq, .. } => *obs_seq,
        }
    }
}

/// The run directories found on disk.
struct Scan {
    /// `(session_id, run_id, dir)` of every live run directory.
    runs: Vec<(String, String, PathBuf)>,
    /// Why `sessions/` couldn't be listed.
    sessions_error: Option<String>,
    /// Sessions whose `runs/` couldn't be listed, and why.
    session_errors: HashMap<String, String>,
}

impl Scan {
    /// Why runs of `session` may exist without being listed.
    fn unlisted(&self, session: &str) -> Option<&str> {
        self.sessions_error
            .as_deref()
            .or_else(|| self.session_errors.get(session).map(String::as_str))
    }
}

/// Lists every live run directory. Hidden entries and sealed archives
/// (`<run>.sealed`, `<run>.sealed.tmp`) are skipped.
fn scan(paths: &ChannelPaths) -> Scan {
    fn dirs(path: &Path) -> io::Result<Vec<(String, PathBuf)>> {
        let entries = match fs::read_dir(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.starts_with('.') {
                dirs.push((name, entry.path()));
            }
        }
        // Runs in their order (2 before 10), anything else by name.
        dirs.sort_by(|(a, _), (b, _)| {
            let key = |name: &str| (crate::source::parse_run(name).map(|r| r.0), name.to_owned());
            key(a).cmp(&key(b))
        });
        Ok(dirs)
    }
    let mut scan = Scan {
        runs: Vec::new(),
        sessions_error: None,
        session_errors: HashMap::new(),
    };
    let sessions = match dirs(&paths.data_dir.join(SESSIONS_DIR)) {
        Ok(sessions) => sessions,
        Err(e) => {
            scan.sessions_error = Some(format!("cannot list {SESSIONS_DIR}: {e}"));
            return scan;
        }
    };
    for (session, session_dir) in sessions {
        match dirs(&session_dir.join(RUNS_DIR)) {
            Ok(runs) => scan.runs.extend(
                runs.into_iter()
                    .filter(|(run, _)| !run.ends_with(".sealed") && !run.ends_with(".sealed.tmp"))
                    .map(|(run, dir)| (session.clone(), run, dir)),
            ),
            Err(e) => {
                let why = format!("cannot list the runs of session {session}: {e}");
                scan.session_errors.insert(session, why);
            }
        }
    }
    scan
}

/// Recovers every run, then settles pending rows whose run has no
/// directory: `unsent` if the run was recorded as a failed spawn,
/// `uncertain` otherwise. Returns what recovery couldn't do: a listing that failed, so
/// runs may exist unseen, or an outbox query that failed. Rows of runs
/// that may exist but couldn't be listed stay pending.
pub(crate) fn recover_all(shared: &Arc<Shared>) -> Vec<String> {
    let scan = scan(&shared.paths);
    let mut errors: Vec<String> = scan
        .sessions_error
        .iter()
        .chain(scan.session_errors.values())
        .cloned()
        .collect();
    let mut seen = HashSet::new();
    shared.state().recovering = (0, scan.runs.len() as u64);
    shared.publish(GlobalMsg::Phase);
    for (session, run, dir) in &scan.runs {
        recover_run(shared, session, run, dir);
        seen.insert((session.clone(), run.clone()));
        shared.state().recovering.0 += 1;
        shared.publish(GlobalMsg::Phase);
    }
    errors.extend(recover_reserved(shared, &scan, &seen));
    let pending = match outbox::pending_runs(&shared.db()) {
        Ok(pending) => pending,
        Err(e) => {
            errors.push(format!("cannot list pending intents: {e}"));
            Vec::new()
        }
    };
    for (session, run) in pending.into_iter().filter(|key| !seen.contains(key)) {
        if let Some(why) = scan.unlisted(&session) {
            shared.set_run(blocked(&session, &run, why));
            continue;
        }
        // Without its directory nothing shows whether a child read the
        // rows, unless the run was recorded as never having started one.
        let liveness = match shared.with_db(|db| seal::ended(db, &session, &run)) {
            Ok(Some(End::SpawnFailed)) => Run::NeverStarted,
            Ok(_) => Run::Dead,
            Err(e) => {
                shared.set_run(blocked(&session, &run, e.to_string()));
                continue;
            }
        };
        match reconcile_dead(shared, &session, &run, &ControlState::default(), liveness) {
            Ok(()) => shared.set_run(status(&session, &run, RunState::Missing)),
            Err(e) => shared.set_run(blocked(&session, &run, e)),
        }
    }
    for e in &errors {
        eprintln!("chasmd: {e}");
    }
    errors
}

/// Settles terminal runs that were reserved and have no directory: their
/// end is recorded already, or chasmd stopped before starting them, which
/// is recorded as a failed start. Earlier runs that failed to start are
/// shown as recorded. Returns why terminals couldn't be listed.
fn recover_reserved(
    shared: &Shared,
    scan: &Scan,
    seen: &HashSet<(String, String)>,
) -> Option<String> {
    let reserved = shared.with_db(|db| {
        let mut runs = crate::terminal::earlier_failed_runs(db)?;
        runs.extend(crate::terminal::current_runs(db)?);
        Ok::<_, rusqlite::Error>(runs)
    });
    let reserved = match reserved {
        Ok(reserved) => reserved,
        Err(e) => return Some(format!("cannot list terminals: {e}")),
    };
    for (terminal, run) in reserved.into_iter().filter(|key| !seen.contains(key)) {
        if let Some(why) = scan.unlisted(&terminal) {
            shared.set_run(blocked(&terminal, &run, why));
            continue;
        }
        let settled = shared.with_db(|db| {
            let end = match seal::ended(db, &terminal, &run)? {
                Some(end) => end,
                None => {
                    let why = "chasmd stopped before starting the shell";
                    seal::record_failed(db, &terminal, &run, why, now_ms())?;
                    End::SpawnFailed
                }
            };
            Ok::<_, rusqlite::Error>(RunStatus {
                kind: Some(ShimKind::Pty),
                detail: seal::detail(db, &terminal, &run)?.unwrap_or_default(),
                ..status(&terminal, &run, end.into())
            })
        });
        shared.set_run(settled.unwrap_or_else(|e| blocked(&terminal, &run, e.to_string())));
    }
    None
}

pub(crate) fn status(session: &str, run: &str, state: RunState) -> RunStatus {
    RunStatus {
        session_id: session.to_owned(),
        run_id: run.to_owned(),
        state,
        signaled: Vec::new(),
        detail: String::new(),
        kind: None,
        build_id: None,
        child_start_us: None,
        title: None,
        cwd: None,
        fg: None,
        spool_broken_at: None,
        retrying: false,
    }
}

fn blocked(session: &str, run: &str, detail: impl Into<String>) -> RunStatus {
    RunStatus {
        detail: detail.into(),
        ..status(session, run, RunState::Blocked)
    }
}

/// Blocked while a background thread keeps trying to attach.
fn retrying(session: &str, run: &str, last: &str) -> RunStatus {
    RunStatus {
        retrying: true,
        ..blocked(session, run, format!("retrying attach: {last}"))
    }
}

enum AttachError {
    /// The shim may still be starting or finishing; look at the lock again.
    Retry(String),
    Fatal(String),
}

/// Attaches to the run's shim if it holds the run's lock, or handles the
/// run as ended once the lock is free. A shim that holds its lock but
/// can't be attached to leaves the run blocked while a background thread
/// keeps trying, until it attaches, the lock is free or chasmd stops, so
/// one slow shim holds up no other run. So does an end that a full disk
/// keeps from being recorded.
fn recover_run(shared: &Arc<Shared>, session: &str, run: &str, dir: &Path) {
    let Some(last) = recover_once(shared, session, run, dir) else {
        return;
    };
    shared.set_run(retrying(session, run, &last));
    let (shared, session, run, dir) = (
        shared.clone(),
        session.to_owned(),
        run.to_owned(),
        dir.to_owned(),
    );
    thread::spawn(move || {
        let mut delay = RETRY;
        loop {
            thread::sleep(delay);
            delay = (delay * 2).min(MAX_RETRY);
            match recover_once(&shared, &session, &run, &dir) {
                None => return,
                Some(last) => shared.set_run(retrying(&session, &run, &last)),
            }
        }
    });
}

/// One look at the run's lock: attaches, or handles the run as ended, or
/// marks it blocked for good. Returns why to try again: the shim holds its
/// lock but couldn't be attached to, or the disk is too full to record the
/// run's end.
fn recover_once(shared: &Arc<Shared>, session: &str, run: &str, dir: &Path) -> Option<String> {
    if shared.state().closing {
        return None;
    }
    match SessionLock::try_acquire(dir) {
        Err(e) => shared.set_run(blocked(session, run, format!("cannot lock: {e}"))),
        Ok(Some(lock)) => return recover_dead(shared, session, run, dir, &lock),
        Ok(None) => match attach(shared, session, run, dir) {
            Ok(()) => {}
            Err(AttachError::Fatal(e)) => shared.set_run(blocked(session, run, e)),
            Err(AttachError::Retry(e)) => return Some(e),
        },
    }
    None
}

/// Becomes the controller of the live shim of `run`, folds its spool and
/// reconciles its pending rows, then follows its acknowledgements in the
/// background.
fn attach(shared: &Arc<Shared>, session: &str, run: &str, dir: &Path) -> Result<(), AttachError> {
    use AttachError::{Fatal, Retry};
    // The shim records child.json while its child is still held before
    // exec, and serves its socket only after the exec. child.json names the
    // child to check the HelloAck against; the HelloAck is what shows it
    // running. A shim without child.json is still starting.
    let child: Option<ChildInfo> =
        session_dir::read_json(dir, CHILD).map_err(|e| Fatal(e.to_string()))?;
    let Some(child) = child else {
        return Err(Retry("the shim hasn't recorded its child yet".into()));
    };
    let intent: Intent = session_dir::read_json(dir, INTENT)
        .map_err(|e| Fatal(format!("cannot read {INTENT}: {e}")))?
        .ok_or_else(|| Fatal(format!("no {INTENT}")))?;
    let socket = shared
        .paths
        .shim_socket_path(session, run)
        .map_err(|e| Fatal(e.to_string()))?;
    let mut stream =
        IpcStream::connect(&socket).map_err(|e| Retry(format!("cannot connect: {e}")))?;
    let io_err = |e: io::Error| Retry(e.to_string());
    stream
        .set_read_timeout(Some(hello_timeout()))
        .map_err(io_err)?;
    stream
        .set_write_timeout(Some(hello_timeout()))
        .map_err(io_err)?;
    let hello = Request::Hello {
        protocol: PROTOCOL,
        channel: shared.paths.channel.to_string(),
        epoch: shared.epoch,
        role: Role::Controller,
        frames: false,
        session_id: Some(session.to_owned()),
        run_id: Some(run.to_owned()),
        features: Features(
            Features::SIGNALS.0
                | Features::SIGNAL_FOREGROUND.0
                | Features::PRIVATE_RPC.0
                | Features::INTERACTIONS.0
                | Features::PI_MCP.0,
        ),
    };
    write_msg(&mut stream, &hello).map_err(|e| Retry(format!("cannot send Hello: {e}")))?;
    // Read exactly the handshake frame. The follower buffers all later
    // frames, even those the shim already sent alongside HelloAck.
    let (kind, build_id, child_pid, ack_run, out_end, features) =
        match read_msg::<Event>(&mut stream) {
            Ok(Some(Event::HelloAck { protocol, .. }))
                if !chasm_shim_protocol::speaks(protocol) =>
            {
                return Err(Fatal(format!(
                    "shim speaks protocol {protocol}, chasmd {PROTOCOL}"
                )));
            }
            Ok(Some(Event::HelloAck {
                kind,
                build_id,
                child_pid,
                run_id,
                out_end,
                features,
                ..
            })) => (kind, build_id, child_pid, run_id, out_end, features),
            Ok(Some(Event::Refused { reason, detail, .. })) => {
                return Err(Fatal(format!("shim refused Hello: {reason:?} {detail}")));
            }
            Ok(Some(event)) => return Err(Fatal(format!("expected HelloAck, got {event:?}"))),
            Ok(None) => return Err(Retry("shim closed the connection".into())),
            Err(e) => {
                let key = (session.to_owned(), run.to_owned());
                *shared.state().abandoned.entry(key).or_default() += 1;
                return Err(Retry(format!("no HelloAck: {e}")));
            }
        };
    // The socket is the run's own; a shim that serves another run, another
    // kind or another child means a hash collision or damaged files.
    if ack_run.as_deref().is_some_and(|r| r != run) || child.pid != child_pid || kind != intent.kind
    {
        return Err(Fatal(format!(
            "the socket serves {kind:?} run {ack_run:?} with child {child_pid}, this run is \
             {:?} with child {}",
            intent.kind, child.pid
        )));
    }
    stream.set_read_timeout(None).map_err(io_err)?;

    let key = (session.to_owned(), run.to_owned());
    let attached = RunStatus {
        kind: Some(kind),
        build_id: Some(build_id),
        child_start_us: (child.start_us > 0).then_some(child.start_us),
        spool_broken_at: read_spool_broken(dir).map_err(Fatal)?,
        retrying: false,
        ..status(session, run, RunState::Attached { child_pid })
    };
    let link = Arc::new(Link::new(kind, features, stream));
    // Held until the replayed rows are written, so no row enqueued meanwhile
    // goes out ahead of them.
    let writer = link.writer();
    if kind == ShimKind::Agent {
        // Output up to `out_end` is read from the spool; `Attach` streams
        // the rest. A line cut by that boundary is completed by the feed.
        let feed = shared.feed(&key);
        let mut feed = feed.lock().unwrap();
        if feed.next() > out_end {
            return Err(Fatal(format!(
                "the shim's output ends at {out_end}, before {} already read",
                feed.next()
            )));
        }
        live::replay(shared, &key, dir, &mut feed, Some(out_end)).map_err(Fatal)?;
        drop(feed);
        // A write may have its outcome in `in.log` from while no chasmd
        // followed the run, with no output after it to decode it by.
        shared.engine.written(&key);
        let mut state = ControlState::default();
        spool::visit_log::<InRecord>(&dir.join(IN_LOG), None, |r| state.apply_in(&r))
            .map_err(|e| Fatal(format!("cannot read {IN_LOG}: {e}")))?;
        let db = shared.db();
        let rows = outbox::pending_for_run(&db, session, run).map_err(|e| Fatal(e.to_string()))?;
        let mut st = shared.state();
        // A stopping chasmd has closed its connections and takes no new
        // ones; dropping the link closes this one.
        if st.closing {
            return Ok(());
        }
        for row in rows {
            match outbox::reconcile(state.evidence(row.req_id), Run::Alive) {
                Action::Mark(status) => {
                    outbox::resolve(&db, row.req_id, status).map_err(|e| Fatal(e.to_string()))?;
                    shared.engine.control_changed(session);
                    st.retry.remove(&row.req_id);
                }
                // The shim answers a `req_id` it has seen with its current
                // state, so an outcome acknowledged to an earlier connection
                // is reported again. Every pending row is written below.
                Action::AwaitAck | Action::Resend => {
                    st.awaiting.remove(&row.req_id);
                }
            }
        }
        st.unaccepted.remove(&key);
        st.conns.insert(key.clone(), link.clone());
        st.runs.insert(key.clone(), attached.clone());
    } else {
        // A terminal has no spool or outbox; chasmd follows its metadata and
        // its exit.
        let mut st = shared.state();
        if st.closing {
            return Ok(());
        }
        st.conns.insert(key.clone(), link.clone());
        st.runs.insert(key.clone(), attached.clone());
    }
    // Before `follow` reports the run's metadata and exit.
    shared.publish_run(&attached);

    thread::spawn({
        let (shared, session, run, dir) = (
            shared.clone(),
            session.to_owned(),
            run.to_owned(),
            dir.to_owned(),
        );
        let link = link.clone();
        move || follow(&shared, &session, &run, &dir, link)
    });
    if kind == ShimKind::Agent {
        // A frame may be cut off mid-way, so the connection is closed and
        // `follow` attaches again.
        let attach = Request::Attach {
            from_offset: out_end,
        };
        if !writer.send(&attach) {
            return Ok(());
        }
        live::dispatch(shared, &key, &writer);
        drop(writer);
        // Prompts may have waited for this run.
        shared.engine.poke(session);
    } else {
        drop(writer);
        crate::terminal::attached(shared, session, run);
    }
    Ok(())
}

/// Applies a controller connection's output and acknowledgements until it
/// closes, then recovers the run again: as ended once the shim lets go of
/// its lock, or by attaching again if the shim lives on.
fn follow(shared: &Arc<Shared>, session: &str, run: &str, dir: &Path, link: Arc<Link>) {
    let kind = link.kind;
    let mut reader = link.reader();
    let key = (session.to_owned(), run.to_owned());
    let mut exited = false;
    let fenced: Option<String> = loop {
        match read_msg::<Event>(&mut reader) {
            Ok(Some(Event::Private(line))) if kind == ShimKind::Agent => {
                link.mcp.receive(shared, &key, line);
            }
            Ok(Some(Event::Data { offset, bytes })) if kind == ShimKind::Agent => {
                let feed = shared.feed(&key);
                let pushed = feed.lock().unwrap().push(offset, &bytes, |at, record| {
                    shared.engine.line(&key, at, record)
                });
                // The shim never skips output; if it did, reading the spool
                // again on the next attach fills the hole.
                if let Err(e) = pushed {
                    eprintln!("chasmd: run {run} of session {session}: {e}");
                    break None;
                }
            }
            Ok(Some(Event::WriteAck { req_id, state })) => {
                match state {
                    WriteState::Accepted => {}
                    WriteState::Written => shared.settle(req_id, outbox::Status::Written),
                    WriteState::Failed => shared.settle(req_id, outbox::Status::Failed),
                }
                if state != WriteState::Accepted {
                    shared.engine.written(&key);
                }
                live::answered(shared, &key, req_id);
            }
            // A controller with an epoch at least ours took over: a
            // connection this chasmd gave up on, or another chasmd, as a
            // shim refuses a Hello meant for another run.
            Ok(Some(Event::Refused {
                reason: Refusal::Fenced,
                detail,
                ..
            })) => break Some(detail),
            Ok(Some(Event::Refused {
                reason,
                req_id: Some(req_id),
                ..
            })) if refused_write(reason).is_some() => {
                shared.settle(req_id, refused_write(reason).unwrap());
                live::answered(shared, &key, req_id);
            }
            // A shim with a broken spool refuses every write before logging
            // it, and records the break before refusing.
            Ok(Some(Event::Refused {
                reason: Refusal::Unavailable,
                req_id: Some(req_id),
                ..
            })) if matches!(read_spool_broken(dir), Ok(Some(_))) => {
                if let Ok(Some(offset)) = read_spool_broken(dir)
                    && let Some(status) = shared.state().runs.get_mut(&key)
                {
                    status.spool_broken_at = Some(offset);
                }
                shared.settle(req_id, outbox::Status::Unsent);
                live::answered(shared, &key, req_id);
            }
            // The shim couldn't log the write, or the agent has too much
            // unread; it had no effect.
            Ok(Some(Event::Refused {
                reason: Refusal::Unavailable,
                req_id: Some(req_id),
                ..
            })) => live::retry_later(shared, &key, req_id),
            // Any other refusal may pass, as the row stays pending; it is
            // tried again after a backoff, as a refusal that doesn't pass
            // would otherwise come back at once, again and again.
            Ok(Some(Event::Refused {
                reason,
                req_id,
                detail,
            })) => {
                if let Some(status) = shared.state().runs.get_mut(&key) {
                    status.detail = format!("shim refused {req_id:?}: {reason:?} {detail}");
                }
                if let Some(req_id) = req_id {
                    live::retry_later(shared, &key, req_id);
                }
            }
            // The run is over; what is left is the shim letting go of its
            // lock, which isn't recovery work.
            Ok(Some(Event::Exited {
                status,
                signal,
                final_offset,
            })) => {
                exited = true;
                let end = End::Exited { status, signal };
                // The shim wrote exit.json before sending this.
                let recorded = (|| {
                    let exit: Option<ExitInfo> = session_dir::read_json(dir, EXIT)
                        .map_err(|e| format!("cannot read {EXIT}: {e}"))?;
                    let spool_broken_at = match exit.as_ref().and_then(|e| e.spool_broken_at) {
                        Some(offset) => Some(offset),
                        None => read_spool_broken(dir)?,
                    };
                    match kind {
                        ShimKind::Pty => crate::terminal::record_end(
                            shared,
                            session,
                            run,
                            end,
                            spool_broken_at,
                            exit.as_ref(),
                        ),
                        _ => seal::record_end(
                            &shared.db(),
                            session,
                            run,
                            end,
                            spool_broken_at,
                            now_ms(),
                        ),
                    }
                    .map_err(|e| format!("cannot record the end of run {run}: {e}"))
                })();
                // Recovery of the ended run, once the shim lets go of its
                // lock, records it again and tells the engine; until then
                // nothing is scheduled.
                let recorded = recorded.inspect_err(|e| match crate::disk::is_why(shared, e) {
                    true => eprintln!("chasmd: {e}"),
                    false => shared.error(e.clone()),
                });
                let recorded = recorded.is_ok();
                let exited = shared.state().runs.get_mut(&key).map(|run| {
                    run.state = RunState::Exited { status, signal };
                    run.clone()
                });
                if let Some(exited) = exited {
                    shared.publish_run(&exited);
                }
                // Every `Data` up to `final_offset` came first, so the engine
                // is told after the end is recorded and has every line.
                if kind == ShimKind::Agent
                    && recorded
                    && let Err(e) = live::finish(shared, &key, dir, Some(final_offset))
                {
                    eprintln!("chasmd: run {run} of session {session}: {e}");
                }
            }
            Ok(Some(Event::Meta(meta))) if kind == ShimKind::Pty => {
                if let Some(status) = shared.state().runs.get_mut(&key) {
                    match &meta {
                        Meta::Title(title) => status.title = Some(title.clone()),
                        Meta::Cwd(cwd) => status.cwd = Some(cwd.clone()),
                        Meta::Fg { name } => status.fg = Some(name.clone()),
                        _ => {}
                    }
                }
                shared.publish_meta(session, run, meta);
            }
            Ok(Some(Event::Effect(Effect::Notify { title, body }))) if kind == ShimKind::Pty => {
                shared.publish_notice(session, run, title, body);
            }
            Ok(Some(_)) => {}
            Ok(None) => break None,
            Err(e) if !e.is_fatal() => {}
            Err(_) => break None,
        }
    };
    // Release the old socket before recovery tries to open another.
    drop(reader);
    link.mcp.disconnected(shared, &key);
    drop(link);
    {
        let mut st = shared.state();
        if st.closing {
            return;
        }
        st.conns.remove(&key);
        st.unaccepted.remove(&key);
    }
    if kind == ShimKind::Agent && shared.engine().secrets.active(session) {
        shared.engine().secrets.sync(session, None);
        shared.engine().control_changed(session);
    }
    // Each abandoned Hello fences once at most. Past those it is another
    // chasmd, and this one leaves the run to it rather than fence back.
    let by_abandoned = fenced.is_some()
        && (shared.state().abandoned.get_mut(&key))
            .is_some_and(|n| n.checked_sub(1).map(|left| *n = left).is_some());
    if let Some(detail) = fenced.filter(|_| !by_abandoned) {
        return shared.set_run(blocked(session, run, format!("fenced: {detail}")));
    }
    // Until the run is attached again or recorded as ended, its rows can't
    // be acknowledged. The shim may live on, or be exiting: recovery tells.
    if !exited {
        shared.set_run(retrying(session, run, "the controller connection closed"));
        return recover_run(shared, session, run, dir);
    }
    // A shim closes its controller connection when it exits, then keeps
    // its lock while clients read `Exited`.
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while Instant::now() < deadline {
        match SessionLock::try_acquire(dir) {
            Ok(Some(lock)) => {
                if shared.state().closing {
                    return;
                }
                if recover_dead(shared, session, run, dir, &lock).is_none() {
                    return;
                }
                break;
            }
            Ok(None) => thread::sleep(RETRY * 2),
            Err(e) => {
                return shared.set_run(blocked(session, run, format!("cannot lock: {e}")));
            }
        }
    }
    recover_run(shared, session, run, dir);
}

/// Why a run whose shim never recorded a child failed, when nothing more
/// is known.
pub(crate) const NEVER_STARTED: &str = "the shim never started the child";

/// Has the prompts that run `run` of `session` was started for, but never
/// got, ask for another: they lost the mark they had for it as it was
/// recorded. The first launch of an automation's run is made again as that
/// says ([`crate::automation::start::relaunch`]).
fn ask_again(db: &rusqlite::Connection, session: &str, run: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE prompts SET resume_from = ?2 \
         WHERE session_id = ?1 AND status = 'queued' AND resume_from IS NULL \
         AND EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = ?1 AND s.current_run = ?2 \
           AND (s.automation_run = 0 OR EXISTS (SELECT 1 FROM runs r \
             WHERE r.session_id = ?1 AND r.run_id <> ?2 AND r.end_detail IS NOT ?3))) \
         AND NOT EXISTS (SELECT 1 FROM stop_intents i \
           WHERE i.session_id = ?1 AND i.run_id = ?2)",
        [session, run, NEVER_STARTED],
    )
    .map(drop)
}

/// Handles a run whose lock is free: decides how it ended, settles its
/// pending rows as dead and removes its shim's stale socket. A run already
/// recorded with nothing pending is not read again. Returns why to try again,
/// if the disk is too full to record what it decided.
#[must_use]
fn recover_dead(
    shared: &Shared,
    session: &str,
    run: &str,
    dir: &Path,
    lock: &SessionLock,
) -> Option<String> {
    let result = (|| -> Result<RunStatus, String> {
        fn err(name: &str) -> impl Fn(io::Error) -> String + '_ {
            move |e| format!("cannot read {name}: {e}")
        }
        // A shim killed outright leaves its socket. The run's lock, held
        // here, is what a shim takes before it binds.
        if let Ok(socket) = shared.paths.shim_socket_path(session, run) {
            let _ = fs::remove_file(socket);
        }
        let (ended, pending) = {
            let db = shared.db();
            let ended = seal::ended(&db, session, run).map_err(|e| e.to_string())?;
            let pending = outbox::pending_for_run(&db, session, run).map_err(|e| e.to_string())?;
            (ended, pending)
        };
        let key = (session.to_owned(), run.to_owned());
        if let (Some(end), true) = (ended, pending.is_empty()) {
            live::finish(shared, &key, dir, None)?;
            let spool_broken_at =
                seal::spool_broken_at(&shared.db(), session, run).map_err(|e| e.to_string())?;
            return Ok(RunStatus {
                spool_broken_at,
                ..status(session, run, end.into())
            });
        }
        let mut state = ControlState::default();
        let mut obs_seq = 0;
        spool::visit_log::<InRecord>(&dir.join(IN_LOG), Some(lock), |record| {
            obs_seq = obs_seq.max(record_obs_seq(&record));
            state.apply_in(&record);
        })
        .map_err(err(IN_LOG))?;
        let mut signaled = Vec::new();
        let exit: Option<ExitInfo> = session_dir::read_json(dir, EXIT).map_err(err(EXIT))?;
        let end = match ended {
            Some(end) => end,
            None => {
                let child: Option<ChildInfo> =
                    session_dir::read_json(dir, CHILD).map_err(err(CHILD))?;
                match (child, &exit) {
                    (None, _) => {
                        abandon(dir)?;
                        signaled = signal_unrecorded(dir, chasm_core::os::Signal::Terminate.raw());
                        End::SpawnFailed
                    }
                    (Some(child), None) => {
                        let reason;
                        (reason, signaled) =
                            interrupt_once(shared.epoch, dir, lock, &child, obs_seq)?;
                        End::Interrupted(reason)
                    }
                    (Some(_), Some(exit)) => End::Exited {
                        status: exit.status,
                        signal: exit.signal,
                    },
                }
            }
        };
        let spool_broken_at = match exit.as_ref().and_then(|e| e.spool_broken_at) {
            Some(offset) => Some(offset),
            None => read_spool_broken(dir)?,
        };
        // What a shim that was killed still held is gone.
        let spool_broken_at = match spool_broken_at {
            None if exit.is_none() && session_dir::output_held(dir) => {
                Some(spool::out_stat(dir).map_err(err(OUT))?.len)
            }
            at => at,
        };
        let liveness = match end {
            End::SpawnFailed => Run::NeverStarted,
            _ => Run::Dead,
        };
        reconcile_dead(shared, session, run, &state, liveness)?;
        if ended.is_none() {
            // What ignores the SIGTERM is killed after the grace, even if
            // chasmd restarts first.
            if !signaled.is_empty() {
                crate::stop::request_cleanup(
                    &shared.db(),
                    session,
                    run,
                    chasm_core::clock::system_ms(),
                )
                .map_err(|e| format!("cannot record the run's cleanup: {e}"))?;
            }
            match end {
                End::SpawnFailed => {
                    // Now, a chasmd that died starting it; later, a shim
                    // that did, which another try may not survive either.
                    if !shared.state().recovered {
                        ask_again(&shared.db(), session, run)
                            .map_err(|e| format!("cannot keep its prompts: {e}"))?;
                    }
                    seal::record_failed(&shared.db(), session, run, NEVER_STARTED, now_ms())
                }
                // Closes a terminal whose shell exited while chasmd was down.
                _ => crate::terminal::record_end(
                    shared,
                    session,
                    run,
                    end,
                    spool_broken_at,
                    exit.as_ref(),
                ),
            }
            .map_err(|e| format!("cannot record the run's end: {e}"))?;
            if !signaled.is_empty() {
                shared.wake_stop(crate::stop::Wake::Run(key.clone()));
            }
        }
        // The engine reads the end recorded.
        live::finish(shared, &key, dir, None)?;
        Ok(RunStatus {
            signaled,
            spool_broken_at,
            ..status(session, run, end.into())
        })
    })();
    let result = result.and_then(|mut status| {
        if status.detail.is_empty() {
            let detail = seal::detail(&shared.db(), session, run).map_err(|e| e.to_string())?;
            status.detail = detail.unwrap_or_default();
        }
        status.kind = session_dir::read_json::<Intent>(dir, INTENT)
            .ok()
            .flatten()
            .map(|intent| intent.kind);
        Ok(status)
    });
    match result {
        Ok(status) => shared.set_run(status),
        Err(e) if crate::disk::is_why(shared, &e) => return Some(format!("the disk is full: {e}")),
        Err(e) => shared.set_run(blocked(session, run, e)),
    }
    None
}

/// Where the run's spool broke, from its [`SPOOL_BROKEN`] marker.
pub(crate) fn read_spool_broken(dir: &Path) -> Result<Option<u64>, String> {
    session_dir::read_json::<SpoolBroken>(dir, SPOOL_BROKEN)
        .map(|b| b.map(|b| b.out_offset))
        .map_err(|e| format!("cannot read {SPOOL_BROKEN}: {e}"))
}

impl From<End> for RunState {
    fn from(end: End) -> Self {
        match end {
            End::Exited { status, signal } => Self::Exited { status, signal },
            End::Interrupted(reason) => Self::Interrupted { reason },
            End::SpawnFailed => Self::SpawnFailed,
        }
    }
}

/// Settles every pending row of a run whose process is gone.
fn reconcile_dead(
    shared: &Shared,
    session: &str,
    run: &str,
    state: &ControlState,
    liveness: Run,
) -> Result<(), String> {
    let db = shared.db();
    let rows = outbox::pending_for_run(&db, session, run).map_err(|e| e.to_string())?;
    let mut st = shared.state();
    for row in rows {
        if let Action::Mark(status) = outbox::reconcile(state.evidence(row.req_id), liveness) {
            outbox::resolve(&db, row.req_id, status).map_err(|e| e.to_string())?;
            shared.engine.control_changed(session);
            st.awaiting.remove(&row.req_id);
        }
    }
    Ok(())
}

/// The outcome of a write the shim refused, if the refusal settles it. A
/// shim answers a `req_id` it has logged with its logged state, so a
/// refusal is for a write that was never logged and never reached the
/// child.
fn refused_write(reason: Refusal) -> Option<outbox::Status> {
    match reason {
        // The child is gone, so it never will be written.
        Refusal::ChildExited => Some(outbox::Status::Unsent),
        // `enqueue` keeps payloads within the shim's limits, so this is a
        // row no shim accepts.
        Refusal::BadRequest => Some(outbox::Status::Failed),
        // Unavailable, NotController and the rest may pass: the row stays
        // pending.
        _ => None,
    }
}

/// Marks a run that never recorded a child so that no shim starts it
/// later: a shim checks for [`ABANDONED`] under the run's lock, which the
/// caller holds.
fn abandon(dir: &Path) -> Result<(), String> {
    fs::File::create(dir.join(ABANDONED))
        .and_then(|f| f.sync_all())
        .and_then(|()| chasm_core::os::sync_dir(dir))
        .map_err(|e| format!("cannot write {ABANDONED}: {e}"))
}

/// Ends what is left of a run whose shim died. Nothing is signaled unless
/// the run is from this boot. The child's group is signaled only if its
/// leader is still the process the shim started; other descendants are
/// found by their run token.
fn interrupt(child: &ChildInfo) -> Result<(InterruptReason, Vec<i32>), String> {
    let boot = procs::boot_session_uuid().map_err(|e| format!("cannot read the boot UUID: {e}"))?;
    if child.boot_uuid != boot {
        return Ok((InterruptReason::HostRestart, Vec::new()));
    }
    let mut signaled = Vec::new();
    if procs::signal_group(child) {
        signaled.push(child.pid);
    }
    if !child.run_token.is_empty() {
        let leftovers = procs::terminate_leftovers(
            &child.run_token,
            None,
            child.coalition,
            child.start_us,
            &boot,
        )
        .map_err(|e| format!("cannot look for leftover processes: {e}"))?;
        signaled.extend(leftovers.into_iter().filter(|p| *p != child.pid));
    }
    Ok((InterruptReason::ShimCrash, signaled))
}

/// A shim that died between spawning its child and writing `child.json`
/// leaves the child unrecorded. It still carries the run's token,
/// so processes with it that started after `intent.json` was written are
/// sent `sig`, if that was on this boot. Processes whose environment macOS
/// withholds, such as platform binaries, can't be found this way. Returns
/// the pids signaled.
pub(crate) fn signal_unrecorded(dir: &Path, sig: i32) -> Vec<i32> {
    let Ok(Some(intent)) = session_dir::read_json::<Intent>(dir, INTENT) else {
        return Vec::new();
    };
    if intent.run_token.is_empty() {
        return Vec::new();
    }
    let written_us = fs::metadata(dir.join(INTENT))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_micros() as u64);
    let Ok(boot) = procs::boot_session_uuid() else {
        return Vec::new();
    };
    // A run from an earlier boot has no processes left; ones carrying its
    // ID now are another run's.
    if procs::boot_time_us().is_none_or(|booted| written_us < booted) {
        return Vec::new();
    }
    let not_before = procs::earliest_start_us(written_us);
    procs::signal_leftovers(&intent.run_token, None, None, not_before, &boot, sig)
        .unwrap_or_default()
}

/// Ends what is left of a run whose shim died and appends `Interrupted`
/// to `life.log`, unless an earlier recovery already did: then its record
/// stands, even if the host has restarted since.
fn interrupt_once(
    epoch: u64,
    dir: &Path,
    lock: &SessionLock,
    child: &ChildInfo,
    in_log_obs_seq: u64,
) -> Result<(InterruptReason, Vec<i32>), String> {
    let path = dir.join(LIFE_LOG);
    let life = session_dir::recover_log::<LifeRecord>(&path, lock)
        .map_err(|e| format!("cannot read {LIFE_LOG}: {e}"))?;
    if let Some(LifeRecord::Interrupted {
        reason, signaled, ..
    }) = life.records.first()
    {
        return Ok((*reason, signaled.clone()));
    }
    let (reason, signaled) = interrupt(child)?;
    let mut obs_seq = in_log_obs_seq;
    spool::visit_log::<IdxRecord>(&dir.join(OUT_IDX), Some(lock), |r| {
        obs_seq = obs_seq.max(r.obs_seq)
    })
    .map_err(|e| format!("cannot read {OUT_IDX}: {e}"))?;
    let obs_seq = life
        .records
        .iter()
        .map(LifeRecord::obs_seq)
        .fold(obs_seq, u64::max)
        + 1;
    let record = LifeRecord::Interrupted {
        reason,
        epoch,
        obs_seq,
        wall_ms: now_ms() as u64,
        signaled: signaled.clone(),
    };
    let frame = encode_msg(&record).map_err(|e| e.to_string())?;
    let mut file = session_dir::open_append(&path).map_err(|e| e.to_string())?;
    file.write_all(&frame)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot append to {LIFE_LOG}: {e}"))?;
    Ok((reason, signaled))
}

fn record_obs_seq(record: &InRecord) -> u64 {
    match record {
        InRecord::Accepted { obs_seq, .. }
        | InRecord::Written { obs_seq, .. }
        | InRecord::Failed { obs_seq, .. } => *obs_seq,
    }
}

/// Recovers a run chasmd launched once its shim process has exited, or if
/// it never started: the shim held the run's lock for its whole life, so
/// it is free unless another chasmd's recovery holds it.
pub(crate) fn recover_launched(shared: &Arc<Shared>, session: &str, run: &str, dir: &Path) {
    match SessionLock::try_acquire(dir) {
        Ok(Some(lock)) => {
            if recover_dead(shared, session, run, dir, &lock).is_some() {
                drop(lock);
                recover_run(shared, session, run, dir);
            }
        }
        Ok(None) => recover_run(shared, session, run, dir),
        Err(e) => shared.set_run(blocked(session, run, format!("cannot lock: {e}"))),
    }
}

/// Tries once to attach to the shim of a run chasmd launched, which may
/// still be starting.
pub(crate) fn attach_launched(
    shared: &Arc<Shared>,
    session: &str,
    run: &str,
    dir: &Path,
) -> Launched {
    match attach(shared, session, run, dir) {
        Ok(()) => Launched::Attached,
        Err(AttachError::Retry(_)) => Launched::Starting,
        Err(AttachError::Fatal(e)) => {
            shared.set_run(blocked(session, run, e));
            Launched::Blocked
        }
    }
}

impl Shared {
    pub(crate) fn set_run(&self, status: RunStatus) {
        let key = (status.session_id.clone(), status.run_id.clone());
        self.state().runs.insert(key, status.clone());
        self.publish_run(&status);
    }

    /// Hands the global actor metadata of a PTY run.
    /// Hands a notification a program in a PTY run asked for to the global
    /// actor, which tells the app if the run is its terminal's current one.
    fn publish_notice(&self, terminal: &str, run: &str, title: String, body: String) {
        let publisher = &self.publisher;
        if publisher.meta.push_notice(terminal, run, title, body) {
            let _ = publisher.global.send(GlobalMsg::TerminalMeta {
                terminal: terminal.to_owned(),
                run: run.to_owned(),
            });
        }
    }

    fn publish_meta(&self, terminal: &str, run: &str, meta: Meta) {
        let publisher = &self.publisher;
        if publisher.meta.push(terminal, run, meta) {
            let _ = publisher.global.send(GlobalMsg::TerminalMeta {
                terminal: terminal.to_owned(),
                run: run.to_owned(),
            });
        }
    }

    /// Tells the global actor a run's state, which shows in its terminal's
    /// row if it is a terminal's current run. The [`crate::stop`] worker
    /// looks again at the run's stop, if it has one, as the run may have
    /// been attached or ended.
    fn publish_run(&self, status: &RunStatus) {
        self.wake_stop(crate::stop::Wake::Run((
            status.session_id.clone(),
            status.run_id.clone(),
        )));
        if status.kind != Some(ShimKind::Agent) {
            self.publish(GlobalMsg::RunState {
                session: status.session_id.clone(),
                run: status.run_id.clone(),
                state: status.state.clone(),
                detail: status.detail.clone(),
            });
        }
    }

    /// Records a `WriteAck`'s outcome for a pending row. If it can't be
    /// stored the row stays pending and awaited, for the next chasmd to
    /// reconcile, and the scheduler stays off.
    fn settle(&self, req_id: u128, status: outbox::Status) {
        let db = self.db();
        match outbox::resolve(&db, req_id, status) {
            Ok(_) => {
                if let Ok(session) = db.query_row(
                    "SELECT session_id FROM outbox WHERE req_id = ?1",
                    [req_id.to_be_bytes().as_slice()],
                    |r| r.get::<_, String>(0),
                ) {
                    self.engine.control_changed(&session);
                    // A prompt that didn't go out holds back no other.
                    self.engine.poke(&session);
                }
                let mut st = self.state();
                st.awaiting.remove(&req_id);
                st.retry.remove(&req_id);
            }
            Err(e) => self.error(format!("cannot record the outcome of {req_id:032x}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_writes() {
        use outbox::Status::*;
        let cases = [
            (Refusal::ChildExited, Some(Unsent)),
            (Refusal::BadRequest, Some(Failed)),
            (Refusal::Unavailable, None),
            (Refusal::NotController, None),
            (Refusal::Fenced, None),
        ];
        for (reason, outcome) in cases {
            assert_eq!(refused_write(reason), outcome, "{reason:?}");
        }
    }
}
