//! Simulators being copied.
//!
//! Until a copy is whole, its source must stay shut down and exist, and
//! nothing may touch the copy. Devices are copied from bases, so whoever
//! starts, evicts or deletes a simulator asks here first. What is given up meanwhile goes to the trash as always and is
//! deleted once the copy is done.
//!
//! The system copies, and goes on when the `simctl` or the chasmd that
//! asked for it is gone. So a copy is recorded before it begins, and one
//! nobody waits for anymore counts until it was seen to be over
//! ([`Copies::settle`]).

use std::time::{Duration, Instant};

use super::core::Core;
use super::sim::{DriverError, Sim};
use super::store;
use chasm_protocol::DevicePlatform;

#[derive(Debug)]
pub(super) struct Copy {
    /// The name of what is made.
    pub name: String,
    /// The ID of the simulator that is copied.
    pub source: String,
    /// Since when nobody waits for it.
    pub left: Option<Instant>,
}

#[derive(Debug, Default)]
pub(super) struct Copies(Vec<Copy>);

impl Copies {
    pub fn add(&mut self, copy: Copy) {
        self.0.push(copy);
    }

    pub fn end(&mut self, name: &str) {
        self.0.retain(|c| c.name != name);
    }

    /// Whoever asked for it has given up, and the system may not have.
    pub fn leave(&mut self, name: &str) {
        for copy in self.0.iter_mut().filter(|c| c.name == name) {
            copy.left = Some(Instant::now());
        }
    }

    /// Whether `sim` is being copied or is itself being made as a copy.
    pub fn involve(&self, sim: &Sim) -> bool {
        (self.0.iter()).any(|c| c.source == sim.udid || c.name == sim.name)
    }

    pub fn any_left(&self) -> bool {
        self.0.iter().any(|c| c.left.is_some())
    }

    /// Takes out those left that are over, by their names: what they made
    /// is among `sims`, or the system `is_copying` nothing. It takes up to
    /// `begin` to be seen to, and none takes longer than `limit`.
    pub fn settle(
        &mut self,
        sims: &[Sim],
        is_copying: bool,
        begin: Duration,
        limit: Duration,
    ) -> Vec<String> {
        let mut over = Vec::new();
        self.0.retain(|c| {
            let Some(left) = c.left else { return true };
            let made = sims.iter().any(|s| s.name == c.name);
            let since = left.elapsed();
            let ends = made || (!is_copying && since >= begin) || since >= limit;
            if ends {
                over.push(c.name.clone());
            }
            !ends
        });
        over
    }
}

/// A simulator is being copied, until this is dropped ([`Copies`]).
pub(super) struct Copying<'a> {
    core: &'a Core,
    platform: DevicePlatform,
    name: String,
    /// The system may go on with it.
    goes_on: bool,
}

impl<'a> Copying<'a> {
    pub(super) fn new(core: &'a Core, platform: DevicePlatform, name: &str) -> Self {
        Self {
            core,
            platform,
            name: name.to_owned(),
            goes_on: false,
        }
    }

    /// The copy is about to begin, and outlives this chasmd.
    pub(super) fn begins(&mut self, source: &str) -> rusqlite::Result<()> {
        store::add_copy(
            &self.core.db(),
            self.platform,
            &self.name,
            source,
            &self.core.boot,
        )
    }

    /// What came of it.
    pub(super) fn ended<T>(&mut self, result: Result<T, DriverError>) -> Result<T, DriverError> {
        self.goes_on = matches!(result, Err(DriverError::TimedOut(_)));
        result
    }
}

impl Drop for Copying<'_> {
    fn drop(&mut self) {
        {
            let mut st = self.core.state();
            if st.leaving {
                return;
            }
            if self.goes_on {
                st.platform(self.platform).copies.leave(&self.name);
            } else {
                st.platform(self.platform).copies.end(&self.name);
                let _ = store::end_copy(&self.core.db(), &self.name);
                // What it was made from may have been given up.
                st.trash_at = Instant::now();
            }
        }
        self.core.changed();
        self.core.poke();
    }
}

impl Core {
    /// Finds out which copies nobody waits for are over.
    pub(super) fn settle_copies(&self, p: DevicePlatform, driver: &dyn super::sim::DeviceDriver) {
        if !self.state().platforms[&p].copies.any_left() {
            return;
        }
        let Ok(sims) = driver.list() else { return };
        let is_copying = driver.is_copying();
        let mut st = self.state();
        let over = (st.platform(p).copies).settle(&sims, is_copying, self.t.settle, self.t.late);
        if !over.is_empty() {
            let db = self.db();
            for name in over {
                let _ = store::end_copy(&db, &name);
            }
            st.trash_at = Instant::now();
        }
    }
}
