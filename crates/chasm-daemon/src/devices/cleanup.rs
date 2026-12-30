//! Deleting simulators: those given up, and unused ones for their space.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chasm_protocol::{DevicePlatform, DeviceSystem, UnrecordedDevice};

use super::core::{Core, State, is_active, problem};
use super::sim::{DriverError, Power, Runtime, Sim};
use super::store::{self, Of};
use crate::now_ms;

/// Free space below which simulators nobody uses are deleted.
const SPACE_LOW: u64 = 15 << 30;
/// How many simulators that are shut down are kept for their worktrees.
/// How much of the disk each takes can't be told, since clones share
/// blocks.
const KEPT: usize = 12;
/// How long one is kept without being used.
const KEPT_MS: i64 = 14 * 24 * 3600 * 1000;

impl Core {
    pub(super) fn clean_up(self: &Arc<Self>, st: &mut State) {
        if st.emptying || !(st.enabled || st.winding_down) {
            return;
        }
        let now = Instant::now();
        let housekeeping = st.enabled && now >= st.housekeeping_at;
        // Also to see whether what kept it from looking is over.
        let pending = store::trash(&self.db()).unwrap_or_default();
        let due = st.platforms.iter().any(|(platform, state)| {
            state.counted_ok
                && (state.unlisted.is_some() || pending.iter().any(|t| t.platform == *platform))
        });
        let trash = now >= st.trash_at && due;
        if !housekeeping && !trash {
            if pending.is_empty() && st.live.is_empty() && st.bases.is_empty() {
                st.winding_down = false;
            }
            return;
        }
        if housekeeping {
            // Without a system there is nothing to do but to wait for one.
            let none = st
                .platforms
                .values()
                .all(|p| p.installed.as_ref().is_none_or(Vec::is_empty));
            st.housekeeping_at = now
                + match none {
                    true => self.t.housekeeping.min(self.t.tick * 15),
                    false => self.t.housekeeping,
                };
        }
        st.emptying = true;
        let core = self.clone();
        thread::spawn(move || {
            if housekeeping {
                for (p, driver) in core.drivers.iter() {
                    core.note_installed(p, &driver.runtimes());
                }
                core.evict();
            }
            let (mut left, mut standing) = (false, false);
            for (p, driver) in core.drivers.iter() {
                if core.state().platforms[&p].counted_ok {
                    let result = core.empty_trash(p, driver);
                    left |= result.0;
                    standing |= result.1;
                } else if pending.iter().any(|t| t.platform == p) {
                    // A skipped driver still has work when its count recovers.
                    standing = true;
                }
            }
            let mut st = core.state();
            st.emptying = false;
            if !standing && st.live.is_empty() && st.bases.is_empty() {
                st.winding_down = false;
            }
            // What can't be deleted now is tried again after a while.
            let wait = if left {
                core.t.tick * 15
            } else {
                Duration::ZERO
            };
            st.trash_at = Instant::now() + wait;
            drop(st);
            core.changed();
        });
    }

    /// Publishes which systems and models there are to choose from.
    pub fn note_installed(
        &self,
        platform: DevicePlatform,
        result: &Result<Vec<Runtime>, DriverError>,
    ) {
        let runtimes = result.as_deref().unwrap_or_default();
        let installed = (runtimes.iter())
            .map(|r| DeviceSystem {
                platform,
                system: r.system.name.clone(),
                models: r.models.iter().map(|m| m.name.clone()).collect(),
            })
            .collect();
        {
            let mut st = self.state();
            let state = st.platform(platform);
            state.discovery = result.as_ref().err().map(DriverError::problem);
            state.installed = Some(installed);
        }
        self.changed();
    }

    /// Gives up simulators nobody used for long, or that take too much of
    /// the disk, and the devices of worktrees that are gone.
    fn evict(self: &Arc<Self>) {
        let devices = store::devices(&self.db()).unwrap_or_default();
        for d in &devices {
            let path = Path::new(&d.worktree.path);
            // Without its parent too, the disk may just not be mounted.
            if !path.exists() && path.parent().is_some_and(Path::exists) {
                self.forget_worktree(&d.worktree.path);
            }
        }
        let low = self
            .drivers
            .host
            .free_bytes()
            .is_some_and(|free| free < SPACE_LOW);
        let now = now_ms();
        let st = self.state();
        let mut db = self.db();
        let leases = store::leases(&db).unwrap_or_default();
        let mut idle: Vec<_> = (store::devices(&db).unwrap_or_default().into_iter())
            .filter(|d| st.platforms.get(&d.platform).is_some_and(|p| p.counted_ok))
            .filter(|d| d.sim.udid.is_some() && !st.live.contains_key(&d.id))
            .filter(|d| !leases.iter().any(|l| l.device == d.id))
            .collect();
        idle.sort_by_key(|d| std::cmp::Reverse(d.used_ms));
        let last = idle.len().saturating_sub(1);
        for (i, d) in idle.iter().enumerate() {
            let why = if now - d.used_ms > KEPT_MS {
                "its simulator was deleted after two weeks without use"
            } else if low && i == last {
                // One at a time, until there is room.
                "its simulator was deleted because the disk was almost full"
            } else if i >= KEPT {
                "its simulator was deleted to make room for others"
            } else {
                continue;
            };
            let why = problem(
                why,
                "Open the device for a new one, and install your app again",
            );
            let _ = store::drop_sim(&mut db, Of::Device(&d.id), now);
            let _ = store::set_problem(&db, Of::Device(&d.id), Some(&why));
        }
        drop(db);
        drop(st);
        // Until a driver has counted boots we cannot tell which of its
        // shims still serve a live device.
        self.shims.sweep(|id| {
            let st = self.state();
            st.live.contains_key(id)
                || devices.iter().any(|d| {
                    d.id == id && !st.platforms.get(&d.platform).is_some_and(|p| p.recovered)
                })
        });
    }

