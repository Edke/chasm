//! What everyone is told of the devices, and to whom it goes.

use std::collections::HashMap;
use std::sync::Arc;

use chasm_protocol::{
    DeviceAsk, DeviceBaseRow, DeviceBaseState, DeviceFeature, DeviceLease, DeviceOutage,
    DevicePhase, DevicePlatform, DevicePlatformStatus, DevicePool, DeviceProblem, DeviceProject,
    DeviceRow, DeviceRun, DeviceWait, DevicesSnapshot, SubId, TopicSnapshot,
};

use super::core::{Core, Outage, Stage, Waiting, elsewhere, limit, lock, ours, problem, waiting};
use super::memory::CEILING;
use super::slim::Profile;
use super::store;
use crate::publish::out::Conn;

/// A tenth of a gigabyte.
const TENTH: u64 = (1 << 30) / 10;

#[derive(Default)]
pub(super) struct Subs {
    list: Vec<(Arc<Conn>, SubId)>,
    /// Those told nothing yet, as nothing is known yet.
    waiting: Vec<(Arc<Conn>, SubId)>,
    last: DevicesSnapshot,
}

impl Core {
    pub fn subscribe(&self, conn: Arc<Conn>, sub: SubId) {
        let mut subs = lock(&self.subs);
        if !self.knows() {
            subs.waiting.push((conn, sub));
            return;
        }
        let snapshot = Box::new(self.snapshot());
        if conn.subscribe(sub, TopicSnapshot::Devices { snapshot }) {
            subs.list.push((conn, sub));
        }
    }

    pub fn unsubscribe(&self, conn: u64, sub: SubId) {
        let mut subs = lock(&self.subs);
        subs.waiting.retain(|(c, s)| c.id != conn || *s != sub);
        let at = (subs.list.iter()).position(|(c, s)| c.id == conn && *s == sub);
        if let Some(at) = at {
            let (conn, sub) = subs.list.remove(at);
            conn.unsubscribe(sub);
        }
    }

    pub fn closed(&self, conn: u64) {
        let mut subs = lock(&self.subs);
        subs.list.retain(|(c, _)| c.id != conn);
        subs.waiting.retain(|(c, _)| c.id != conn);
    }

    /// Whether what is said of the devices holds. Until an earlier chasmd's
    /// are taken up, those that run would be told of as off, and whoever
    /// shows one would take it away.
    fn knows(&self) -> bool {
        let st = self.state();
        st.configured
            && (!st.enabled
                || st
                    .platforms
                    .values()
                    .all(|p| p.recovered || p.problem.is_some()))
    }

    /// Publishes the state if it changed.
    pub fn changed(&self) {
        let mut subs = lock(&self.subs);
        if !self.knows() {
            return;
        }
        let now = self.snapshot();
        let snapshot = || TopicSnapshot::Devices {
            snapshot: Box::new(now.clone()),
        };
        if now != subs.last {
            (subs.list).retain(|(conn, sub)| conn.push_snapshot(*sub, snapshot()));
        }
        for (conn, sub) in std::mem::take(&mut subs.waiting) {
            if conn.subscribe(sub, snapshot()) {
                subs.list.push((conn, sub));
            }
        }
        subs.last = now;
    }

    pub(super) fn project_platforms(&self) -> Vec<DeviceProject> {
        self.builds
            .for_devices()
            .into_iter()
            .map(|project| DeviceProject {
                project,
                platforms: vec![DevicePlatform::Ios],
            })
            .collect()
    }

    pub fn snapshot(&self) -> DevicesSnapshot {
        let all = self.whole_snapshot();
        if all.enabled {
            return all;
        }
        // What is still on the disk, to be deleted.
        DevicesSnapshot {
            devices: all.devices,
            bases: all.bases,
            ..DevicesSnapshot::default()
        }
    }

