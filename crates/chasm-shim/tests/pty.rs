#![cfg(unix)]

//! Runs `chasm-shim --pty` over a real shell, and over this test binary as a
//! scripted terminal program, and talks to it as the UI and chasmd would.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chasm_core::channel::{Channel, ChannelPaths};
use chasm_run::session_dir::{self, CHILD, ChildInfo, EXIT, ExitInfo, INTENT, Intent, SHIM_LOG};
use chasm_shim_protocol::{
    DefaultColors, Effect, Event, Features, InputEvent, Key, KeyKind, Meta, Modes, Mods, PROTOCOL,
    Refusal, Request, Rgb, Role, Screen, ShimKind, read_msg, write_msg,
};
use serde::{Deserialize, Serialize};

const TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_ID: &str = "01JF0TESTPTYSESSION00000A";
const CLIENT_ENV: &str = "CHASM_PTY_TEST_CLIENT";
const SCRIPT_ENV: &str = "CHASM_PTY_TEST_SCRIPT";
const FRAMES_SCRIPT_ENV: &str = "CHASM_PTY_TEST_FRAMES_SCRIPT";
/// What the shim acknowledges to a frame-taking viewer offering everything:
/// all but what only a controller does.
const VIEWER_FEATURES: Features = Features(
    Features::ALL.0
        & !(Features::SIGNALS.0
            | Features::SIGNAL_FOREGROUND.0
            | Features::PRIVATE_RPC.0
            | Features::PI_MCP.0
            | Features::INTERACTIONS.0),
);
/// What the shim acknowledges to a connection without frames offering
/// everything.
const INPUT_FEATURES: Features = Features(Features::KEY_EVENTS.0 | Features::IME_COMMIT.0);
const KIND: ShimKind = ShimKind::Pty;

/// A PTY shim running in a fresh session directory on its own channel.
struct Session {
    tmp: tempfile::TempDir,
    channel: String,
    socket: PathBuf,
    shim: Child,
}

impl Session {
    fn start(argv: Vec<String>, env: BTreeMap<String, String>, size: (u16, u16)) -> Self {
        Self::start_with(argv, env, size, None)
    }

    fn start_with(
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        size: (u16, u16),
        scrollback: Option<usize>,
    ) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let channel = format!("test-pty-{}-{n}", std::process::id());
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
            size: Some(size),
            sync_markers: Vec::new(),
            redact: Vec::new(),
            scrollback,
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
        let shim = chasm_fake::locate::channel_command(chasm_fake::locate::own_bin(
            "CHASM_TEST_SHIM_BIN",
            env!("CARGO_BIN_EXE_chasm-shim"),
        ))
        .arg("--pty")
        .arg(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(tmp.path().join("shim.stderr")).unwrap())
        .spawn()
        .unwrap();
        let mut session = Self {
            tmp,
            channel,
            socket,
            shim,
        };
        let deadline = Instant::now() + TIMEOUT;
        let viewer = hello(&session.channel, Role::Viewer, false);
        while !serving(&session.socket, &viewer) {
            if let Some(status) = session.shim.try_wait().unwrap() {
                panic!("shim exited with {status}: {}", session.stderr());
            }
            assert!(Instant::now() < deadline, "no socket: {}", session.stderr());
            std::thread::sleep(Duration::from_millis(20));
        }
        session
    }

    /// `/bin/sh` with a fixed prompt and no startup files.
    fn shell() -> Self {
        let env = BTreeMap::from([
            ("PS1".to_owned(), "chasm$ ".to_owned()),
            ("ENV".to_owned(), String::new()),
            ("HISTFILE".to_owned(), "/dev/null".to_owned()),
        ]);
        Self::start(vec!["/bin/sh".into()], env, (80, 24))
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("session")
    }

    fn stderr(&self) -> String {
        let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
        read(self.tmp.path().join("shim.stderr")) + &read(self.dir().join(SHIM_LOG))
    }

    fn child(&self) -> ChildInfo {
        session_dir::read_json(&self.dir(), CHILD).unwrap().unwrap()
    }

    fn connect(&self, role: Role, frames: bool) -> Client {
        Client::connect(&self.socket, &hello(&self.channel, role, frames))
    }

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
            eprintln!("shim stderr:\n{}", self.stderr());
        }
        if let Ok(Some(child)) = session_dir::read_json::<ChildInfo>(&self.dir(), CHILD)
            && !self.dir().join(EXIT).exists()
        {
            // SAFETY: no preconditions.
            unsafe { libc::kill(-child.pgid, libc::SIGKILL) };
        }
        let _ = self.shim.kill();
        let _ = self.shim.wait();
        if let Some(channel_dir) = self.socket.parent().and_then(Path::parent) {
            let _ = fs::remove_dir_all(channel_dir);
        }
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

fn hello(channel: &str, role: Role, frames: bool) -> Request {
    Request::Hello {
        protocol: PROTOCOL,
        channel: channel.into(),
        epoch: 1,
        role,
        frames,
        session_id: Some(SESSION_ID.into()),
        run_id: None,
        features: Features::ALL,
    }
}

struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    screen: Option<Screen>,
    /// Every event other than frames, in order.
    events: Vec<Event>,
    frames: usize,
    /// What the shim acknowledged.
    features: Features,
}

impl Client {
    fn connect(socket: &Path, hello: &Request) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut client = Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
            screen: None,
            events: Vec::new(),
            frames: 0,
            features: Features::EMPTY,
        };
        client.send(hello);
        let ack = client.next().expect("HelloAck");
        let Event::HelloAck {
            kind: ShimKind::Pty,
            features,
            ..
        } = ack
        else {
            panic!("{ack:?}");
        };
        client.features = features;
        client
    }

    fn send(&mut self, request: &Request) {
        write_msg(&mut self.stream, request).unwrap();
    }

    fn key(&mut self, key: Key) {
        self.send(&Request::Input(InputEvent::key(key, Mods::default(), None)));
    }

    fn type_line(&mut self, line: &str) {
        for c in line.chars() {
            self.key(Key::Char(c.to_string()));
        }
        self.key(Key::Enter);
    }

    /// The next event, applying frames to the screen. `None` once the shim
    /// closes the connection.
    fn next(&mut self) -> Option<Event> {
        let event = match read_msg(&mut self.reader) {
            Ok(event) => event?,
            Err(chasm_shim_protocol::Error::Io(e))
                if e.kind() == std::io::ErrorKind::ConnectionReset =>
            {
                return None;
            }
            Err(e) => panic!(
                "reading an event: {e}; screen: {:#?}",
                self.screen.as_ref().map(Screen::text)
            ),
        };
        if let Event::Frame(frame) = &event {
            self.frames += 1;
            match &mut self.screen {
                Some(screen) => screen.apply(frame).expect("frames follow each other"),
                None => self.screen = Screen::from_full(frame),
            }
        } else {
            self.events.push(event.clone());
        }
        Some(event)
    }

    /// Reads events until the screen satisfies `done`.
    fn until(&mut self, what: &str, done: impl Fn(&Screen) -> bool) -> Screen {
        loop {
            if let Some(screen) = &self.screen
                && done(screen)
            {
                return Screen {
                    stream_gen: 0,
                    rev: 0,
                    ..screen.clone()
                };
            }
            let shown = self.screen.clone();
            self.next()
                .unwrap_or_else(|| panic!("closed before {what}: {shown:#?}"));
        }
    }

    /// Reads events until the screen shows a row satisfying `row`.
    fn until_row(&mut self, what: &str, row: impl Fn(&str) -> bool) -> String {
        loop {
            if let Some(screen) = &self.screen
                && let Some(found) = screen.text().into_iter().find(|r| row(r))
            {
                return found;
            }
            let shown = self.screen.as_ref().map(Screen::text);
            self.next()
                .unwrap_or_else(|| panic!("closed before {what}: {shown:#?}"));
        }
    }

    /// Waits until the shim has handled every request sent so far.
    fn sync(&mut self) {
        self.send(&Request::GetRows {
            from_abs_line: 0,
            count: 0,
        });
        self.until_event("Rows", |e| matches!(e, Event::Rows { .. }));
    }

    /// Reads events until one satisfies `want`.
    fn until_event(&mut self, what: &str, want: impl Fn(&Event) -> bool) -> Event {
        loop {
            let event = self
                .next()
                .unwrap_or_else(|| panic!("closed before {what}: {:?}", self.events));
            if want(&event) {
                return event;
            }
        }
    }

    fn effects(&self) -> Vec<&Effect> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Effect(effect) => Some(effect),
                _ => None,
            })
            .collect()
    }
}

