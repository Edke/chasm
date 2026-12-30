#![cfg(unix)]

//! Runs `chasm-shim --agent` over `fake-claude` and talks to it through its
//! socket as chasmd and the UI would.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chasm_core::channel::{CHANNEL_ENV, Channel, ChannelPaths};
use chasm_fake::claude;
use chasm_run::sample;
use chasm_run::session_dir::{
    self, CHILD, ChildInfo, EXIT, ExitInfo, IN_LOG, INTENT, IdxRecord, InRecord, Intent,
    KEEPS_SAVED, OUT_IDX, SHIM_LOG, SPOOL_BROKEN, SessionLock, SpoolBroken,
};
use chasm_shim_protocol::{
    Event, Features, PROTOCOL, Refusal, Request, Role, ShimKind, WriteState, encode_msg, read_msg,
    write_msg,
};

const TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_ID: &str = "01JF0TESTSESSION000000000A";
const RESULT: &[u8] = br#"{"type":"result""#;
const KIND: ShimKind = ShimKind::Agent;
/// The shim's test hook for holding its child before recording it.
const HOLD_ENV: &str = "CHASM_SHIM_TEST_HOLD_CHILD";
/// How long output may take after the child's end, on a disk that is full.
const DRAIN_GRACE: (&str, &str) = ("CHASM_TEST_DRAIN_GRACE_MS", "1500");

/// A shim running in a fresh session directory on its own channel.
struct Session {
    tmp: tempfile::TempDir,
    /// `FAKE_CLAUDE_DIR`, when the session owns it.
    _fake: Option<tempfile::TempDir>,
    channel: String,
    socket: PathBuf,
    shim: Child,
}

impl Session {
    fn start(argv: Vec<String>, env: BTreeMap<String, String>) -> Self {
        Self::start_with(argv, env, None)
    }

    /// Starts the shim with `setup` run in it before exec.
    fn start_with(
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        setup: Option<fn() -> std::io::Result<()>>,
    ) -> Self {
        let mut session = Self::launch(argv, env, setup, None);
        session.wait_for_socket();
        session
    }

    /// Starts the shim without waiting for it to serve. With `hold`, the
    /// shim writes its held child's pid there and waits for the file to be
    /// removed before recording the child.
    fn launch(
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        setup: Option<fn() -> std::io::Result<()>>,
        hold: Option<&Path>,
    ) -> Self {
        Self::launch_redacting(argv, env, setup, hold, Vec::new())
    }

    fn launch_redacting(
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        setup: Option<fn() -> std::io::Result<()>>,
        hold: Option<&Path>,
        redact: Vec<session_dir::Redaction>,
    ) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let channel = format!("test-shim-{}-{n}", std::process::id());
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("session");
        fs::create_dir(&dir).unwrap();
        let run_id = format!("{SESSION_ID}:{channel}");
        let intent = Intent {
            session_id: SESSION_ID.into(),
            run_id: run_id.clone(),
            kind: KIND,
            run_token: session_dir::new_run_token().unwrap(),
            channel: channel.clone(),
            argv,
            cwd: Some(tmp.path().to_owned()),
            env,
            size: None,
            sync_markers: vec![r#""type":"result""#.to_owned()],
            redact,
            scrollback: None,
            direnv_keys: Vec::new(),
        };
        session_dir::write_json_atomic(&dir, INTENT, &intent).unwrap();
        let paths = ChannelPaths::new(
            Channel::parse(&channel).unwrap(),
            &std::env::home_dir().unwrap(),
            // SAFETY: no preconditions.
            unsafe { libc::geteuid() },
        );
        let socket = paths.shim_socket_path(SESSION_ID, &run_id).unwrap();
        let mut command = chasm_fake::locate::channel_command(chasm_fake::locate::own_bin(
            "CHASM_TEST_SHIM_BIN",
            env!("CARGO_BIN_EXE_chasm-shim"),
        ));
        command
            .env(CHANNEL_ENV, &channel)
            .arg("--agent")
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(tmp.path().join("shim.stderr")).unwrap());
        if let Some(setup) = setup {
            // SAFETY: callers pass async-signal-safe setups.
            unsafe { command.pre_exec(setup) };
        }
        if let Some(hold) = hold {
            command.env(HOLD_ENV, hold);
        }
        let shim = command.spawn().unwrap();
        Self {
            tmp,
            _fake: None,
            channel,
            socket,
            shim,
        }
    }

    /// Runs fake-claude with scenario `name`.
    fn scenario(name: &str) -> Self {
        let fake = tempfile::tempdir().unwrap();
        claude::install(name, fake.path()).unwrap();
        let argv = vec![claude::fake_claude().to_str().unwrap().into()];
        let mut session = Self::fake(fake.path(), argv);
        session._fake = Some(fake);
        session
    }

    fn fake(fake_dir: &Path, argv: Vec<String>) -> Self {
        let env = BTreeMap::from([(
            "FAKE_CLAUDE_DIR".to_owned(),
            fake_dir.to_str().unwrap().to_owned(),
        )]);
        Self::start(argv, env)
    }

    fn wait_for_socket(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        while !serving(&self.socket, &self.hello(Role::Viewer, 0)) {
            if let Some(status) = self.shim.try_wait().unwrap() {
                panic!("shim exited with {status}: {}", self.stderr());
            }
            assert!(Instant::now() < deadline, "no socket: {}", self.stderr());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("session")
    }

    /// What the shim wrote before and after taking over its stderr.
    fn stderr(&self) -> String {
        let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
        read(self.tmp.path().join("shim.stderr")) + &read(self.dir().join(SHIM_LOG))
    }

    fn child(&self) -> ChildInfo {
        session_dir::read_json(&self.dir(), CHILD).unwrap().unwrap()
    }

    fn out(&self) -> Vec<u8> {
        fs::read(self.dir().join("out.bin")).unwrap()
    }

    fn hello(&self, role: Role, epoch: u64) -> Request {
        Request::Hello {
            protocol: PROTOCOL,
            channel: self.channel.clone(),
            epoch,
            role,
            frames: false,
            session_id: Some(SESSION_ID.into()),
            run_id: None,
            features: Features::EMPTY,
        }
    }

    /// Connects and returns the client with the shim's `HelloAck`.
    fn connect(&self, role: Role, epoch: u64) -> (Client, Event) {
        let mut client = Client::connect(&self.socket, &self.hello(role, epoch));
        let ack = client.next().expect("HelloAck");
        assert!(matches!(ack, Event::HelloAck { .. }), "{ack:?}");
        (client, ack)
    }

    /// Sends `hello` and returns every event until the shim closes.
    fn refused(&self, hello: Request) -> Vec<Event> {
        let mut client = Client::connect(&self.socket, &hello);
        std::iter::from_fn(|| client.next()).collect()
    }

    /// Like [`Self::wait_exit`], closing `client` once the exit is recorded.
    /// A client still connected that never attaches holds the shim open for
    /// its client grace.
    fn wait_exit_closing(&mut self, client: Client) -> ExitInfo {
        wait_until("exit.json", || {
            session_dir::read_json::<ExitInfo>(&self.dir(), EXIT).is_ok_and(|e| e.is_some())
        });
        drop(client);
        self.wait_exit()
    }

    /// Waits for the shim to exit and returns `exit.json`.
    fn wait_exit(&mut self) -> ExitInfo {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.shim.try_wait().unwrap() {
                assert!(status.success(), "shim: {status}: {}", self.stderr());
                return session_dir::read_json(&self.dir(), EXIT).unwrap().unwrap();
            }
            assert!(Instant::now() < deadline, "shim still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let err = fs::read(self.dir().join("err.bin")).unwrap_or_default();
            eprintln!("shim stderr:\n{}", self.stderr());
            eprintln!("child stderr:\n{}", String::from_utf8_lossy(&err));
        }
        let exited = self.dir().join(EXIT).exists();
        if let Ok(Some(child)) = session_dir::read_json::<ChildInfo>(&self.dir(), CHILD)
            && !exited
        {
            // SAFETY: no preconditions.
            unsafe { libc::kill(-child.pgid, libc::SIGKILL) };
        }
        let _ = self.shim.kill();
        let _ = self.shim.wait();
        chasm_fake::locate::remove_channel(&self.channel);
    }
}

struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Client {
    fn connect(socket: &Path, hello: &Request) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut client = Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        };
        client.send(hello);
        client
    }

    fn send(&mut self, request: &Request) {
        write_msg(&mut self.stream, request).unwrap();
    }

    fn write(&mut self, req_id: u128, line: &str) {
        self.send(&Request::Write {
            req_id,
            bytes: line.as_bytes().to_vec(),
        });
    }

    /// The next event, or `None` once the shim closes the connection.
    fn next(&mut self) -> Option<Event> {
        match read_msg(&mut self.reader) {
            Ok(event) => event,
            Err(chasm_shim_protocol::Error::Io(e))
                if e.kind() == std::io::ErrorKind::ConnectionReset =>
            {
                None
            }
            Err(e) => panic!("reading an event: {e}"),
        }
    }

    /// Collects `Data` from `from` until `done` holds for the bytes so far.
    /// Other events go to `events`.
    fn data_until(
        &mut self,
        from: u64,
        events: &mut Vec<Event>,
        done: impl Fn(&[u8]) -> bool,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        while !done(&bytes) {
            match self.next().expect("connection closed") {
                Event::Data {
                    offset,
                    bytes: chunk,
                } => {
                    assert_eq!(offset, from + bytes.len() as u64, "gap or overlap");
                    bytes.extend(chunk);
                }
                event => events.push(event),
            }
        }
        bytes
    }
}

/// Whether the shim at `socket` answers `hello`. A shim serves only once its
/// child has exec'd; `child.json` is written before that.
fn serving(socket: &Path, hello: &Request) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    write_msg(&mut stream, hello).is_ok()
        && matches!(
            read_msg(&mut BufReader::new(&stream)),
            Ok(Some(Event::HelloAck { .. }))
        )
}

/// The stdin lines scenario `name` expects, newline-terminated.
fn inputs(name: &str) -> Vec<String> {
    fs::read_to_string(claude::dir(name).join("script-0"))
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix(">>> "))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// Whether `bytes` holds a complete line starting with `prefix`.
fn has_line(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes
        .split_inclusive(|&b| b == b'\n')
        .any(|line| line.starts_with(prefix) && line.ends_with(b"\n"))
}

fn alive(pid: i32) -> bool {
    sample::proc(pid).is_some_and(|p| !p.zombie)
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn acks(events: &[Event], id: u128) -> Vec<WriteState> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::WriteAck { req_id, state } if *req_id == id => Some(*state),
            _ => None,
        })
        .collect()
}

#[test]
fn streams_output_by_offset_across_reattach() {
    let mut s = Session::scenario("streaming");
    let (mut c, ack) = s.connect(Role::Controller, 1);
    let Event::HelloAck {
        child_pid,
        session_id,
        out_end,
        ..
    } = ack
    else {
        unreachable!()
    };
    assert_eq!(child_pid, s.child().pid);
    assert_eq!(session_id.as_deref(), Some(SESSION_ID));
    assert_eq!(out_end, 0);
    c.send(&Request::Attach { from_offset: 0 });
    for (i, line) in inputs("streaming").iter().enumerate() {
        c.write(i as u128 + 1, line);
    }
    let mut events = Vec::new();
    let out = c.data_until(0, &mut events, |b| has_line(b, RESULT));
    assert_eq!(out, s.out(), "Data matches out.bin");
    assert!(out.ends_with(b"\n"));

    // One index record per line, in order.
    let idx = session_dir::scan_log::<IdxRecord>(&s.dir().join(OUT_IDX)).unwrap();
    assert!(!idx.torn());
    let ends: Vec<u64> = out
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .map(|(i, _)| i as u64 + 1)
        .collect();
    assert_eq!(
        idx.records.iter().map(|r| r.out_offset).collect::<Vec<_>>(),
        ends
    );
    assert!(idx.records.windows(2).all(|w| w[0].obs_seq < w[1].obs_seq));

    // Detach, then reattach from inside a multibyte character.
    drop(c);
    let k = out.windows(2).position(|w| w == "é".as_bytes()).unwrap() as u64 + 1;
    let (mut v, ack) = s.connect(Role::Viewer, 0);
    assert!(matches!(ack, Event::HelloAck { out_end, .. } if out_end == out.len() as u64));
    v.send(&Request::Attach { from_offset: k });
    let rest = v.data_until(k, &mut events, |b| b.len() == out.len() - k as usize);
    assert_eq!(rest, out[k as usize..]);

    // The same epoch may come back once its connection is gone.
    let (mut c, _) = s.connect(Role::Controller, 1);
    c.send(&Request::Signal { sig: libc::SIGTERM });
    let exited = std::iter::from_fn(|| v.next())
        .find(|e| matches!(e, Event::Exited { .. }))
        .unwrap();
    let final_offset = out.len() as u64;
    assert_eq!(
        exited,
        Event::Exited {
            status: None,
            signal: Some(libc::SIGTERM),
            final_offset
        }
    );
    let exit = s.wait_exit_closing(c);
    assert_eq!(
        (exit.signal, exit.final_offset),
        (Some(libc::SIGTERM), final_offset)
    );
}

#[test]
fn a_connection_is_sent_exited_only_after_it_attaches_and_reads_the_tail() {
    let mut s = Session::scenario("streaming");
    let (mut c, _) = s.connect(Role::Controller, 1);
    // Connected, but attaching only after the child has exited.
    let (mut late, _) = s.connect(Role::Viewer, 0);
    c.send(&Request::Attach { from_offset: 0 });
    for (i, line) in inputs("streaming").iter().enumerate() {
        c.write(i as u128 + 1, line);
    }
    let mut events = Vec::new();
    let out = c.data_until(0, &mut events, |b| has_line(b, RESULT));
    c.send(&Request::Signal { sig: libc::SIGTERM });
    assert!(
        std::iter::from_fn(|| c.next()).any(|e| matches!(e, Event::Exited { .. })),
        "the attached connection sees Exited"
    );

    // Nothing, `Exited` included, reached the connection that had not
    // attached; once it does, every byte comes first.
    late.send(&Request::Attach { from_offset: 0 });
    let mut events = Vec::new();
    let bytes = late.data_until(0, &mut events, |b| b.len() == out.len());
    assert_eq!(bytes, out);
    assert!(
        events.iter().all(|e| !matches!(e, Event::Exited { .. })),
        "{events:?}"
    );
    assert!(matches!(
        late.next(),
        Some(Event::Exited { final_offset, .. }) if final_offset == out.len() as u64
    ));
    s.wait_exit();
}

#[test]
fn duplicate_writes_reach_the_child_once() {
    let mut s = Session::scenario("approval-pending");
    let inputs = inputs("approval-pending");
    let (mut c, _) = s.connect(Role::Controller, 1);
    c.send(&Request::Attach { from_offset: 0 });
    c.write(1, &inputs[0]);
    c.write(1, &inputs[0]);
    c.write(2, &inputs[1]);
    let mut events = Vec::new();
    let pending = br#"{"type":"control_request","request_id":"perm-1""#;
    let out = c.data_until(0, &mut events, |b| has_line(b, pending));
    c.write(3, &inputs[2]);
    c.write(3, &inputs[2]);
    c.write(2, &inputs[1]);
    let rest = c.data_until(out.len() as u64, &mut events, |b| has_line(b, RESULT));
    // fake-claude exits 99 if a line arrives where it waits for stdin to
    // close, so a duplicate would end it.
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(s.child().pid), "a duplicate reached the child");
    assert_eq!(fs::read(s.dir().join("err.bin")).unwrap(), b"");
    assert_eq!([out, rest].concat(), s.out());

    // Collect the acks still in flight: Accepted and Written for each
    // request, plus one ack per duplicate.
    while [1, 2, 3].iter().any(|&id| {
        let acks = acks(&events, id);
        acks.len() < 3 || !acks.contains(&WriteState::Written)
    }) {
        events.push(c.next().unwrap());
    }
    for id in [1, 2, 3] {
        let acks = acks(&events, id);
        // A duplicate is answered with the state at that moment, which may
        // come before the original's Written.
        assert_eq!(acks[0], WriteState::Accepted, "req {id}");
        assert!(acks.contains(&WriteState::Written), "req {id}: {acks:?}");
        assert!(acks.len() >= 3, "req {id}: the duplicate got no ack");
    }
    assert!(
        !events.iter().any(|e| matches!(e, Event::Refused { .. })),
        "{events:?}"
    );

    let log = session_dir::scan_log::<InRecord>(&s.dir().join(IN_LOG)).unwrap();
    assert_eq!(log.records.len(), 6, "{:?}", log.records);
    for (id, line) in [1, 2, 3].into_iter().zip(&inputs) {
        let states: Vec<_> = log.records.iter().filter(|r| r.req_id() == id).collect();
        assert!(
            matches!(states[..], [
                InRecord::Accepted { payload, epoch: 1, .. },
                InRecord::Written { .. },
            ] if payload == line.as_bytes()),
            "req {id}: {states:?}"
        );
    }

    c.send(&Request::Signal { sig: libc::SIGTERM });
    s.wait_exit();

    // A torn final record in either log is detected, then cut off by the
    // lock holder.
    let lock = SessionLock::try_acquire(&s.dir()).unwrap().unwrap();
    let tear = |name: &str| {
        let path = s.dir().join(name);
        let intact = fs::read(&path).unwrap();
        let next = encode_msg(&IdxRecord {
            out_offset: 1,
            wall_ms: 2,
            mono_ns: 3,
            obs_seq: 4,
        })
        .unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&next[..next.len() / 2]).unwrap();
        (path, intact)
    };
    let (path, intact) = tear(IN_LOG);
    assert!(session_dir::scan_log::<InRecord>(&path).unwrap().torn());
    let recovered = session_dir::recover_log::<InRecord>(&path, &lock).unwrap();
    assert!(recovered.torn());
    assert_eq!(recovered.records, log.records);
    assert_eq!(fs::read(&path).unwrap(), intact);
    let (path, intact) = tear(OUT_IDX);
    assert!(
        session_dir::recover_log::<IdxRecord>(&path, &lock)
            .unwrap()
            .torn()
    );
    assert_eq!(fs::read(&path).unwrap(), intact);
}

