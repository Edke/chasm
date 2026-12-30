use crate::support;

use std::process::Command;

use support::chasm_bin;

/// Ends what runs on test channel `channel` of data home `home` and
/// removes its runtime directory when dropped, even if the test fails.
fn ended(channel: &str, home: &std::path::Path) -> chasm_run::procs::ChannelGuard {
    chasm_run::procs::ChannelGuard::new(paths(channel, home))
}

fn paths(channel: &str, home: &std::path::Path) -> chasm_core::channel::ChannelPaths {
    let uid = current_uid().parse().unwrap();
    let channel = chasm_core::channel::Channel::parse(channel).unwrap();
    chasm_core::channel::ChannelPaths::new(channel, home, uid)
}

fn current_uid() -> String {
    let out = Command::new("id").arg("-u").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn start_status_and_stop_a_live_chasmd() {
    use std::os::unix::fs::PermissionsExt;
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let channel = format!("test-ctl-live-{}", std::process::id());
    let home = tempfile::tempdir().unwrap();
    let _end = ended(&channel, home.path());
    // chasmd by way of a script that records the environment it got.
    let env_dump = home.path().join("chasmd.env");
    let wrapper = home.path().join("chasmd");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nenv > '{}'\nexec '{}' \"$@\"\n",
            env_dump.display(),
            chasmd.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = |sub: &str| {
        let out = chasm_fake::locate::channel_command(chasm_bin())
            .args(["ctl", sub])
            .env("CHASM_CHANNEL", &channel)
            .env("CHASMD_BIN", &wrapper)
            .env("HOME", home.path())
            // As in a chasm terminal, whose run's cleanup must not reach a
            // chasmd started from it.
            .env("CHASM_RUN_ID", "0123456789abcdef")
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success(),
            "ctl {sub}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    };
    let status = chasm_fake::locate::channel_command(chasm_bin())
        .args(["ctl", "status"])
        .env("CHASM_CHANNEL", &channel)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!status.status.success());
    let stderr = String::from_utf8(status.stderr).unwrap();
    assert!(stderr.contains("chasmd is not running"), "{stderr}");
    let started = run("start");
    assert!(started.contains("epoch=1\nphase=ready\n"), "{started}");
    let env = std::fs::read_to_string(&env_dump).unwrap();
    assert!(env.contains("CHASM_CHANNEL="), "{env}");
    assert!(!env.contains("CHASM_RUN_ID="), "{env}");
    let again = run("start");
    assert!(again.starts_with("already running\n"), "{again}");
    assert!(run("status").contains("scheduler_enabled=true\n"));
    assert_eq!(run("stop"), "stopped\n");
    // stop waits for chasmd to exit, so a start right after starts anew.
    let restarted = run("start");
    assert!(restarted.contains("epoch=2\nphase=ready\n"), "{restarted}");
    assert_eq!(run("stop"), "stopped\n");
    assert_eq!(run("stop"), "not running\n");
}

/// Unlike the app, an installed `chasm` and chasmd go by the variable, so a
/// `chasm` run in a chasm terminal talks to the chasm it runs in.
#[test]
fn an_installed_chasm_and_chasmd_prefer_the_variable() {
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let home = tempfile::tempdir().unwrap();
    let id = std::process::id();
    let (own, other) = (format!("test-ctl-own-{id}"), format!("test-ctl-var-{id}"));
    let _end = [ended(&own, home.path()), ended(&other, home.path())];
    let bundle = home.path().join("g.app/Contents");
    let tree = home.path().join("tree");
    let mut dirs = vec![bundle.join("MacOS")];
    if cfg!(target_os = "linux") {
        dirs.push(tree.clone());
    }
    for dir in &dirs {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::copy(chasm_bin(), dirs[0].join("chasm")).unwrap();
    std::fs::copy(&chasmd, dirs[0].join("chasmd")).unwrap();
    for dir in &dirs[1..] {
        std::fs::hard_link(dirs[0].join("chasm"), dir.join("chasm")).unwrap();
        std::fs::hard_link(dirs[0].join("chasmd"), dir.join("chasmd")).unwrap();
    }
    std::fs::write(
        bundle.join("Info.plist"),
        format!("<dict><key>ChasmChannel</key><string>{own}</string></dict>"),
    )
    .unwrap();
    if cfg!(target_os = "linux") {
        std::fs::write(tree.join(".chasm-channel"), format!("{own}\n")).unwrap();
    }
    for dir in &dirs {
        for (var, expected) in [(Some(&other), &other), (None, &own)] {
            let run = |sub: &str| {
                let mut cmd = chasm_fake::locate::channel_command(dir.join("chasm"));
                cmd.args(["ctl", sub])
                    .env_remove("CHASM_CHANNEL")
                    .env_remove("CHASMD_BIN")
                    .env("CHASM_SHELL_ENV", "0")
                    .env("HOME", home.path());
                if let Some(var) = var {
                    cmd.env("CHASM_CHANNEL", var);
                }
                let out = cmd.output().unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap()
            };
            let channel = run("channel");
            assert!(
                channel.starts_with(&format!("channel={expected}\n")),
                "{channel}"
            );
            run("start");
            let log = paths(expected, home.path()).data_dir.join("chasmd.log");
            let log = std::fs::read_to_string(log).unwrap();
            assert!(log.contains(&format!(" channel {expected} epoch")), "{log}");
            run("stop");
        }
    }
}

/// A chasmd of protocol 1, as builds before terminals were: it refuses this
/// build's `Hello`, then takes only `ShutdownForUpgrade` on the connection.
/// Returns the build sequence that asked, after holding its lock a while
/// longer.
fn old_chasmd(
    paths: chasm_core::channel::ChannelPaths,
    data_dir: &std::path::Path,
) -> std::thread::JoinHandle<Option<u64>> {
    use chasm_protocol::{Refusal, ServerMsg};
    older_chasmd(paths, data_dir, |_| ServerMsg::Refused {
        reason: Refusal::Protocol {
            min: 1,
            max: 1,
            build_id: "old".into(),
            build_seq: 0,
        },
    })
}

/// A chasmd that answers every `Hello` with `answer(the hello's build_seq)`
/// and takes `ShutdownForUpgrade` after it. Returns the build sequence that
/// asked, after holding its lock a while longer.
fn older_chasmd(
    paths: chasm_core::channel::ChannelPaths,
    data_dir: &std::path::Path,
    answer: impl Fn(u64) -> chasm_protocol::ServerMsg + Send + 'static,
) -> std::thread::JoinHandle<Option<u64>> {
    use chasm_protocol::{ClientMsg, wire};
    let lock = chasm_core::daemon::DaemonLock::try_acquire(data_dir)
        .unwrap()
        .unwrap();
    paths.ensure_runtime_dir().unwrap();
    let socket = paths.socket_path(chasm_core::daemon::SOCKET).unwrap();
    let _ = std::fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let Ok(Some(ClientMsg::Hello { build_seq, .. })) = wire::read::<ClientMsg>(&mut reader)
            else {
                continue;
            };
            wire::write(&mut writer, &answer(build_seq)).unwrap();
            if let Ok(Some(ClientMsg::ShutdownForUpgrade { build_seq })) = wire::read(&mut reader) {
                drop((writer, reader));
                let _ = std::fs::remove_file(&socket);
                // Stopping takes a moment; `stop` waits for the lock. Nothing
                // waits for it after `let_go`, which asks as u64::MAX.
                if build_seq != u64::MAX {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                drop(lock);
                return Some(build_seq);
            }
        }
        None
    })
}

