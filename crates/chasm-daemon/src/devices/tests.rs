use std::io::BufReader;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::{Channel, ChannelPaths};
use chasm_core::ipc::IpcStream;
use chasm_device_protocol::Actor;
use chasm_model::SessionId;
use chasm_protocol::queue::Limits;
use chasm_protocol::{
    DeviceBaseState, DeviceCall, DeviceCommand, DeviceInput, DeviceLink, DeviceOutcome,
    DevicePhase, DeviceProblem, DeviceRow, DeviceVerb, DeviceWait, DevicesSnapshot, ProjectId,
    ServerMsg, SubId, TopicSnapshot, WorktreeRef, wire,
};
use chasm_run::sample::Pressure;

use super::core::{Core, Timings};
use super::fake::{Fake, Fault};
use super::runs::Shims;
use super::sim::{DriverError, DriverRegistry};
use super::slim::Profile;
use super::{agent_may, carry_out, drive, reached};
use crate::publish::out::Conn;
use chasm_protocol::DevicePlatform;

const HOUR: Duration = Duration::from_secs(3600);
const APP: &str = "test.App";

fn quick() -> Timings {
    let ms = Duration::from_millis;
    Timings {
        tick: ms(5),
        settle: ms(150),
        idle: HOUR,
        lapse: HOUR,
        first_boot: HOUR,
        boot: HOUR,
        shows: HOUR,
        listing: ms(200),
        late: HOUR,
        backoff: [ms(20), ms(400), ms(400), ms(400)],
        quiet: HOUR,
        housekeeping: ms(20),
        measure: ms(20),
        known: ms(100),
        projects: ms(20),
    }
}

/// chasmd's devices over pretended simulators.
struct World {
    dir: tempfile::TempDir,
    fake: Arc<Fake>,
    t: Timings,
    limit: Option<usize>,
    /// What projects ask for.
    profile: Profile,
    core: Arc<Core>,
}

impl World {
    fn new() -> Self {
        Self::with(Some(1), |_| ())
    }

    fn with(limit: Option<usize>, timings: impl FnOnce(&mut Timings)) -> Self {
        Self::with_drivers(limit, timings, None)
    }

    fn with_drivers(
        limit: Option<usize>,
        timings: impl FnOnce(&mut Timings),
        android: Option<Arc<Fake>>,
    ) -> Self {
        let mut t = quick();
        timings(&mut t);
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new();
        let mut registry = DriverRegistry::new(fake.clone());
        if let Some(android) = android {
            registry.register(android);
        }
        let core = with_registry(&dir, registry, &t, "boot-1");
        let world = Self {
            dir,
            fake,
            t,
            limit,
            profile: Profile::Stock,
            core,
        };
        world.start(true);
        world
    }

    fn start(&self, enabled: bool) {
        self.core.configure(enabled, self.limit);
        let core = self.core.clone();
        thread::spawn(move || core.manage());
    }

    /// chasmd dies and another starts, in the same boot of the machine.
    fn restart(&mut self) {
        self.restart_in("boot-1", true);
    }

    fn restart_in(&mut self, boot: &str, enabled: bool) {
        self.core.leave();
        self.core = core(&self.dir, &self.fake, &self.t, boot);
        self.start(enabled);
    }

    /// A worktree, which exists.
    fn worktree(&self, name: &str) -> WorktreeRef {
        let path = self.dir.path().join("worktrees").join(name);
        std::fs::create_dir_all(&path).unwrap();
        WorktreeRef {
            project: ProjectId("p".into()),
            path: path.to_str().unwrap().into(),
        }
    }

    fn ask(&self, name: &str, command: DeviceCommand) -> Result<String, DeviceProblem> {
        let call = DeviceCall {
            worktree: None,
            from: None,
            command,
        };
        let done = carry_out(&self.core, &call, Some(self.worktree(name)), &self.profile)?;
        Ok(done.id)
    }

    /// As [`ask`](Self::ask), by an agent.
    fn by(&self, agent: SessionId, command: DeviceCommand) -> Result<String, DeviceProblem> {
        let call = DeviceCall {
            worktree: None,
            from: Some(agent),
            command,
        };
        let at = Some(self.worktree("a"));
        carry_out(&self.core, &call, at, &self.profile).map(|done| done.id)
    }

    fn open(&self, name: &str) -> String {
        self.ask(
            name,
            DeviceCommand::Open {
                base: None,
                platform: None,
            },
        )
        .unwrap()
    }

    fn close(&self, name: &str) {
        self.ask(name, DeviceCommand::Close { delete: false })
            .unwrap();
    }

    fn install(&self, name: &str) -> Result<String, DeviceProblem> {
        let app = "/build/App.app".into();
        self.ask(name, DeviceCommand::Install { app })
    }