#[test]
fn higher_epoch_fences_and_others_are_refused_with_a_reason() {
    let s = Session::scenario("approval-pending");
    let (mut a, _) = s.connect(Role::Controller, 2);
    let (mut b, _) = s.connect(Role::Controller, 3);
    assert!(matches!(
        a.next(),
        Some(Event::Refused {
            reason: Refusal::Fenced,
            ..
        })
    ));
    assert_eq!(a.next(), None, "the fenced controller is closed");

    let reason = |events: Vec<Event>| match events.as_slice() {
        [Event::Refused { reason, .. }] => *reason,
        other => panic!("{other:?}"),
    };
    for epoch in [1, 2] {
        let events = s.refused(s.hello(Role::Controller, epoch));
        assert_eq!(reason(events), Refusal::StaleEpoch, "epoch {epoch}");
    }
    let Request::Hello { epoch, role, .. } = s.hello(Role::Controller, 4) else {
        unreachable!()
    };
    let other_channel = Request::Hello {
        protocol: PROTOCOL,
        channel: "test-other".into(),
        epoch,
        role,
        frames: false,
        session_id: None,
        run_id: None,
        features: Features::EMPTY,
    };
    assert_eq!(reason(s.refused(other_channel)), Refusal::WrongChannel);
    let other_session = Request::Hello {
        protocol: PROTOCOL,
        channel: s.channel.clone(),
        epoch,
        role,
        frames: false,
        session_id: Some("another".into()),
        run_id: None,
        features: Features::EMPTY,
    };
    assert_eq!(reason(s.refused(other_session)), Refusal::WrongSession);
    // Another run of the same session is refused before it can fence the
    // controller at epoch 3.
    let other_run = Request::Hello {
        protocol: PROTOCOL,
        channel: s.channel.clone(),
        epoch,
        role,
        frames: false,
        session_id: Some(SESSION_ID.into()),
        run_id: Some("another-run".into()),
        features: Features::EMPTY,
    };
    assert_eq!(reason(s.refused(other_run)), Refusal::WrongSession);
    // A protocol the shim doesn't speak, older or newer.
    for protocol in [0, PROTOCOL + 1] {
        let other_protocol = Request::Hello {
            protocol,
            channel: s.channel.clone(),
            epoch,
            role,
            frames: false,
            session_id: Some(SESSION_ID.into()),
            run_id: None,
            features: Features::EMPTY,
        };
        let refused = reason(s.refused(other_protocol));
        assert_eq!(refused, Refusal::UnsupportedProtocol, "protocol {protocol}");
    }

    // Viewers can't write; the connection stays open.
    let (mut v, _) = s.connect(Role::Viewer, 0);
    v.write(9, "{}\n");
    assert!(matches!(
        v.next(),
        Some(Event::Refused {
            reason: Refusal::NotController,
            req_id: Some(9),
            ..
        })
    ));
    v.send(&Request::Attach { from_offset: 0 });

    // The controller at epoch 3 is still in charge.
    b.write(1, &inputs("approval-pending")[0]);
    let mut events = Vec::new();
    while acks(&events, 1) != [WriteState::Accepted, WriteState::Written] {
        events.push(b.next().unwrap());
    }
    let log = session_dir::scan_log::<InRecord>(&s.dir().join(IN_LOG)).unwrap();
    assert!(log.records.iter().all(|r| r.req_id() == 1));
    assert!(matches!(
        log.records[0],
        InRecord::Accepted { epoch: 3, .. }
    ));
}

#[test]
fn leftover_descendants_are_terminated_after_the_child_exits() {
    let fake = tempfile::tempdir().unwrap();
    fs::write(fake.path().join("script-0"), "### hang\n").unwrap();
    let pids = tempfile::tempdir().unwrap();
    // A fake-claude in its own process group, as Claude's Bash tool starts
    // commands, and a sleep in the child's group. perl makes the group:
    // `set -m` needs a terminal in dash.
    let script = r#"/usr/bin/perl -e 'setpgrp(0, 0) or die; exec @ARGV or die' "$0" &
echo $! > "$1/leftover"
/bin/sleep 600 & echo $! > "$1/groupmate"
exec /bin/sleep 600"#;
    let mut s = Session::fake(
        fake.path(),
        vec![
            "/bin/sh".into(),
            "-c".into(),
            script.into(),
            claude::fake_claude().to_str().unwrap().into(),
            pids.path().to_str().unwrap().into(),
        ],
    );
    let read_pid = |name: &str| -> i32 {
        let path = pids.path().join(name);
        wait_until(name, || {
            fs::read_to_string(&path).is_ok_and(|s| s.ends_with('\n'))
        });
        fs::read_to_string(&path).unwrap().trim().parse().unwrap()
    };
    let (leftover, groupmate) = (read_pid("leftover"), read_pid("groupmate"));
    let child = s.child();
    wait_until("the leftover's own group", || {
        sample::proc(leftover).is_some_and(|p| p.pgid == leftover)
    });
    assert_eq!(sample::proc(groupmate).unwrap().pgid, child.pgid);

    let (mut c, _) = s.connect(Role::Controller, 1);
    c.send(&Request::Signal { sig: libc::SIGTERM });
    let exit = s.wait_exit_closing(c);
    assert_eq!(exit.signal, Some(libc::SIGTERM));
    wait_until("leftovers to end", || !alive(leftover) && !alive(groupmate));
    assert!(s.stderr().contains("leftover"), "{}", s.stderr());
}

/// A descendant the child put in a session of its own with an empty
/// environment, as agy starts its tool commands, carries neither the
/// shim's session nor the run token, and outlives the child; a stop ends
/// it too.
#[test]
fn a_stop_ends_descendants_in_sessions_of_their_own() {
    let fake = tempfile::tempdir().unwrap();
    let pids = tempfile::tempdir().unwrap();
    let script = r#"/usr/bin/env -i /usr/bin/perl -MPOSIX -e 'POSIX::setsid() or die; exec "/bin/sleep", "600"' &
echo $! > "$0/stray"
exec /bin/sleep 600"#;
    let mut s = Session::fake(
        fake.path(),
        vec![
            "/bin/sh".into(),
            "-c".into(),
            script.into(),
            pids.path().to_str().unwrap().into(),
        ],
    );
    let path = pids.path().join("stray");
    wait_until("the stray", || {
        fs::read_to_string(&path).is_ok_and(|s| s.ends_with('\n'))
    });
    let stray: i32 = fs::read_to_string(&path).unwrap().trim().parse().unwrap();
    // SAFETY: no preconditions.
    wait_until("the stray's own session", || unsafe {
        libc::getsid(stray) == stray
    });

    let (mut c, _) = s.connect(Role::Controller, 1);
    c.send(&Request::Signal { sig: libc::SIGTERM });
    let exit = s.wait_exit_closing(c);
    assert_eq!(exit.signal, Some(libc::SIGTERM));
    wait_until("the stray to end", || !alive(stray));
}

