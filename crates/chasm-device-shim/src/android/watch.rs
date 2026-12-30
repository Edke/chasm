//! Watches Android focus, IME, and UI tree for `Guard::strict`, and controls
//! reviewed video recording on macOS.
//!
//! Unlike iOS, any helper error, disconnect, or timeout calls
//! `guard.observation_lost(now)` immediately so undecided buffered frames are
//! discarded and video is never cleared without fresh positive observation.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[cfg(target_os = "macos")]
use chasm_device_capture::{Capture, RecordingConfig};
use chasm_device_input::tree::{Scope, UiTree};
#[cfg(not(target_os = "macos"))]
use chasm_device_protocol::journal::GapCause;
#[cfg(target_os = "macos")]
use chasm_device_protocol::journal::{GapCause, MediaEntry};

use super::device::{Inner, now};
use crate::clock::lock;
use crate::guard::{Look, Verdict};

const MS: u64 = 1_000_000;
const REST: u64 = 100 * MS;
const RESTLESS: u64 = 1000 * MS;
const STOPPED: u64 = 200 * MS;
const STOPPED_LONG: u64 = 1000 * MS;
const LONG: u64 = 20_000 * MS;
const IDLE: u64 = 1000 * MS;
const RETRY: u64 = 5000 * MS;

#[derive(Default)]
struct Watch {
    recording: bool,
    paused: bool,
    retry_at: u64,
    looked: u64,
    seen: u64,
    first: Option<u64>,
    last: u64,
    at: u64,
    undecided: bool,
    failed: bool,
    stopped_since: Option<u64>,
    told: Option<GapCause>,
    reported: Option<UiTree>,
}

pub fn run(device: &Arc<Inner>) {
    #[cfg(target_os = "macos")]
    let capture = device.capture.get();
    let mut watch = Watch::default();

    while !device.halt.is_set() {
        #[cfg(target_os = "macos")]
        if let Some(capture) = capture {
            watch.note(capture.changes());
        }
        if device.recording_failed.swap(false, Ordering::AcqRel) {
            watch.recording = false;
            watch.retry_at = now() + RETRY;
        }
        if device.observation_lost_flag.swap(false, Ordering::AcqRel) {
            watch.recording = false;
            watch.stopped_since.get_or_insert_with(now);
            watch.told = Some(GapCause::Unknown);
            device.set_mmap_allowed(false);
        }
        let due = if lock(&device.status).is_on() {
            watch.due(device)
        } else {
            device.set_mmap_allowed(false);
            watch.stopped_since = None;
            watch.reported = None;
            if std::mem::take(&mut watch.recording) {
                #[cfg(target_os = "macos")]
                if let Some(capture) = capture {
                    drop(capture.stop_recording());
                }
            }
            now() + STOPPED
        };

        if device.pause_began.swap(false, Ordering::AcqRel) {
            if std::mem::take(&mut watch.recording) {
                #[cfg(target_os = "macos")]
                if let Some(capture) = capture {
                    drop(capture.stop_recording());
                }
            }
            watch.stopped_since = None;
            watch.paused = true;
        }
        if watch.paused && !device.paused.load(Ordering::Acquire) {
            watch.paused = false;
            watch.reported = None;
            watch.first.get_or_insert(now());
        }

        let wait = due.saturating_sub(now());
        if wait > 0 {
            let wait = Duration::from_nanos(wait);
            #[cfg(target_os = "macos")]
            match (watch.first, capture) {
                (None, Some(capture)) => drop(capture.wait_for_change(watch.seen, wait)),
                _ => device.halt.wait(wait),
            }
            #[cfg(not(target_os = "macos"))]
            device.halt.wait(wait);
            continue;
        }
        #[cfg(target_os = "macos")]
        watch.look(device, capture);
        #[cfg(not(target_os = "macos"))]
        watch.look(device);
    }
}

impl Watch {
    #[cfg(target_os = "macos")]
    fn note(&mut self, changes: u64) {
        if changes != self.seen {
            self.seen = changes;
            self.last = now();
            self.first.get_or_insert(self.last);
        }
    }

    fn due(&self, device: &Inner) -> u64 {
        let guard = lock(&device.guard);
        self.due_at(&guard, now())
    }

    fn due_at(&self, guard: &crate::guard::Guard, now: u64) -> u64 {
        let mut due = now + IDLE;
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
        if let Some(input) = guard.focus_due() {
            due = due.min(input);
        }
        if self.failed {
            due = due.max(self.at + STOPPED);
        }
        due
    }

