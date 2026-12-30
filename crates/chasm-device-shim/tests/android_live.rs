//! Live macOS end-to-end and break tests for `AndroidDevice` against a
//! disposable headless Android emulator.
//!
//! Run only on macOS when `CHASM_LIVE_*` env vars point to a prepared
//! disposable emulator environment (managed under `mac-emulator.lock`).

#![cfg(target_os = "macos")]

use std::env;
use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::{Channel, ChannelPaths};
use chasm_device_protocol::journal::{Cursor, Entry, Item, JournalReader, MediaEntry};
use chasm_device_protocol::run::{self, BackendIntent, INTENT, Intent, Limits, MEDIA_DIR};
use chasm_device_protocol::{
    Act, Action, Actor, Button, Event, Features, Hello, InputEvent, Orientation, PROTOCOL, Point,
    Press, Request, RequestId, Role, Stop, Target, TouchPhase, TypedText, read_msg, write_gated,
};
use chasm_device_shim::android::{AndroidDevice, AndroidLaunch};
use chasm_device_shim::{Backend, BackendError};
use chasm_run::session_dir;

fn env_var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("missing env var {name}"))
}

fn run_adb(
    sdk_root: &Path,
    launch_home: &Path,
    avd_home: &Path,
    serial: &str,
    args: &[&str],
) -> String {
    let out = Command::new(sdk_root.join("platform-tools/adb"))
        .env("HOME", launch_home)
        .env("ANDROID_HOME", sdk_root)
        .env("ANDROID_SDK_ROOT", sdk_root)
        .env("ANDROID_AVD_HOME", avd_home)
        .env("ANDROID_EMULATOR_HOME", launch_home.join(".android"))
        .env("ANDROID_USER_HOME", launch_home.join(".android"))
        .args(["-s", serial])
        .args(args)
        .output()
        .expect("adb command");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct LiveClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl LiveClient {
    fn connect(
        socket: &Path,
        channel: &str,
        device_id: &str,
        run_id: &str,
        role: Role,
        epoch: u64,
    ) -> Self {
        let stream = UnixStream::connect(socket).expect("connect shim socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        let mut client = Self {
            writer: stream,
            reader,
        };
        client.send(&Request::Hello(Hello {
            protocol: PROTOCOL,
            channel: channel.to_owned(),
            device_id: device_id.to_owned(),
            run_id: run_id.to_owned(),
            role,
            epoch,
            features: Features::ALL,
        }));
        let welcome = client.event();
        assert!(
            matches!(welcome, Event::Welcome(_)),
            "expected Welcome, got {welcome:?}"
        );
        client
    }

    fn send(&mut self, req: &Request) {
        write_gated(&mut self.writer, Features::ALL, req).expect("write request");
    }

    fn event(&mut self) -> Event {
        read_msg(&mut self.reader)
            .expect("read event")
            .expect("stream closed")
    }

    fn wait_for<T>(&mut self, mut pred: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            let ev = self.event();
            if let Some(val) = pred(ev) {
                return val;
            }
        }
        panic!("timed out waiting for expected shim event");
    }
}

