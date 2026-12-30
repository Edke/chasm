//! A device through real processes: chasmd and `chasm-device-shim`, over
//! pretended simulators (`CHASM_DEVICE_SCRIPT`).

use crate::support;
use crate::worktrees::{Fixture, done, inspect};

use std::fs;
use std::path::PathBuf;

use chasm_client::{TopicHandle, View};
use chasm_device_protocol::run::{self, EndCause, SHIM, ShimInfo, Status};
use chasm_protocol::{
    ActResult, Action, ClientKind, DeviceCall, DeviceCommand, DeviceLink, DevicePhase, DeviceRow,
    ProjectId, Rejection, RemovalPolicy, SessionId, Topic, WorktreeRef,
};
use chasm_run::session_dir;
use support::app::App;
use support::live::Live;
use support::*;

pub(crate) fn device_shim() -> PathBuf {
    let var = "CHASM_TEST_DEVICE_SHIM_BIN";
    chasm_fake::locate::cargo_bin("chasm-device-shim", "chasm-device-shim", var)
}

fn device(app: &App, topic: TopicHandle) -> Option<DeviceRow> {
    match &app.store.get(topic)?.view {
        View::Devices(devices) => devices.devices.first().cloned(),
        _ => None,
    }
}

fn wait_connected(app: &mut App, topic: TopicHandle) -> DeviceRow {
    app.wait("the device's viewer", |app| {
        device(app, topic).is_some_and(|d| {
            let link = d.run.map(|r| r.link);
            d.phase == DevicePhase::Ready {} && link == Some(DeviceLink::Connected {})
        })
    });
    device(app, topic).unwrap()
}

fn connect(live: &Live) -> (App, TopicHandle) {
    let mut app = App::with_kind(live, ClientKind::Ctl);
    let topic = app.subscribe(Topic::Devices {});
    (app, topic)
}

/// A script of pretended simulators that show nothing.
pub(crate) const BLANK: &str = r#"{"model": "iPhone 18", "system": "iOS 27.3"}"#;

/// Starts chasmd again with pretended simulators that follow `script`, after
/// adding `devices` to its config if given.
pub(crate) fn pretend(live: &mut Live, devices: Option<&str>, script: &str) {
    live.kill9();
    if let Some(devices) = devices {
        let config = fs::read_to_string(live.env.config_path()).unwrap();
        (live.env).write_config(&format!("{config}devices: {{ {devices} }}\n"));
    }
    let path = live.env.home.path().join("device.json");
    fs::write(&path, script).unwrap();
    live.os_vars
        .push(("CHASM_DEVICE_SCRIPT", path.into_os_string()));
    live.os_vars
        .push(("CHASM_DEVICE_SHIM_BIN", device_shim().into_os_string()));
    live.os_vars
        .push(("CHASM_TEST_DEVICE_BOOT_MS", "50".into()));
    // A screen that stays blank is waited out before the device is let go.
    if script == BLANK {
        live.os_vars
            .push(("CHASM_TEST_DEVICE_SHOWS_MS", "200".into()));
    }
    live.start();
}

#[test]
fn a_server_has_no_devices_whatever_its_config_says() {
    let mut live = Live::with_config(&[], &[], "devices: { enabled: true }\n");
    live.env.install_headless();
    pretend(&mut live, None, BLANK);
    let (mut app, topic) = connect(&live);
    app.wait("what it says of devices", |app| {
        app.store
            .get(topic)
            .is_some_and(|s| matches!(&s.view, View::Devices(_)))
    });
    assert!(matches!(&app.store.get(topic).unwrap().view, View::Devices(d) if !d.enabled));
    let refused = app.act(Action::Device(DeviceCall {
        worktree: Some(WorktreeRef {
            project: ProjectId("p".into()),
            path: live.env.home.path().to_str().unwrap().into(),
        }),
        from: None,
        command: DeviceCommand::Open {
            base: None,
            platform: None,
        },
    }));
    let ActResult::Rejected {
        reason: Rejection::Device(why),
    } = &refused
    else {
        panic!("{refused:?}")
    };
    assert_eq!(why.message, "a server has no devices");
}