    fn wait(&self, what: &str, ready: impl Fn(&DevicesSnapshot) -> bool) -> DevicesSnapshot {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let now = self.core.snapshot();
            if ready(&now) {
                return now;
            }
            assert!(
                Instant::now() < end,
                "not {what}: {now:#?}\n{:#?}",
                self.fake.calls()
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn row(&self, name: &str) -> Option<DeviceRow> {
        let worktree = self.worktree(name);
        row(&self.core.snapshot(), &worktree)
    }

    fn wait_row(&self, name: &str, what: &str, ready: impl Fn(&DeviceRow) -> bool) -> DeviceRow {
        let worktree = self.worktree(name);
        let found = |s: &DevicesSnapshot| row(s, &worktree);
        let now = self.wait(what, |s| found(s).is_some_and(|r| ready(&r)));
        found(&now).unwrap()
    }

    fn ready(&self, name: &str) -> DeviceRow {
        self.wait_row(name, "ready", |r| r.phase == DevicePhase::Ready {})
    }

    fn off(&self, name: &str) -> DeviceRow {
        self.wait_row(name, "off", |r| r.phase == DevicePhase::Off {})
    }

    fn opened(&self, name: &str) -> String {
        self.open(name);
        self.ready(name).udid.unwrap()
    }

    fn exists(&self, udid: &str) -> bool {
        self.fake.sims().iter().any(|s| s.udid == udid)
    }

    fn wait_for(&self, what: &str, done: impl Fn() -> bool) {
        self.wait(what, |_| done());
    }

    /// The runs kept of the worktree's device.
    fn runs(&self, name: &str) -> usize {
        let id = self.row(name).unwrap().id;
        let runs = self.dir.path().join("data/devices").join(id).join("runs");
        std::fs::read_dir(runs).map_or(0, |runs| runs.count())
    }

    fn booted(&self) -> usize {
        self.fake.sims().iter().filter(|s| s.boot.is_some()).count()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.core.leave();
        if !thread::panicking() {
            // What is being copied was left alone.
            assert_eq!(self.fake.broken(), [""; 0]);
        }
    }
}

fn row(s: &DevicesSnapshot, worktree: &WorktreeRef) -> Option<DeviceRow> {
    s.devices.iter().find(|d| d.worktree == *worktree).cloned()
}

fn core(dir: &tempfile::TempDir, fake: &Arc<Fake>, t: &Timings, boot: &str) -> Arc<Core> {
    with_registry(dir, DriverRegistry::new(fake.clone()), t, boot)
}

fn with_registry(
    dir: &tempfile::TempDir,
    drivers: DriverRegistry,
    t: &Timings,
    boot: &str,
) -> Arc<Core> {
    let channel = Channel::parse("test-devices").unwrap();
    let mut paths = ChannelPaths::new(channel, dir.path(), 0);
    paths.data_dir = dir.path().join("data");
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    let db = crate::db::open(&paths.data_dir.join(crate::db::DB_FILE)).unwrap();
    let shims = Shims {
        paths,
        epoch: 1,
        bin: Err("no viewer here".into()),
        script: None,
    };
    Core::new(drivers, shims, boot.into(), db, t.clone())
}

#[test]
fn a_worktree_gets_a_clone_of_a_base_made_once() {
    let w = World::with(Some(2), |_| ());
    let a = w.opened("a");
    let b = w.opened("b");
    assert_ne!(a, b);
    let s = w.core.snapshot();
    let [base] = &s.bases[..] else {
        panic!("{s:#?}")
    };
    assert_eq!(
        (base.model.as_str(), base.system.as_str()),
        ("iPhone 18", "iOS 27.3")
    );
    assert_eq!(base.clones, 2);
    assert!(matches!(base.state, DeviceBaseState::Ready { .. }));
    let creates = (w.fake.calls().iter())
        .filter(|c| c.starts_with("create"))
        .count();
    assert_eq!(creates, 1);
    // It can be used though its viewer can't start, and says why.
    let run = w.wait_row("a", "unavailable", |r| {
        r.run
            .as_ref()
            .is_some_and(|r| r.link != DeviceLink::Connecting {})
    });
    assert_eq!(
        run.run.unwrap().link,
        DeviceLink::Unavailable {
            why: "no viewer here".into()
        }
    );
    w.install("a").unwrap();
}

#[test]
fn a_clone_that_reaches_into_its_base_is_refused_and_deleted() {
    let w = World::new();
    w.fake.set_leaky();
    let apps = vec!["/build/App.app".to_owned()];
    let (model, system) = (None, None);
    w.ask(
        "a",
        DeviceCommand::AddBase {
            platform: None,
            model,
            system,
            apps,
        },
    )
    .unwrap();
    w.wait("prepared", |s| {
        matches!(s.bases[0].state, DeviceBaseState::Ready { .. })
    });
    w.open("a");
    let row = w.wait_row("a", "refused", |r| {
        r.problem.is_some() && r.phase == DevicePhase::Off {}
    });
    assert!(row.lease.is_none());
    let problem = row.problem.unwrap();
    assert!(problem.message.contains("shared files"), "{problem:?}");
    assert!(problem.detail.contains(APP), "{problem:?}");
    assert!(!problem.hint.is_empty());
    // Its screen could be watched by then, and nothing of that is left.
    assert_eq!((row.run, w.runs("a")), (None, 0));
    assert!(w.install("a").is_err());
    let base = &w.core.snapshot().bases[0];
    assert_eq!(base.state, DeviceBaseState::Unprepared {});
    w.wait_for("deleted", || w.fake.sims().len() == 1);
}

#[test]
fn a_second_worktree_waits_its_turn_and_can_give_up() {
    let w = World::new();
    w.opened("a");
    w.open("b");
    w.open("c");
    let queued = |position| DevicePhase::Queued {
        position,
        wait: DeviceWait::Slot {},
    };
    assert_eq!(w.row("b").unwrap().phase, queued(1));
    assert_eq!(w.row("c").unwrap().phase, queued(2));
    w.close("b");
    assert_eq!(w.row("b").unwrap().phase, DevicePhase::Off {});
    assert_eq!(w.row("c").unwrap().phase, queued(1));
    w.close("a");
    w.ready("c");
    assert_eq!(w.booted(), 1);
}

#[test]
fn worktrees_racing_for_the_last_place_never_exceed_it() {
    let w = World::with(Some(2), |_| ());
    w.opened("first");
    let names = ["a", "b", "c", "d", "e"];
    thread::scope(|s| {
        for name in names {
            s.spawn(|| w.open(name));
        }
    });
    let mut left: Vec<&str> = names.to_vec();
    while !left.is_empty() {
        let s = w.wait("one more ready", |s| {
            left.iter()
                .any(|n| row(s, &w.worktree(n)).is_some_and(|r| r.phase == DevicePhase::Ready {}))
        });
        assert!(s.pool.booted <= 2, "{s:#?}");
        left.retain(|n| {
            let ready = row(&s, &w.worktree(n)).unwrap().phase == DevicePhase::Ready {};
            if ready {
                w.close(n);
            }
            !ready
        });
    }
    assert_eq!(w.fake.most_booted(), 2);
}

#[test]
fn a_crash_between_making_a_clone_and_recording_it_leaks_nothing() {
    for op in ["clone", "create"] {
        let mut w = World::new();
        let stranger = w.fake.stranger("Aven iPhone");
        let core: Weak<Core> = Arc::downgrade(&w.core);
        w.fake.after(op, move |_| {
            core.upgrade().unwrap().leave();
            Ok(())
        });
        w.open("a");
        w.wait_for("made", || w.fake.calls().iter().any(|c| c.starts_with(op)));
        thread::sleep(Duration::from_millis(30));
        let orphan = w.fake.sims().last().unwrap().udid.clone();
        assert_ne!(orphan, stranger);
        w.restart();
        // The lease survived, and gets a clone that is recorded.
        let udid = w.ready("a").udid.unwrap();
        assert_ne!(udid, orphan);
        w.wait_for("orphan deleted", || !w.exists(&orphan));
        assert!(w.exists(&stranger));
        assert_eq!(w.fake.sims().len(), 3, "{op}: base, clone and stranger");
    }
}

#[test]
fn a_clone_that_turns_up_after_its_making_failed_is_deleted() {
    let w = World::with(Some(1), |t| t.settle = Duration::from_millis(20));
    w.fake
        .after("clone", |_| Err(DriverError::TimedOut("be cloned")));
    w.open("a");
    let row = w.wait_row("a", "failed", |r| r.problem.is_some());
    let problem = row.problem.unwrap();
    assert!(problem.message.contains("in time"));
    // Nothing was made, so there is nothing to start over from.
    assert!(!problem.start_over);
    w.wait_for("deleted", || w.fake.sims().len() == 1);
}

#[test]
fn a_boot_that_hangs_is_given_up() {
    let w = World::with(Some(1), |t| {
        t.boot = Duration::from_millis(50);
        t.settle = Duration::from_millis(20);
    });
    w.opened("a");
    w.close("a");
    w.off("a");
    w.fake.fault("boot", Fault::Hang);
    w.open("a");
    let row = w.wait_row("a", "given up", |r| {
        r.problem.is_some() && r.phase == DevicePhase::Off {}
    });
    assert!(row.lease.is_none());
    assert!(row.problem.unwrap().start_over);
    // The next try works.
    w.opened("a");
}

#[test]
fn one_opened_while_it_closes_comes_back() {
    let w = World::new();
    let udid = w.opened("a");
    let run = w.row("a").unwrap().run.unwrap().id;
    w.close("a");
    w.open("a");
    let row = w.wait_row("a", "ready anew", |r| {
        r.phase == DevicePhase::Ready {} && r.run.as_ref().is_some_and(|r| r.id != run)
    });
    assert_eq!(row.udid, Some(udid));
}

#[test]
fn closing_calls_off_a_boot() {
    let w = World::new();
    w.opened("a");
    w.close("a");
    w.off("a");
    assert_eq!(w.runs("a"), 1);
    w.fake.fault("boot", Fault::Hang);
    w.open("a");
    // It has a run before it has booted, for its screen to be watched.
    w.wait_row("a", "booting", |r| {
        matches!(r.phase, DevicePhase::Starting { .. }) && r.run.is_some()
    });
    assert_eq!(w.runs("a"), 2);
    w.close("a");
    let row = w.off("a");
    assert_eq!((row.problem, row.run), (None, None));
    assert_eq!(w.booted(), 0);
    // Nobody looks back on a start that was called off.
    assert_eq!(w.runs("a"), 1);
}

#[test]
fn a_device_that_never_shows_anything_is_let_go_all_the_same() {
    use super::lifecycle::{Failed, wait_shown};
    let begun = Instant::now();
    let limit = Duration::from_millis(50);
    assert!(wait_shown(limit, |_| Some(false), || Ok(())).is_ok());
    assert!(begun.elapsed() >= limit);
    // One that can't be asked isn't waited for, and one called off neither.
    assert!(wait_shown(HOUR, |_| None, || Ok(())).is_ok());
    assert!(wait_shown(HOUR, |_| Some(false), || Err(Failed::Stopped)).is_err());
}

#[test]
fn a_device_that_doesnt_shut_down_is_tried_until_it_does() {
    let w = World::new();
    w.opened("a");
    let busy = || w.fake.fails("shutdown", DriverError::Failed("busy".into()));
    busy();
    w.close("a");
    let row = w.wait_row("a", "told of", |r| r.problem.is_some());
    assert_eq!(row.phase, DevicePhase::Stopping {});
    assert_eq!(w.booted(), 1);
    w.fake.works("shutdown");
    assert_eq!(w.off("a").problem, None);
    assert_eq!(w.booted(), 0);

    // One that is wanted again needn't be off first.
    w.opened("a");
    busy();
    w.close("a");
    w.wait_row("a", "told of", |r| r.problem.is_some());
    assert_eq!(w.booted(), 1);
    w.open("a");
    assert_eq!(w.ready("a").problem, None);
    assert_eq!(w.booted(), 1);
}

#[test]
fn a_clone_deleted_outside_is_made_again() {
    let w = World::new();
    let old = w.opened("a");
    w.close("a");
    w.off("a");
    w.fake.delete_outside(&old);
    w.open("a");
    let row = w.ready("a");
    assert_ne!(row.udid.unwrap(), old);
    assert!(row.problem.unwrap().hint.contains("outside Chasm"));
}

#[test]
fn a_full_disk_is_told_and_leaves_nothing() {
    let w = World::new();
    w.opened("a");
    w.close("a");
    w.off("a");
    w.fake.fault("clone", Fault::Fail(DriverError::DiskFull));
    w.open("b");
    let row = w.wait_row("b", "failed", |r| r.problem.is_some());
    assert!(row.problem.unwrap().hint.contains("Free some space"));
    assert_eq!(w.booted(), 0);
    w.fake.set_free(1 << 30);
    w.open("c");
    w.wait_row("c", "failed", |r| r.problem.is_some());
    assert!(!w.fake.sims().iter().any(|s| s.boot.is_some()));
}

#[test]
fn a_missed_count_recovers_the_same_boot() {
    let w = World::with(Some(1), |t| t.settle = HOUR);
    let id = w.open("a");
    let ready = w.ready("a");
    w.core.with_live(&id, |live| {
        live.stage = super::core::Stage::Lost {
            since: Instant::now(),
            at: std::time::SystemTime::now(),
            before: [(live.udid.clone().unwrap(), live.boot.unwrap())].into(),
        };
    });
    w.core.poke();
    assert_eq!(w.ready("a").run.unwrap().id, ready.run.unwrap().id);
}

#[test]
fn a_shutdown_outside_ends_only_that_lease() {
    let w = World::with(Some(2), |t| t.settle = Duration::from_millis(20));
    let a = w.opened("a");
    w.opened("b");
    w.fake.shut_down_outside(&a);
    let row = w.wait_row("a", "told", |r| r.problem.is_some());
    assert!(row.lease.is_none());
    let problem = row.problem.unwrap();
    assert!(problem.message.starts_with("iPhone 1"), "{problem:?}");
    assert!(problem.message.ends_with(" stopped unexpectedly"));
    assert_eq!(w.row("b").unwrap().phase, DevicePhase::Ready {});
    assert!(w.core.snapshot().outage.is_none());
}

#[test]
fn an_outage_keeps_leases_and_brings_devices_back_one_by_one() {
    let w = World::with(Some(2), |_| ());
    let (a, b) = (w.opened("a"), w.opened("b"));
    let checks = |udid: &str| {
        let call = format!("containment {udid}");
        w.fake.calls().iter().filter(|c| **c == call).count()
    };
    // No report, but both stopped together.
    w.fake.crash(false);
    w.wait("over", |s| s.outage.as_ref().is_some_and(|o| o.over));
    for (name, udid) in [("a", &a), ("b", &b)] {
        let row = w.ready(name);
        assert!(row.lease.is_some());
        assert_eq!(row.udid.as_ref(), Some(udid));
        assert_eq!(checks(udid), 2, "checked again after the boot");
    }
}

#[test]
fn an_outage_of_one_device_is_known_by_its_report_and_backs_off() {
    let w = World::with(Some(1), |t| {
        t.settle = Duration::from_millis(50);
        t.backoff[1] = HOUR;
    });
    w.opened("a");
    w.fake.crash(true);
    w.wait("over", |s| s.outage.as_ref().is_some_and(|o| o.over));
    w.ready("a");
    thread::sleep(Duration::from_millis(60));
    w.fake.crash(true);
    let row = w.wait_row("a", "waiting", |r| {
        matches!(
            r.phase,
            DevicePhase::Queued {
                wait: DeviceWait::Outage { .. },
                ..
            }
        )
    });
    assert!(row.lease.is_some());
    let outage = w.core.snapshot().outage.unwrap();
    let message = outage.problem.message;
    assert!(message.contains("2 times in a row"), "{message}");
    // The wait is over.
    w.core
        .state()
        .platform(DevicePlatform::Ios)
        .outage
        .as_mut()
        .unwrap()
        .retry = Instant::now();
    w.ready("a");
}

#[test]
fn a_boot_cut_off_by_an_outage_is_tried_again() {
    let w = World::new();
    w.opened("a");
    w.close("a");
    w.off("a");
    w.fake.after("boot", |fake| {
        fake.crash(true);
        Err(DriverError::Failed("the service went away".into()))
    });
    w.open("a");
    w.wait("an outage", |s| s.outage.is_some());
    let row = w.ready("a");
    assert!(row.lease.is_some());
    assert_eq!(row.problem, None);
}

#[test]
fn simulators_chasm_didnt_boot_take_room() {
    let w = World::with(Some(2), |_| ());
    w.fake.boot_elsewhere(&["V", "W", "X", "Y"]);
    w.wait("counted", |s| s.pool.elsewhere == 4);
    w.open("a");
    let row = w.row("a").unwrap();
    let wait = DeviceWait::Elsewhere {};
    assert_eq!(row.phase, DevicePhase::Queued { position: 1, wait });
    w.fake.boot_elsewhere(&["V", "W", "X"]);
    w.ready("a");
    w.open("b");
    thread::sleep(Duration::from_millis(30));
    let phase = w.row("b").unwrap().phase;
    assert_eq!(phase, DevicePhase::Queued { position: 1, wait });
}

const GB: u64 = 1 << 30;

fn waits_for_memory(r: &DeviceRow) -> bool {
    let wait = DeviceWait::Memory {};
    r.phase == DevicePhase::Queued { position: 1, wait }
}

#[test]
fn a_mac_short_of_memory_starts_no_second_device() {
    let w = World::with(None, |_| ());
    w.fake.set_memory(64 * GB, 0, GB);
    w.fake.set_pressure(Pressure::Warning);
    w.opened("a");
    w.open("b");
    w.wait_row("b", "waiting", waits_for_memory);
    w.fake.set_pressure(Pressure::Normal);
    w.ready("b");
}

#[test]
fn as_many_devices_run_as_the_measured_memory_has_room_for() {
    let w = World::with(None, |_| ());
    // 28 GB are for use. The first runs even if there is no room for it.
    w.fake.set_memory(32 * GB, 30 * GB, 6 * GB);
    w.opened("a");
    w.wait("measured", |s| s.pool.next_bytes == Some(6 * GB));
    w.wait_row("a", "measured", |r| {
        r.memory_bytes.is_some_and(|b| b.abs_diff(6 * GB) < GB / 5)
    });
    w.open("b");
    w.wait_row("b", "waiting", waits_for_memory);
    assert_eq!(w.core.snapshot().pool.limit, 1);
    // Room for one more, and not for two.
    w.fake.set_memory(32 * GB, 14 * GB, 6 * GB);
    w.ready("b");
    w.open("c");
    w.wait_row("c", "waiting", waits_for_memory);
    let pool = w.core.snapshot().pool;
    assert_eq!((pool.limit, pool.fixed), (2, false));
    // Memory for many, but only so many at once.
    w.fake.set_memory(512 * GB, 0, GB);
    w.ready("c");
    w.wait("at the ceiling", |s| s.pool.limit == 4);
}

#[test]
fn the_users_number_of_devices_wins_over_what_is_measured() {
    let w = World::with(Some(2), |_| ());
    w.fake.set_memory(32 * GB, 31 * GB, 6 * GB);
    w.fake.set_pressure(Pressure::Warning);
    w.opened("a");
    w.opened("b");
    let pool = w.core.snapshot().pool;
    assert_eq!((pool.limit, pool.fixed), (2, true));
    w.close("b");
    w.off("b");
    // Another would have the system end apps.
    w.fake.set_pressure(Pressure::Critical);
    thread::sleep(Duration::from_millis(50));
    w.open("b");
    w.wait_row("b", "waiting", waits_for_memory);
}

#[test]
fn a_device_boots_with_the_services_its_project_asks_for() {
    let mut w = World::new();
    w.profile = Profile::named("slim+push");
    let udid = w.opened("a");
    let services = |w: &World| {
        let sims = w.fake.sims();
        let of = sims.iter().find(|s| s.udid == udid);
        of.unwrap().services.clone()
    };
    assert_eq!(services(&w), "slim+push");
    // Set after the clone was made and before it first booted.
    let calls = w.fake.calls();
    let at = |call: String| calls.iter().position(|c| *c == call).unwrap();
    assert!(at(format!("services {udid}")) < at(format!("boot {udid}")));
    // The base is left as it is.
    let given = calls.iter().filter(|c| c.starts_with("services"));
    assert_eq!(given.count(), 1);

    let has = |row: &DeviceRow, name: &str| row.off.iter().any(|f| f.name == name);
    let row = w.row("a").unwrap();
    assert!(has(&row, "storekit") && !has(&row, "push"));
    let profiles = |row: &DeviceRow| {
        let lease = row.lease.as_ref().unwrap().profile.clone();
        (lease, row.run.as_ref().unwrap().profile.clone())
    };
    let named = |name: &str| Some(name.to_owned());
    assert_eq!(profiles(&row), (named("slim+push"), named("slim+push")));

    // The project changes its mind: the one that runs stays as it is, over
    // a restart of chasmd too, and the next boot follows.
    w.profile = Profile::Stock;
    w.open("a");
    w.restart();
    let row = w.ready("a");
    assert_eq!(profiles(&row), (named("stock"), named("slim+push")));
    assert!(has(&row, "storekit"));
    w.close("a");
    w.off("a");
    w.open("a");
    let row = w.ready("a");
    assert_eq!(profiles(&row), (named("stock"), named("stock")));
    assert_eq!(services(&w), "stock");
    assert!(row.off.is_empty());
}

#[test]
fn a_device_nobody_uses_is_given_up_and_shut_down() {
    let w = World::new();
    let udid = w.opened("a");
    let id = w.row("a").unwrap().id;
    let long_ago = crate::now_ms() - 2 * HOUR.as_millis() as i64;
    let unused_since = move |core: &Core, id: &str| core.with_live(id, |l| l.used_ms = long_ago);
    // An install that takes longer keeps it.
    let (core, installing) = (Arc::downgrade(&w.core), id.clone());
    w.fake.after("install", move |_| {
        let core = core.upgrade().unwrap();
        unused_since(&core, &installing);
        let end = Instant::now() + Duration::from_secs(20);
        while core.state().live[&installing].used_ms == long_ago {
            assert!(Instant::now() < end, "not seen to be in use");
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    });
    w.install("a").unwrap();
    let row = w.row("a").unwrap();
    assert_eq!(row.phase, DevicePhase::Ready {});
    assert!(row.lease.is_some());
    unused_since(&w.core, &id);
    let row = w.off("a");
    assert!(row.lease.is_none());
    assert!(row.unused);
    assert!(w.exists(&udid), "its simulator is kept");
    // Closed by the user it is off for another reason.
    w.close("a");
    assert!(!w.row("a").unwrap().unused);
}

#[test]
fn a_restarted_chasmd_takes_devices_up_and_checks_them() {
    let mut w = World::new();
    let udid = w.opened("a");
    let before = w.fake.calls().len();
    w.restart();
    let row = w.ready("a");
    assert_eq!(row.udid.as_ref(), Some(&udid));
    assert!(row.lease.is_some());
    let calls = w.fake.calls()[before..].to_vec();
    assert!(calls.contains(&format!("containment {udid}")));
    assert!(!calls.iter().any(|c| c.starts_with("shutdown")));
}

/// The app shows what it heard last until it is told otherwise.
#[test]
fn a_new_chasmd_says_nothing_of_devices_until_it_knows_them() {
    let mut w = World::new();
    w.opened("a");
    w.core.leave();
    w.core = core(&w.dir, &w.fake, &w.t, "boot-1");
    let (stream, peer) = IpcStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut peer = BufReader::new(peer);
    let conn = Arc::new(Conn::new(stream, Limits::default()));
    let writer = conn.clone();
    thread::spawn(move || writer.run_writer());
    // One that leaves meanwhile is told nothing.
    w.core.subscribe(conn.clone(), SubId(1));
    w.core.subscribe(conn.clone(), SubId(2));
    w.core.unsubscribe(conn.id, SubId(1));
    w.core.changed();
    w.start(true);
    let msg = wire::read::<ServerMsg>(&mut peer).unwrap();
    let Some(ServerMsg::Snapshot {
        sub: SubId(2),
        body: TopicSnapshot::Devices { snapshot },
        ..
    }) = msg
    else {
        panic!("{msg:?}");
    };
    assert!(snapshot.enabled);
    let phase = &snapshot.devices[0].phase;
    assert!(
        matches!(phase, DevicePhase::Starting { .. } | DevicePhase::Ready {}),
        "{phase:?}"
    );
}

#[test]
fn a_request_that_waits_keeps_its_place_over_a_restart() {
    let mut w = World::with(Some(1), |t| t.lapse = Duration::from_millis(1));
    w.fake.boot_elsewhere(&["V", "W", "X", "Y"]);
    w.wait("counted", |s| s.pool.elsewhere == 4);
    w.open("a");
    thread::sleep(Duration::from_millis(20));
    w.restart();
    w.wait("counted", |s| s.pool.elsewhere == 4);
    let queued = |r: &DeviceRow| matches!(r.phase, DevicePhase::Queued { .. });
    w.wait_row("a", "waiting", queued);
}

#[test]
fn a_restarted_mac_leaves_no_lease() {
    let mut w = World::new();
    let udid = w.opened("a");
    w.fake.crash(false);
    w.restart_in("boot-2", true);
    let row = w.off("a");
    assert!(row.lease.is_none());
    assert_eq!(row.udid, Some(udid));
}

#[test]
fn a_device_booted_again_outside_is_checked_again() {
    let w = World::new();
    let udid = w.opened("a");
    w.fake.reboot_outside(&udid);
    let check = format!("containment {udid}");
    w.wait_for("checked again", || {
        w.fake.calls().iter().filter(|c| **c == check).count() == 2
    });
    w.ready("a");
}

#[test]
fn a_lost_database_deletes_nothing() {
    let mut w = World::new();
    w.opened("a");
    w.close("a");
    w.off("a");
    let before = w.fake.sims().len();
    w.core.leave();
    std::fs::remove_dir_all(w.dir.path().join("data")).unwrap();
    w.restart();
    let s = w.wait("listed", |s| s.unrecorded.len() == before);
    assert!(s.devices.is_empty());
    thread::sleep(Duration::from_millis(50));
    assert_eq!(w.fake.sims().len(), before);
}

#[test]
fn while_off_no_simulator_is_looked_at() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let core = core(&dir, &fake, &quick(), "boot-1");
    core.configure(false, Some(1));
    let managing = core.clone();
    thread::spawn(move || managing.manage());
    let open = DeviceCall {
        worktree: None,
        from: None,
        command: DeviceCommand::Open {
            base: None,
            platform: None,
        },
    };
    let refused = carry_out(&core, &open, None, &Profile::Stock).unwrap_err();
    assert!(refused.hint.contains("devices.enabled"));
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.calls(), [""; 0]);
    assert_eq!(core.snapshot(), DevicesSnapshot::default());
    core.leave();
}

#[test]
fn turning_devices_off_shuts_them_down_and_then_looks_no_more() {
    let mut w = World::new();
    let udid = w.opened("a");
    w.core.configure(false, Some(1));
    w.wait_for("shut down", || w.booted() == 0);
    assert!(w.exists(&udid));
    // Also when it was turned off while no chasmd ran.
    w.core.configure(true, Some(1));
    w.opened("a");
    w.restart_in("boot-1", false);
    w.wait_for("shut down", || w.booted() == 0);
    w.wait_for("wound down", || !w.core.state().winding_down);
    let calls = w.fake.calls().len();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(w.fake.calls().len(), calls);
}

#[test]
fn while_off_what_chasm_made_can_be_deleted_and_nothing_starts() {
    let mut w = World::new();
    for name in ["a", "b", "c"] {
        w.opened(name);
        w.close(name);
        w.off(name);
    }
    let base = w.core.snapshot().bases[0].id.clone();
    w.core.configure(false, Some(1));
    let quiet = |w: &World| {
        w.wait_for("wound down", || !w.core.state().winding_down);
        let calls = w.fake.calls().len();
        thread::sleep(Duration::from_millis(50));
        assert_eq!(w.fake.calls().len(), calls);
        calls
    };
    let before = quiet(&w);
    // They are still listed, for whoever wants to delete them.
    let listed = w.core.snapshot();
    assert!(!listed.enabled);
    assert_eq!((listed.devices.len(), listed.bases.len()), (3, 1));

    let delete = || DeviceCommand::Close { delete: true };
    for refused in [
        DeviceCommand::Open {
            base: None,
            platform: None,
        },
        DeviceCommand::RefreshBase { base: base.clone() },
        DeviceCommand::Close { delete: false },
    ] {
        let refused = w.ask("a", refused).unwrap_err();
        assert!(refused.hint.contains("devices.enabled"));
    }
    w.ask("a", delete()).unwrap();
    w.wait_for("deleted", || w.fake.sims().len() == 3);
    quiet(&w);
    // A worktree that is removed takes its device along.
    let path = w.worktree("b").path;
    w.core.forget_worktree(&path);
    w.core.wind_down();
    w.wait_for("deleted", || w.fake.sims().len() == 2);
    // chasmd may stop before it is done.
    w.core.leave();
    w.ask("c", delete()).unwrap();
    w.ask("c", DeviceCommand::DeleteBase { base }).unwrap();
    w.restart_in("boot-1", false);
    w.wait_for("deleted", || w.fake.sims().is_empty());
    assert_eq!(w.core.snapshot(), DevicesSnapshot::default());
    quiet(&w);
    let calls = w.fake.calls();
    let starts = |c: &&String| {
        ["boot ", "clone ", "create "]
            .iter()
            .any(|s| c.starts_with(s))
    };
    assert_eq!(calls[before..].iter().find(starts), None);
}

#[test]
fn a_removed_worktrees_device_goes_with_it() {
    let w = World::new();
    let udid = w.opened("a");
    let path: PathBuf = w.worktree("a").path.into();
    w.core.forget_worktree(path.to_str().unwrap());
    assert_eq!(w.row("a"), None);
    w.wait_for("deleted", || !w.exists(&udid));
    // One removed outside Chasm is noticed.
    let udid = w.opened("a");
    std::fs::remove_dir_all(&path).unwrap();
    w.wait_for("deleted", || !w.exists(&udid));
    // One restored starts afresh.
    assert_ne!(w.opened("a"), udid);
}

#[test]
fn a_session_that_moves_away_gives_up_the_device_it_took() {
    let w = World::new();
    let agent = SessionId(ulid::Ulid::generate());
    let call = DeviceCall {
        worktree: None,
        from: Some(agent),
        command: DeviceCommand::Open {
            base: None,
            platform: None,
        },
    };
    carry_out(&w.core, &call, Some(w.worktree("a")), &Profile::Stock).unwrap();
    let udid = w.ready("a").udid.unwrap();
    w.open("b");
    let a = w.worktree("a").path;
    // Another's leaving changes nothing.
    let other = ulid::Ulid::generate().to_string();
    w.core.session_left(&a, &other);
    assert!(w.row("a").unwrap().lease.is_some());

    w.core.session_left(&a, &agent.to_string());
    w.ready("b");
    assert!(w.off("a").lease.is_none());
    assert!(w.exists(&udid), "what is on it is kept");
    // The user's stays.
    w.core
        .session_left(&w.worktree("b").path, &agent.to_string());
    assert!(w.row("b").unwrap().lease.is_some());
}

#[test]
fn a_base_can_be_made_anew_and_deleted() {
    let w = World::new();
    w.opened("a");
    let base = w.core.snapshot().bases[0].id.clone();
    let refresh = || DeviceCommand::RefreshBase { base: base.clone() };
    w.ask("a", refresh()).unwrap();
    // It waits for a place as a device does.
    let state = w.core.snapshot().bases[0].state.clone();
    assert!(matches!(state, DeviceBaseState::Queued { .. }), "{state:?}");
    w.close("a");
    w.wait("ready", |s| {
        matches!(s.bases[0].state, DeviceBaseState::Ready { .. })
    });
    let delete = DeviceCommand::DeleteBase { base: base.clone() };
    w.ask("a", delete).unwrap();
    // A device made from it doesn't need it.
    w.opened("a");
    w.wait_for("deleted", || w.fake.sims().len() == 1);
}

#[test]
fn what_is_made_and_given_up_during_a_listing_is_deleted() {
    let w = World::with(Some(2), |_| ());
    w.opened("a");
    let base = w.core.snapshot().bases[0].id.clone();
    let (begun, begins) = std::sync::mpsc::channel();
    let (end, ends) = std::sync::mpsc::channel::<()>();
    let ends = std::sync::Mutex::new(ends);
    w.fake.after("list", move |_| {
        let _ = begun.send(());
        let _ = ends.lock().unwrap().recv_timeout(Duration::from_secs(20));
        Ok(())
    });
    begins.recv_timeout(Duration::from_secs(20)).unwrap();
    let refresh = DeviceCommand::RefreshBase { base: base.clone() };
    w.ask("a", refresh).unwrap();
    w.wait("made anew", |s| {
        matches!(s.bases[0].state, DeviceBaseState::Ready { .. })
    });
    w.ask("a", DeviceCommand::DeleteBase { base }).unwrap();
    end.send(()).unwrap();
    w.wait_for("deleted", || w.fake.sims().len() == 1);
}

#[test]
fn an_agent_reaches_only_its_own_worktree() {
    let at = |path: &str| WorktreeRef {
        project: ProjectId("p".into()),
        path: path.into(),
    };
    let own = Some(at("/w/own"));
    assert_eq!(reached(None, own.clone()), Ok(at("/w/own")));
    assert_eq!(reached(own.as_ref(), own.clone()), Ok(at("/w/own")));
    assert!(reached(Some(&at("/w/other")), own).is_err());
    assert!(reached(None, None).is_err());
    for command in [
        DeviceCommand::Open {
            base: None,
            platform: None,
        },
        DeviceCommand::AddBase {
            platform: None,
            model: None,
            system: None,
            apps: Vec::new(),
        },
    ] {
        assert!(agent_may(&command).is_ok(), "{command:?}");
    }
    for command in [
        DeviceCommand::RefreshBase { base: "b".into() },
        DeviceCommand::DeleteBase { base: "b".into() },
    ] {
        let refused = agent_may(&command).unwrap_err();
        assert!(
            refused.message.contains("other worktrees"),
            "{command:?}: {refused:?}"
        );
    }
    assert!(agent_may(&DeviceCommand::DeclineAsk {}).is_err());
}

#[test]
fn what_is_installed_is_published_to_choose_from() {
    let w = World::new();
    let now = w.wait("looked for", |s| !s.installed.is_empty());
    let newest = now.installed.last().unwrap();
    assert_eq!(newest.system, "iOS 27.3");
    // Each can be asked for by the names published, and two agents asking at
    // once share the same base without disturbing it.
    let model = newest.models[0].clone();
    let (begun, begins) = std::sync::mpsc::channel();
    let (end, ends) = std::sync::mpsc::channel();
    let ends = std::sync::Mutex::new(ends);
    w.fake.after("create", move |_| {
        let _ = begun.send(());
        let _ = ends.lock().unwrap().recv_timeout(Duration::from_secs(10));
        Ok(())
    });
    let add = || DeviceCommand::AddBase {
        platform: None,
        model: Some(model.clone()),
        system: Some(newest.system.clone()),
        apps: Vec::new(),
    };
    let (a, b) = thread::scope(|s| {
        let first = s.spawn(|| {
            let call = DeviceCall {
                worktree: None,
                from: Some(SessionId(ulid::Ulid::generate())),
                command: add(),
            };
            carry_out(&w.core, &call, Some(w.worktree("one")), &w.profile).map(|d| d.id)
        });
        let second = s.spawn(|| {
            let call = DeviceCall {
                worktree: None,
                from: Some(SessionId(ulid::Ulid::generate())),
                command: add(),
            };
            carry_out(&w.core, &call, Some(w.worktree("two")), &w.profile).map(|d| d.id)
        });
        (
            first.join().unwrap().unwrap(),
            second.join().unwrap().unwrap(),
        )
    });
    assert_eq!(a, b);
    begins.recv().unwrap();
    // Asking again while it is being prepared doesn't make a second base, and
    // opening from it waits until the base is ready.
    assert_eq!(w.ask("one", add()).unwrap(), a);
    w.ask(
        "one",
        DeviceCommand::Open {
            base: Some(a.clone()),
            platform: None,
        },
    )
    .unwrap();
    end.send(()).unwrap();
    let row = w.ready("one");
    assert_eq!(row.base.as_deref(), Some(a.as_str()));
    assert_eq!(row.model, model);
    assert_eq!(w.ask("one", add()).unwrap(), a);
    let snap = w.core.snapshot();
    assert_eq!(snap.bases.len(), 1);
    assert_eq!(snap.bases[0].model, model);
    let creates = w
        .fake
        .calls()
        .iter()
        .filter(|c| c.starts_with("create "))
        .count();
    assert_eq!(creates, 1);
}

/// Has the next copy wait: the first tells that it has begun, the second
/// ends it.
fn slow_copy(w: &World) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (begun, begins) = std::sync::mpsc::channel();
    let (end, ends) = std::sync::mpsc::channel();
    let ends = std::sync::Mutex::new(ends);
    w.fake.after("clone", move |_| {
        let _ = begun.send(());
        let _ = ends.lock().unwrap().recv_timeout(Duration::from_secs(10));
        Ok(())
    });
    (begins, end)
}