// Once out.bin stops taking stdout, writes are refused, since the sender
// couldn't see their effect, and the gap is recorded durably.
#[test]
fn broken_spool_refuses_writes_and_records_the_gap() {
    const LIMIT: u64 = 64 << 10;
    // Writes past the limit fail with EFBIG instead of raising SIGXFSZ.
    fn limit_file_size() -> std::io::Result<()> {
        let limit = libc::rlimit {
            rlim_cur: LIMIT,
            rlim_max: LIMIT,
        };
        // SAFETY: signal and setrlimit are async-signal-safe.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
    let fake = tempfile::tempdir().unwrap();
    fs::write(fake.path().join("script-0"), "### big 200000\n### hang\n").unwrap();
    let env = BTreeMap::from([(
        "FAKE_CLAUDE_DIR".to_owned(),
        fake.path().to_str().unwrap().to_owned(),
    )]);
    let argv = vec![claude::fake_claude().to_str().unwrap().into()];
    let mut s = Session::start_with(argv, env, Some(limit_file_size));
    let deadline = Instant::now() + TIMEOUT;
    let broken = loop {
        if let Some(broken) = session_dir::read_json::<SpoolBroken>(&s.dir(), SPOOL_BROKEN).unwrap()
        {
            break broken;
        }
        assert!(
            Instant::now() < deadline,
            "no {SPOOL_BROKEN}: out {} bytes, files {:?}: {}",
            s.out().len(),
            fs::read_dir(s.dir())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<Vec<_>>(),
            s.stderr()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(broken.out_offset <= LIMIT, "{broken:?}");
    assert_eq!(s.out().len() as u64, broken.out_offset);

    let (mut c, _) = s.connect(Role::Controller, 1);
    c.write(1, "{}\n");
    assert!(
        matches!(
            c.next(),
            Some(Event::Refused {
                reason: Refusal::Unavailable,
                req_id: Some(1),
                ..
            })
        ),
        "the write is refused"
    );
    let log = session_dir::scan_log::<InRecord>(&s.dir().join(IN_LOG)).unwrap();
    assert!(log.records.is_empty(), "{:?}", log.records);

    // SAFETY: no preconditions.
    unsafe { libc::kill(s.child().pid, libc::SIGKILL) };
    let exit = s.wait_exit_closing(c);
    assert_eq!(exit.spool_broken_at, Some(broken.out_offset));
}

/// A disk that is full while its file is there, for a shim started after it
/// was made (see `CHASM_SHIM_TEST_FULL` in the shim).
struct FullDisk {
    tmp: tempfile::TempDir,
}

impl FullDisk {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: each test is a process of its own, and has no other thread
        // yet.
        unsafe {
            std::env::set_var("CHASM_SHIM_TEST_FULL", tmp.path().join("full"));
            std::env::set_var(DRAIN_GRACE.0, DRAIN_GRACE.1);
        }
        Self { tmp }
    }

    /// Fills it, for writes, for the index or for syncs.
    fn fill(&self, what: &str) {
        fs::write(self.tmp.path().join("full.new"), what).unwrap();
        fs::rename(
            self.tmp.path().join("full.new"),
            self.tmp.path().join("full"),
        )
        .unwrap();
    }

    fn free(&self) {
        fs::remove_file(self.tmp.path().join("full")).unwrap();
    }

    /// A child that prints `lines` lines, waits for [`Self::go_on`], prints
    /// as many more and exits with 3.
    fn session(&self, lines: usize) -> Session {
        let script = r#"i=0
while [ $i -lt $1 ]; do echo "line $i"; i=$((i+1)); done
while [ -d "${0%/*}" ] && [ ! -e "$0" ]; do sleep 0.02; done
while [ $i -lt $(($1 * 2)) ]; do echo "line $i"; i=$((i+1)); done
exit 3"#;
        let go = self.tmp.path().join("go").to_str().unwrap().to_owned();
        let argv = ["/bin/sh", "-c", script, &go, &lines.to_string()];
        Session::start(argv.map(String::from).to_vec(), BTreeMap::new())
    }

    fn go_on(&self) {
        fs::write(self.tmp.path().join("go"), "").unwrap();
    }
}

fn numbered(lines: usize) -> Vec<u8> {
    (0..lines)
        .flat_map(|i| format!("line {i}\n").into_bytes())
        .collect()
}

/// The run ended as its child did, with all of its output and an index of it.
fn ended_whole(s: &mut Session, lines: usize) {
    let exit = s.wait_exit();
    assert_eq!((exit.status, exit.spool_broken_at), (Some(3), None));
    assert!(s.out() == numbered(lines), "{} bytes", s.out().len());
    let index = session_dir::scan_log::<IdxRecord>(&s.dir().join(OUT_IDX)).unwrap();
    assert!(!index.torn());
    let seqs: Vec<u64> = index.records.iter().map(|r| r.obs_seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]) && seqs.len() == lines);
    assert_eq!(index.records.last().unwrap().out_offset, exit.final_offset);
    assert!(!s.dir().join(SPOOL_BROKEN).exists());
    assert!(!s.dir().join(KEEPS_SAVED).exists());
}

/// A disk whose file system finds out that it is full only as it writes back,
/// and forgets what it had taken: that is written again.
#[test]
fn output_lost_by_a_failed_sync_is_written_again() {
    let disk = FullDisk::new();
    disk.fill("sync");
    let mut s = disk.session(500);
    wait_until("output to be held", || session_dir::output_held(&s.dir()));
    let (mut c, _) = s.connect(Role::Controller, 1);
    c.write(1, "{}\n");
    let refused = c.next();
    assert!(
        matches!(
            refused,
            Some(Event::Refused {
                reason: Refusal::Unavailable,
                req_id: Some(1),
                ..
            })
        ),
        "{refused:?}"
    );
    assert!(!s.dir().join(SPOOL_BROKEN).exists(), "to be tried again");
    // Not read from the file, which lost it.
    c.send(&Request::Attach { from_offset: 0 });
    let mut data = Vec::new();
    while data.is_empty() {
        if let Some(Event::Data { bytes, .. }) = c.next() {
            data = bytes;
        }
    }
    assert!(numbered(500).starts_with(&data), "{data:?}");
    disk.go_on();
    std::thread::sleep(Duration::from_millis(700));
    disk.free();
    wait_until("room", || !session_dir::output_held(&s.dir()));
    drop(c);
    ended_whole(&mut s, 1000);
}

/// A child that ends while the disk is full leaves its shim waiting for as
/// long as it takes, and the shim serves clients meanwhile.
#[test]
fn a_shim_waits_for_room_after_its_child_ended() {
    let disk = FullDisk::new();
    // The second half fits in a pipe of a single page, so the child ends.
    const LINES: usize = 300;
    let mut s = disk.session(LINES);
    wait_until("the first half", || s.out().len() == numbered(LINES).len());
    disk.fill("write");
    disk.go_on();
    wait_until("output to be held", || session_dir::output_held(&s.dir()));
    let child = s.child().pid;
    wait_until("the child to end", || !alive(child));
    // Past the time that output may take after the child's end.
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(500));
        assert!(s.shim.try_wait().unwrap().is_none(), "{}", s.stderr());
    }
    assert!(!s.dir().join(EXIT).exists() && !s.dir().join(SPOOL_BROKEN).exists());
    let (mut c, _) = s.connect(Role::Controller, 1);
    c.send(&Request::Attach { from_offset: 0 });
    disk.free();
    let mut events = Vec::new();
    let whole = numbered(2 * LINES);
    let got = c.data_until(0, &mut events, |got| got.len() >= whole.len());
    assert!(got == whole);
    let exited = c.next();
    assert!(
        matches!(
            exited,
            Some(Event::Exited {
                status: Some(3),
                ..
            })
        ),
        "{exited:?}"
    );
    drop(c);
    ended_whole(&mut s, 2 * LINES);
}

/// A shim killed while it waits leaves word that output is missing.
#[test]
fn a_shim_killed_with_output_held_leaves_word() {
    let disk = FullDisk::new();
    let mut s = disk.session(100);
    disk.fill("write");
    disk.go_on();
    wait_until("output to be held", || session_dir::output_held(&s.dir()));
    let child = s.child().pid;
    wait_until("the child to end", || !alive(child));
    s.shim.kill().unwrap();
    s.shim.wait().unwrap();
    assert!(session_dir::output_held(&s.dir()));
    assert!(!s.dir().join(EXIT).exists());
    assert!(numbered(200).starts_with(&s.out()));
}

/// Files the shim writes may grow to this many bytes and no more.
const OUTCOME_LIMIT: u64 = 16 << 10;

