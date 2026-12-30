//! Deleting simulators: those given up, and unused ones for their space.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chasm_protocol::{DeviceSystem, UnrecordedDevice};

use super::core::{Core, State, is_active, problem};
use super::sim::{Power, Runtime, Sim, SimError};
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
        let due = st.unlisted.is_some() || !store::trash(&self.db()).unwrap_or_default().is_empty();
        let trash = now >= st.trash_at && due;
        if !housekeeping && !trash {
            let empty = store::trash(&self.db()).unwrap_or_default().is_empty();
            if empty && st.live.is_empty() && st.bases.is_empty() {
                st.winding_down = false;
            }
            return;
        }
        if housekeeping {
            // Without a system there is nothing to do but to wait for one.
            let none = st.installed.as_ref().is_none_or(Vec::is_empty);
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
                if let Ok(runtimes) = core.sims.runtimes() {
                    core.note_installed(&runtimes);
                }
                core.evict();
            }
            let (left, standing) = core.empty_trash();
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
    pub fn note_installed(&self, runtimes: &[Runtime]) {
        let installed = (runtimes.iter())
            .map(|r| DeviceSystem {
                platform: chasm_protocol::DevicePlatform::Ios,
                system: r.system.name.clone(),
                models: r.models.iter().map(|m| m.name.clone()).collect(),
            })
            .collect();
        self.state().installed = Some(installed);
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
        let low = self.sims.free_bytes().is_some_and(|free| free < SPACE_LOW);
        let now = now_ms();
        let st = self.state();
        let mut db = self.db();
        let leases = store::leases(&db).unwrap_or_default();
        let mut idle: Vec<_> = (store::devices(&db).unwrap_or_default().into_iter())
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
        self.shims
            .sweep(|device| self.state().live.contains_key(device));
    }

    /// Deletes the simulators records say are to go, and no others.
    /// Whether anything is left to do, and whether a simulator that exists
    /// is.
    fn empty_trash(&self) -> (bool, bool) {
        // Read before the simulators are listed: one made and given up during
        // the listing isn't in it, and would be taken for gone.
        let trash = store::trash(&self.db()).unwrap_or_default();
        let sims = match self.sims.list() {
            Ok(sims) => sims,
            Err(e) => {
                let mut st = self.state();
                st.unlisted = st.enabled.then(|| e.problem());
                return (true, true);
            }
        };
        self.state().unlisted = None;
        self.note_unrecorded(&sims);
        let (mut left, mut standing) = (false, false);
        for t in trash {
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
                    || found.is_some_and(|s| is_active(&st, &s.udid) || st.copies.involve(s))
            };
            if in_use {
                (left, standing) = (true, true);
                continue;
            }
            let gone = match found {
                Some(sim) => self.delete(sim),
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

    fn delete(&self, sim: &Sim) -> bool {
        if sim.power != Power::Off {
            let _ = self.sims.shutdown(&sim.udid);
        }
        match self.sims.delete(&sim.udid) {
            Ok(()) | Err(SimError::Gone) => true,
            Err(e) => {
                eprintln!("chasmd: cannot delete simulator {}: {e:?}", sim.udid);
                false
            }
        }
    }

    fn note_unrecorded(&self, sims: &[Sim]) {
        let mut st = self.state();
        let db = self.db();
        let devices = store::devices(&db).unwrap_or_default();
        let bases = store::bases(&db).unwrap_or_default();
        let trash = store::trash(&db).unwrap_or_default();
        drop(db);
        let made = (devices.into_iter().map(|d| d.sim)).chain(bases.into_iter().map(|b| b.sim));
        let known: HashSet<String> = made
            .flat_map(|m| [m.name, m.udid])
            .chain(trash.into_iter().flat_map(|t| [t.sim_name, t.udid]))
            .flatten()
            .collect();
        st.unrecorded = (sims.iter())
            .filter(|s| !known.contains(&s.udid) && !known.contains(&s.name))
            .filter(|s| !is_active(&st, &s.udid))
            .map(|s| UnrecordedDevice {
                platform: chasm_protocol::DevicePlatform::Ios,
                udid: s.udid.clone(),
                name: s.name.clone(),
            })
            .collect();
    }
}