#[test]
fn a_base_is_deleted_only_once_nothing_is_copied_from_it() {
    for delete in [true, false] {
        let w = World::with(Some(2), |_| ());
        w.opened("a");
        let base = w.core.snapshot().bases[0].id.clone();
        let from = {
            let db = w.core.db();
            let base = super::store::base(&db, &base).unwrap().unwrap();
            base.sim.udid.unwrap()
        };
        let (begun, end) = slow_copy(&w);
        w.open("b");
        begun.recv().unwrap();
        let command = match delete {
            true => DeviceCommand::DeleteBase { base },
            false => DeviceCommand::RefreshBase { base },
        };
        w.ask("b", command).unwrap();
        thread::sleep(Duration::from_millis(80));
        assert!(w.exists(&from), "delete: {delete}");
        end.send(()).unwrap();
        let row = w.ready("b");
        assert_eq!(row.problem, None, "delete: {delete}");
        w.wait_for("deleted", || !w.exists(&from));
    }
}

#[test]
fn a_copy_that_outlives_its_chasmd_keeps_its_source() {
    let mut w = World::new();
    let core = Arc::downgrade(&w.core);
    w.fake.after("clone", move |fake| {
        fake.linger();
        core.upgrade().unwrap().leave();
        Ok(())
    });
    w.open("a");
    w.wait_for("half made", || w.fake.sims().len() == 2);
    thread::sleep(Duration::from_millis(20));
    let [from, copy] = [0, 1].map(|n| w.fake.sims()[n].udid.clone());
    w.restart();
    w.close("a");
    let base = w.wait("a base", |s| !s.bases.is_empty()).bases[0]
        .id
        .clone();
    w.ask("a", DeviceCommand::DeleteBase { base }).unwrap();
    thread::sleep(Duration::from_millis(160));
    assert!(w.exists(&from));
    w.fake.end_copies();
    // The device may have been copied anew before it was closed, and keeps that.
    let gone = || !w.exists(&from) && !w.exists(&copy);
    w.wait_for("both deleted", gone);
}