    /// Deletes the simulators records say are to go, and no others.
    /// Whether anything is left to do, and whether a simulator that exists
    /// is.
    fn empty_trash(
        &self,
        platform: DevicePlatform,
        driver: &dyn super::sim::DeviceDriver,
    ) -> (bool, bool) {
        // Read before the simulators are listed: one made and given up during
        // the listing isn't in it, and would be taken for gone.
        let trash = store::trash(&self.db()).unwrap_or_default();
        let sims = match driver.list() {
            Ok(sims) => sims,
            Err(e) => {
                let mut st = self.state();
                st.platform(platform).unlisted = st.enabled.then(|| e.problem());
                return (true, true);
            }
        };
        self.state().platform(platform).unlisted = None;
        self.note_unrecorded(platform, &sims);
        let (mut left, mut standing) = (false, false);
        for t in trash.into_iter().filter(|t| t.platform == platform) {
            if self.leaving() {
                return (true, true);
            }
            let found = sims.iter().find(|s| match (&t.udid, &t.sim_name) {
                (Some(udid), _) => s.udid == *udid,
                (None, Some(name)) => s.name == *name,
                (None, None) => false,
            });
            let in_use = {
                let st = self.state();
                t.device.as_ref().is_some_and(|d| st.live.contains_key(d))
                    || found.is_some_and(|s| {
                        is_active(&st, platform, &s.udid)
                            || st.platforms[&platform].copies.involve(s)
                    })
            };
            if in_use {
                (left, standing) = (true, true);
                continue;
            }
            let gone = match found {
                Some(sim) => Self::delete(driver, sim),
                None => {
                    // One whose making was cut off may turn up late.
                    let late = self.t.late.as_millis() as i64;
                    t.udid.is_some() || t.sim_name.is_none() || now_ms() - t.since_ms > late
                }
            };
            let cleared = t.device.as_ref().is_none_or(|d| self.shims.retire(d));
            if gone && cleared {
                let _ = store::emptied(&self.db(), t.id);
            } else {
                left = true;
                standing |= found.is_some() && !gone;
            }
        }
        (left, standing)
    }

    fn delete(driver: &dyn super::sim::DeviceDriver, sim: &Sim) -> bool {
        if sim.power != Power::Off {
            let _ = driver.shutdown(&sim.udid);
        }
        match driver.delete(&sim.udid) {
            Ok(()) | Err(DriverError::Gone) => true,
            Err(e) => {
                eprintln!("chasmd: cannot delete simulator {}: {e:?}", sim.udid);
                false
            }
        }
    }

    fn note_unrecorded(&self, platform: DevicePlatform, sims: &[Sim]) {
        let mut st = self.state();
        let db = self.db();
        let devices = store::devices(&db).unwrap_or_default();
        let bases = store::bases(&db).unwrap_or_default();
        let trash = store::trash(&db).unwrap_or_default();
        drop(db);
        let made = (devices
            .into_iter()
            .filter(|d| d.platform == platform)
            .map(|d| d.sim))
        .chain(
            bases
                .into_iter()
                .filter(|b| b.platform == platform)
                .map(|b| b.sim),
        );
        let known: HashSet<String> = made
            .flat_map(|m| [m.name, m.udid])
            .chain(
                trash
                    .into_iter()
                    .filter(|t| t.platform == platform)
                    .flat_map(|t| [t.sim_name, t.udid]),
            )
            .flatten()
            .collect();
        st.platform(platform).unrecorded = (sims.iter())
            .filter(|s| !known.contains(&s.udid) && !known.contains(&s.name))
            .filter(|s| !is_active(&st, platform, &s.udid))
            .map(|s| UnrecordedDevice {
                platform,
                udid: s.udid.clone(),
                name: s.name.clone(),
            })
            .collect();
    }
}