// A write whose outcome can't be logged stays `Accepted`, also to a
// duplicate, and in.log keeps only whole records.
#[test]
fn a_write_whose_outcome_cant_be_logged_stays_accepted() {
    fn limit_file_size() -> std::io::Result<()> {
        let limit = libc::rlimit {
            rlim_cur: OUTCOME_LIMIT,
            rlim_max: OUTCOME_LIMIT,
        };
        // SAFETY: signal and setrlimit are async-signal-safe.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
    // The longest payload whose `Accepted` record fits under the limit,
    // which leaves no room for its outcome's.
    let accepted = |len: usize| {
        encode_msg(&InRecord::Accepted {
            req_id: 1,
            epoch: 1,
            out_offset: 0,
            obs_seq: 1,
            wall_ms: 1 << 40,
            payload: vec![b'x'; len],
        })
        .unwrap()
        .len() as u64
    };
    let len = (0..OUTCOME_LIMIT as usize)
        .rev()
        .find(|&len| accepted(len) <= OUTCOME_LIMIT)
        .unwrap();
    let argv = ["/bin/sh", "-c", "cat >/dev/null"]
        .map(String::from)
        .to_vec();
    let mut s = Session::start_with(argv, BTreeMap::new(), Some(limit_file_size));
    let (mut c, _) = s.connect(Role::Controller, 1);
    let payload = format!("{}\n", "x".repeat(len - 1));
    c.write(1, &payload);
    assert!(matches!(
        c.next(),
        Some(Event::WriteAck {
            req_id: 1,
            state: WriteState::Accepted
        })
    ));
    // Logged once, then tried again by the flusher.
    wait_until("the outcome to fail twice", || {
        s.stderr().matches("cannot log write").count() >= 2
    });
    c.write(1, &payload);
    let ack = c.next();
    assert!(
        matches!(
            ack,
            Some(Event::WriteAck {
                req_id: 1,
                state: WriteState::Accepted
            })
        ),
        "{ack:?}"
    );
    let log = session_dir::scan_log::<InRecord>(&s.dir().join(IN_LOG)).unwrap();
    assert!(!log.torn());
    assert!(
        matches!(log.records[..], [InRecord::Accepted { req_id: 1, .. }]),
        "{:?}",
        log.records
    );
    // SAFETY: no preconditions.
    unsafe { libc::kill(s.child().pid, libc::SIGKILL) };
    s.wait_exit_closing(c);
}

// Writes to an agent that stops reading its stdin queue up only to a
// budget; past it they are refused for the sender to try again.
#[test]
fn writes_to_an_agent_that_doesnt_read_are_bounded() {
    let fake = tempfile::tempdir().unwrap();
    fs::write(fake.path().join("script-0"), "### hang\n").unwrap();
    let env = BTreeMap::from([(
        "FAKE_CLAUDE_DIR".to_owned(),
        fake.path().to_str().unwrap().to_owned(),
    )]);
    let argv = vec![claude::fake_claude().to_str().unwrap().into()];
    let mut s = Session::start_with(argv, env, None);
    let (mut c, _) = s.connect(Role::Controller, 1);
    let line = format!("{}\n", "x".repeat(3 << 20));
    let mut refused = None;
    for req_id in 1..=10 {
        c.write(req_id, &line);
        match c.next() {
            Some(Event::WriteAck {
                state: WriteState::Accepted,
                ..
            }) => {}
            Some(Event::Refused {
                reason: Refusal::Unavailable,
                req_id: Some(id),
                ..
            }) => {
                refused = Some(id);
                break;
            }
            other => panic!("write {req_id}: {other:?}"),
        }
    }
    // 3 MiB each against an 8 MiB budget: the third waits.
    assert_eq!(refused, Some(3));
    let log = session_dir::scan_log::<InRecord>(&s.dir().join(IN_LOG)).unwrap();
    assert_eq!(log.records.len(), 2, "the refused write isn't logged");

    // SAFETY: no preconditions.
    unsafe { libc::kill(s.child().pid, libc::SIGKILL) };
    s.wait_exit_closing(c);
}

// A signal mask the shim inherits doesn't reach the child: blocked SIGTERM
// would keep it from ever being stopped.
#[test]
fn child_starts_with_an_empty_signal_mask() {
    fn block_sigterm() -> std::io::Result<()> {
        // SAFETY: sigemptyset, sigaddset and sigprocmask are
        // async-signal-safe and `set` is initialized before use.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
        Ok(())
    }
    let fake = tempfile::tempdir().unwrap();
    fs::write(fake.path().join("script-0"), "### hang\n").unwrap();
    let env = BTreeMap::from([(
        "FAKE_CLAUDE_DIR".to_owned(),
        fake.path().to_str().unwrap().to_owned(),
    )]);
    let argv = vec![claude::fake_claude().to_str().unwrap().into()];
    let mut s = Session::start_with(argv, env, Some(block_sigterm));
    // SAFETY: no preconditions.
    unsafe { libc::kill(s.child().pid, libc::SIGTERM) };
    let exit = s.wait_exit();
    assert_eq!(exit.signal, Some(libc::SIGTERM));
}

#[cfg(debug_assertions)]
/// A shell child that creates `marker`, started with the shim holding it
/// before `child.json`. Returns the session and the held child's pid.
fn held_marker_child(marker: &Path, hold: &Path) -> (Session, i32) {
    let argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        r#"touch "$0""#.into(),
        marker.to_str().unwrap().into(),
    ];
    let s = Session::launch(argv, BTreeMap::new(), None, Some(hold));
    wait_until("the held child", || hold.exists());
    let pid = fs::read_to_string(hold).unwrap().parse().unwrap();
    assert!(alive(pid), "the child is forked and waiting");
    assert!(!s.dir().join(CHILD).exists());
    (s, pid)
}

// A shim that dies after spawning its child but before child.json names it
// leaves nothing running that recovery can't find: the child never execs.
// The hold hook exists only with debug assertions.
#[cfg(debug_assertions)]
#[test]
fn child_never_runs_if_the_shim_dies_before_recording_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (marker, hold) = (tmp.path().join("ran"), tmp.path().join("held"));
    let (mut s, pid) = held_marker_child(&marker, &hold);
    s.shim.kill().unwrap();
    s.shim.wait().unwrap();
    wait_until("the held child to end", || !alive(pid));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!marker.exists(), "the child's program ran");
    assert!(!s.dir().join(CHILD).exists());
}

// A program that can't be executed fails the spawn and leaves no
// child.json, so recovery reads the run as never started.
#[test]
fn exec_failure_leaves_no_child_record() {
    let argv = vec!["/nonexistent/chasm-test-program".into()];
    let mut s = Session::launch(argv, BTreeMap::new(), None, None);
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = s.shim.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "shim still running");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    assert!(!s.dir().join(CHILD).exists());
    assert!(s.stderr().contains("cannot start"), "{}", s.stderr());
}

/// The resident memory of process `pid`, in bytes.
fn resident(pid: i32) -> u64 {
    sample::resident(pid).unwrap_or_else(|| panic!("resident size of {pid}"))
}