/// Who has control of a device.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    ByNobody,
    ByUser,
    ByItself,
    ByAnother,
    ByAnotherIdle,
    ByAnotherThatEnded,
    /// Its shim isn't connected yet.
    Unknown,
}

/// What can be done to a device.
#[derive(Clone, Copy, Debug)]
enum Doing {
    Close,
    Delete,
    Install,
    Reset,
    /// These two while looking at what comes of it.
    ActLaunch,
    ActOpenUrl,
}

fn agent() -> SessionId {
    SessionId(ulid::Ulid::generate())
}

/// Whether `who`, or the user, gets to do it.
fn gets_to(doing: Doing, held: Held, by_user: bool) -> bool {
    let w = World::new();
    w.opened("a");
    w.install("a").unwrap();
    let path = w.worktree("a").path;
    w.wait_row("a", "without a viewer", |r| {
        let link = r.run.as_ref().map(|r| &r.link);
        matches!(link, Some(DeviceLink::Unavailable { .. }))
    });
    let me = agent();
    let other = |session: String| {
        Some(Some(Actor::Agent {
            session,
            turn: None,
        }))
    };
    let another = || other(agent().to_string());
    let control = match held {
        Held::ByNobody => Some(None),
        Held::ByUser => Some(Some(Actor::User)),
        Held::ByItself => other(me.to_string()),
        Held::ByAnother | Held::ByAnotherIdle | Held::ByAnotherThatEnded => another(),
        Held::Unknown => None,
    };
    let ended = held == Held::ByAnotherThatEnded;
    let known = move |_: &str| super::hold::Known {
        title: Some("Fix the login".into()),
        ended,
    };
    let _ = w.core.who.set(Box::new(known));
    let ago = Duration::from_secs(if held == Held::ByAnotherIdle { 121 } else { 5 });
    w.core.run_of(&path).unwrap().1.pretend(control, ago);

    let before = w.fake.calls().len();
    let did = |op: &str| w.fake.calls()[before..].iter().any(|c| c.starts_with(op));
    let bundle = APP.to_owned();
    let from = (!by_user).then_some(me);
    let command = |command: DeviceCommand, op: &str| {
        let done = match from {
            None => w.ask("a", command),
            Some(me) => w.by(me, command),
        };
        if done.is_err() {
            assert!(!did(op), "refused, and done all the same");
            assert!(w.row("a").unwrap().lease.is_some());
        }
        done.is_ok()
    };
    let act = |input: DeviceInput, op: &str| {
        let verb = DeviceVerb::Act {
            input,
            expect: None,
            limit_ms: Some(10),
        };
        let asked = drive::Asked {
            worktree: &w.worktree("a"),
            actor: match from {
                None => Actor::User,
                Some(me) => Actor::Agent {
                    session: me.to_string(),
                    turn: None,
                },
            },
            verb: &verb,
            probe: false,
            gone: &Default::default(),
        };
        let told = drive::run(&w.core, &asked);
        let refused = matches!(
            told.outcome,
            DeviceOutcome::NotInControl | DeviceOutcome::NotDone
        );
        assert_ne!(refused, did(op), "{told:?}");
        !refused
    };
    match doing {
        Doing::Close => command(DeviceCommand::Close { delete: false }, "shutdown"),
        Doing::Delete => command(DeviceCommand::Close { delete: true }, "shutdown"),
        Doing::Install => {
            let app = "/build/App.app".into();
            command(DeviceCommand::Install { app }, "install")
        }
        Doing::Reset => command(DeviceCommand::ResetApp { bundle }, "reset"),
        Doing::ActLaunch => {
            let (args, env) = Default::default();
            act(DeviceInput::Launch { bundle, args, env }, "launch")
        }
        Doing::ActOpenUrl => {
            let url = "app://x".into();
            act(DeviceInput::OpenUrl { url }, "openurl")
        }
    }
}