/// The argv running the ignored test `name` of this binary as the
/// terminal's program.
fn script(name: &str) -> Vec<String> {
    let exe = std::env::current_exe().unwrap();
    [
        exe.to_str().unwrap(),
        "--exact",
        name,
        "--ignored",
        "--nocapture",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Puts the terminal on stdin in raw mode, without echo.
fn raw_mode() {
    // SAFETY: fd 0 is the PTY; `raw` is a valid termios.
    unsafe {
        let mut raw = std::mem::zeroed::<libc::termios>();
        assert_eq!(libc::tcgetattr(0, &mut raw), 0);
        libc::cfmakeraw(&mut raw);
        assert_eq!(libc::tcsetattr(0, libc::TCSANOW, &raw), 0);
    }
}

fn resize(cols: u16, rows: u16, cell_width: u16, cell_height: u16) -> Request {
    Request::Resize {
        cols,
        rows,
        cell_width,
        cell_height,
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn viewer_input_reaches_the_shell_and_it_survives_a_killed_client() {
    let mut session = Session::shell();
    let pastes = session.dir().join(session_dir::PASTES);
    fs::create_dir(&pastes).unwrap();
    let image = pastes.join("clipboard.png");
    fs::write(&image, b"example").unwrap();
    let mut viewer = session.connect(Role::Viewer, true);
    viewer.until_row("the prompt", |r| r.starts_with("chasm$"));
    // The arithmetic shows the shell ran the line, not just echoed it.
    viewer.type_line("echo hi-$((6*7))");
    viewer.until_row("the echo", |r| r == "hi-42");

    // A client process killed mid-session takes nothing down with it.
    let mut killed = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "client_process", "--ignored"])
        .env(
            CLIENT_ENV,
            format!("{}\n{}", session.socket.display(), session.channel),
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    viewer.until_row("the killed client's input", |r| r == "from-killed");
    killed.kill().unwrap();
    killed.wait().unwrap();
    drop(viewer);
    assert!(alive(session.child().pid), "{}", session.stderr());

    // A new client gets the screen as it is, then keeps going.
    let mut viewer = session.connect(Role::Viewer, true);
    viewer.until_row("the earlier output", |r| r == "hi-42");
    viewer.send(&Request::Input(InputEvent::Focus(true)));
    viewer.send(&Request::Resize {
        cols: 100,
        rows: 30,
        cell_width: 0,
        cell_height: 0,
    });
    viewer.type_line("stty size");
    viewer.until_row("the new size", |r| r == "30 100");
    viewer.type_line("seq 1 60");
    viewer.until_row("the last line", |r| r == "60");
    let screen = viewer.screen.clone().unwrap();
    assert_eq!(screen.size, (100, 30));

    // Scrollback by absolute line number covers what scrolled off.
    viewer.send(&Request::GetRows {
        from_abs_line: 0,
        count: 1000,
    });
    let rows = loop {
        match viewer.next().expect("Rows") {
            Event::Rows {
                from_abs_line,
                evicted_before,
                rows,
                ..
            } => break (from_abs_line, evicted_before, rows),
            _ => continue,
        }
    };
    let (from, evicted_before, rows) = rows;
    assert_eq!(from, evicted_before);
    let text: Vec<String> = rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| c.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    for n in ["1", "30", "60"] {
        assert!(text.iter().any(|r| r == n), "{n} missing from {text:#?}");
    }
    let history_start = viewer.screen.as_ref().unwrap().history_start;
    assert_eq!(history_start, evicted_before);

    assert!(image.exists());
    viewer.type_line("exit 3");
    while viewer.next().is_some() {}
    assert!(
        viewer.events.iter().any(|e| matches!(
            e,
            Event::Exited {
                status: Some(3),
                ..
            }
        )),
        "{:?}",
        viewer.events
    );
    let exit = session.wait_exit();
    assert_eq!(exit.status, Some(3));
    assert!(!pastes.exists());
}

/// Run by the test above: connects as a viewer, types a line and waits to
/// be killed.
#[test]
#[ignore = "a helper process for another test"]
fn client_process() {
    let Ok(spec) = std::env::var(CLIENT_ENV) else {
        return;
    };
    let (socket, channel) = spec.split_once('\n').unwrap();
    let mut client = Client::connect(Path::new(socket), &hello(channel, Role::Viewer, true));
    client.type_line("echo from-killed");
    loop {
        if client.next().is_none() {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
}

#[test]
fn shim_answers_queries_and_effects_reach_only_attached_clients() {
    let env = BTreeMap::from([(SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(script("vt_script"), env, (200, 30));
    let mut first = session.connect(Role::Viewer, true);
    let bg = Rgb {
        r: 0x12,
        g: 0x34,
        b: 0x56,
    };
    first.send(&Request::Input(InputEvent::Theme {
        fg: Rgb::default(),
        bg,
        cursor: Rgb::default(),
        ansi: None,
    }));
    // The theme applies, and clipboard writes come, once it owns.
    first.send(&Request::Input(InputEvent::Focus(true)));
    first.until_row("the script", |r| r == "WAITING");
    first.key(Key::Char("x".into()));
    let replies = first.until_row("the replies", |r| r.starts_with("REPLIES"));
    for reply in [
        r"\u{1b}[3;1R",
        r"\u{1b}[?6c",
        r"\u{1b}]11;rgb:1212/3434/5656\u{7}",
        r"\u{1b}[?1u",
    ] {
        assert!(replies.contains(reply), "{reply} missing from {replies}");
    }
    first.until_row("the effects", |r| r == "EFFECTS-DONE");
    // A frame rendered while the effects were being queued shows the line
    // ahead of them; they are sent before the answer to a later request.
    first.sync();
    assert_eq!(
        first.effects(),
        [
            &Effect::Bell,
            &Effect::Clipboard("hi".into()),
            &Effect::Notify {
                title: String::new(),
                body: "note".into()
            }
        ]
    );

    // Later clients get the screen and the title, never the effects.
    let mut later = session.connect(Role::Viewer, true);
    let mut chasmd = session.connect(Role::Controller, false);
    later.until_row("the effects line", |r| r == "EFFECTS-DONE");
    later.key(Key::Char("y".into()));
    later.until_row("the second key", |r| r == "SECOND-KEY");
    later.key(Key::Char("z".into()));
    for client in [&mut first, &mut later, &mut chasmd] {
        while client.next().is_some() {}
        assert!(
            matches!(
                client.events.last(),
                Some(Event::Exited {
                    status: Some(0),
                    ..
                })
            ),
            "{:?}",
            client.events
        );
    }
    assert!(later.effects().is_empty(), "{:?}", later.events);
    assert!(chasmd.effects().is_empty(), "{:?}", chasmd.events);
    assert_eq!(chasmd.frames, 0);
    assert!(
        chasmd
            .events
            .contains(&Event::Meta(Meta::Title("vt-script".into()))),
        "{:?}",
        chasmd.events
    );
    session.wait_exit();
}

/// Run on the shim's PTY by the test above: puts the terminal in raw mode,
/// asks it questions, prints the answers, then rings, copies and notifies.
#[test]
#[ignore = "a terminal program for another test"]
fn vt_script() {
    if std::env::var(SCRIPT_ENV).is_err() {
        return;
    }
    raw_mode();
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    let mut key = || {
        let mut byte = [0; 1];
        input.read_exact(&mut byte).unwrap();
        byte[0]
    };
    // A blank line clears the harness's own output from row 0.
    out.write_all(b"\x1b[2J\x1b[HWAITING\r\n").unwrap();
    out.flush().unwrap();
    key();
    out.write_all(b"\x1b[3;1H\x1b[6n\x1b[c\x1b]11;?\x07\x1b[>1u\x1b[?u")
        .unwrap();
    out.flush().unwrap();
    let mut replies = Vec::new();
    while !replies.ends_with(b"\x1b[?1u") {
        replies.push(key());
    }
    let replies = String::from_utf8(replies).unwrap();
    write!(out, "\x1b[5;1HREPLIES {replies:?}\r\n").unwrap();
    out.write_all(b"\x07\x1b]52;c;aGk=\x07\x1b]9;note\x07\x1b]0;vt-script\x07EFFECTS-DONE\r\n")
        .unwrap();
    out.flush().unwrap();
    key();
    out.write_all(b"SECOND-KEY\r\n").unwrap();
    out.flush().unwrap();
    key();
    std::process::exit(0);
}

/// A shell that doesn't report its directory (OSC 7) has it reported for
/// it from the kernel, while one that does keeps its own spelling, such
/// as through a symlink, until it moves again.
#[test]
fn the_shells_directory_is_reported_with_or_without_osc_7() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().canonicalize().unwrap().join("real");
    fs::create_dir_all(real.join("sub")).unwrap();
    let link = tmp.path().canonicalize().unwrap().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let (real, link) = (real.to_str().unwrap(), link.to_str().unwrap());
    let script = format!(
        "cd {real} && sleep 1.5 && printf '\\033]7;file://localhost{link}\\007' \\
         && sleep 2.5 && cd sub && sleep 30"
    );
    let session = Session::start(
        vec!["/bin/sh".into(), "-c".into(), script],
        BTreeMap::new(),
        (80, 24),
    );
    let mut chasmd = session.connect(Role::Controller, false);
    let cwd = |c: &mut Client, what: &str| match c
        .until_event(what, |e| matches!(e, Event::Meta(Meta::Cwd(_))))
    {
        Event::Meta(Meta::Cwd(cwd)) => cwd,
        _ => unreachable!(),
    };
    let mut seen = cwd(&mut chasmd, "the first directory");
    while seen != real {
        seen = cwd(&mut chasmd, "the shell's directory");
    }
    assert_eq!(cwd(&mut chasmd, "the shell's own report"), link);
    assert_eq!(
        cwd(&mut chasmd, "the move after it"),
        format!("{real}/sub"),
        "the report held until the shell moved"
    );
}

/// A program's notification (OSC 9) reaches chasmd's controller too, which
/// tells the app while no view of the terminal is attached.
#[test]
fn notifications_reach_the_controller() {
    let session = Session::start(
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "while [ ! -e controller-ready ]; do sleep 0.01; done; \
             printf '\\033]9;built\\007'; exec sleep 30"
                .into(),
        ],
        BTreeMap::new(),
        (80, 24),
    );
    let mut chasmd = session.connect(Role::Controller, false);
    fs::write(session.tmp.path().join("controller-ready"), "").unwrap();
    let notice = chasmd.until_event("the notification", |e| matches!(e, Event::Effect(_)));
    assert_eq!(
        notice,
        Event::Effect(Effect::Notify {
            title: String::new(),
            body: "built".into()
        })
    );
}

/// The launch sets how much scrollback the terminal keeps.
#[test]
fn the_launch_sets_the_scrollback() {
    // 500 numbers, DONE and the cursor's row are 502 lines; 24 on screen.
    for (scrollback, kept) in [(Some(100), 100), (Some(0), 0), (None, 478)] {
        let argv = ["/bin/sh", "-c", "seq 1 500; echo DONE; exec sleep 60"];
        let session = Session::start_with(
            argv.map(str::to_owned).to_vec(),
            BTreeMap::new(),
            (80, 24),
            scrollback,
        );
        let mut viewer = session.connect(Role::Viewer, true);
        let screen = viewer.until("the output", |s| s.text().iter().any(|r| r == "DONE"));
        assert_eq!(screen.history_len, kept, "{scrollback:?}");
        drop(viewer);
        drop(session);
    }
}

/// A program exits right after output that queues thousands of events:
/// the client still gets each of them, the final screen, and `Exited`
/// after all of them.
#[test]
fn exit_after_an_event_backlog_brings_every_event_the_last_frame_and_exited() {
    let env = BTreeMap::from([(SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(script("backlog_script"), env, (80, 24));
    let mut viewer = session.connect(Role::Viewer, true);
    viewer.until_row("the script", |r| r == "WAITING");
    viewer.key(Key::Char("x".into()));
    while viewer.next().is_some() {}
    assert!(
        matches!(
            viewer.events.last(),
            Some(Event::Exited {
                status: Some(0),
                ..
            })
        ),
        "{:?}",
        viewer.events.last()
    );
    let notes: Vec<_> = viewer
        .effects()
        .into_iter()
        .filter_map(|e| match e {
            Effect::Notify { body, .. } => Some(body.clone()),
            _ => None,
        })
        .collect();
    let expected: Vec<String> = (0..BACKLOG).map(|i| format!("note {i}")).collect();
    assert_eq!(notes, expected);
    assert!(
        viewer
            .screen
            .as_ref()
            .unwrap()
            .text()
            .iter()
            .any(|r| r == "LAST")
    );
    session.wait_exit();
}

/// A program that fails after reading `count` bytes of input, once it has
/// turned on focus reports.
fn fails_after_reading(count: usize) -> Vec<String> {
    let script = format!(
        "stty raw -echo; printf '\\033[?1004hREADY\\r\\n'; \
         dd bs=1 count={count} of=/dev/null 2>/dev/null; exit 3"
    );
    ["/bin/sh", "-c", &script].map(String::from).to_vec()
}

/// Focus reports reach the program but aren't typing, so a program that
/// fails at once after one still failed as it started.
#[test]
fn a_focus_report_is_not_typed_input() {
    let mut session = Session::start(fails_after_reading(3), BTreeMap::new(), (80, 24));
    let mut viewer = session.connect(Role::Viewer, true);
    viewer.until_row("focus reports on", |r| r == "READY");
    viewer.send(&Request::Input(InputEvent::Focus(true)));
    let exit = session.wait_exit();
    assert_eq!(exit.status, Some(3));
    assert!(!exit.typed, "{exit:?}");

    let mut session = Session::start(fails_after_reading(1), BTreeMap::new(), (80, 24));
    let mut viewer = session.connect(Role::Viewer, true);
    viewer.until_row("focus reports on", |r| r == "READY");
    viewer.key(Key::Char("x".into()));
    let exit = session.wait_exit();
    assert_eq!(exit.status, Some(3));
    assert!(exit.typed, "{exit:?}");
}

/// A viewer attaching while the shim waits for others to take the exit
/// gets its `HelloAck` before the last frame.
#[test]
fn a_viewer_attaching_after_the_exit_is_greeted_first() {
    let env = BTreeMap::from([(SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(script("backlog_script"), env, (80, 24));
    let mut stalled = session.connect(Role::Viewer, true);
    stalled.until_row("the script", |r| r == "WAITING");
    // Stops reading: its backlog fills the socket, so the shim waits out
    // its grace for it.
    stalled.key(Key::Char("x".into()));
    let deadline = Instant::now() + TIMEOUT;
    while !session.dir().join(EXIT).exists() {
        assert!(Instant::now() < deadline, "no exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut late = session.connect(Role::Viewer, true);
    while late.next().is_some() {}
    assert!(matches!(late.events.last(), Some(Event::Exited { .. })));
    let screen = late.screen.as_ref().expect("a frame");
    assert!(screen.text().iter().any(|r| r == "LAST"));
    drop(stalled);
    session.wait_exit();
}

const BACKLOG: usize = 3000;

/// Run on the shim's PTY by the test above.
#[test]
#[ignore = "a terminal program for another test"]
fn backlog_script() {
    if std::env::var(SCRIPT_ENV).is_err() {
        return;
    }
    raw_mode();
    let mut out = std::io::stdout().lock();
    out.write_all(b"\x1b[2J\x1b[HWAITING\r\n").unwrap();
    out.flush().unwrap();
    std::io::stdin().lock().read_exact(&mut [0; 1]).unwrap();
    for i in 0..BACKLOG {
        write!(out, "\x1b]9;note {i}\x07").unwrap();
    }
    // The final frame must include an unfinished synchronized update.
    out.write_all(b"\x1b[?2026hLAST\r\n").unwrap();
    out.flush().unwrap();
    std::process::exit(0);
}

/// `Hello` and `HelloAck` as a client from before feature negotiation
/// encodes and decodes them.
#[derive(Serialize)]
enum LegacyRequest {
    Hello {
        protocol: u16,
        channel: String,
        epoch: u64,
        role: Role,
        frames: bool,
        session_id: Option<String>,
        run_id: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
enum LegacyEvent {
    HelloAck { kind: ShimKind, child_pid: i32 },
}

#[test]
fn shim_negotiates_only_features_it_implements() {
    let session = Session::shell();

    // A controller from before negotiation attaches as before.
    let mut stream = UnixStream::connect(&session.socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let legacy = LegacyRequest::Hello {
        protocol: PROTOCOL,
        channel: session.channel.clone(),
        epoch: 1,
        role: Role::Controller,
        frames: false,
        session_id: Some(SESSION_ID.into()),
        run_id: None,
    };
    write_msg(&mut stream, &legacy).unwrap();
    let ack: LegacyEvent = read_msg(&mut BufReader::new(&stream)).unwrap().unwrap();
    let LegacyEvent::HelloAck { kind, child_pid } = ack;
    assert_eq!((kind, child_pid), (ShimKind::Pty, session.child().pid));

    // A viewer offering every feature gets none this shim lacks. Only a
    // display may own the terminal.
    let mut viewer = session.connect(Role::Viewer, true);
    assert_eq!(viewer.features, VIEWER_FEATURES);
    let headless = session.connect(Role::Viewer, false);
    assert_eq!(headless.features, INPUT_FEATURES);
    let mut controller = session.connect(Role::Controller, false);
    assert_eq!(
        controller.features,
        Features(INPUT_FEATURES.0 | Features::SIGNALS.0 | Features::SIGNAL_FOREGROUND.0)
    );
    viewer.until_row("the prompt", |r| r.starts_with("chasm$"));

    // The shell at its prompt is in the foreground itself: a signal for
    // its group is refused, never sent to the shell.
    let shell = session.child().pid;
    controller.send(&Request::SignalForeground {
        sig: libc::SIGINT,
        pgid: shell,
    });
    let refusal = loop {
        match controller.next().expect("Refused") {
            Event::Refused { reason, .. } => break reason,
            _ => continue,
        }
    };
    assert_eq!(refusal, Refusal::Unavailable);

    // Input needing a feature the client didn't negotiate is refused
    // without reaching the shell.
    let mut old = hello(&session.channel, Role::Viewer, true);
    if let Request::Hello { features, .. } = &mut old {
        *features = Features::EMPTY;
    }
    let mut old = Client::connect(&session.socket, &old);
    old.send(&Request::Input(InputEvent::ImeCommit {
        text: "echo ime".into(),
    }));
    old.send(&Request::Input(InputEvent::Key {
        key: Key::Char("x".into()),
        mods: Mods::default(),
        text: Some("x".into()),
        kind: KeyKind::Release,
        shifted_key: None,
        base_layout_key: None,
    }));
    for _ in 0..2 {
        let refusal = loop {
            match old.next().expect("Refused") {
                Event::Refused { reason, .. } => break reason,
                _ => continue,
            }
        };
        assert_eq!(refusal, Refusal::Unsupported);
    }
    // A negotiated IME commit is typed once; a release at a shell prompt
    // types nothing.
    viewer.send(&Request::Input(InputEvent::ImeCommit {
        text: "echo ime-".into(),
    }));
    viewer.send(&Request::Input(InputEvent::Key {
        key: Key::Char("x".into()),
        mods: Mods::default(),
        text: None,
        kind: KeyKind::Release,
        shifted_key: None,
        base_layout_key: None,
    }));
    viewer.type_line("$((1+1))");
    viewer.until_row("the echo", |r| r == "ime-2");
    let typed = viewer.screen.as_ref().unwrap().text();
    assert!(
        typed.iter().any(|r| r == "chasm$ echo ime-$((1+1))"),
        "the shell read something else: {typed:#?}"
    );
}

const SIZE_SCRIPT_ENV: &str = "CHASM_PTY_TEST_SIZE_SCRIPT";

#[test]
fn the_focused_viewer_owns_size_theme_and_clipboard() {
    let env = BTreeMap::from([(SIZE_SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(script("size_script"), env, (80, 24));
    let mut a = session.connect(Role::Viewer, true);
    let mut b = session.connect(Role::Viewer, true);
    let mut chasmd = session.connect(Role::Controller, false);
    // A viewer from before ownership.
    let mut legacy = hello(&session.channel, Role::Viewer, true);
    if let Request::Hello { features, .. } = &mut legacy {
        *features = Features::EMPTY;
    }
    let mut legacy = Client::connect(&session.socket, &legacy);
    for viewer in [&mut a, &mut b] {
        assert_eq!(viewer.features, VIEWER_FEATURES);
        viewer.until_event("not owning", |e| {
            matches!(e, Event::Ownership { owned: false })
        });
    }
    a.until_row("the script", |r| r == "READY");
    // A gray background, `v` in each channel.
    let theme = |v: u8| InputEvent::Theme {
        fg: Rgb::default(),
        bg: Rgb { r: v, g: v, b: v },
        cursor: Rgb::default(),
        ansi: None,
    };
    // Numbers the program's reports.
    let n = std::cell::Cell::new(0);
    let next = || {
        n.set(n.get() + 1);
        n.get()
    };
    // Has the program report its size, its pixel size queries and its
    // gray background.
    let report = |a: &mut Client, (cols, rows, w, h): (u16, u16, u16, u16), bg: u8| {
        let n = next();
        a.key(Key::Char("s".into()));
        let (xpix, ypix) = (cols * w, rows * h);
        let c = format!("{bg:02x}{bg:02x}");
        let want = format!(
            "SIZE#{n} {cols}x{rows} {xpix}x{ypix} \
             ^[4;{ypix};{xpix}t^[6;{h};{w}t^]11;rgb:{c}/{c}/{c}!"
        );
        a.until_row(&want, |r| r == want);
    };

    // Asking for a size or theme doesn't apply it before owning.
    a.send(&resize(100, 30, 9, 17));
    a.send(&Request::Input(theme(0x10)));
    b.send(&resize(90, 25, 8, 16));
    b.send(&Request::Input(theme(0x20)));
    b.sync();
    report(&mut a, (80, 24, 0, 0), 0x1e);
    // Focus makes A the owner and applies its size and theme.
    a.send(&Request::Input(InputEvent::Focus(true)));
    a.until_event("owning", |e| matches!(e, Event::Ownership { owned: true }));
    report(&mut a, (100, 30, 9, 17), 0x10);
    // Ownership moves to B with focus.
    b.send(&Request::Input(InputEvent::Focus(true)));
    b.until_event("owning", |e| matches!(e, Event::Ownership { owned: true }));
    a.until_event("losing", |e| matches!(e, Event::Ownership { owned: false }));
    report(&mut a, (90, 25, 8, 16), 0x20);
    // A pixel-only change reaches the PTY and the size queries.
    b.send(&resize(90, 25, 10, 20));
    b.sync();
    report(&mut a, (90, 25, 10, 20), 0x20);
    // Neither a former owner, a viewer that can't own nor the controller
    // sizes the terminal while B owns it.
    a.send(&resize(120, 40, 9, 17));
    a.sync();
    legacy.send(&resize(60, 20, 0, 0));
    legacy.sync();
    chasmd.send(&resize(50, 10, 0, 0));
    chasmd.until_event("the refusal", |e| {
        matches!(
            e,
            Event::Refused {
                reason: Refusal::Unsupported,
                ..
            }
        )
    });
    report(&mut a, (90, 25, 10, 20), 0x20);
    // Clipboard writes go to the owner only.
    a.key(Key::Char("c".into()));
    let copied = format!("COPIED#{}", next());
    for viewer in [&mut a, &mut b, &mut legacy] {
        viewer.until_row("the copy", |r| r == copied);
        viewer.sync();
    }
    chasmd.sync();
    assert_eq!(b.effects(), [&Effect::Clipboard("hi".into())]);
    for client in [&a, &legacy, &chasmd] {
        assert!(client.effects().is_empty(), "{:?}", client.events);
    }

    // When the owner leaves, the size stays, and viewers that can't own
    // get clipboard writes.
    drop(b);
    report(&mut a, (90, 25, 10, 20), 0x20);
    let deadline = Instant::now() + TIMEOUT;
    while legacy.effects().is_empty() {
        assert!(Instant::now() < deadline, "no clipboard write");
        a.key(Key::Char("c".into()));
        let copied = format!("COPIED#{}", next());
        legacy.until_row("the copy", |r| r == copied);
    }
    // A takes over with the size and theme it asked for last.
    a.send(&Request::Input(InputEvent::Focus(true)));
    a.until_event("owning", |e| matches!(e, Event::Ownership { owned: true }));
    report(&mut a, (120, 40, 9, 17), 0x10);
    assert!(a.effects().is_empty(), "{:?}", a.events);
    chasmd.sync();
    assert!(chasmd.effects().is_empty(), "{:?}", chasmd.events);
    a.key(Key::Char("q".into()));
    session.wait_exit();
}

#[test]
fn the_only_display_claims_size_and_theme_without_focus() {
    let env = BTreeMap::from([(SIZE_SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(script("size_script"), env, (80, 24));
    let theme = |v: u8| {
        Request::Input(InputEvent::Theme {
            fg: Rgb::default(),
            bg: Rgb { r: v, g: v, b: v },
            cursor: Rgb::default(),
            ansi: None,
        })
    };
    let viewer = |features| {
        let mut hello = hello(&session.channel, Role::Viewer, true);
        if let Request::Hello { features: f, .. } = &mut hello {
            *f = features;
        }
        Client::connect(&session.socket, &hello)
    };
    let n = std::cell::Cell::new(0);
    // Has the program report its size, pixel size queries and gray
    // background until they are `want`: a claim made when another client
    // leaves comes when the shim notices.
    let report = |c: &mut Client, (cols, rows, w, h): (u16, u16, u16, u16), bg: u8| {
        let (xpix, ypix) = (cols * w, rows * h);
        let gray = format!("{bg:02x}{bg:02x}");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            n.set(n.get() + 1);
            c.key(Key::Char("s".into()));
            let tag = format!("SIZE#{} ", n.get());
            let row = c.until_row(&tag, |r| r.starts_with(&tag));
            let want = format!(
                "{tag}{cols}x{rows} {xpix}x{ypix} \
                 ^[4;{ypix};{xpix}t^[6;{h};{w}t^]11;rgb:{gray}/{gray}/{gray}!"
            );
            if row == want {
                return;
            }
            assert!(Instant::now() < deadline, "{row:?}, not {want:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let gained = |c: &mut Client, want: u32| {
        n.set(n.get() + 1);
        c.key(Key::Char("f".into()));
        let want = format!("FOCUS#{} {want}", n.get());
        c.until_row(&want, |r| r == want);
    };
    let owned = |c: &Client| {
        (c.events.iter())
            .filter_map(|e| match e {
                Event::Ownership { owned } => Some(*owned),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    // A viewer that doesn't offer the claim sizes nothing unfocused, alone.
    let mut old = viewer(Features(Features::ALL.0 & !Features::CLAIM_GEOMETRY.0));
    assert!(!old.features.contains(Features::CLAIM_GEOMETRY));
    old.until_row("the script", |r| r == "READY");
    old.send(&resize(70, 20, 7, 14));
    old.sync();
    report(&mut old, (80, 24, 0, 0), 0x1e);
    drop(old);

    // The only display claims size and theme with its size, unfocused.
    let mut a = viewer(Features::ALL);
    assert!(a.features.contains(Features::CLAIM_GEOMETRY));
    a.send(&theme(0x10));
    a.send(&resize(100, 30, 9, 17));
    report(&mut a, (100, 30, 9, 17), 0x10);
    // A claim isn't ownership: no clipboard writes.
    a.key(Key::Char("c".into()));
    a.until_row("the copy", |r| r.starts_with("COPIED#"));
    n.set(n.get() + 1);
    a.sync();
    assert!(a.effects().is_empty(), "{:?}", a.events);
    // Nor a focus report.
    gained(&mut a, 0);

    // Neither a second display nor one that can't own displaces it.
    let mut b = viewer(Features::ALL);
    b.send(&resize(90, 25, 8, 16));
    b.send(&theme(0x20));
    b.sync();
    let mut legacy = viewer(Features::EMPTY);
    legacy.send(&resize(60, 20, 0, 0));
    legacy.sync();
    report(&mut a, (100, 30, 9, 17), 0x10);
    // A size it asks for while it holds the claim still applies.
    a.send(&resize(110, 35, 9, 17));
    report(&mut a, (110, 35, 9, 17), 0x10);
    drop(legacy);

    // Focus moves ownership as before; the claimant was never told it
    // owned, so it isn't told it lost.
    b.send(&Request::Input(InputEvent::Focus(true)));
    b.until_event("owning", |e| matches!(e, Event::Ownership { owned: true }));
    report(&mut a, (90, 25, 8, 16), 0x20);
    gained(&mut a, 1);
    a.key(Key::Char("c".into()));
    b.until_event("the copy", |e| {
        matches!(e, Event::Effect(Effect::Clipboard(_)))
    });
    n.set(n.get() + 1);

    // When the owner leaves, the display left claims with what it asked
    // for last, without asking again.
    drop(b);
    report(&mut a, (110, 35, 9, 17), 0x10);
    gained(&mut a, 1);
    a.sync();
    assert_eq!(owned(&a), [false]);
    assert!(a.effects().is_empty(), "{:?}", a.events);

    // Focus makes the claimant the owner.
    a.send(&Request::Input(InputEvent::Focus(true)));
    a.until_event("owning", |e| matches!(e, Event::Ownership { owned: true }));
    gained(&mut a, 2);
    a.key(Key::Char("c".into()));
    a.until_event("the copy", |e| {
        matches!(e, Event::Effect(Effect::Clipboard(_)))
    });
    a.key(Key::Char("q".into()));
    session.wait_exit();
}

/// Run on the shim's PTY by the tests above: on `s` reports the PTY's size
/// and its answers to the pixel size and background queries, with ESC as
/// `^` and BEL as `!`; on `c` copies `hi` (OSC 52); on `f` reports how many
/// times it was told the terminal gained focus.
#[test]
#[ignore = "a terminal program for another test"]
fn size_script() {
    if std::env::var(SIZE_SCRIPT_ENV).is_err() {
        return;
    }
    raw_mode();
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    let mut key = || {
        let mut byte = [0; 1];
        input.read_exact(&mut byte).unwrap();
        byte[0]
    };
    // Asks for focus reports, to count focus gains.
    out.write_all(b"\x1b[?1004h\x1b[2J\x1b[HREADY\r\n").unwrap();
    out.flush().unwrap();
    let mut gained = 0;
    for n in 1.. {
        let mut k = key();
        while k == 0x1b {
            match [key(), key()] {
                [b'[', b'I'] => gained += 1,
                [b'[', b'O'] => {}
                other => panic!("unexpected input {other:?}"),
            }
            k = key();
        }
        match k {
            b's' => {
                // SAFETY: fd 0 is the PTY; `ws` is a valid winsize.
                let ws = unsafe {
                    let mut ws = std::mem::zeroed::<libc::winsize>();
                    assert_eq!(libc::ioctl(0, libc::TIOCGWINSZ, &mut ws), 0);
                    ws
                };
                out.write_all(b"\x1b[14t\x1b[16t\x1b]11;?\x07").unwrap();
                out.flush().unwrap();
                let mut replies = Vec::new();
                while replies.iter().filter(|&&b| b == b't').count() < 2
                    || !replies.ends_with(b"\x07")
                {
                    replies.push(key());
                }
                let replies = String::from_utf8(replies)
                    .unwrap()
                    .replace('\x1b', "^")
                    .replace('\x07', "!");
                write!(
                    out,
                    "\x1b[2J\x1b[HSIZE#{n} {}x{} {}x{} {replies}\r\n",
                    ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel
                )
                .unwrap();
            }
            b'c' => write!(out, "\x1b]52;c;aGk=\x07\x1b[2J\x1b[HCOPIED#{n}\r\n").unwrap(),
            b'f' => write!(out, "\x1b[2J\x1b[HFOCUS#{n} {gained}\r\n").unwrap(),
            _ => std::process::exit(0),
        }
        out.flush().unwrap();
    }
}

const FLOOD_SCRIPT_ENV: &str = "CHASM_PTY_TEST_FLOOD_SCRIPT";

#[test]
fn input_to_a_program_not_reading_it_is_refused_and_output_continues() {
    let tmp = tempfile::tempdir().unwrap();
    let (gate, got) = (tmp.path().join("gate"), tmp.path().join("got"));
    let spec = format!("{}\n{}", gate.display(), got.display());
    let env = BTreeMap::from([(FLOOD_SCRIPT_ENV.to_owned(), spec)]);
    let mut session = Session::start(script("flood_script"), env, (80, 24));
    let mut viewer = session.connect(Role::Viewer, true);
    let mut chasmd = session.connect(Role::Controller, false);
    viewer.until_row("output", |r| r.starts_with("TICK"));

    // Sends `paste`; whether the shim refused it as overloaded. `GetRows`
    // marks where the paste's refusal would be.
    let send = |viewer: &mut Client, paste: String| -> bool {
        viewer.send(&Request::Input(InputEvent::Paste(paste)));
        viewer.send(&Request::GetRows {
            from_abs_line: 0,
            count: 0,
        });
        let mut refused = false;
        loop {
            match viewer.next().expect("Rows") {
                Event::Rows { .. } => return refused,
                Event::Refused { reason, .. } => {
                    assert_eq!(reason, Refusal::Unavailable);
                    refused = true;
                }
                _ => {}
            }
        }
    };
    let mut accepted = String::new();
    let mut refusals = 0;
    for k in 0..16u8 {
        let fill = char::from(b'a' + k).to_string().repeat(200 * 1024);
        let paste = format!("<{k}{fill}>");
        if send(&mut viewer, paste.clone()) {
            refusals += 1;
        } else {
            accepted.push_str(&paste);
        }
    }
    assert!(refusals > 0 && !accepted.is_empty(), "{refusals} refused");
    // A paste over the limit is refused whatever the queue holds.
    viewer.send(&Request::Input(InputEvent::Paste(
        "x".repeat(256 * 1024 + 1),
    )));
    viewer.until_event("the refusal", |e| {
        matches!(
            e,
            Event::Refused {
                reason: Refusal::BadRequest,
                ..
            }
        )
    });

    // Output keeps being read, and chasmd keeps hearing of it.
    let activity = |chasmd: &mut Client| match chasmd.until_event("activity", |e| {
        matches!(e, Event::Meta(Meta::Activity { .. }))
    }) {
        Event::Meta(Meta::Activity { out_offset }) => out_offset,
        _ => unreachable!(),
    };
    let first = activity(&mut chasmd);
    assert!(activity(&mut chasmd) > first);
    viewer.until_row("later output", |r| r.starts_with("TICK"));

    // Once the program reads, it gets every accepted byte once, in order.
    fs::write(&gate, "").unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while send(&mut viewer, "END".into()) {
        assert!(Instant::now() < deadline, "input still refused");
        std::thread::sleep(Duration::from_millis(50));
    }
    accepted.push_str("END");
    viewer.until_row("the end", |r| r == "DONE");
    let got = fs::read_to_string(&got).unwrap();
    assert!(
        got == accepted,
        "got {} bytes, accepted {}",
        got.len(),
        accepted.len()
    );
    session.wait_exit();
}

/// Run on the shim's PTY by the test above: writes output without reading
/// input until the gate file exists, then saves its input up to `END`.
#[test]
#[ignore = "a terminal program for another test"]
fn flood_script() {
    let Ok(spec) = std::env::var(FLOOD_SCRIPT_ENV) else {
        return;
    };
    let (gate, got) = spec.split_once('\n').unwrap();
    raw_mode();
    let mut out = std::io::stdout().lock();
    for n in 0.. {
        if Path::new(gate).exists() {
            break;
        }
        write!(out, "TICK {n}\r\n").unwrap();
        out.flush().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut input = std::io::stdin().lock();
    let mut read = Vec::new();
    let mut buf = [0; 64 * 1024];
    while !read.ends_with(b"END") {
        let n = input.read(&mut buf).unwrap();
        assert!(n > 0, "input ended");
        read.extend_from_slice(&buf[..n]);
    }
    fs::write(got, &read).unwrap();
    out.write_all(b"DONE\r\n").unwrap();
    out.flush().unwrap();
}

/// A program changes modes and colors without touching cell text, links
/// text it already printed, then resets everything. Viewers attached all
/// along, with and without palette resets in deltas, agree at each step
/// with one attaching fresh.
#[test]
fn modes_colors_and_links_reach_live_and_fresh_viewers() {
    let argv = vec![
        std::env::current_exe()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        "--exact".into(),
        "frames_script".into(),
        "--ignored".into(),
    ];
    let env = BTreeMap::from([(FRAMES_SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(argv, env, (40, 6));
    let legacy_hello = |features| Request::Hello {
        protocol: PROTOCOL,
        channel: session.channel.clone(),
        epoch: 1,
        role: Role::Viewer,
        frames: true,
        session_id: Some(SESSION_ID.into()),
        run_id: None,
        features,
    };
    let mut live = session.connect(Role::Viewer, true);
    let mut legacy = Client::connect(&session.socket, &legacy_hello(Features::EMPTY));
    assert_eq!(live.features, VIEWER_FEATURES);
    assert_eq!(legacy.features, Features::EMPTY);
    let ready = |s: &Screen| s.row_text(1) == "READY";
    let ready_cursor = live.until("the script", ready).cursor;
    legacy.until("the script", ready);

    let rgb = |r, g, b| Some(Rgb { r, g, b });
    let colors = DefaultColors {
        fg: rgb(0x10, 0x20, 0x30),
        bg: rgb(0x40, 0x50, 0x60),
        cursor: rgb(0x70, 0x80, 0x90),
    };
    let modes = Modes(
        Modes::MOUSE_DRAG
            | Modes::MOUSE_SGR
            | Modes::BRACKETED_PASTE
            | Modes::FOCUS_REPORTING
            | Modes::ALTERNATE_SCROLL,
    );
    let uri = "https://example.com/a";
    let linked = |s: &Screen| {
        let ids: Vec<_> = s.rows[0].cells[..5].iter().map(|c| c.link).collect();
        ids[4].is_none()
            && ids[..4].iter().all(|id| *id == ids[0])
            && ids[0].is_some_and(|id| s.links.get(&id).is_some_and(|u| u == uri))
    };
    type Done<'a> = &'a dyn Fn(&Screen) -> bool;
    let steps: [(char, Done); 3] = [
        ('a', &|s: &Screen| {
            s.modes == Some(modes)
                && s.default_colors == colors
                && s.palette.get(&1) == rgb(0xaa, 0xbb, 0xcc).as_ref()
        }),
        ('b', &|s: &Screen| linked(s) && s.cursor == ready_cursor),
        ('c', &|s: &Screen| {
            s.cursor == ready_cursor
                && s.modes == Some(Modes(Modes::ALTERNATE_SCROLL))
                && s.default_colors == DefaultColors::default()
                && s.palette.is_empty()
                && s.links.is_empty()
                && s.rows[0].cells.iter().all(|c| c.link.is_none())
        }),
    ];
    for (key, done) in steps {
        let frames = live.frames;
        live.key(Key::Char(key.to_string()));
        let state = live.until(&format!("step {key}"), done);
        assert!(live.frames > frames);
        assert_eq!(state.row_text(0), "LINK HERE");
        let legacy_state = legacy.until(&format!("legacy {key}"), done);
        assert_eq!(state, legacy_state, "legacy {key}");
        let mut fresh = session.connect(Role::Viewer, true);
        let fresh_state = fresh.until(&format!("fresh {key}"), |_| true);
        assert_eq!(state, fresh_state, "fresh {key}");
    }
    live.key(Key::Char("d".into()));
    while live.next().is_some() {}
    session.wait_exit();
}

/// Run on the shim's PTY by the test above: each key sends one step.
#[test]
#[ignore = "a terminal program for another test"]
fn frames_script() {
    if std::env::var(FRAMES_SCRIPT_ENV).is_err() {
        return;
    }
    // SAFETY: fd 0 is the PTY; `raw` is a valid termios.
    unsafe {
        let mut raw = std::mem::zeroed::<libc::termios>();
        assert_eq!(libc::tcgetattr(0, &mut raw), 0);
        libc::cfmakeraw(&mut raw);
        assert_eq!(libc::tcsetattr(0, libc::TCSANOW, &raw), 0);
    }
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    out.write_all(b"\x1b[2J\x1b[HLINK HERE\r\nREADY").unwrap();
    out.flush().unwrap();
    loop {
        let mut byte = [0; 1];
        input.read_exact(&mut byte).unwrap();
        let step: &[u8] = match byte[0] {
            b'a' => {
                b"\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?1004h\
                  \x1b]10;#102030\x07\x1b]11;#405060\x07\x1b]12;#708090\x07\x1b]4;1;#aabbcc\x07"
            }
            b'b' => b"\x1b7\x1b[1;1H\x1b]8;id=a;https://example.com/a\x07LINK\x1b]8;;\x07\x1b8",
            b'c' => {
                b"\x1b[?1002l\x1b[?1006l\x1b[?2004l\x1b[?1004l\
                  \x1b]110\x07\x1b]111\x07\x1b]112\x07\x1b]104\x07\x1b7\x1b[1;1HLINK\x1b8"
            }
            _ => std::process::exit(0),
        };
        out.write_all(step).unwrap();
        out.flush().unwrap();
    }
}

const KEYS_SCRIPT_ENV: &str = "CHASM_PTY_TEST_KEYS_SCRIPT";

/// A program pushes and pops kitty keyboard flags and records the bytes
/// the same keys produce under each.
#[test]
fn keys_encode_against_the_current_kitty_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap().to_owned();
    let env = BTreeMap::from([(KEYS_SCRIPT_ENV.to_owned(), dir)]);
    let mut session = Session::start(script("keys_script"), env, (80, 24));
    let mut viewer = session.connect(Role::Viewer, true);
    assert!(viewer.features.contains(INPUT_FEATURES));

    let key = |key: Key, mods: u8, text: Option<&str>, kind, alternates: (_, _)| {
        Request::Input(InputEvent::Key {
            key,
            mods: Mods(mods),
            text: text.map(Into::into),
            kind,
            shifted_key: alternates.0,
            base_layout_key: alternates.1,
        })
    };
    use KeyKind::*;
    let none = (None, None);
    let a = || Key::Char("a".into());
    let cyr = || Key::Char("с".into());
    let sequence = [
        key(a(), 0, Some("a"), Press, none),
        key(a(), 0, Some("a"), Repeat, none),
        key(a(), 0, None, Release, none),
        key(a(), Mods::SHIFT, Some("A"), Press, (Some('A'), None)),
        key(a(), Mods::SHIFT, None, Release, (Some('A'), None)),
        key(cyr(), Mods::CTRL, None, Press, (Some('С'), Some('c'))),
        key(cyr(), Mods::CTRL, None, Repeat, (Some('С'), Some('c'))),
        key(cyr(), Mods::CTRL, None, Release, (Some('С'), Some('c'))),
        key(Key::Enter, 0, None, Press, none),
        key(Key::Enter, 0, None, Release, none),
        key(Key::Enter, Mods::SHIFT, None, Press, none),
        key(Key::Enter, Mods::SHIFT, None, Release, none),
        key(Key::Up, 0, None, Press, none),
        key(Key::Up, 0, None, Repeat, none),
        key(Key::Up, 0, None, Release, none),
        key(Key::Escape, 0, None, Press, none),
        key(Key::Escape, 0, None, Release, none),
        Request::Input(InputEvent::ImeCommit {
            text: "日本\n".into(),
        }),
        Request::Input(InputEvent::Paste("p".into())),
        // Ends the phase's recording.
        Request::Input(InputEvent::ImeCommit { text: "|".into() }),
    ];
    let legacy = "aaA\x03\x03\r\r\x1b[A\x1b[A\x1b日本\np";
    let events = concat!(
        "aa\x1b[97;1:3u",
        "A\x1b[97;2:3u",
        "\x03\x1b[1089;5:2u\x1b[1089;5:3u",
        "\r",
        "\r\x1b[13;2:3u",
        "\x1b[A\x1b[1;1:2A\x1b[1;1:3A",
        "\x1b\x1b[27;1:3u",
        "日本\np",
    );
    let disambiguate = concat!(
        "aa\x1b[97;1:3u",
        "A\x1b[97;2:3u",
        "\x1b[1089;5u\x1b[1089;5:2u\x1b[1089;5:3u",
        "\r",
        "\x1b[13;2u\x1b[13;2:3u",
        "\x1b[A\x1b[1;1:2A\x1b[1;1:3A",
        "\x1b[27u\x1b[27;1:3u",
        "日本\np",
    );
    let all = concat!(
        "\x1b[97;1;97u\x1b[97;1:2;97u\x1b[97;1:3u",
        "\x1b[97:65;2;65u\x1b[97:65;2:3u",
        "\x1b[1089::99;5u\x1b[1089::99;5:2u\x1b[1089::99;5:3u",
        "\x1b[13u\x1b[13;1:3u",
        "\x1b[13;2u\x1b[13;2:3u",
        "\x1b[A\x1b[1;1:2A\x1b[1;1:3A",
        "\x1b[27u\x1b[27;1:3u",
        "日本\n\x1b[200~p\x1b[201~",
    );
    // The flags the program reports after each push or pop, and what the
    // sequence produces under them.
    let phases = [
        (0, legacy),
        (3, disambiguate),
        (31, all),
        (3, disambiguate),
        (2, events),
        (0, legacy),
    ];
    for (n, (flags, _)) in phases.iter().enumerate() {
        let ready = format!("PHASE {n} FLAGS {flags}");
        viewer.until_row(&ready, |r| r == ready);
        for request in &sequence {
            viewer.send(request);
        }
    }
    viewer.until_row("the end", |r| r == "DONE");
    session.wait_exit();
    for (n, (_, want)) in phases.iter().enumerate() {
        let got = fs::read(tmp.path().join(format!("phase{n}"))).unwrap();
        assert_eq!(String::from_utf8_lossy(&got), *want, "phase {n}");
    }
}

/// Run on the shim's PTY by the test above: sets kitty keyboard flags for
/// each phase, reports them, and saves its input up to `|` in the
/// directory named by the environment.
#[test]
#[ignore = "a terminal program for another test"]
fn keys_script() {
    let Ok(dir) = std::env::var(KEYS_SCRIPT_ENV) else {
        return;
    };
    raw_mode();
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    let mut read_until = |end: u8| {
        let mut read = Vec::new();
        let mut byte = [0; 1];
        while read.last() != Some(&end) {
            input.read_exact(&mut byte).unwrap();
            read.push(byte[0]);
        }
        read.pop();
        read
    };
    let setups = [
        "",
        "\x1b[>3u",
        "\x1b[>31u\x1b[?2004h",
        "\x1b[<u\x1b[?2004l",
        "\x1b[>2u",
        "\x1b[<2u",
    ];
    for (n, setup) in setups.iter().enumerate() {
        write!(out, "{setup}\x1b[?u").unwrap();
        out.flush().unwrap();
        let reply = read_until(b'u');
        let flags = String::from_utf8(reply).unwrap();
        let flags = flags.trim_start_matches("\x1b[?");
        write!(out, "\x1b[2J\x1b[HPHASE {n} FLAGS {flags}\r\n").unwrap();
        out.flush().unwrap();
        fs::write(Path::new(&dir).join(format!("phase{n}")), read_until(b'|')).unwrap();
    }
    out.write_all(b"DONE\r\n").unwrap();
    out.flush().unwrap();
}

const HISTORY_SCRIPT_ENV: &str = "CHASM_PTY_TEST_HISTORY_SCRIPT";

/// A page of history as a viewer gets it.
struct Page {
    from: u64,
    evicted_before: u64,
    history_gen: Option<u64>,
    text: Vec<String>,
    rows: Vec<chasm_shim_protocol::Row>,
    links: Vec<chasm_shim_protocol::Hyperlink>,
}

impl Client {
    fn page(&mut self, from_abs_line: u64, count: u32) -> Page {
        self.send(&Request::GetRows {
            from_abs_line,
            count,
        });
        let Event::Rows {
            from_abs_line: from,
            evicted_before,
            rows,
            history_gen,
            links,
        } = self.until_event("Rows", |e| matches!(e, Event::Rows { .. }))
        else {
            unreachable!()
        };
        let text = rows
            .iter()
            .map(|r| {
                let s: String = r.cells.iter().map(|c| c.text.as_str()).collect();
                s.trim_end().to_owned()
            })
            .collect();
        Page {
            from,
            evicted_before,
            history_gen,
            text,
            rows,
            links,
        }
    }
}

/// A shell's numbered, wrapped and linked output stays pageable while a
/// full-screen program runs on the alternate screen and keeps taking keys.
/// A resize renumbers it: a page asked for under the old numbering comes
/// back under a new generation, so a viewer drops it. Leaving the alternate
/// screen keeps the generation; a clear starts a new one; eviction moves
/// the start without one.
#[test]
fn primary_history_is_paged_while_the_alternate_screen_is_live() {
    let env = BTreeMap::from([(HISTORY_SCRIPT_ENV.to_owned(), "1".to_owned())]);
    let mut session = Session::start(script("history_script"), env, (20, 5));
    let mut viewer = session.connect(Role::Viewer, true);
    let screen = viewer.until("the alternate screen", |s| s.row_text(0) == "ALT-READY");
    assert!(screen.alt_screen);
    let gen1 = screen.history_gen;
    assert!(gen1.is_some());
    let (start, len) = (screen.history_start, screen.history_len);

    let page = viewer.page(start, 1000);
    assert_eq!((page.from, page.history_gen), (start, gen1));
    assert_eq!(page.text.len() as u64, len);
    for n in 0..30 {
        let line = format!("line-{n:02}");
        assert!(
            page.text.contains(&line),
            "{line} missing: {:#?}",
            page.text
        );
    }
    assert!(
        !page.text.iter().any(|r| r.contains("ALT")),
        "{:#?}",
        page.text
    );
    let wrapped = page
        .text
        .iter()
        .position(|r| r == "wrapped-0123456789ab")
        .unwrap();
    assert!(page.rows[wrapped].wrapped);
    assert_eq!(page.text[wrapped + 1], "cdef");
    let linked = page.text.iter().position(|r| r == "line-07").unwrap();
    let id = page.rows[linked].cells[0].link.expect("linked");
    let uri = page
        .links
        .iter()
        .find(|l| l.id == id)
        .map(|l| l.uri.as_str());
    assert_eq!(uri, Some("https://example.com/7"));
    // Past the scrollback nothing comes back: the alternate screen isn't
    // history.
    let page = viewer.page(start + len, 1000);
    assert!(page.rows.is_empty() && page.from == start + len);

    // The program still takes keys.
    viewer.key(Key::Char("k".into()));
    viewer.until_row("the program's answer", |r| r == "ALT-KEY");

    // Resize, then ask for a page by the numbers seen before it.
    viewer.send(&Request::Input(InputEvent::Focus(true)));
    viewer.until_event("ownership", |e| {
        matches!(e, Event::Ownership { owned: true, .. })
    });
    viewer.send(&resize(30, 6, 0, 0));
    let stale = viewer.page(start, 1000);
    assert_ne!(stale.history_gen, gen1, "a stale page must not match");
    assert!(stale.from >= start + len + 5, "old numbers named new rows");
    let screen = viewer.until("the resize", |s| s.size == (30, 6));
    assert!(screen.alt_screen);
    assert_eq!(screen.history_gen, stale.history_gen);
    let gen2 = screen.history_gen;
    let page = viewer.page(screen.history_start, 1000);
    assert_eq!(page.history_gen, gen2);
    // Reflowed to the new width.
    assert!(
        page.text.contains(&"wrapped-0123456789abcdef".to_owned()),
        "{:#?}",
        page.text
    );

    // Leaving keeps the generation and pages the shell's screen again.
    viewer.key(Key::Char("x".into()));
    let screen = viewer.until("the primary screen", |s| {
        !s.alt_screen && s.row_text(5) == "BACK"
    });
    assert_eq!(screen.history_gen, gen2);
    let page = viewer.page(screen.history_start, 1000);
    assert_eq!(page.text.last().map(String::as_str), Some("BACK"));

    // A clear starts a generation.
    viewer.key(Key::Char("c".into()));
    let screen = viewer.until("the clear", |s| s.history_gen != gen2);
    assert_eq!(screen.history_len, 0);
    let gen3 = screen.history_gen;
    let page = viewer.page(0, 1000);
    assert_eq!(page.from, screen.history_start);
    // Only the screen is left.
    assert_eq!(page.text.len(), 6, "{:#?}", page.text);
    assert!(!page.text.contains(&"line-00".to_owned()));

    // Eviction doesn't. Each flood line scrolls one up from the bottom
    // row, so line `flood-n` is numbered `cleared + 6 + n`.
    let cleared = screen.history_start;
    viewer.key(Key::Char("f".into()));
    let screen = viewer.until("the flood", |s| s.row_text(5) == "FLOODED");
    assert_eq!(screen.history_gen, gen3);
    assert_eq!(screen.history_len, chasm_shim::vt::HISTORY as u64);
    let flood = |n: u64| format!("flood-{n}");
    let page = viewer.page(0, 1);
    assert_eq!(
        (page.from, page.evicted_before),
        (screen.history_start, screen.history_start)
    );
    assert_eq!(page.text[0], flood(screen.history_start - cleared - 6));
    let newest = screen.history_start + screen.history_len - 1;
    assert_eq!(viewer.page(newest, 1).text[0], flood(newest - cleared - 6));

    viewer.key(Key::Char("q".into()));
    while viewer.next().is_some() {}
    session.wait_exit();
}

/// Run on the shim's PTY by the test above: prints shell-like output, then
/// runs as a full-screen program until told to leave.
#[test]
#[ignore = "a terminal program for another test"]
fn history_script() {
    if std::env::var(HISTORY_SCRIPT_ENV).is_err() {
        return;
    }
    raw_mode();
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    out.write_all(b"\x1b[2J\x1b[H").unwrap();
    for n in 0..30 {
        if n == 7 {
            write!(
                out,
                "\x1b]8;;https://example.com/7\x07line-07\x1b]8;;\x07\r\n"
            )
            .unwrap();
        } else {
            write!(out, "line-{n:02}\r\n").unwrap();
        }
    }
    out.write_all(b"wrapped-0123456789abcdef\r\n").unwrap();
    for n in 30..40 {
        write!(out, "line-{n:02}\r\n").unwrap();
    }
    out.write_all(b"\x1b[?1049h\x1b[HALT-READY").unwrap();
    out.flush().unwrap();
    loop {
        let mut byte = [0; 1];
        input.read_exact(&mut byte).unwrap();
        match byte[0] {
            b'k' => out.write_all(b"\x1b[2;1HALT-KEY").unwrap(),
            b'x' => out.write_all(b"\x1b[?1049lBACK").unwrap(),
            b'c' => out.write_all(b"\x1b[3J").unwrap(),
            b'f' => {
                for n in 0..chasm_shim::vt::HISTORY + 100 {
                    write!(out, "\r\nflood-{n}").unwrap();
                }
                out.write_all(b"\r\nFLOODED").unwrap();
            }
            _ => std::process::exit(0),
        }
        out.flush().unwrap();
    }
}