    fn look(&mut self, device: &Arc<Inner>, #[cfg(target_os = "macos")] capture: Option<&Capture>) {
        #[cfg(target_os = "macos")]
        let looked = capture.map_or(0, Capture::changes);
        #[cfg(not(target_os = "macos"))]
        let looked = 0;

        let read = device.read_observation(false);
        let at = match &read {
            Ok((_, _, _, at)) => *at,
            Err(_) => now(),
        };
        let rests = self.first.is_none() || at >= self.last + REST;
        self.at = at;
        self.failed = read.is_err();

        let verdict = match &read {
            Ok((tree, focus, keyboard, at)) => {
                let look = Look {
                    at: *at,
                    focus: *focus,
                    tree,
                    keyboard: *keyboard,
                };
                // Synthetic guest process IDs are kept alive until emulator restart.
                lock(&device.guard).look(&look, now(), |_| true)
            }
            Err(_) => lock(&device.guard).observation_lost(now()),
        };

        // Keep disk-backed MMAP disabled whenever the guard is not Clear so
        // password-field frames only ever travel over in-RAM gRPC.
        device.set_mmap_allowed(matches!(verdict, Verdict::Clear(_)));

        self.undecided = verdict == Verdict::Wait;
        if verdict != Verdict::Wait {
            self.looked = looked;
            self.first = (self.seen != looked).then_some(at);
        }

        #[cfg(target_os = "macos")]
        if let Some(capture) = capture {
            self.record(device, capture, verdict);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = verdict;

        if let Ok((tree, _, _, _)) = read
            && rests
        {
            self.report(device, tree);
        }
    }

    #[cfg(target_os = "macos")]
    fn record(&mut self, device: &Inner, capture: &Capture, verdict: Verdict) {
        let Some(host) = device.host.get() else {
            return;
        };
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
                        self.first = Some(now());
                        self.last = now();
                    }
                    Err(e) => {
                        log!("cannot record android screen: {e}");
                        self.retry_at = now() + RETRY;
                    }
                }
            }
            Verdict::Stop(cause) => {
                let since = now();
                if self.stopped_since.is_some() {
                    if self.told.replace(cause) != Some(cause) {
                        host.video(MediaEntry::VideoGap { cause, since });
                    }
                    return;
                }
                self.stopped_since = Some(since);
                self.told = Some(cause);
                if std::mem::take(&mut self.recording) {
                    *lock(&device.gap) = Some(cause);
                    drop(capture.stop_recording());
                } else {
                    host.video(MediaEntry::VideoGap { cause, since });
                }
            }
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Keyboard;
    use crate::guard::{Guard, Look};
    use chasm_device_input::geometry::{Rotation, Screen, Size};
    use chasm_device_input::tree::{Focus, Taker};

    fn clear_guard(at: u64) -> Guard {
        let mut guard = Guard::strict(true);
        let tree = UiTree {
            process: 1,
            screen: Screen {
                panel: Size {
                    width: 400.0,
                    height: 800.0,
                },
                rotation: Rotation::Upright,
                scale: 2.0,
                digitizer: 0,
                fold: None,
            },
            closing: false,
            truncated: false,
            unseen: Vec::new(),
            nodes: Vec::new(),
        };
        let focus = Focus {
            process: 1,
            taker: Taker::Nothing,
        };
        let look = Look {
            at,
            focus,
            tree: &tree,
            keyboard: Keyboard::Hidden,
        };
        assert!(matches!(guard.look(&look, at, |_| true), Verdict::Clear(_)));
        guard
    }

    #[test]
    fn idle_watch_does_not_poll_op_tree_while_clear() {
        let t0 = 10_000 * MS;
        let guard = clear_guard(t0);
        let watch = Watch {
            at: t0,
            ..Watch::default()
        };

        // Simulate 5 seconds of idle wakeups (1 Hz loop iterations).
        let mut looks = 0;
        for sec in 1..=5 {
            let t = t0 + sec * IDLE;
            let due = watch.due_at(&guard, t);
            if due.saturating_sub(t) == 0 {
                looks += 1;
            }
        }
        assert_eq!(looks, 0, "idle clear watch must not trigger OP_TREE polls");
    }

    #[test]
    fn watch_still_fires_on_startup_invalidation_stopped_undecided_and_screen_change() {
        let t0 = 10_000 * MS;

        // Startup: guard starts stopped (GapCause::Starting), so look is due immediately.
        let starting = Guard::strict(true);
        let watch = Watch::default();
        assert_eq!(watch.due_at(&starting, t0).saturating_sub(t0), 0);

        // Input / rotation invalidation triggers an immediate look.
        let mut guard = clear_guard(t0);
        let mut watch = Watch {
            at: t0,
            ..Watch::default()
        };
        let t1 = t0 + 2_000 * MS;
        guard.invalidate(t1);
        assert_eq!(watch.due_at(&guard, t1).saturating_sub(t1), 0);

        // Undecided verdict retries after STOPPED (200 ms).
        let guard = clear_guard(t0);
        watch.undecided = true;
        assert_eq!(watch.due_at(&guard, t0), t0 + STOPPED);
        watch.undecided = false;

        // Screen change schedules a look after REST (100 ms).
        watch.first = Some(t1);
        watch.last = t1;
        assert_eq!(watch.due_at(&guard, t1), t1 + REST);

        // Privacy-guard stopped state (e.g. secure field focused) polls at
        // STOPPED until LONG, then STOPPED_LONG.
        let mut stopped = clear_guard(t0);
        let tree = UiTree {
            process: 1,
            screen: Screen {
                panel: Size {
                    width: 400.0,
                    height: 800.0,
                },
                rotation: Rotation::Upright,
                scale: 2.0,
                digitizer: 0,
                fold: None,
            },
            closing: false,
            truncated: false,
            unseen: Vec::new(),
            nodes: Vec::new(),
        };
        let secret_look = Look {
            at: t1,
            focus: Focus {
                process: 1,
                taker: Taker::SecureField,
            },
            tree: &tree,
            keyboard: Keyboard::Hidden,
        };
        assert!(matches!(
            stopped.look(&secret_look, t1, |_| true),
            Verdict::Stop(_)
        ));
        watch.first = None;
        watch.at = t1;
        watch.stopped_since = Some(t1);
        assert_eq!(watch.due_at(&stopped, t1), t1 + STOPPED);
        watch.at = t1 + LONG + MS;
        assert_eq!(watch.due_at(&stopped, watch.at), watch.at + STOPPED_LONG);
    }
}