#[test]
fn what_an_agent_may_do_to_a_device_depends_only_on_who_holds_it() {
    let doing = [
        Doing::Close,
        Doing::Delete,
        Doing::Install,
        Doing::Reset,
        Doing::ActLaunch,
        Doing::ActOpenUrl,
    ];
    let holders = [
        (Held::ByNobody, true),
        (Held::ByUser, false),
        (Held::ByItself, true),
        (Held::ByAnother, false),
        (Held::ByAnotherIdle, true),
        (Held::ByAnotherThatEnded, true),
        (Held::Unknown, false),
    ];
    let wrong = std::sync::Mutex::new(Vec::new());
    thread::scope(|s| {
        let wrong = &wrong;
        for doing in doing {
            // Two of them meet every holder; the rest share their check.
            let all = matches!(doing, Doing::Close | Doing::ActLaunch);
            for (held, may) in holders {
                if !all && !matches!(held, Held::ByNobody | Held::ByAnother) {
                    continue;
                }
                s.spawn(move || {
                    if gets_to(doing, held, false) != may {
                        wrong.lock().unwrap().push(format!("{doing:?} {held:?}"));
                    }
                });
                // The user always does.
                if matches!(held, Held::ByAnother) {
                    s.spawn(move || {
                        if !gets_to(doing, held, true) {
                            wrong
                                .lock()
                                .unwrap()
                                .push(format!("{doing:?} {held:?} by user"));
                        }
                    });
                }
            }
        }
    });
    let mut wrong = wrong.into_inner().unwrap();
    wrong.sort();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn what_an_agent_that_ended_still_does_is_not_cut_off() {
    let w = World::new();
    w.opened("a");
    let known = |_: &str| super::hold::Known {
        title: None,
        ended: true,
    };
    let _ = w.core.who.set(Box::new(known));
    let session = agent().to_string();
    let path = w.worktree("a").path;
    let control = Actor::Agent {
        session: session.clone(),
        turn: None,
    };
    let run = w.core.run_of(&path).unwrap().1;
    run.pretend(Some(Some(control)), Duration::ZERO);
    let at_it = w.core.permit(&path, Some(&session)).ok().unwrap();
    let close = || w.by(agent(), DeviceCommand::Close { delete: false });
    let told = close().unwrap_err();
    assert!(told.hint.contains("right now"), "{told:?}");
    drop(at_it);
    assert!(close().is_ok());
}

#[test]
fn an_agent_that_opens_the_users_device_doesnt_take_it() {
    let w = World::new();
    w.opened("a");
    let a = w.worktree("a").path;
    let (one, two) = (agent(), agent());
    let open = || DeviceCommand::Open {
        base: None,
        platform: None,
    };
    w.by(one, open()).unwrap();
    w.core.session_left(&a, &one.to_string());
    assert!(w.row("a").unwrap().lease.is_some(), "it is the user's");

    // Of two agents, the last has it.
    w.close("a");
    w.off("a");
    w.by(one, open()).unwrap();
    w.by(two, open()).unwrap();
    w.core.session_left(&a, &one.to_string());
    assert!(w.row("a").unwrap().lease.is_some());
    w.core.session_left(&a, &two.to_string());
    assert!(w.row("a").unwrap().lease.is_none());
}

fn without_xcode(w: &World) {
    let why = "xcrun: error: unable to find utility".into();
    w.fake.fails(
        "list",
        DriverError::MissingToolchain {
            platform: DevicePlatform::Ios,
            detail: why,
        },
    );
}

#[test]
fn a_missing_xcode_is_told_until_there_is_one() {
    let w = World::new();
    without_xcode(&w);
    let told = w.wait("told", |s| s.problem.is_some()).problem.unwrap();
    assert_eq!(told.message, "Chasm needs Xcode for its devices");
    assert!(!told.hint.contains("xcrun"), "{told:?}");
    w.fake.works("list");
    w.wait("over", |s| s.problem.is_none());
}

#[test]
fn a_project_that_turns_into_one_for_devices_is_told_of() {
    let w = World::new();
    let add = |id: &str| {
        let root = w.dir.path().join(id);
        std::fs::create_dir_all(&root).unwrap();
        let kind = if id == "home" { "home" } else { "folder" };
        let sql = "INSERT INTO projects (project_id, kind, root, name, created_at) \
                   VALUES (?1, ?2, ?3, ?1, 1)";
        let root = root.to_str().unwrap();
        w.core.db().execute(sql, [id, kind, root]).unwrap();
    };
    let app = |id: &str| {
        let app = w.dir.path().join(id).join("ios/App.xcodeproj");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("project.pbxproj"), "SDKROOT = iphoneos;\n").unwrap();
    };
    ["app", "home", "tool"].into_iter().for_each(add);
    app("app");
    app("home");
    let told = |ids: &'static [&str]| {
        move |s: &DevicesSnapshot| {
            s.projects
                .iter()
                .map(|p| p.0.as_str())
                .eq(ids.iter().copied())
        }
    };
    w.wait("the one", told(&["app"]));
    // Home is all of the user's, and isn't looked through.
    thread::sleep(w.t.projects * 5);
    assert!(told(&["app"])(&w.core.snapshot()));
    app("tool");
    w.wait("both", told(&["app", "tool"]));
    // Those that come while devices are off are seen once they are on.
    w.core.configure(false, Some(1));
    add("late");
    app("late");
    w.core.configure(true, Some(1));
    w.wait("all three", told(&["app", "late", "tool"]));
    let gone = "DELETE FROM projects WHERE project_id = 'late'";
    w.core.db().execute(gone, []).unwrap();
    std::fs::remove_dir_all(w.dir.path().join("tool/ios")).unwrap();
    w.wait("the one again", told(&["app"]));
    (w.core.db())
        .execute("DELETE FROM projects WHERE project_id = 'app'", [])
        .unwrap();
    w.wait("none", told(&[]));
}

