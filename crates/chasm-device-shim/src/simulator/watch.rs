//! Looks at the interface as it changes, for the [guard](crate::guard) and
//! the journal, and records the screen while it may be recorded.
//!
//! A look makes the app work, so there are few: once the screen has come to
//! rest, now and then while it doesn't, and none while nothing happens. The
//! pictures wait for the look meanwhile.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chasm_core::os::process_alive;
use chasm_device_capture::{Capture, RecordingConfig};
use chasm_device_input::simulator::SimulatorError;
use chasm_device_input::tree::{Scope, UiTree};
use chasm_device_protocol::journal::{GapCause, MediaEntry};

use super::device::{Inner, now};
use crate::clock::lock;
use crate::guard::{Look, Verdict};

const MS: u64 = 1_000_000;
/// How long the screen must be the same to count as at rest.
const REST: u64 = 100 * MS;
/// How long a screen that never rests goes without a look.
const RESTLESS: u64 = 1000 * MS;
/// How often to look while nothing is recorded: at first, and once the
/// secret has been there for so long.
const STOPPED: u64 = 200 * MS;
const STOPPED_LONG: u64 = 1000 * MS;
const LONG: u64 = 20_000 * MS;
/// How often to see whether there is something to do otherwise.
const IDLE: u64 = 1000 * MS;
/// Between attempts to record.
const RETRY: u64 = 5000 * MS;

#[derive(Default)]
struct Watch {
    recording: bool,
    /// The recording was paused when last seen.
    paused: bool,
    /// Not to start recording before.
    retry_at: u64,
    /// The changes of the screen as of the last look, and when the first and
    /// the last since came.
    looked: u64,
    seen: u64,
    first: Option<u64>,
    last: u64,
    /// When the last look began.
    at: u64,
    undecided: bool,
    /// The last look failed.
    failed: bool,
    stopped_since: Option<u64>,
    /// Why nothing is recorded, as the journal has it.
    told: Option<GapCause>,
    reported: Option<UiTree>,
}

pub fn run(device: &Arc<Inner>) {
    let Some(capture) = device.capture.get() else {
        return;
    };
    let mut watch = Watch::default();
    while !device.halt.is_set() {
        watch.note(capture.changes());
        if device.recording_failed.swap(false, Ordering::AcqRel) {
            watch.recording = false;
            watch.retry_at = now() + RETRY;
        }
        let due = if lock(&device.status).is_on() {
            watch.due(device)
        } else {
            watch.stopped_since = None;
            watch.reported = None;
            // It goes on in a file of its own once the device is back.
            if std::mem::take(&mut watch.recording) {
                drop(capture.stop_recording());
            }
            now() + STOPPED
        };
        // Pictures from the pause on were never cleared, so they are dropped.
        if device.pause_began.swap(false, Ordering::AcqRel) {
            if std::mem::take(&mut watch.recording) {
                drop(capture.stop_recording());
            }
            watch.stopped_since = None;
            watch.paused = true;
        }
        if watch.paused && !device.paused.load(Ordering::Acquire) {
            watch.paused = false;
            // What is on the screen may not change, and is news all the same.
            watch.reported = None;
            watch.first.get_or_insert(now());
        }
        let wait = due.saturating_sub(now());
        if wait > 0 {
            let wait = Duration::from_nanos(wait);
            match watch.first {
                // It changes on and on, and each time is no news.
                Some(_) => device.halt.wait(wait),
                None => drop(capture.wait_for_change(watch.seen, wait)),
            }
            continue;
        }
        watch.look(device, capture);
    }
}

impl Watch {
    fn note(&mut self, changes: u64) {
        if changes != self.seen {
            self.seen = changes;
            self.last = now();
            self.first.get_or_insert(self.last);
        }
    }