#[test]
fn stop_replaces_a_chasmd_of_an_older_protocol() {
    let channel = format!("test-ctl-old-{}", std::process::id());
    let home = tempfile::tempdir().unwrap();
    let _end = ended(&channel, home.path());
    let paths = paths(&channel, home.path());
    let data_dir = paths.data_dir.clone();
    std::fs::create_dir_all(&data_dir).unwrap();
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let old = old_chasmd(paths.clone(), &data_dir);
    let ctl = |args: &[&str]| {
        let out = chasm_fake::locate::channel_command(chasm_bin())
            .arg("ctl")
            .args(args)
            .env("CHASM_CHANNEL", &channel)
            .env("CHASMD_BIN", &chasmd)
            .env("HOME", home.path())
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    // Clients that only talk to chasmd say why it refused them, at once.
    for args in [
        &["watch", "index"][..],
        &["act", "set-ui-state", "{}"],
        &["status"],
    ] {
        let (ok, _, stderr) = ctl(args);
        assert!(!ok, "{args:?}");
        assert!(
            stderr.contains("speaks protocol 1..=1") && stderr.contains("chasm ctl stop"),
            "{args:?}: {stderr}"
        );
    }
    let (ok, stdout, stderr) = ctl(&["stop"]);
    assert!(ok, "{stdout}{stderr}");
    assert_eq!(stdout, "stopped\n", "{stderr}");
    // `stop` returned once the old chasmd let go of the channel.
    assert!(
        chasm_core::daemon::DaemonLock::try_acquire(&data_dir)
            .unwrap()
            .is_some()
    );
    assert!(old.join().unwrap().is_some(), "no ShutdownForUpgrade");

    // `start` replaces one with this build's chasmd.
    let old = old_chasmd(paths, &data_dir);
    let (ok, stdout, stderr) = ctl(&["start"]);
    assert!(ok, "{stdout}{stderr}");
    assert!(stdout.contains("phase=ready\n"), "{stdout}");
    assert!(old.join().unwrap().is_some(), "no ShutdownForUpgrade");
    let (ok, stdout, stderr) = ctl(&["stop"]);
    assert!(ok && stdout == "stopped\n", "{stdout}{stderr}");
}

#[test]
fn upgrade_replaces_only_a_chasmd_of_an_older_build() {
    use chasm_protocol::{DaemonPhase, ServerMsg};
    let channel = format!("test-ctl-upgrade-{}", std::process::id());
    let home = tempfile::tempdir().unwrap();
    let _end = ended(&channel, home.path());
    let paths = paths(&channel, home.path());
    let data_dir = paths.data_dir.clone();
    std::fs::create_dir_all(&data_dir).unwrap();
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let ctl = |args: &[&str]| {
        let out = chasm_fake::locate::channel_command(chasm_bin())
            .arg("ctl")
            .args(args)
            .env("CHASM_CHANNEL", &channel)
            .env("CHASMD_BIN", &chasmd)
            .env("HOME", home.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{args:?}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    };
    let ours = ctl(&["upgrade", "--start"]);
    let ours = ours
        .strip_prefix("started chasmd ")
        .unwrap_or_else(|| panic!("{ours}"));
    let ours = ours.split(' ').next().unwrap().to_owned();
    assert_eq!(ctl(&["upgrade"]), format!("chasmd already runs {ours}\n"));
    assert_eq!(ctl(&["stop"]), "stopped\n");
    assert_eq!(
        ctl(&["upgrade"]),
        "not running\n",
        "starts none without --start"
    );

    // An older build of this protocol, on the welcomed connection, and
    // one of another protocol, after its refusal.
    let welcome = ServerMsg::Welcome {
        protocol: chasm_protocol::PROTOCOL,
        instance: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        build_id: "old".into(),
        build_seq: 0,
        projection_epoch: 1,
        phase: DaemonPhase::Ready {},
        store_id: String::new(),
    };
    for welcome in [Some(welcome), None] {
        let old = match welcome {
            Some(welcome) => older_chasmd(paths.clone(), &data_dir, move |_| welcome.clone()),
            None => old_chasmd(paths.clone(), &data_dir),
        };
        let replaced = ctl(&["upgrade"]);
        assert!(
            replaced.starts_with(&format!("replaced chasmd old with {ours} (pid ")),
            "{replaced}"
        );
        assert!(old.join().unwrap().is_some(), "no ShutdownForUpgrade");
        assert_eq!(ctl(&["stop"]), "stopped\n");
    }

    // A newer build stays.
    let newer = ServerMsg::Welcome {
        protocol: chasm_protocol::PROTOCOL,
        instance: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        build_id: "newer".into(),
        build_seq: u64::MAX,
        projection_epoch: 1,
        phase: DaemonPhase::Ready {},
        store_id: String::new(),
    };
    let newer = older_chasmd(paths.clone(), &data_dir, move |_| newer.clone());
    let kept = ctl(&["upgrade"]);
    assert!(
        kept.starts_with("chasmd runs newer, newer than this build"),
        "{kept}"
    );
    let_go(&paths, &channel);
    assert_eq!(
        newer.join().unwrap(),
        Some(u64::MAX),
        "`upgrade` asked it to exit"
    );
}

/// Asks a fake chasmd to exit, as a still newer build would.
fn let_go(paths: &chasm_core::channel::ChannelPaths, channel: &str) {
    use chasm_protocol::ServerMsg;
    let hello = chasm_client::Config {
        channel: channel.to_owned(),
        kind: chasm_protocol::ClientKind::Ctl,
        build_id: "newest".into(),
        build_seq: u64::MAX,
    }
    .hello();
    let stream = std::os::unix::net::UnixStream::connect(
        paths.socket_path(chasm_core::daemon::SOCKET).unwrap(),
    )
    .unwrap();
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    chasm_protocol::wire::write(&mut writer, &hello).unwrap();
    let _ = chasm_protocol::wire::read::<ServerMsg>(&mut reader);
    let ask = chasm_protocol::ClientMsg::ShutdownForUpgrade {
        build_seq: u64::MAX,
    };
    chasm_protocol::wire::write(&mut writer, &ask).unwrap();
}

/// `chasm ctl upgrade` on `channel` against a fake chasmd answering with
/// `answer`: whether it succeeded, its output, and whether the fake was
/// asked to exit.
fn upgrade_against(
    channel: &str,
    answer: impl Fn(u64) -> chasm_protocol::ServerMsg + Send + 'static,
) -> (bool, String, Option<u64>) {
    let home = tempfile::tempdir().unwrap();
    let _end = ended(channel, home.path());
    let paths = paths(channel, home.path());
    let data_dir = paths.data_dir.clone();
    std::fs::create_dir_all(&data_dir).unwrap();
    let fake = older_chasmd(paths.clone(), &data_dir, answer);
    let out = chasm_fake::locate::channel_command(chasm_bin())
        .args(["ctl", "upgrade"])
        .env("CHASM_CHANNEL", channel)
        .env("HOME", home.path())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !fake.is_finished() {
        let_go(&paths, channel);
    }
    // `let_go` asks for u64::MAX: `upgrade` asked if the fake left before.
    let asked = fake.join().unwrap().filter(|&seq| seq != u64::MAX);
    (out.status.success(), text, asked)
}

#[test]
fn upgrade_leaves_a_chasmd_of_this_or_a_newer_build_of_another_protocol() {
    use chasm_protocol::{Refusal, ServerMsg};
    let refusal = |delta: u64| {
        move |ours: u64| ServerMsg::Refused {
            reason: Refusal::Protocol {
                min: 1,
                max: 1,
                build_id: if delta == 0 { "same" } else { "newer" }.into(),
                build_seq: ours.saturating_add(delta),
            },
        }
    };
    let pid = std::process::id();
    let (ok, text, asked) = upgrade_against(&format!("test-ctl-up-same-{pid}"), refusal(0));
    assert_eq!(asked, None, "{text}");
    assert!(ok && text == "chasmd already runs same\n", "{text}");
    let (ok, text, asked) = upgrade_against(&format!("test-ctl-up-newer-{pid}"), refusal(1));
    assert_eq!(asked, None, "{text}");
    assert!(
        ok && text.starts_with("chasmd runs newer, newer than this build"),
        "{text}"
    );
}

#[test]
fn upgrade_fails_for_a_chasmd_of_this_build_that_isnt_ready() {
    use chasm_protocol::{DaemonPhase, ServerMsg};
    let channel = format!("test-ctl-up-failed-{}", std::process::id());
    let (ok, text, asked) = upgrade_against(&channel, |ours| ServerMsg::Welcome {
        protocol: chasm_protocol::PROTOCOL,
        instance: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        build_id: "same".into(),
        build_seq: ours,
        projection_epoch: 1,
        phase: DaemonPhase::Failed {
            errors: vec!["the database is damaged".into()],
        },
        store_id: String::new(),
    });
    assert_eq!(asked, None, "{text}");
    assert!(!ok, "{text}");
    assert!(text.contains("the database is damaged"), "{text}");
}

#[test]
fn restart_brings_up_a_new_chasmd_that_keeps_the_runs() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let shim = chasm_fake::locate::cargo_bin("chasm-shim", "chasm-shim", "CHASM_TEST_SHIM_BIN");
    let channel = format!("test-ctl-restart-{}", std::process::id());
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let data = home.path().join("data");
    let runtime = home.path().join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut expected = paths(&channel, home.path());
    if cfg!(target_os = "linux") {
        expected.data_dir = data.join("chasm").join(&channel);
        expected.runtime_dir = runtime.join("chasm").join(&channel);
    }
    let end = chasm_run::procs::ChannelGuard::new(expected.clone());
    // An agent that never answers, so its run stays as it started.
    let claude = home.path().join("claude");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\n[ -z \"$CHASM_SIGN_IN_CHECK\" ] || exit 0\n'{}' ctl channel > \"$HOME/child-paths\"\nexec sleep 600\n",
            chasm_bin().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ctl = |args: &[&str]| {
        let mut cmd = Command::new(chasm_bin());
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_DATA_HOME", &data)
            .env("XDG_RUNTIME_DIR", &runtime);
        if args == ["status"] || args == ["restart"] {
            cmd.env_remove("XDG_RUNTIME_DIR")
                .env("SHELL", "/bin/sh")
                .env("TERM", "xterm");
        }
        cmd.arg("ctl")
            .args(args)
            .env("CHASM_CHANNEL", &channel)
            .env("CHASMD_BIN", &chasmd)
            .env("CHASM_SHIM_BIN", &shim)
            .env("CHASM_CLAUDE_BIN", &claude)
            .env("HOME", home.path())
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let out = ctl(args);
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success(),
            "ctl {args:?}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    };
    let attached = || {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = run(&["status"]);
            let child = status.lines().find_map(|l| {
                let (_, rest) = l.split_once("attached child_pid=")?;
                rest.split_whitespace().next().map(str::to_owned)
            });
            if let Some(child) = child {
                return child;
            }
            assert!(Instant::now() < deadline, "no run attached:\n{status}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let layout = run(&["channel"]);
    assert!(layout.contains(&format!("data_dir={}\n", expected.data_dir.display())));
    assert!(layout.contains(&format!("runtime_dir={}\n", expected.runtime_dir.display())));
    assert!(run(&["start"]).contains("epoch=1\n"));
    run(&["session", "new", "--cwd", home.path().to_str().unwrap()]);
    let child = attached();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(home.path().join("child-paths"))
        .as_deref()
        .ok()
        != Some(&layout)
    {
        assert!(
            Instant::now() < deadline,
            "nested CLI did not report {layout}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let restarted = run(&["restart"]);
    assert!(restarted.contains("epoch=2\nphase=ready\n"), "{restarted}");
    // The new chasmd took over the run its predecessor left running.
    assert_eq!(attached(), child);

    assert_eq!(run(&["stop"]), "stopped\n");
    // With nothing running, restart starts one.
    assert!(run(&["restart"]).contains("epoch=3\n"));
    let session = std::fs::read_dir(expected.data_dir.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    drop(end);
    assert!(!expected.runtime_dir.exists());
    assert!(expected.data_dir.join("chasm.sqlite").is_file());
    assert!(expected.data_dir.join("history.sqlite").is_file());
    assert!(session.join("runs/1/intent.json").is_file());
}

#[test]
fn act_open_project_registers_the_repository_once() {
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let channel = format!("test-ctl-open-{}", std::process::id());
    let home = tempfile::tempdir().unwrap();
    let _end = ended(&channel, home.path());
    let repo = home.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let ctl = |args: &[&str]| {
        let out = chasm_fake::locate::channel_command(chasm_bin())
            .arg("ctl")
            .args(args)
            .env("CHASM_CHANNEL", &channel)
            .env("CHASMD_BIN", &chasmd)
            .env("HOME", home.path())
            .env("CHASM_CONFIG", home.path().join("config.yaml"))
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let text = text + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    };
    assert!(ctl(&["start"]).0);
    let project = |path: &std::path::Path| {
        let (ok, out) = ctl(&["act", "open-project", path.to_str().unwrap()]);
        assert!(ok, "{out}");
        let result: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let project = result["result"]["Done"]["created"]["Project"].clone();
        assert!(project["project"].is_string(), "{out}");
        project
    };
    // A path inside the repository opens it, at its main worktree.
    let first = project(&repo.join("sub"));
    let root = std::fs::canonicalize(&repo).unwrap();
    assert_eq!(first["root"], root.to_str().unwrap(), "{first}");
    // Opening it again finds the same project.
    assert_eq!(project(&repo)["project"], first["project"]);
    // A directory in no repository opens as a folder project; one that
    // isn't there is refused.
    let outside = home.path().join("plain");
    std::fs::create_dir_all(&outside).unwrap();
    let folder = project(&outside);
    let outside = std::fs::canonicalize(&outside).unwrap();
    assert_eq!(folder["root"], outside.to_str().unwrap(), "{folder}");
    let missing = home.path().join("missing");
    let (ok, out) = ctl(&["act", "open-project", missing.to_str().unwrap()]);
    assert!(!ok && out.contains("NotARepository"), "{out}");

    // `ctl fetch` prints the answer's body: the project's uncommitted
    // changes include a new file.
    std::fs::write(repo.join("new.txt"), "new\n").unwrap();
    let request = serde_json::json!({"Changes": {
        "worktree": {"project": first["project"], "path": root},
        "scope": {"Uncommitted": {}},
    }});
    let (ok, out) = ctl(&["fetch", &request.to_string()]);
    assert!(ok, "{out}");
    let body: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let files = body["Changes"]["changes"]["files"].as_array().unwrap();
    assert!(files.iter().any(|f| f["path"] == "new.txt"), "{out}");
    // An answer that is an error prints it and fails.
    let request = serde_json::json!({"Changes": {
        "worktree": {"project": "01M000000000000000000NOPE0", "path": root},
        "scope": {"Uncommitted": {}},
    }});
    let (ok, out) = ctl(&["fetch", &request.to_string()]);
    let body: serde_json::Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
    assert!(!ok && body["error"].is_object(), "{out}");
}

#[test]
fn ctl_project_rename_and_add_name_cli() {
    let chasmd = chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN");
    let channel = format!("test-ctl-rename-{}", std::process::id());
    let home = tempfile::tempdir().unwrap();
    let _ended = ended(&channel, home.path());
    let repo = home.path().join("projects/app/master");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "master"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "t"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let ctl = |args: &[&str]| {
        let out = chasm_fake::locate::channel_command(chasm_bin())
            .arg("ctl")
            .args(args)
            .env("CHASM_CHANNEL", &channel)
            .env("CHASMD_BIN", &chasmd)
            .env("HOME", home.path())
            .env("CHASM_CONFIG", home.path().join("config.yaml"))
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    };
    assert!(ctl(&["start"]).0);

    // Clap enforces mutually exclusive <name> and --reset.
    let (ok, out) = ctl(&[
        "project",
        "rename",
        repo.to_str().unwrap(),
        "app",
        "--reset",
    ]);
    assert!(!ok && out.contains("cannot be used with"), "{out}");
    let (ok, out) = ctl(&["project", "rename", repo.to_str().unwrap()]);
    assert!(!ok, "{out}");

    // Unregistered path is rejected before adding.
    let (ok, out) = ctl(&["project", "rename", repo.to_str().unwrap(), "app"]);
    assert!(!ok && out.contains("chasm ctl project add"), "{out}");

    // Add with --name prints both derived name and custom renamed value.
    let (ok, out) = ctl(&["project", "add", repo.to_str().unwrap(), "--name", "app"]);
    assert!(ok, "{out}");
    assert!(out.contains("name=master\n"), "{out}");
    assert!(out.contains("renamed=app\n"), "{out}");

    // Rename to a new display name.
    let (ok, out) = ctl(&["project", "rename", repo.to_str().unwrap(), "My App"]);
    assert!(ok, "{out}");
    assert!(out.contains("name=master\n"), "{out}");
    assert!(out.contains("renamed=My App\n"), "{out}");

    // Empty name is rejected with a hint pointing to --reset.
    let (ok, out) = ctl(&["project", "rename", repo.to_str().unwrap(), "   "]);
    assert!(!ok && out.contains("--reset"), "{out}");

    // --reset clears the custom name.
    let (ok, out) = ctl(&["project", "rename", repo.to_str().unwrap(), "--reset"]);
    assert!(ok, "{out}");
    assert!(out.contains("name=master\n"), "{out}");
    assert!(!out.contains("renamed="), "{out}");

    // The icon takes an image, the letter or neither, and one of them.
    let at = ["--project", repo.to_str().unwrap()];
    let icon = |args: &[&str]| ctl(&[&["project", "icon"], args, &at].concat());
    let image = repo.join("drawn.svg");
    std::fs::write(&image, "<svg/>").unwrap();
    let (ok, out) = icon(&[image.to_str().unwrap()]);
    assert!(ok && out.contains("that image"), "{out}");
    let (ok, out) = icon(&["--letter"]);
    assert!(ok && out.contains("first letter"), "{out}");
    let (ok, out) = icon(&["--emoji", "🏠"]);
    assert!(ok && out.contains("that emoji"), "{out}");
    let (ok, out) = icon(&["--emoji", "home"]);
    assert!(!ok && out.contains("isn't a single emoji"), "{out}");
    let (ok, out) = icon(&["--reset"]);
    assert!(ok && out.contains("automatic"), "{out}");
    assert!(!icon(&[]).0);
    assert!(!icon(&["--letter", "--reset"]).0);
    std::fs::write(&image, "not an image").unwrap();
    let (ok, out) = icon(&[image.to_str().unwrap()]);
    assert!(!ok && out.contains("isn't an SVG"), "{out}");
}