#[test]
fn a_devices_run_outlives_chasmd_and_its_shim() {
    let mut live = Live::with_config(&[], &[], "");
    pretend(&mut live, None, BLANK);

    let worktree = WorktreeRef {
        project: ProjectId("p".into()),
        path: live.env.home.path().to_str().unwrap().into(),
    };
    let act = |app: &mut App, command| {
        app.act(Action::Device(DeviceCall {
            worktree: Some(worktree.clone()),
            from: None,
            command,
        }))
    };
    let (mut app, topic) = connect(&live);
    let refused = act(
        &mut app,
        DeviceCommand::Open {
            base: None,
            platform: None,
        },
    );
    assert!(
        matches!(refused, ActResult::Rejected { .. }),
        "off by default: {refused:?}"
    );
    // Turned on while chasmd runs.
    live.env.write_config("devices: { enabled: true }\n");
    app.wait(
        "devices to be on",
        |app| matches!(&app.store.get(topic).unwrap().view, View::Devices(d) if d.enabled),
    );
    let opened = act(
        &mut app,
        DeviceCommand::Open {
            base: None,
            platform: None,
        },
    );
    assert!(matches!(opened, ActResult::Done { .. }), "{opened:?}");
    let first = wait_connected(&mut app, topic);
    let run = first.run.clone().unwrap();
    let dir = run::run_dir(&live.env.paths, &first.id, &run.id).unwrap();
    let shim = || {
        let info = session_dir::read_json::<ShimInfo>(&dir, SHIM);
        info.unwrap().unwrap()
    };
    let served = shim();

    live.kill9();
    live.start();
    let (mut app, topic) = connect(&live);
    let again = wait_connected(&mut app, topic);
    assert_eq!(again.run.unwrap().id, run.id);
    assert_eq!(again.udid, first.udid);
    assert!(again.lease.is_some());
    assert_eq!(shim(), served, "the shim went on");

    // SAFETY: a signal to the shim this test had started.
    unsafe { libc::kill(served.pid, libc::SIGKILL) };
    wait_until("another shim", || shim().instance == served.instance + 1);
    let after = wait_connected(&mut app, topic);
    assert_eq!(after.run.unwrap().id, run.id);

    act(&mut app, DeviceCommand::Close { delete: false });
    app.wait("the device to be off", |app| {
        device(app, topic).is_some_and(|d| d.phase == DevicePhase::Off {})
    });
    match run::status(&dir).unwrap() {
        Status::Ended(ended) => assert_eq!(ended.cause, EndCause::Finished),
        other => panic!("{other:?}"),
    }

    // Its runs outlive it, for as long as the worktree is there.
    act(&mut app, DeviceCommand::Close { delete: true });
    app.wait("the device to go", |app| device(app, topic).is_none());
    let kept = run::kept(&live.env.paths);
    assert_eq!(kept.len(), 1);
    assert!(kept[0].about.worktree.is_some() && !kept[0].about.model.is_empty());
    assert!(run::delete(&dir).unwrap());
    assert_eq!(run::kept(&live.env.paths), []);
}

/// The removal of a worktree its agent merged goes the way of any other.
#[test]
fn a_removed_worktree_lets_its_device_go() {
    let mut fx = Fixture::with_scripts(30_000, &[]);
    pretend(&mut fx.live, None, BLANK);
    fx.live.env.write_config("devices: { enabled: true }\n");
    let (mut app, topic) = connect(&fx.live);
    app.wait(
        "devices to be on",
        |app| matches!(&app.store.get(topic).unwrap().view, View::Devices(d) if d.enabled),
    );
    done(&app.act(fx.create("merged", false)));
    let worktree = fx.worktree("merged");
    done(&app.act(Action::Device(DeviceCall {
        worktree: Some(worktree.clone()),
        from: None,
        command: DeviceCommand::Open {
            base: None,
            platform: None,
        },
    })));
    let row = wait_connected(&mut app, topic);
    let dir = run::run_dir(&fx.live.env.paths, &row.id, &row.run.unwrap().id).unwrap();
    let token = inspect(&mut app, worktree.clone()).token.unwrap();
    done(&app.act(Action::RemoveMergedWorktree {
        worktree,
        token,
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
        from: SessionId(ulid::Ulid::generate()),
    }));
    assert!(!fx.path("merged").exists());
    app.wait("the device to go", |app| device(app, topic).is_none());
    wait_until("its run to end", || {
        !matches!(run::status(&dir), Ok(Status::Served(_)))
    });
}