#[test]
#[ignore = "live macOS Android emulator break test"]
fn live_android_shim_end_to_end_and_break_tests() {
    let sdk_root = PathBuf::from(env_var("CHASM_LIVE_SDK_ROOT"));
    let launch_home = PathBuf::from(env_var("CHASM_LIVE_LAUNCH_HOME"));
    let avd_home = PathBuf::from(env_var("CHASM_LIVE_AVD_HOME"));
    let avd_name = env_var("CHASM_LIVE_AVD_NAME");
    let avd_dir = PathBuf::from(env_var("CHASM_LIVE_AVD_DIR"));
    let adb_serial = env_var("CHASM_LIVE_ADB_SERIAL");
    let grpc_port: u16 = env_var("CHASM_LIVE_GRPC_PORT").parse().unwrap();
    let pid: u32 = env_var("CHASM_LIVE_EMU_PID").parse().unwrap();
    let start_us: u64 = env::var("CHASM_LIVE_EMU_START_US")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v != 0)
        .unwrap_or_else(|| chasm_run::sample::start_us(pid as i32).expect("emulator start_us"));

    let run_dir = tempfile::tempdir().expect("temp run dir");
    let channel_name = format!("live-{}", std::process::id());
    let channel = Channel::parse(&channel_name).unwrap();
    let paths = ChannelPaths::for_channel(channel).unwrap();

    let launch = AndroidLaunch {
        avd_name: avd_name.clone(),
        avd_dir: avd_dir.clone(),
        avd_home: avd_home.clone(),
        sdk_root: sdk_root.clone(),
        adb_serial: adb_serial.clone(),
        adb_port: None,
        adb_server_pid: None,
        adb_server_start_us: None,
        grpc_port,
        pid,
        start_us,
        launch_home: launch_home.clone(),
        run_dir: run_dir.path().to_path_buf(),
    };

    // 1. Verify ownership rejection when AVD name mismatches.
    let mut bad_launch = launch.clone();
    bad_launch.avd_name = "wrong_avd".to_owned();
    let bad_dev = AndroidDevice::open(bad_launch, true, &Default::default()).expect("open");
    assert_eq!(
        bad_dev.input(&InputEvent::Button {
            button: Button::Back,
            phase: Press::Down,
        }),
        Err(BackendError::NoDevice)
    );

    // 2. Start real `chasm_device_shim::run` with `BackendIntent::AndroidEmulator`.
    let device_id = "android-live-test".to_owned();
    let run_id = "run-1".to_owned();
    let intent = Intent {
        device_id: device_id.clone(),
        run_id: run_id.clone(),
        channel: channel_name.clone(),
        backend: BackendIntent::AndroidEmulator {
            avd_name: avd_name.clone(),
            avd_dir: avd_dir.clone(),
            avd_home: avd_home.clone(),
            sdk_root: sdk_root.clone(),
            adb_serial: adb_serial.clone(),
            adb_port: None,
            adb_server_pid: None,
            adb_server_start_us: None,
            grpc_port,
            pid,
            start_us,
            launch_home: launch_home.clone(),
        },
        limits: Limits::default(),
        user_away_ms: 30_000,
        fresh: true,
        locked: false,
        about: Default::default(),
    };
    session_dir::write_json_atomic(run_dir.path(), INTENT, &intent).unwrap();

    let shim_dir = run_dir.path().to_path_buf();
    let shim_thread = thread::spawn(move || {
        chasm_device_shim::run(&shim_dir, || Ok(())).expect("shim run");
    });

    let socket_path = run::socket_path(&paths, &device_id, &run_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !socket_path.exists() {
        assert!(Instant::now() < deadline, "shim socket did not appear");
        thread::sleep(Duration::from_millis(100));
    }

    let mut daemon = LiveClient::connect(
        &socket_path,
        &channel_name,
        &device_id,
        &run_id,
        Role::Daemon,
        1,
    );

    // 3. Wait for UiTree from persistent guest DEX helper.
    println!("[live] waiting for Android UiTree...");
    let tree_deadline = Instant::now() + Duration::from_secs(25);
    let mut req_id = 1u64;
    let tree = loop {
        let id = req_id;
        req_id += 1;
        daemon.send(&Request::Tree {
            req: id,
            offscreen: false,
        });
        let res = daemon.wait_for(|ev| match ev {
            Event::Tree { req, tree } if req == id => Some(Ok(tree)),
            Event::Refused {
                request: Some(RequestId::Req(r)),
                detail,
                ..
            } if r == id => Some(Err(detail)),
            _ => None,
        });
        match res {
            Ok(t) if !t.nodes.is_empty() => break t,
            other if Instant::now() < tree_deadline => {
                println!("[live] waiting for tree: {other:?}");
                thread::sleep(Duration::from_millis(500));
            }
            other => panic!("tree failed: {other:?}"),
        }
    };
    println!(
        "[live] got UiTree: app={:?}, nodes={}",
        tree.app,
        tree.nodes.len()
    );

    // 4. Live PNG still via Capture::start_external (MMAP) -> verify PNG file!
    let shot_id = req_id;
    req_id += 1;
    daemon.send(&Request::Screenshot { req: shot_id });
    let shot_file = daemon.wait_for(|ev| match ev {
        Event::Screenshot { req, file } if req == shot_id => Some(file),
        Event::Refused {
            request: Some(RequestId::Req(r)),
            detail,
            ..
        } if r == shot_id => panic!("screenshot refused: {detail}"),
        _ => None,
    });
    let png = fs::read(run_dir.path().join(MEDIA_DIR).join(&shot_file)).expect("read png");
    assert!(png.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
    println!(
        "[live] screenshot PNG ok: {shot_file} ({} bytes)",
        png.len()
    );

    // 5. Open Android Settings and wait for its content to load, then test
    //    Tap + Unicode Type (`Zürich 😀`) + secret Type.
    run_adb(
        &sdk_root,
        &launch_home,
        &avd_home,
        &adb_serial,
        &["shell", "am", "start", "-a", "android.settings.SETTINGS"],
    );

    let agent = Actor::Agent {
        session: "live-agent".to_owned(),
        turn: Some("t1".to_owned()),
    };

    let settings_deadline = Instant::now() + Duration::from_secs(12);
    let settings_tree = loop {
        let st_id = req_id;
        req_id += 1;
        daemon.send(&Request::Tree {
            req: st_id,
            offscreen: false,
        });
        let t = daemon.wait_for(|ev| match ev {
            Event::Tree { req, tree } if req == st_id => Some(tree),
            _ => None,
        });
        let has_search = t.nodes.iter().any(|n| {
            n.element
                .label
                .as_deref()
                .is_some_and(|l| l.to_ascii_lowercase().contains("search"))
                || n.element
                    .identifier
                    .as_deref()
                    .is_some_and(|id| id.to_ascii_lowercase().contains("search"))
        });
        let in_settings = t.app.as_deref() == Some("com.android.settings");
        if (in_settings && has_search) || Instant::now() >= settings_deadline {
            break t;
        }
        thread::sleep(Duration::from_millis(500));
    };
    println!(
        "[live] Settings tree: app={:?}, nodes={}",
        settings_tree.app,
        settings_tree.nodes.len()
    );

    let mut act_id = 1u128;
    let search_target = settings_tree
        .nodes
        .iter()
        .find(|n| {
            n.element
                .label
                .as_deref()
                .is_some_and(|l| l.to_ascii_lowercase().contains("search"))
                || n.element
                    .identifier
                    .as_deref()
                    .is_some_and(|id| id.to_ascii_lowercase().contains("search"))
        })
        .map(|n| Target::Element(n.element.clone()));
    if search_target.is_none() {
        let labels: Vec<_> = settings_tree
            .nodes
            .iter()
            .filter_map(|n| {
                n.element
                    .label
                    .as_deref()
                    .or(n.element.identifier.as_deref())
            })
            .take(15)
            .collect();
        println!("[live] Settings sample nodes: {labels:?}");
    }

    if let Some(target) = search_target {
        let id = act_id;
        act_id += 1;
        daemon.send(&Request::Act(Box::new(Act {
            id,
            actor: agent.clone(),
            action: Action::Tap {
                target,
                hold_ms: None,
            },
            expect: None,
            limit_ms: Some(5000),
            step: None,
        })));
        let tap_res = daemon.wait_for(|ev| match ev {
            Event::ActDone { id: eid, result } if eid == id => Some(result),
            _ => None,
        });
        println!("[live] tap search result: stop={:?}", tap_res.stop);
        thread::sleep(Duration::from_millis(800));

        // Type Unicode `Zürich 😀` via ACTION_SET_TEXT.
        let id = act_id;
        act_id += 1;
        daemon.send(&Request::Act(Box::new(Act {
            id,
            actor: agent.clone(),
            action: Action::Type {
                target: None,
                text: TypedText("Zürich 😀".to_owned()),
                replace: true,
                secret: false,
            },
            expect: None,
            limit_ms: Some(5000),
            step: None,
        })));
        let type_res = daemon.wait_for(|ev| match ev {
            Event::ActDone { id: eid, result } if eid == id => Some(result),
            _ => None,
        });
        println!(
            "[live] type Unicode result: stop={:?}, typed={:?}",
            type_res.stop, type_res.typed
        );

        // Break test: type a secret with `secret: true` and verify it NEVER leaks into journal!
        let id = act_id;
        act_id += 1;
        daemon.send(&Request::Act(Box::new(Act {
            id,
            actor: agent.clone(),
            action: Action::Type {
                target: None,
                text: TypedText("ChasmSecret99!".to_owned()),
                replace: true,
                secret: true,
            },
            expect: None,
            limit_ms: Some(5000),
            step: None,
        })));
        let secret_res = daemon.wait_for(|ev| match ev {
            Event::ActDone { id: eid, result } if eid == id => Some(result),
            _ => None,
        });
        println!("[live] secret type result: stop={:?}", secret_res.stop);
    }

    // 6. Back button & Rotate (LandscapeLeft -> Portrait).
    for action in [
        Action::Button {
            button: Button::Back,
        },
        Action::Rotate {
            to: Orientation::LandscapeLeft,
        },
        Action::Rotate {
            to: Orientation::Portrait,
        },
    ] {
        let id = act_id;
        act_id += 1;
        daemon.send(&Request::Act(Box::new(Act {
            id,
            actor: agent.clone(),
            action: action.clone(),
            expect: None,
            limit_ms: Some(5000),
            step: None,
        })));
        let res = daemon.wait_for(|ev| match ev {
            Event::ActDone { id: eid, result } if eid == id => Some(result),
            _ => None,
        });
        println!("[live] action {action:?} -> stop={:?}", res.stop);
    }

    // 7. Break test: Takeover mid-action (agent slow drag interrupted by viewer user touch).
    let viewer_sock = socket_path.clone();
    let viewer_ch = channel_name.clone();
    let viewer_dev = device_id.clone();
    let viewer_run = run_id.clone();
    let takeover_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(250));
        let mut viewer = LiveClient::connect(
            &viewer_sock,
            &viewer_ch,
            &viewer_dev,
            &viewer_run,
            Role::Viewer,
            0,
        );
        viewer.send(&Request::Show { visible: true });
        viewer.send(&Request::Input {
            actor: Actor::User,
            event: InputEvent::Touch {
                finger: 0,
                phase: TouchPhase::Down,
                at: Point::new(100.0, 200.0),
                edge: None,
            },
        });
        thread::sleep(Duration::from_millis(50));
        viewer.send(&Request::Input {
            actor: Actor::User,
            event: InputEvent::Touch {
                finger: 0,
                phase: TouchPhase::Up,
                at: Point::new(100.0, 200.0),
                edge: None,
            },
        });
        thread::sleep(Duration::from_millis(100));
    });

    let drag_id = act_id;
    daemon.send(&Request::Act(Box::new(Act {
        id: drag_id,
        actor: agent.clone(),
        action: Action::Drag {
            from: Target::Point(Point::new(200.0, 600.0)),
            to: Target::Point(Point::new(200.0, 200.0)),
            duration_ms: Some(2000),
            edge: None,
        },
        expect: None,
        limit_ms: Some(5000),
        step: None,
    })));
    let drag_res = daemon.wait_for(|ev| match ev {
        Event::ActDone { id: eid, result } if eid == drag_id => Some(result),
        _ => None,
    });
    takeover_handle.join().unwrap();
    println!("[live] takeover mid-drag result: stop={:?}", drag_res.stop);
    assert_eq!(drag_res.stop, Stop::TakenOver { by: Actor::User });

    // 8. Break test: Logcat + crash ingestion (emit real log + fatal exception).
    run_adb(
        &sdk_root,
        &launch_home,
        &avd_home,
        &adb_serial,
        &[
            "shell",
            "log",
            "-p",
            "i",
            "-t",
            "ChasmLiveTest",
            "hello from android live",
        ],
    );
    run_adb(
        &sdk_root,
        &launch_home,
        &avd_home,
        &adb_serial,
        &[
            "shell",
            "log -p e -t AndroidRuntime \"$(printf 'FATAL EXCEPTION: main\\nProcess: com.chasm.demo, PID: 9999\\njava.lang.IllegalStateException: demo crash\\n\\tat com.chasm.demo.Main.run(Main.java:12)')\"",
        ],
    );
    thread::sleep(Duration::from_millis(1200));

    // 9. Break test: Kill guest helper mid-run -> verify clean reconnect!
    run_adb(
        &sdk_root,
        &launch_home,
        &avd_home,
        &adb_serial,
        &["shell", "pkill", "-f", "GuestHelper"],
    );
    thread::sleep(Duration::from_millis(500));
    let rec_deadline = Instant::now() + Duration::from_secs(15);
    let recovered_tree = loop {
        let id = req_id;
        req_id += 1;
        daemon.send(&Request::Tree {
            req: id,
            offscreen: false,
        });
        let res = daemon.wait_for(|ev| match ev {
            Event::Tree { req, tree } if req == id => Some(Ok(tree)),
            Event::Refused {
                request: Some(RequestId::Req(r)),
                detail,
                ..
            } if r == id => Some(Err(detail)),
            _ => None,
        });
        match res {
            Ok(t) if !t.nodes.is_empty() => break t,
            other if Instant::now() < rec_deadline => {
                println!("[live] reconnecting guest helper: {other:?}");
                thread::sleep(Duration::from_millis(500));
            }
            other => panic!("guest helper failed to recover: {other:?}"),
        }
    };
    println!(
        "[live] guest helper recovered after kill: nodes={}",
        recovered_tree.nodes.len()
    );

    // 10. Break test: Kill emulator mid-run -> verify shim transitions to Power::Off!
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let off_deadline = Instant::now() + Duration::from_secs(10);
    let saw_off = loop {
        if Instant::now() >= off_deadline {
            break false;
        }
        let ev = daemon.event();
        if let Event::State(st) = ev
            && st.power == chasm_device_protocol::Power::Off
        {
            break true;
        }
    };
    println!("[live] emulator death detected as Power::Off={saw_off}");
    assert!(saw_off, "expected Power::Off after emulator death");

    // 11. Shutdown cleanly and inspect the actual journal on disk!
    daemon.send(&Request::Shutdown {});
    drop(daemon);
    shim_thread.join().unwrap();

    let journal_dir = run_dir.path().join("journal");
    let mut raw_journal_bytes = Vec::new();
    for entry in fs::read_dir(&journal_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            raw_journal_bytes.extend(fs::read(&path).unwrap());
        }
    }
    let journal_lossy = String::from_utf8_lossy(&raw_journal_bytes);
    assert!(
        !journal_lossy.contains("ChasmSecret99!"),
        "SECRET LEAKED INTO JOURNAL!"
    );

    let mut reader = JournalReader::open(&journal_dir, Cursor::Start).unwrap();
    let mut saw_log = false;
    let mut saw_crash = false;
    let mut saw_media = false;
    let mut saw_tree = false;
    while let Some(item) = reader.read_next().unwrap() {
        let Item::Record(rec) = item else { continue };
        match rec.entry {
            Entry::Log(l) if l.category == "ChasmLiveTest" => saw_log = true,
            Entry::Crash(c) if c.process == "com.chasm.demo" => saw_crash = true,
            Entry::Media(MediaEntry::VideoStarted { .. } | MediaEntry::VideoGap { .. }) => {
                saw_media = true
            }
            Entry::Tree(_) => saw_tree = true,
            _ => {}
        }
    }
    println!(
        "[live] journal verification: saw_log={saw_log}, saw_crash={saw_crash}, saw_media={saw_media}, saw_tree={saw_tree}, secret_leaked=false"
    );
    assert!(saw_log, "expected ChasmLiveTest log in journal");
    assert!(saw_crash, "expected com.chasm.demo crash in journal");
    assert!(saw_media, "expected media/video entries in journal");
}