fn open_on(platform: DevicePlatform) -> DeviceCommand {
    DeviceCommand::Open {
        base: None,
        platform: Some(platform),
    }
}

#[test]
fn mixed_devices_share_fifo_and_count_external_ids_per_platform() {
    use DevicePlatform::{Android, Ios};
    let android = Fake::for_platform(Android);
    let w = World::with_drivers(Some(1), |_| (), Some(android.clone()));
    w.fake.boot_elsewhere(&["X", "Y"]);
    android.boot_elsewhere(&["X", "Y"]);
    w.wait("four external devices", |s| s.pool.elsewhere == 4);
    w.ask("a", open_on(Android)).unwrap();
    assert_eq!(w.row("a").unwrap().platform, Android);
    assert!(matches!(
        w.row("a").unwrap().phase,
        DevicePhase::Queued {
            wait: DeviceWait::Elsewhere {},
            ..
        }
    ));
    w.ask("b", open_on(Ios)).unwrap();
    w.ask("c", open_on(Android)).unwrap();
    android.boot_elsewhere(&[]);
    w.ready("a");
    for (name, position) in [("b", 1), ("c", 2)] {
        assert_eq!(
            w.row(name).unwrap().phase,
            DevicePhase::Queued {
                position,
                wait: DeviceWait::Slot {}
            }
        );
    }
    w.close("a");
    w.ready("b");
    assert_eq!(w.core.snapshot().pool.booted, 1);
    w.close("b");
    w.ready("c");
}