// A controller that stops reading doesn't hold up the child's output. Once
// it also keeps sending, it is cut off as its replies back up, and a new
// connection picks the output up by offset.
#[test]
fn stalled_controller_is_dropped_and_the_spool_stays_complete() {
    const SIZE: usize = 8 << 20;
    const FLOOD: usize = 1_000_000;
    let tmp = tempfile::tempdir().unwrap();
    let go = tmp.path().join("go");
    let script = format!(
        r#"while [ -d "${{0%/*}}" ] && [ ! -e "$0" ]; do sleep 0.02; done
head -c {SIZE} /dev/zero | tr '\0' x; echo; read line; echo "got $line""#
    );
    let argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        script,
        go.to_str().unwrap().into(),
    ];
    let mut s = Session::start(argv, BTreeMap::new());
    let shim_pid = s.shim.id() as i32;
    let (mut stalled, _) = s.connect(Role::Controller, 1);
    stalled.send(&Request::Attach { from_offset: 0 });
    File::create(&go).unwrap();
    wait_until("the whole output", || s.out().len() == SIZE + 1);
    assert!(!s.stderr().contains("fell behind"), "{}", s.stderr());

    // Each request queues a refusal the stalled client never reads.
    let mut flood = stalled.stream.try_clone().unwrap();
    flood.set_write_timeout(Some(TIMEOUT)).unwrap();
    let flooder = std::thread::spawn(move || {
        let request = Request::Attach {
            from_offset: u64::MAX,
        };
        (0..FLOOD)
            .take_while(|_| write_msg(&mut flood, &request).is_ok())
            .count()
    });
    wait_until("the stalled controller to be cut off", || {
        s.stderr().contains("fell behind")
    });
    let sent = flooder.join().unwrap();
    assert!(sent < FLOOD, "the shim kept reading a cut-off connection");
    let rss = resident(shim_pid);
    assert!(rss < 64 << 20, "shim resident size {rss}");
    let out = s.out();
    assert_eq!(out.len(), SIZE + 1);
    assert!(out[..SIZE].iter().all(|&b| b == b'x'));
    // The stalled connection ends without a backlog of replies. The cut may
    // fall mid-frame.
    let replies = std::iter::from_fn(|| read_msg::<Event>(&mut stalled.reader).ok().flatten())
        .filter(|e| matches!(e, Event::Refused { .. }))
        .count();
    assert!(
        replies < sent,
        "{replies} of {sent} refusals were delivered"
    );

    let (mut c, _) = s.connect(Role::Controller, 1);
    let from = (SIZE / 2) as u64;
    c.send(&Request::Attach { from_offset: from });
    let mut events = Vec::new();
    let bytes = c.data_until(from, &mut events, |b| b.len() == SIZE + 1 - from as usize);
    assert_eq!(bytes, out[from as usize..]);
    c.write(1, "hi\n");
    let more = c.data_until((SIZE + 1) as u64, &mut events, |b| has_line(b, b"got hi"));
    assert_eq!(more, b"got hi\n");
    assert_eq!(s.wait_exit().status, Some(0));
}

#[test]
fn private_replies_are_only_for_the_requesting_controller() {
    use chasm_shim_protocol::PrivateLine;
    let argv = ["/bin/sh","-c", r#"read -r first
printf '{"method":"received"}\n'
read -r second
head -c 4200000 /dev/zero | tr '\000' x
printf '\n'
printf '{"id":"chasm-private-1","result":"old-secret"}\n{"id":"chasm-private-2","result":"new-secret"}\n'
read -r end"#].map(String::from).to_vec();
    let s = Session::start(argv, BTreeMap::new());
    let connect = |role, epoch| {
        let mut hello = s.hello(role, epoch);
        let Request::Hello { features, .. } = &mut hello else {
            unreachable!()
        };
        *features = Features::PRIVATE_RPC;
        let mut client = Client::connect(&s.socket, &hello);
        let Some(Event::HelloAck { features, .. }) = client.next() else {
            panic!("missing ack")
        };
        assert_eq!(
            features.contains(Features::PRIVATE_RPC),
            role == Role::Controller
        );
        client
    };
    let private = |n| {
        Request::Private(PrivateLine(
            format!("{{\"id\":\"chasm-private-{n}\",\"params\":\"input-secret\"}}\n").into_bytes(),
        ))
    };
    let mut viewer = connect(Role::Viewer, 0);
    viewer.send(&private(1));
    assert!(matches!(
        viewer.next(),
        Some(Event::Refused {
            reason: Refusal::Unsupported,
            ..
        })
    ));
    let mut first = connect(Role::Controller, 1);
    first.send(&private(1));
    wait_until("first request", || {
        has_line(&s.out(), b"{\"method\":\"received\"")
    });
    let mut second = connect(Role::Controller, 2);
    second.send(&private(2));
    let Some(Event::Private(line)) = second.next() else {
        panic!("missing private reply")
    };
    assert!(String::from_utf8_lossy(&line.0).contains("new-secret"));
    assert!(!String::from_utf8_lossy(&s.out()).contains("secret"));
    assert!(
        !String::from_utf8_lossy(&fs::read(s.dir().join("in.log")).unwrap()).contains("secret")
    );
}

fn interaction_pipe(script: &str) -> (Session, Client) {
    let rule = session_dir::Redaction {
        when: "/result/config".into(),
        keep: vec![],
    };
    let mut s = Session::launch_redacting(
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        BTreeMap::new(),
        None,
        None,
        vec![rule],
    );
    s.wait_for_socket();
    let mut hello = s.hello(Role::Controller, 1);
    let Request::Hello { features, .. } = &mut hello else {
        unreachable!()
    };
    *features = Features::ALL;
    let mut client = Client::connect(&s.socket, &hello);
    client.next().unwrap();
    (s, client)
}

#[test]
fn interaction_queued_grant_can_be_revoked_without_retiring_the_request() {
    use serde_json::{Value, json};
    let (mut s, mut client) = interaction_pipe(
        r#"printf '{"id":7,"method":"item/permissions/requestApproval"}\n'
while [ -d "$PWD" ] && [ ! -f drain ]; do sleep 0.02; done
read -r block
read -r reply
printf '%s\n' "$reply" > received"#,
    );
    wait_until("open", || !s.out().is_empty());
    let open: Value = serde_json::from_slice(&s.out()).unwrap();
    client.write(1, &format!("{}\n", "x".repeat(512 * 1024)));
    let grant = json!({"id":"chasm-private-blocked","chasm_interaction":open["chasm_interaction"],"reply":{"id":7,"result":{"permissions":{"network":{"enabled":true}},"scope":"session"}},"outcome":"accept","expires_us":u64::MAX});
    let revoke = json!({"id":"chasm-private-blocked","chasm_interaction":open["chasm_interaction"],"revoke":true});
    for frame in [grant, revoke] {
        client.send(&Request::Private(chasm_shim_protocol::PrivateLine(
            frame.to_string().into_bytes(),
        )));
    }
    client.write(2, "sentinel\n");
    while !matches!(client.next().unwrap(), Event::WriteAck { req_id: 2, .. }) {}
    fs::write(s.tmp.path().join("drain"), "").unwrap();
    s.wait_exit_closing(client);
    assert_eq!(
        fs::read_to_string(s.tmp.path().join("received")).unwrap(),
        "sentinel\n"
    );
}

#[test]
fn interaction_overflow_is_refused_even_under_stdin_pressure() {
    let (mut s, mut client) = interaction_pipe(
        r#"while [ -d "$PWD" ] && [ ! -f start ]; do sleep 0.02; done
i=0
while [ $i -lt 65 ]; do
printf '{"id":%d,"method":"item/permissions/requestApproval"}\n' "$i"
i=$((i+1))
done
while [ -d "$PWD" ] && [ ! -f drain ]; do sleep 0.02; done
cat > received"#,
    );
    for (i, len) in [3 << 20, 3 << 20, (2 << 20) - 3].into_iter().enumerate() {
        client.write(i as u128 + 1, &"x".repeat(len));
        assert!(matches!(
            client.next().unwrap(),
            Event::WriteAck {
                state: WriteState::Accepted,
                ..
            }
        ));
    }
    fs::write(s.tmp.path().join("start"), "").unwrap();
    wait_until("open", || {
        s.out().iter().filter(|b| **b == b'\n').count() == 64
    });
    fs::write(s.tmp.path().join("drain"), "").unwrap();
    wait_until("stdin", || {
        fs::metadata(s.tmp.path().join("received")).is_ok_and(|m| m.len() > (8 << 20) - 3)
    });
    assert!(
        fs::read_to_string(s.tmp.path().join("received"))
            .unwrap()
            .contains("permissions")
    );
    // SAFETY: no preconditions.
    unsafe { libc::kill(s.child().pid, libc::SIGKILL) };
    s.wait_exit_closing(client);
}

#[test]
fn interaction_open_precedes_interrupt() {
    let (mut s, mut client) = interaction_pipe(
        r#"printf '{"id":7,"method":"item/permissions/requestApproval","params":{"threadId":"t","turnId":"u"}}\n'
read -r first
read -r second"#,
    );
    wait_until("open", || !s.out().is_empty());
    client.write(
        1,
        "{\"method\":\"turn/interrupt\",\"params\":{\"threadId\":\"t\",\"turnId\":\"u\"}}\n",
    );
    s.wait_exit_closing(client);
    let out = String::from_utf8(s.out()).unwrap();
    assert!(
        out.find("open").unwrap() < out.find("cancel").unwrap(),
        "{out}"
    );
}

#[test]
fn interaction_withdrawal_while_the_pipe_is_full_prevents_delivery() {
    use serde_json::{Value, json};
    let rule = session_dir::Redaction {
        when: "/config".into(),
        keep: vec![],
    };
    let argv = [
        "/bin/sh",
        "-c",
        r#"printf '{"id":7,"method":"item/permissions/requestApproval"}\n'
while [ -d "$PWD" ] && [ ! -f withdraw ]; do sleep 0.02; done
printf '{"method":"serverRequest/resolved","params":{"requestId":7}}\n'
while [ -d "$PWD" ] && [ ! -f drain ]; do sleep 0.02; done
cat > received"#,
    ]
    .map(String::from)
    .to_vec();
    let mut s = Session::launch_redacting(argv, BTreeMap::new(), None, None, vec![rule]);
    s.wait_for_socket();
    wait_until("open", || !s.out().is_empty());
    let open: Value = serde_json::from_slice(&s.out()).unwrap();
    let mut hello = s.hello(Role::Controller, 1);
    let Request::Hello { features, .. } = &mut hello else {
        unreachable!()
    };
    *features = Features::ALL;
    let mut client = Client::connect(&s.socket, &hello);
    client.next().unwrap();
    let msg = json!({"id":"chasm-private-blocked","chasm_interaction":open["chasm_interaction"],"reply":{"id":7,"result":{"action":"accept","content":{"text":"x".repeat(512*1024)}}},"outcome":"accept","expires_us":u64::MAX});
    client.send(&Request::Private(chasm_shim_protocol::PrivateLine(
        msg.to_string().into_bytes(),
    )));
    std::thread::sleep(Duration::from_millis(150));
    fs::write(s.tmp.path().join("withdraw"), "").unwrap();
    wait_until("withdrawal", || {
        s.out().iter().filter(|&&b| b == b'\n').count() >= 2
    });
    fs::write(s.tmp.path().join("drain"), "").unwrap();
    let Some(Event::Private(line)) = client.next() else {
        panic!()
    };
    assert!(!serde_json::from_slice::<Value>(&line.0).unwrap()["result"].is_object());
    assert!(String::from_utf8_lossy(&s.out()).contains("cancel"));
}

#[test]
fn interaction_feature_requires_redaction() {
    let s = Session::start(vec!["/bin/cat".into()], BTreeMap::new());
    let mut hello = s.hello(Role::Controller, 1);
    let Request::Hello { features, .. } = &mut hello else {
        unreachable!()
    };
    *features = Features::ALL;
    let mut client = Client::connect(&s.socket, &hello);
    let Some(Event::HelloAck { features, .. }) = client.next() else {
        panic!()
    };
    assert!(!features.contains(Features::INTERACTIONS));

    // Unnegotiated, an interaction fails promptly.
    client
        .stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let msg = serde_json::json!({"id":"chasm-private-test","chasm_interaction":"a"});
    client.send(&Request::Private(chasm_shim_protocol::PrivateLine(
        msg.to_string().into_bytes(),
    )));
    let Some(Event::Private(line)) = client.next() else {
        panic!()
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&line.0).unwrap()["error"],
        true
    );
}