    fn whole_snapshot(&self) -> DevicesSnapshot {
        let st = self.state();
        let db = self.db();
        let devices = store::devices(&db).unwrap_or_default();
        let bases = store::bases(&db).unwrap_or_default();
        let leases = store::leases(&db).unwrap_or_default();
        let asks = store::asks(&db).unwrap_or_default();
        drop(db);
        let waiting = waiting(&st, &leases, &bases);
        let wait = self.wait(&st);
        let made_from: HashMap<String, String> = (devices.iter())
            .map(|d| (d.id.clone(), d.base.clone()))
            .collect();
        let place = |of: &dyn Fn(&Waiting) -> bool| {
            // The first may be about to start: it has no reason to wait.
            let at = waiting.iter().position(|(_, w)| of(w))?;
            let wait = Self::platform_wait(&st, waiting[at].0)
                .or(wait)
                .unwrap_or(DeviceWait::Slot {});
            // What a device is made from is part of getting that device, and
            // nobody it waits for.
            let part = |w: &Waiting| {
                let Waiting::Base(base) = w else { return false };
                waiting[..=at].iter().any(
                    |(_, w)| matches!(w, Waiting::Device(id) if made_from.get(id) == Some(base)),
                )
            };
            let ahead = waiting[..at].iter().filter(|(_, w)| !part(w)).count();
            Some((ahead as u32 + 1, wait))
        };
        let elsewhere = elsewhere(&st) as u32;
        let project_platforms = self.project_platforms();
        let projects = project_platforms
            .iter()
            .map(|p| p.project.clone())
            .collect();
        let mut installed = Vec::new();
        let mut unrecorded = Vec::new();
        let platforms: Vec<_> = self
            .drivers
            .iter()
            .map(|(platform, driver)| {
                let state = &st.platforms[&platform];
                installed.extend(state.installed.iter().flatten().cloned());
                unrecorded.extend(state.unrecorded.iter().cloned());
                DevicePlatformStatus {
                    platform,
                    root: Some(driver.set().display().to_string()),
                    looked: state.installed.is_some(),
                    outage: state.outage.as_ref().map(|o| DeviceOutage {
                        over: o.over,
                        problem: outage_problem(platform, o),
                    }),
                    problem: state
                        .unlisted
                        .clone()
                        .or_else(|| state.discovery.clone())
                        .or_else(|| state.problem.clone()),
                }
            })
            .collect();
        let ios = platforms.iter().find(|s| s.platform == DevicePlatform::Ios);
        DevicesSnapshot {
            enabled: st.enabled,
            device_set: ios.and_then(|s| s.root.clone()),
            pool: DevicePool {
                limit: limit(&st) as u32,
                fixed: st.limit.is_some(),
                next_bytes: Some(st.need),
                new_bytes: Some(st.need_new),
                total: CEILING as u32,
                booted: ours(&st) as u32,
                elsewhere,
            },
            bases: (bases.iter())
                .map(|b| DeviceBaseRow {
                    platform: b.platform,
                    id: b.id.clone(),
                    model: b.model.clone(),
                    system: b.system.clone(),
                    apps: b.apps.clone(),
                    state: match (
                        st.bases.get(&b.id),
                        place(&|w| matches!(w, Waiting::Base(id) if *id == b.id)),
                        b.prepared_ms,
                    ) {
                        (Some(work), ..) => DeviceBaseState::Preparing {
                            since_ms: work.since_ms,
                        },
                        (_, Some((position, wait)), _) => {
                            DeviceBaseState::Queued { position, wait }
                        }
                        (.., Some(prepared_ms)) => DeviceBaseState::Ready { prepared_ms },
                        _ => DeviceBaseState::Unprepared {},
                    },
                    clones: (devices.iter())
                        .filter(|d| d.base == b.id && d.sim.udid.is_some())
                        .count() as u32,
                    problem: b.problem.clone(),
                })
                .collect(),
            devices: (devices.into_iter())
                .map(|d| {
                    let live = st.live.get(&d.id);
                    let lease = leases.iter().find(|l| l.device == d.id);
                    let phase = match live.map(|l| &l.stage) {
                        Some(Stage::Starting {
                            step,
                            since_ms,
                            detail,
                        }) => DevicePhase::Starting {
                            step: *step,
                            since_ms: *since_ms,
                            detail: detail.clone(),
                        },
                        Some(Stage::Ready) => DevicePhase::Ready {},
                        Some(Stage::Lost { .. } | Stage::Stopping) => DevicePhase::Stopping {},
                        None => match place(&|w| matches!(w, Waiting::Device(id) if *id == d.id)) {
                            Some((position, wait)) => DevicePhase::Queued { position, wait },
                            None => DevicePhase::Off {},
                        },
                    };
                    let asked = lease.map(|l| l.profile.as_str());
                    let running = live.and_then(|l| l.profile.clone());
                    let profile = running
                        .or_else(|| asked.map(|p| Profile::named(p).on(&d.system)))
                        .unwrap_or(Profile::Stock);
                    DeviceRow {
                        platform: d.platform,
                        lost: live.is_some_and(|l| matches!(l.stage, Stage::Lost { .. })),
                        unused: phase == DevicePhase::Off {} && st.unused.contains(&d.id),
                        phase,
                        off: (profile.off())
                            .map(|f| DeviceFeature {
                                name: f.name.to_owned(),
                                what: f.what.to_owned(),
                            })
                            .collect(),
                        // To a tenth of a gigabyte, so as not to publish
                        // every breath it takes.
                        memory_bytes: (live.and_then(|l| l.memory))
                            .map(|b| b.div_ceil(TENTH) * TENTH),
                        lease: lease.map(|l| DeviceLease {
                            since_ms: l.asked_ms,
                            session: l.session.as_ref().and_then(|s| s.parse().ok()),
                            profile: Some(l.profile.clone()),
                        }),
                        run: live.and_then(|l| l.run.as_ref()).map(|r| DeviceRun {
                            ask: (asks.iter().find(|a| a.device == d.id)).and_then(|a| {
                                Some(DeviceAsk {
                                    session: a.session.parse().ok()?,
                                    why: a.why.clone(),
                                    since_ms: a.asked_ms,
                                })
                            }),
                            ..r.row()
                        }),
                        udid: d.sim.udid,
                        id: d.id,
                        worktree: d.worktree,
                        base: Some(d.base),
                        model: d.model,
                        system: d.system,
                        problem: d.problem,
                    }
                })
                .collect(),
            project_platforms,
            projects,
            unrecorded,
            installed,
            looked: ios.is_some_and(|s| s.looked),
            outage: ios.and_then(|s| s.outage.clone()),
            problem: ios.and_then(|s| s.problem.clone()),
            platforms,
        }
    }
}

fn outage_problem(platform: DevicePlatform, o: &Outage) -> DeviceProblem {
    if platform == DevicePlatform::Android {
        return problem(
            "Android emulators stopped together",
            "Chasm restarts them one at a time",
        );
    }
    let message = if o.count == 1 {
        "macOS's simulator service failed, and every simulator stopped".to_owned()
    } else {
        format!(
            "macOS's simulator service failed {} times in a row, and every simulator stopped",
            o.count
        )
    };
    let hint = match (o.over, o.count) {
        (true, _) => "The devices run again; what was open on them has to be launched again",
        (false, 1) => "Chasm starts the devices again, one at a time",
        (false, _) => {
            "Chasm waits longer before each try; closing other simulators, or \
             restarting the Mac, may help"
        }
    };
    problem(message, hint)
}