#[test]
fn mixed_devices_can_switch_after_a_failed_first_clone() {
    let w = World::with_drivers(
        Some(1),
        |_| (),
        Some(Fake::for_platform(DevicePlatform::Android)),
    );
    w.fake.fault("clone", Fault::Fail(DriverError::DiskFull));
    let id = w.open("a");
    w.wait_row("a", "failed", |r| r.problem.is_some() && r.lease.is_none());
    assert_eq!(w.ask("a", open_on(DevicePlatform::Android)).unwrap(), id);
    assert_eq!(w.ready("a").platform, DevicePlatform::Android);
}

#[test]
fn mixed_devices_keep_their_base_until_deleted() {
    use DevicePlatform::{Android, Ios};
    let android = Fake::for_platform(Android);
    let w = World::with_drivers(Some(2), |_| (), Some(android.clone()));
    let ios = w.opened("a");
    let base = w.ready("a").base;
    assert!(
        w.ask(
            "b",
            DeviceCommand::Open {
                platform: Some(Android),
                base
            }
        )
        .is_err()
    );
    let id = w.ask("b", open_on(Android)).unwrap();
    let b = w.ready("b");
    assert_eq!(b.platform, Android);
    assert_eq!(b.udid.as_deref(), Some(ios.as_str()));
    assert_eq!(w.open("b"), id);
    assert!(w.install("b").is_err());
    w.ask(
        "b",
        DeviceCommand::Install {
            app: "/build/App.apk".into(),
        },
    )
    .unwrap();
    w.close("b");
    w.off("b");
    assert!(w.ask("b", open_on(Ios)).is_err());
    w.ask("b", DeviceCommand::Close { delete: true }).unwrap();
    w.wait_for("Android clone deleted", || android.sims().len() == 1);
    assert!(w.exists(&ios));
    assert_ne!(w.open("b"), id);
    assert_eq!(w.ready("b").base, w.ready("a").base);
}