#[test]
fn interaction_eof_retires_pending_after_truncated_line() {
    let rule = session_dir::Redaction {
        when: "/config".into(),
        keep: vec![],
    };
    let argv = ["/bin/sh","-c", r#"printf '{"id":7,"method":"item/permissions/requestApproval"}\n{"truncated"'; exec 1>&-; read -r answer"#].map(String::from).to_vec();
    let mut s = Session::launch_redacting(argv, BTreeMap::new(), None, None, vec![rule]);
    s.wait_for_socket();
    wait_until("withheld", || {
        String::from_utf8_lossy(&s.out()).contains("withheld")
    });
    let out = String::from_utf8(s.out()).unwrap();
    let records: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 3);
    assert_eq!(records[2]["outcome"], "cancel");
}

#[test]
fn claude_parse_error_keeps_diagnostics_without_echoing_the_private_callback() {
    let rule = session_dir::Redaction {
        when: "/response/pending_elicitation_requests".into(),
        keep: vec![],
    };
    check_callback_stderr(vec![rule]);
    check_callback_stderr(vec![]);
    check_callback_stderr(vec![session_dir::Redaction {
        when: "/result/config".into(),
        keep: vec![],
    }]);
}

fn check_callback_stderr(rules: Vec<session_dir::Redaction>) {
    use chasm_shim_protocol::PrivateLine;
    let argv = [
        "/bin/sh",
        "-c",
        r#"printf 'Error parsing streaming input line (type=user, 18 chars): SyntaxError\n' >&2
IFS= read -r callback
printf 'Error parsing streaming input line: %s: TypeError: invalid input\n' "$callback" >&2
printf 'connection closed' >&2"#,
    ]
    .map(String::from)
    .to_vec();
    let codex = rules.iter().any(|r| r.when == "/result/config");
    let mut s = Session::launch_redacting(argv, BTreeMap::new(), None, None, rules);
    s.wait_for_socket();
    let mut hello = s.hello(Role::Controller, 1);
    let Request::Hello { features, .. } = &mut hello else {
        unreachable!()
    };
    *features = Features::ALL;
    let mut client = Client::connect(&s.socket, &hello);
    client.next().unwrap();
    let callback = serde_json::json!({
        "type":"control_request", "request_id":"chasm-private-fixture",
        "request":{"subtype":"mcp_oauth_callback_url","serverName":"docs",
            "callbackUrl":"http://127.0.0.1:7777/cb?code=private-fixture&state=state-fixture"}
    });
    client.send(&Request::Private(PrivateLine(
        format!("{callback}\n").into_bytes(),
    )));
    s.wait_exit_closing(client);
    if codex {
        assert!(
            fs::read_to_string(s.dir().join("err.bin"))
                .unwrap()
                .contains(&callback.to_string())
        );
        return;
    }
    assert_eq!(
        fs::read_to_string(s.dir().join("err.bin")).unwrap(),
        concat!(
            "Error parsing streaming input line (type=user, 18 chars): SyntaxError\n",
            "Error parsing streaming input line: [private input]: TypeError: invalid input\n",
            "connection closed",
        )
    );
}

#[test]
fn interaction_private_writes_reject_expired_and_invalid_settlements() {
    use chasm_shim_protocol::PrivateLine;
    use serde_json::{Value, json};
    let rule = session_dir::Redaction {
        when: "/config".into(),
        keep: vec![],
    };
    let argv = [
        "/bin/sh",
        "-c",
        r#"printf 'startup diagnostic\n' >&2
printf '{"id":7,"method":"item/permissions/requestApproval"}\n'
printf 'warning: failed to load workspace settings\n' >&2
read -r answer
printf '{"method":"received"}\n'
printf 'error: MCP server disconnected\n' >&2
read -r end"#,
    ]
    .map(String::from)
    .to_vec();
    let mut s = Session::launch_redacting(argv, BTreeMap::new(), None, None, vec![rule]);
    wait_until("pending", || {
        fs::read(s.dir().join("out.bin")).is_ok_and(|v| !v.is_empty())
    });
    let open: Value = serde_json::from_slice(&s.out()).unwrap();
    let mut hello = s.hello(Role::Controller, 1);
    let Request::Hello { features, .. } = &mut hello else {
        unreachable!()
    };
    *features = Features::ALL;
    let mut client = Client::connect(&s.socket, &hello);
    client.next().unwrap();
    let send = |client: &mut Client, reply: Value, expires: u64| {
        let msg = json!({"id":"chasm-private-test","chasm_interaction":open["chasm_interaction"],"reply":reply,"outcome":"accept","expires_us":expires});
        client.send(&Request::Private(PrivateLine(msg.to_string().into_bytes())));
        let Some(Event::Private(line)) = client.next() else {
            panic!("no reply")
        };
        serde_json::from_slice::<Value>(&line.0).unwrap()["result"].is_object()
    };
    let grant = json!({"id":7,"result":{"permissions":{"network":{"enabled":true}}}});
    let invalid = send(&mut client, Value::Null, u64::MAX);
    let expired = send(&mut client, grant.clone(), 1);
    let valid = send(&mut client, grant, u64::MAX);
    assert_eq!((expired, invalid, valid), (false, false, true));
    client.write(1, "end\n");
    s.wait_exit_closing(client);
    let out = String::from_utf8(s.out()).unwrap();
    assert!(
        out.find("accept").unwrap() < out.find("received").unwrap(),
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(s.dir().join("err.bin")).unwrap(),
        "startup diagnostic\nwarning: failed to load workspace settings\nerror: MCP server disconnected\n"
    );
}

