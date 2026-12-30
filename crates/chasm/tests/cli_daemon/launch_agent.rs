//! What clients and chasmd do while `chasm ctl launch-agent install` holds
//! the channel's lock.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chasm_client::{ChannelConnector, Client, Config, Event};
use chasm_core::channel::{Channel, ChannelPaths};
use chasm_core::daemon::{self, DaemonLock};

fn paths(name: &str, home: &Path) -> ChannelPaths {
    let channel = Channel::parse(&format!("test-{name}-{}", std::process::id())).unwrap();
    // SAFETY: getuid has no preconditions.
    let paths = ChannelPaths::new(channel, home, unsafe { libc::getuid() });
    daemon::ensure_data_dir(&paths.data_dir).unwrap();
    paths
}

fn chasmd() -> std::path::PathBuf {
    chasm_fake::locate::cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN")
}

/// A process holding the channel's lock, as an installer does.
fn installer(paths: &ChannelPaths) -> std::process::Child {
    let file = std::fs::File::create(paths.data_dir.join(daemon::LOCK_FILE)).unwrap();
    file.try_lock().unwrap();
    // The lock belongs to the open file, which now only `sleep` has.
    Command::new("sleep")
        .arg("600")
        .stdin(file)
        .spawn()
        .unwrap()
}

#[test]
fn a_client_starts_chasmd_only_once_a_killed_installer_lets_go() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths("installer", home.path());
    let _end = chasm_run::procs::ChannelGuard::new(paths.clone());
    // SAFETY: nothing else in this process reads the environment yet.
    unsafe {
        std::env::set_var(daemon::CHASMD_BIN_ENV, chasmd());
        std::env::set_var("HOME", home.path());
    }
    let mut installer = installer(&paths);
    let config = Config {
        channel: paths.channel.to_string(),
        kind: chasm_protocol::ClientKind::Ctl,
        build_id: "client".into(),
        build_seq: 1,
    };
    let (_client, events) = Client::start(config, ChannelConnector::new(paths.clone(), true));
    // The connector logs what it starts to chasmd.log, made as it does.
    let log = paths.data_dir.join(daemon::LOG_FILE);
    let until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < until {
        if let Ok(Event::ConnectFailed(e)) = events.recv_timeout(Duration::from_millis(50)) {
            panic!("reported a failure: {e}");
        }
        assert!(!log.exists(), "started a chasmd beside the installer's");
    }
    installer.kill().unwrap();
    installer.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Welcome { .. }) => break,
            Ok(_) => {}
            Err(e) => panic!("no chasmd after the installer died: {e:?}"),
        }
    }
}

#[test]
fn launchds_chasmd_waits_for_the_installer_but_not_for_another_chasmd() {
    // Each half has a home and channel of its own, so that the second runs
    // while the first waits out the installer.
    let (other_home, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let other = paths("waits-other", other_home.path());
    let paths = paths("waits", home.path());
    let _end = [
        chasm_run::procs::ChannelGuard::new(other.clone()),
        chasm_run::procs::ChannelGuard::new(paths.clone()),
    ];
    let start = |paths: &ChannelPaths, home: &Path| {
        chasm_fake::locate::channel_command(chasmd())
            .env("CHASM_CHANNEL", paths.channel.as_str())
            .env("HOME", home)
            .env(daemon::LAUNCH_AGENT_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let _chasmd = DaemonLock::try_acquire(&other.data_dir).unwrap().unwrap();
    let held = DaemonLock::try_acquire(&paths.data_dir).unwrap().unwrap();
    let mut beside = start(&other, other_home.path());
    let mut waiting = start(&paths, home.path());
    std::thread::sleep(Duration::from_millis(500));
    assert!(waiting.try_wait().unwrap().is_none(), "gave up at once");
    drop(held);
    let socket = paths.socket_path(daemon::SOCKET).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < deadline, "never served");
        assert!(waiting.try_wait().unwrap().is_none(), "exited");
        std::thread::sleep(Duration::from_millis(20));
    }
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    // Beside another chasmd it gives up; launchd restarts it after any other
    // exit status.
    assert!(beside.wait().unwrap().success());
}