#[test]
fn mixed_devices_skip_a_platform_that_cannot_count_boots() {
    use DevicePlatform::{Android, Ios};
    for (missing, other) in [(Ios, Android), (Android, Ios)] {
        let android = Fake::for_platform(Android);
        let w = World::with_drivers(Some(1), |_| (), Some(android.clone()));
        let failed = if missing == Android {
            &android
        } else {
            &w.fake
        };
        let error = DriverError::MissingToolchain {
            platform: missing,
            detail: "missing".into(),
        };
        failed.fails("booted", error.clone());
        failed.fails("runtimes", error);
        w.wait("platform problem", |s| {
            s.platforms
                .iter()
                .any(|p| p.platform == missing && p.problem.is_some() && p.looked)
                && !s.installed.iter().any(|r| r.platform == missing)
        });
        w.open("a");
        assert_eq!(w.row("a").unwrap().platform, other);
        assert_eq!(w.ready("a").platform, other);
        assert_eq!(w.core.snapshot().problem.is_some(), missing == Ios);
    }
}

#[test]
fn mixed_devices_skip_ios_outage_without_restarting_android() {
    use DevicePlatform::{Android, Ios};
    let android = Fake::for_platform(Android);
    let w = World::with_drivers(Some(2), |t| t.backoff = [HOUR; 4], Some(android));
    w.ask("a", open_on(Ios)).unwrap();
    w.ready("a");
    w.ask("b", open_on(Android)).unwrap();
    assert_eq!(w.ready("b").platform, Android);
    w.fake.crash(true);
    w.wait("ios outage", |s| s.outage.is_some() && s.pool.booted == 1);
    w.ask("c", open_on(Android)).unwrap();
    w.ready("c");
    assert_eq!(w.row("b").unwrap().phase, DevicePhase::Ready {});
    assert!(
        w.core
            .snapshot()
            .platforms
            .iter()
            .any(|p| p.platform == Android && p.outage.is_none())
    );
}

#[test]
fn mixed_devices_retry_trash_after_counts_recover_even_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let ios = Fake::new();
    let android = Fake::for_platform(DevicePlatform::Android);
    let mut registry = DriverRegistry::new(ios.clone());
    registry.register(android.clone());
    let core = with_registry(&dir, registry, &quick(), "boot");
    let tick = || {
        core.tick();
        let until = Instant::now() + Duration::from_secs(5);
        while core.state().emptying {
            assert!(Instant::now() < until);
            thread::yield_now();
        }
    };
    core.configure(true, Some(1));
    tick();
    core.state().housekeeping_at = Instant::now() + HOUR;
    ios.fails("booted", DriverError::Failed("busy".into()));
    core.db()
        .execute(
            "INSERT INTO device_trash (udid,since_ms) VALUES ('old',1)",
            [],
        )
        .unwrap();
    let lists = || {
        android
            .calls()
            .iter()
            .filter(|s| s.starts_with("list "))
            .count()
    };
    let before = lists();
    tick();
    tick();
    let extra = lists() - before;
    core.configure(false, Some(1));
    tick();
    assert_eq!((extra, core.state().winding_down), (0, true));
    core.db()
        .execute(
            "INSERT INTO device_trash (platform,udid,since_ms) VALUES ('android','old',1)",
            [],
        )
        .unwrap();
    tick();
    assert!(core.state().winding_down);
    assert_eq!(super::store::trash(&core.db()).unwrap().len(), 1);
    ios.works("booted");
    tick();
    assert!(super::store::trash(&core.db()).unwrap().is_empty());
    assert!(!core.state().winding_down);
    core.leave();
}