#[test]
fn redacted_output_never_reaches_the_spool() {
    let rule = session_dir::Redaction {
        when: "/result/config".into(),
        keep: vec!["/result/config/developer_instructions".into()],
    };
    let argv = [
        "/bin/sh",
        "-c",
        r#"printf '{"id":"c","result":{"config":{"developer_instructions":"Be brief.","mcp_servers":{"x":{"env":{"TOKEN":"sk-SECRET"}}}}'; sleep 0.2; printf ',"origins":{}}}\n{"method":"ok"}\n'"#,
    ]
    .map(String::from)
    .to_vec();
    let mut s = Session::launch_redacting(argv, BTreeMap::new(), None, None, vec![rule]);
    s.wait_exit();
    let out = String::from_utf8(s.out()).unwrap();
    assert!(
        !out.contains("sk-SECRET") && !out.contains("mcp_servers"),
        "{out}"
    );
    assert_eq!(
        out,
        "{\"id\":\"c\",\"result\":{\"config\":{\"developer_instructions\":\"Be brief.\"}}}\n{\"method\":\"ok\"}\n"
    );
}

/// A file system of its own that only `holder` has mounted, seen by others
/// through `/proc`. The temporary directory is on it while the test runs.
#[cfg(target_os = "linux")]
struct SmallDisk {
    holder: Child,
    _at: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl SmallDisk {
    fn new(size: &str) -> Self {
        let at = tempfile::tempdir().unwrap();
        let mut holder = Command::new("unshare")
            .args(["-Um", "--map-current-user", "--keep-caps", "sh", "-c"])
            .arg(r#"mount -t tmpfs -o size="$1" small "$2" && echo && exec sleep 600"#)
            .arg("sh")
            .arg(size)
            .arg(at.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut mounted = [0];
        std::io::Read::read_exact(holder.stdout.as_mut().unwrap(), &mut mounted).unwrap();
        let path = PathBuf::from(format!("/proc/{}/root{}", holder.id(), at.path().display()));
        // SAFETY: nextest runs each test in a process of its own, and no
        // other thread reads the environment yet.
        unsafe {
            std::env::set_var("TMPDIR", path);
            std::env::set_var(DRAIN_GRACE.0, DRAIN_GRACE.1);
        }
        Self { holder, _at: at }
    }
}

#[cfg(target_os = "linux")]
impl Drop for SmallDisk {
    fn drop(&mut self) {
        let _ = self.holder.kill();
        let _ = self.holder.wait();
    }
}

/// Takes all the room left on the disk `path` is on.
#[cfg(target_os = "linux")]
fn fill(path: &Path) {
    let mut file = File::create(path).unwrap();
    let mut len = 1 << 16;
    while len > 0 {
        if file.write_all(&vec![1; len]).is_err() {
            len /= 2;
        }
    }
}

/// What an agent printed that a full disk didn't take before the agent ended
/// is saved once there is room, however long after.
#[cfg(target_os = "linux")]
#[test]
fn output_of_an_agent_that_ends_on_a_full_disk_is_saved() {
    let _disk = SmallDisk::new("4m");
    let tmp = tempfile::tempdir().unwrap();
    let (go, filler) = (tmp.path().join("go"), tmp.path().join("filler"));
    let script = format!(
        "while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done; echo '{{\"type\":\"result\",\"result\":\"answer\"}}'",
        tmp.path().display(),
        go.display()
    );
    let argv = vec!["/bin/sh".into(), "-c".into(), script];
    let mut s = Session::start(argv, BTreeMap::new());
    fill(&filler);
    File::create(&go).unwrap();
    // Longer than output may take after an agent's end otherwise.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(s.shim.try_wait().unwrap().is_none(), "{}", s.stderr());
    assert!(session_dir::output_held(&s.dir()));
    assert!(!s.dir().join(EXIT).exists(), "the disk wasn't full");
    fs::remove_file(&filler).unwrap();
    let exit = s.wait_exit();
    assert_eq!((exit.status, exit.spool_broken_at), (Some(0), None));
    assert_eq!(s.out(), b"{\"type\":\"result\",\"result\":\"answer\"}\n");
}

/// Room that comes back about when output may no longer take after an agent's
/// end otherwise lets part of that output in. The rest is saved too, or
/// recorded as missing.
#[cfg(target_os = "linux")]
#[test]
fn output_partly_saved_as_the_wait_for_room_ends_is_recorded() {
    let _disk = SmallDisk::new("4m");
    // The shim holds the first part, and the rest stays in the pipe. It fits
    // in a single page, which is all that Linux may give a pipe of a user who
    // has many, so the agent ends.
    const LEN: usize = 1000 + 3000;
    // The shim looks for room every 500 ms from when it holds output. The agent
    // ends at another point between two looks in each attempt, so that in one
    // of them no look falls between the room and the end of the wait.
    for attempt in 0..2 {
        let tmp = tempfile::tempdir().unwrap();
        let [go, rest, filler] = ["go", "rest", "filler"].map(|name| tmp.path().join(name));
        let dir = tmp.path().display();
        let script = format!(
            "while [ -d {dir} ] && [ ! -e {} ]; do sleep 0.05; done; \
             head -c 1000 /dev/zero | tr '\\0' x; \
             while [ -d {dir} ] && [ ! -e {} ]; do sleep 0.05; done; \
             head -c 3000 /dev/zero | tr '\\0' y",
            go.display(),
            rest.display()
        );
        let argv = vec!["/bin/sh".into(), "-c".into(), script];
        let mut s = Session::start(argv, BTreeMap::new());
        let pid = s.child().pid;
        fill(&filler);
        File::create(&go).unwrap();
        wait_until("output to be held", || session_dir::output_held(&s.dir()));
        std::thread::sleep(Duration::from_millis(250) * attempt);
        File::create(&rest).unwrap();
        // SAFETY: signal zero only checks for the process.
        wait_until("the agent to end", || unsafe { libc::kill(pid, 0) } != 0);
        std::thread::sleep(Duration::from_millis(1350));
        fs::remove_file(&filler).unwrap();
        let exit = s.wait_exit();
        let saved = s.out().len();
        eprintln!("attempt {attempt}: saved {saved} of {LEN}, {exit:?}");
        assert!(
            saved == LEN || exit.spool_broken_at.is_some(),
            "{} bytes are lost and nothing says so: {exit:?}\n{}",
            LEN - saved,
            s.stderr()
        );
    }
}

/// An agent waits for room, however long, and all it printed is then there;
/// a signal still reaches it meanwhile.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_goes_on_once_a_full_disk_has_room() {
    let _disk = SmallDisk::new("32m");
    let tmp = tempfile::tempdir().unwrap();
    let (go, filler) = (tmp.path().join("go"), tmp.path().join("filler"));
    let script = format!(
        "trap 'echo stopped; exit 3' TERM; \
         while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done; seq 1 200000; \
         while [ -d {} ]; do sleep 0.05; done",
        tmp.path().display(),
        go.display(),
        tmp.path().display()
    );
    let argv = vec!["/bin/sh".into(), "-c".into(), script];
    let s = Session::start(argv, BTreeMap::new());
    fill(&filler);
    File::create(&go).unwrap();
    wait_until("output to be held", || session_dir::output_held(&s.dir()));
    std::thread::sleep(Duration::from_millis(700));
    assert!(s.out().len() < 200_000, "the disk wasn't full");
    fs::remove_file(&filler).unwrap();
    let all: Vec<u8> = (1..=200_000)
        .flat_map(|n| format!("{n}\n").into_bytes())
        .collect();
    let deadline = Instant::now() + TIMEOUT;
    while s.out().len() < all.len() {
        assert!(
            Instant::now() < deadline,
            "{} of {} bytes saved since there is room; the shim's threads: {:?}\n{}",
            s.out().len(),
            all.len(),
            fs::read_dir(format!("/proc/{}/task", s.shim.id()))
                .unwrap()
                .map(|t| fs::read_to_string(t.unwrap().path().join("wchan")).unwrap_or_default())
                .collect::<Vec<_>>(),
            s.stderr()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(s.out() == all);
    let idx = session_dir::scan_log::<IdxRecord>(&s.dir().join(OUT_IDX)).unwrap();
    assert_eq!(idx.records.len(), 200_000);
    assert!(!s.dir().join(SPOOL_BROKEN).exists());

    fill(&filler);
    let (mut c, _) = s.connect(Role::Controller, 1);
    c.send(&Request::Signal { sig: libc::SIGTERM });
    let pid = s.child().pid;
    // SAFETY: signal zero only checks for the process.
    wait_until("the agent to stop", || unsafe { libc::kill(pid, 0) } != 0);
}