    /// When the next look is due.
    fn due(&self, device: &Inner) -> u64 {
        let guard = lock(&device.guard);
        let mut due = now() + IDLE;
        if let Some(first) = self.first {
            due = due.min((self.last + REST).min(first + RESTLESS));
        }
        if let Some(input) = guard.tree_due() {
            due = due.min(input);
        }
        if self.undecided {
            due = due.min(self.at + STOPPED);
        }
        if guard.stopped().is_some() {
            let long = self
                .stopped_since
                .is_some_and(|since| self.at > since + LONG);
            due = due.min(self.at + if long { STOPPED_LONG } else { STOPPED });
        }
        // The focus alone is a smaller look, which `look` makes of it.
        if let Some(input) = guard.focus_due() {
            due = due.min(input);
        }
        // What is due stays so, and an app or a device that starts has
        // other things to do than to fail again.
        if self.failed {
            due = due.max(self.at + STOPPED);
        }
        due
    }

    fn look(&mut self, device: &Arc<Inner>, capture: &Capture) {
        let at = now();
        let looked = capture.changes();
        let rests = self.first.is_none() || at >= self.last + REST;
        // Soon after input only the focus is due, and the rest moves still.
        let focus_only = {
            let guard = lock(&device.guard);
            !rests && guard.focus_due().is_some_and(|due| due <= at)
        };
        let focus = device.sim.focus();
        if let (true, Ok(focus)) = (focus_only, &focus) {
            return lock(&device.guard).note_focus(*focus, at);
        }
        let read = focus.and_then(|focus| Ok((focus, device.sim.tree(Scope::Everything)?)));
        self.at = at;
        self.failed = read.is_err();
        let verdict = match &read {
            Ok((focus, tree)) => {
                let look = Look::from_tree(at, *focus, tree);
                lock(&device.guard).look(&look, now(), is_alive)
            }
            Err(SimulatorError::NotBooted { .. }) => return,
            Err(_) => lock(&device.guard).failed(now()),
        };
        self.undecided = verdict == Verdict::Wait;
        if verdict != Verdict::Wait {
            self.looked = looked;
            self.first = (self.seen != looked).then_some(at);
        }
        self.record(device, capture, verdict);
        if let Ok((_, tree)) = read
            && rests
        {
            self.report(device, tree);
        }
    }

    fn record(&mut self, device: &Inner, capture: &Capture, verdict: Verdict) {
        let Some(host) = device.host.get() else {
            return;
        };
        // The looks go on, or a secret entered meanwhile wouldn't be known.
        if device.paused.load(Ordering::Acquire) {
            return;
        }
        match verdict {
            Verdict::Wait => {}
            Verdict::Clear(until) => {
                self.stopped_since = None;
                capture.clear_recording(until);
                if self.recording || now() < self.retry_at {
                    return;
                }
                let config = RecordingConfig {
                    max_file_bytes: host.media().max_file_bytes,
                    reviewed: true,
                    ..RecordingConfig::new(host.media().dir.clone())
                };
                match capture.start_recording(config) {
                    Ok(()) => {
                        self.recording = true;
                        // The picture that is there waits for a look too.
                        self.first = Some(now());
                        self.last = now();
                    }
                    Err(e) => {
                        log!("cannot record: {e}");
                        self.retry_at = now() + RETRY;
                    }
                }
            }
            Verdict::Stop(cause) => {
                let since = now();
                if self.stopped_since.is_some() {
                    // It wasn't known at first.
                    if self.told.replace(cause) != Some(cause) {
                        host.video(MediaEntry::VideoGap { cause, since });
                    }
                    return;
                }
                self.stopped_since = Some(since);
                self.told = Some(cause);
                if std::mem::take(&mut self.recording) {
                    *lock(&device.gap) = Some(cause);
                    // Waits for the file, whose end the supervisor reports.
                    drop(capture.stop_recording());
                } else {
                    host.video(MediaEntry::VideoGap { cause, since });
                }
            }
        }
    }

    /// Tells the journal of an interface that has changed.
    fn report(&mut self, device: &Inner, tree: UiTree) {
        let tree = tree.scoped(Scope::OnScreen);
        let paused = device.paused.load(Ordering::Acquire);
        if paused || self.reported.as_ref() == Some(&tree) {
            return;
        }
        if let Some(host) = device.host.get() {
            host.tree(device.report(&tree));
        }
        self.reported = Some(tree);
    }
}

fn is_alive(process: i32) -> bool {
    u32::try_from(process).is_ok_and(process_alive)
}
