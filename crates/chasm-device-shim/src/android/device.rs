//! Android Emulator [`Backend`] implementation.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_android::controller::Controller;
use chasm_device_android::host::Sdk;
use chasm_device_android::input as android_input;
use chasm_device_android::proto::{
    EVDEV, ImageFormat, KEY_DOWN, KEY_UP, KeyboardEvent, ParameterValue, PhysicalModelValue,
    ROTATION, STEP, Touch, TouchEvent,
};
#[cfg(target_os = "macos")]
use chasm_device_capture::{Capture, FrameSink, StillError};
use chasm_device_input::act;
use chasm_device_input::settle::SettlePolicy;
use chasm_device_input::tree::{self, Focus, Scope};
use chasm_device_protocol::journal::GapCause;
use chasm_device_protocol::{
    Action, Expectation, InputEvent, MAX_COPIED, Press, TouchPhase, UiTree,
};
use futures_lite::future::block_on;

use super::acting::Acting;
use super::guest::GuestClient;
use super::ownership::{AndroidLaunch, verify_and_pin_adb_transport, verify_process};
use super::tree::SessionMap;
use super::{convert, logs, supervise, watch};
use crate::backend::{Backend, BackendError, Host, Keyboard, Outcome, TextFocus};
use crate::clock::{Clock, Halt, lock};
use crate::guard::{FOCUS_ANSWERS, FOCUS_ANSWERS_COPY, Guard};
use crate::steps::{StepError, Steps};

#[cfg(target_os = "macos")]
const STILL: Duration = Duration::from_secs(5);
const PNG_FORMAT: i32 = 0;
/// Hard bound on individual input gRPC calls so a hung socket never stalls takeover.
const INPUT_RPC_TIMEOUT: Duration = Duration::from_secs(2);

struct SystemClock;

impl Clock for SystemClock {
    fn now_ns(&self) -> u64 {
        now()
    }

    fn wall_ms(&self) -> u64 {
        chasm_core::clock::system_ms().max(0) as u64
    }

    fn wait(&self, duration: Duration, halt: &Halt) {
        halt.wait(duration);
    }
}

pub fn now() -> u64 {
    #[cfg(target_os = "macos")]
    {
        chasm_device_capture::now_ns()
    }
    #[cfg(not(target_os = "macos"))]
    {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }
}

/// Runs an async gRPC call with a hard timeout and optional cancellation via `halt`.
fn timed_rpc_cancellable<T, E: std::fmt::Display>(
    fut: impl Future<Output = Result<T, E>>,
    timeout: Duration,
    halt: Option<&Halt>,
) -> Result<T, BackendError> {
    block_on(async {
        let call = async {
            fut.await
                .map_err(|e| BackendError::Failed(format!("emulator RPC failed: {e}")))
        };
        let timer = async {
            async_io::Timer::after(timeout).await;
            Err(BackendError::Failed("emulator RPC timed out".to_owned()))
        };
        match halt {
            None => futures_lite::future::or(call, timer).await,
            Some(halt) => {
                let cancel = async {
                    halt.until_set().await;
                    Err(BackendError::Failed("cancelled".to_owned()))
                };
                futures_lite::future::or(call, futures_lite::future::or(timer, cancel)).await
            }
        }
    })
}

/// Runs an async gRPC call with a hard timeout so takeover and teardown never hang.
fn timed_rpc<T, E: std::fmt::Display>(
    fut: impl Future<Output = Result<T, E>>,
    timeout: Duration,
) -> Result<T, BackendError> {
    timed_rpc_cancellable(fut, timeout, None)
}

/// The backend for a Chasm-owned Android Emulator.
pub struct AndroidDevice(Arc<Inner>);

pub(super) struct Inner {
    pub launch: AndroidLaunch,
    pub sdk: Sdk,
    pub controller: Mutex<Option<Controller>>,
    /// Verified, pinned ADB `transport_id` for this AVD.
    pub adb_transport: Mutex<Option<u64>>,
    pub guest: Mutex<Option<GuestClient>>,
    guest_starting: AtomicBool,
    pub session_map: Mutex<SessionMap>,
    pub guard: Mutex<Guard>,
    display: Mutex<DisplayState>,
    /// Serializes input delivery and uncertain-hold reconciliation so a
    /// concurrent supervisor recovery can never overwrite newer input state.
    input_gate: Mutex<()>,
    held: Mutex<HeldState>,
    focus: FocusRequests,
    #[cfg(target_os = "macos")]
    pub capture: OnceLock<Capture>,
    #[cfg(target_os = "macos")]
    pub frame_sink: OnceLock<FrameSink>,
    pub frames_wanted: AtomicBool,
    /// True only while `Guard` is `Verdict::Clear`; when false, live streaming
    /// uses in-RAM gRPC instead of disk-backed `screen-*.mmap`.
    pub mmap_allowed: AtomicBool,
    pub stream_wake: StreamWake,
    pub host: OnceLock<Host>,
    pub logcat_pid: Mutex<Option<u32>>,
    pub status: Mutex<supervise::Status>,
    pub gap: Mutex<Option<GapCause>>,
    pub paused: AtomicBool,
    pub pause_began: AtomicBool,
    pub recording_failed: AtomicBool,
    pub observation_lost_flag: AtomicBool,
    last_event_seq: AtomicU64,
    pub clipboard_copies: AtomicU64,
    pub halt: Halt,
}

#[derive(Clone, Copy)]
struct DisplayState {
    panel_w: u32,
    panel_h: u32,
    dpi: u32,
    orientation: android_input::Orientation,
}

impl Default for DisplayState {
    fn default() -> Self {
        Self {
            panel_w: 1080,
            panel_h: 2400,
            dpi: 420,
            orientation: android_input::Orientation::Portrait,
        }
    }
}

#[derive(Default)]
struct HeldState {
    /// Active touch slots: `(finger_id, (panel_x, panel_y))`.
    fingers: Vec<(u8, (i32, i32))>,
    /// Held evdev key codes.
    keys: Vec<i32>,
    /// Touch slots whose down/lift RPC failed or timed out and must be
    /// confirmed lifted before accepting new input.
    uncertain_fingers: Vec<(u8, (i32, i32))>,
    /// Evdev key codes whose down/lift RPC failed or timed out and must be
    /// confirmed lifted before accepting new input.
    uncertain_keys: Vec<i32>,
    /// True if any send/lift failed or connection blipped.
    dirty: bool,
}

#[derive(Default)]
struct WakeState {
    seq: u64,
    next_id: u64,
    waiters: Vec<(u64, std::task::Waker)>,
}

/// Wakes both synchronous (`wait_while`) and async (`changed_from`) stream
/// consumers when `frames_wanted`, `mmap_allowed`, or `halt` changes.
#[derive(Default)]
pub(super) struct StreamWake {
    state: Mutex<WakeState>,
    changed: Condvar,
}

impl StreamWake {
    pub fn notify(&self) {
        let waiters = {
            let mut state = lock(&self.state);
            state.seq = state.seq.wrapping_add(1);
            std::mem::take(&mut state.waiters)
        };
        self.changed.notify_all();
        for (_, waker) in waiters {
            waker.wake();
        }
    }

    pub fn seq(&self) -> u64 {
        lock(&self.state).seq
    }

    pub fn wait_while(&self, mut pred: impl FnMut() -> bool) {
        let mut guard = lock(&self.state);
        while pred() {
            guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn changed_from(&self, seen: u64) -> impl Future<Output = u64> + '_ {
        StreamWakeWait {
            wake: self,
            seen,
            id: None,
        }
    }
}

struct StreamWakeWait<'a> {
    wake: &'a StreamWake,
    seen: u64,
    id: Option<u64>,
}

impl Future for StreamWakeWait<'_> {
    type Output = u64;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<u64> {
        let mut state = lock(&self.wake.state);
        if state.seq != self.seen {
            self.id = None;
            return std::task::Poll::Ready(state.seq);
        }
        if let Some(id) = self.id {
            if let Some((_, waker)) = state.waiters.iter_mut().find(|(wid, _)| *wid == id) {
                if !waker.will_wake(cx.waker()) {
                    *waker = cx.waker().clone();
                }
            } else {
                state.waiters.push((id, cx.waker().clone()));
            }
        } else {
            state.next_id += 1;
            let id = state.next_id;
            self.id = Some(id);
            state.waiters.push((id, cx.waker().clone()));
        }
        std::task::Poll::Pending
    }
}

impl Drop for StreamWakeWait<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            lock(&self.wake.state).waiters.retain(|(wid, _)| *wid != id);
        }
    }
}

#[derive(Default)]
struct FocusRequests {
    asked: Mutex<bool>,
    changed: Condvar,
    answered: AtomicU64,
}

impl AndroidDevice {
    pub fn open(
        launch: AndroidLaunch,
        fresh: bool,
        about: &chasm_device_protocol::run::About,
    ) -> Result<Self, BackendError> {
        let sdk = Sdk::discover(Some(&launch.sdk_root)).ok_or_else(|| {
            BackendError::Unavailable(format!(
                "Android SDK not found at {}",
                launch.sdk_root.display()
            ))
        })?;
        // The controller reports the host emulator version, not the guest OS.
        let mut status = supervise::Status::default();
        status.entry.model.clone_from(&about.model);
        status.entry.system.clone_from(&about.system);
        Ok(Self(Arc::new(Inner {
            launch,
            sdk,
            controller: Mutex::new(None),
            adb_transport: Mutex::new(None),
            guest: Mutex::new(None),
            guest_starting: AtomicBool::new(false),
            session_map: Mutex::new(SessionMap::new()),
            guard: Mutex::new(Guard::strict(fresh)),
            display: Mutex::new(DisplayState::default()),
            input_gate: Mutex::new(()),
            held: Mutex::new(HeldState::default()),
            focus: FocusRequests::default(),
            #[cfg(target_os = "macos")]
            capture: OnceLock::new(),
            #[cfg(target_os = "macos")]
            frame_sink: OnceLock::new(),
            frames_wanted: AtomicBool::new(false),
            mmap_allowed: AtomicBool::new(false),
            stream_wake: StreamWake::default(),
            host: OnceLock::new(),
            logcat_pid: Mutex::new(None),
            status: Mutex::new(status),
            gap: Mutex::new(None),
            paused: AtomicBool::new(false),
            pause_began: AtomicBool::new(false),
            recording_failed: AtomicBool::new(false),
            observation_lost_flag: AtomicBool::new(false),
            last_event_seq: AtomicU64::new(0),
            clipboard_copies: AtomicU64::new(0),
            halt: Halt::default(),
        })))
    }
}

impl Backend for AndroidDevice {
    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(SystemClock)
    }

    fn start(&self, host: Host) -> Result<(), BackendError> {
        #[cfg(target_os = "macos")]
        super::stream::sweep_mmap_files(&self.0.launch.run_dir);
        lock(&self.0.guard).know(host.secrets().clone());
        let _ = self.0.host.set(host);
        supervise::start(&self.0)?;
        for run in [answer_focus, watch::run, logs::run, clipboard_watch] {
            let device = self.0.clone();
            thread::spawn(move || run(&device));
        }
        Ok(())
    }

    fn input(&self, event: &InputEvent) -> Result<(), BackendError> {
        self.0.input(event)
    }

    fn text_focus(&self, typing: bool) -> TextFocus {
        // Always demand a fresh observation (bypassing the 100ms staleness
        // grace) for both hardware keys and touchscreen taps, failing closed
        // on timeout or failure so app-driven password autofocus never leaks.
        if !self.0.refresh_focus_bounded(FOCUS_ANSWERS) {
            return TextFocus::Unknown;
        }
        let at = now();
        let guard = lock(&self.0.guard);
        if guard.is_stale(at) {
            return TextFocus::Unknown;
        }
        match typing {
            true => guard.typing(at),
            false => guard.touching(at),
        }
    }

    fn type_text(&self, text: &str, steps: &Steps) -> Result<(), StepError> {
        let mut acting = Acting::new(&self.0, steps, None);
        act::enter(&mut acting, text)
            .or_else(|e| convert::failure(e).and_then(entered))
            .and_then(|()| acting.ended())
    }

    fn act(
        &self,
        action: &Action,
        expect: Option<&Expectation>,
        steps: &Steps,
    ) -> Result<Outcome, StepError> {
        let (text, secret) = match action {
            Action::Type { text, secret, .. } => (Some(text.0.as_str()), *secret),
            _ => (None, false),
        };
        let action = match convert::action(action) {
            Ok(action) => action,
            Err(stop) => return Ok(stop.into()),
        };
        let policy = SettlePolicy {
            limit: steps.limit(),
            busy_limit: steps.limit(),
            ..SettlePolicy::default()
        };
        let mut acting = Acting::new(&self.0, steps, text);
        acting.secret = secret;
        let met = expect.map(|expect| move |tree: &tree::UiTree| convert::is_met(expect, tree));
        let until = met.as_ref().map(|met| met as act::Until);
        let done = act::act(&mut acting, &action, until, policy);
        acting.ended()?;
        match done {
            Ok(mut done) => {
                let guard = lock(&self.0.guard);
                let diff = &mut done.diff;
                let changed = diff.changed.iter_mut();
                changed
                    .flat_map(|c| [&mut c.before, &mut c.after])
                    .chain(diff.added.iter_mut().chain(&mut diff.removed))
                    .for_each(|node| guard.conceal(node));
                drop(guard);
                convert::outcome(&done).ok_or(StepError::Stopped)
            }
            Err(e) => convert::failure(e),
        }
    }

    fn tree(&self, offscreen: bool) -> Result<UiTree, BackendError> {
        let scope = if offscreen {
            Scope::Everything
        } else {
            Scope::OnScreen
        };
        let tree = self.0.read_tree()?;
        Ok(self.0.report(&tree.scoped(scope)))
    }

    fn screenshot(&self) -> Result<Vec<u8>, BackendError> {
        #[cfg(target_os = "macos")]
        if let Some(capture) = self.0.capture.get() {
            match capture.still(STILL) {
                Ok(still) => return Ok(still.png),
                Err(StillError::NoPicture(chasm_device_capture::ScreenState::Off)) => {}
                Err(_) => {}
            }
        }
        let controller = self.0.require_controller()?;
        let image = timed_rpc(
            controller.get_screenshot(ImageFormat {
                format: PNG_FORMAT,
                ..Default::default()
            }),
            Duration::from_secs(5),
        )?;
        if let Some(fmt) = image.format
            && let Some(rot) = fmt.rotation
        {
            let ori = convert::proto_to_android_orientation(rot.rotation);
            if self.0.set_orientation(ori) {
                lock(&self.0.guard).invalidate(now());
            }
        }
        if image.image.is_empty() {
            return Err(BackendError::Failed("empty screenshot".to_owned()));
        }
        Ok(image.image.to_vec())
    }

    fn copies(&self) -> Option<u64> {
        lock(&self.0.controller)
            .is_some()
            .then(|| self.0.clipboard_copies.load(Ordering::Acquire))
    }

    fn copies_openly(&self) -> bool {
        self.0.typing(FOCUS_ANSWERS_COPY);
        lock(&self.0.guard).copies_openly(now())
    }

    fn copied(&self) -> Result<String, BackendError> {
        let controller = self.0.require_controller()?;
        let clip = timed_rpc(controller.get_clipboard(), INPUT_RPC_TIMEOUT)?;
        Ok(truncate_copied(clip.text))
    }

    fn set_paused(&self, paused: bool) {
        self.0.paused.store(paused, Ordering::Release);
        if paused {
            self.0.pause_began.store(true, Ordering::Release);
        }
    }

    fn stop(&self) {
        self.0.halt.set();
        self.0.set_frames_wanted(false);
        self.0.set_mmap_allowed(false);
        self.0.focus.changed.notify_all();
        if let Some(pid) = lock(&self.0.logcat_pid).take() {
            #[cfg(unix)]
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(capture) = self.0.capture.get() {
            drop(capture.stop_recording());
        }
        self.0.release_all_held();
        self.0.drop_guest();
        supervise::drain(&self.0);
        #[cfg(target_os = "macos")]
        super::stream::sweep_mmap_files(&self.0.launch.run_dir);
    }
}

fn entered(outcome: Outcome) -> Result<(), StepError> {
    use chasm_device_protocol::Stop;
    let why = match outcome.stop {
        Stop::Failed { error } => error,
        other => format!("{other:?}"),
    };
    Err(BackendError::Failed(why).into())
}

fn truncate_copied(mut text: String) -> String {
    let limit = MAX_COPIED + 4;
    if text.len() > limit {
        let mut end = limit;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

impl Inner {
    pub fn set_frames_wanted(&self, wanted: bool) {
        self.frames_wanted.store(wanted, Ordering::Release);
        self.stream_wake.notify();
    }

    pub fn set_mmap_allowed(&self, allowed: bool) {
        if self.mmap_allowed.swap(allowed, Ordering::AcqRel) != allowed {
            self.stream_wake.notify();
        }
    }

    pub fn set_display(&self, panel_w: u32, panel_h: u32, dpi: u32) {
        let mut d = lock(&self.display);
        d.panel_w = panel_w;
        d.panel_h = panel_h;
        d.dpi = dpi;
    }

    pub fn panel_px(&self) -> (u32, u32) {
        let d = lock(&self.display);
        (d.panel_w, d.panel_h)
    }

    pub fn orientation(&self) -> android_input::Orientation {
        lock(&self.display).orientation
    }

    /// Updates current orientation, returning `true` if it changed.
    pub fn set_orientation(&self, ori: android_input::Orientation) -> bool {
        let mut d = lock(&self.display);
        if d.orientation != ori {
            d.orientation = ori;
            true
        } else {
            false
        }
    }

    fn require_controller(&self) -> Result<Controller, BackendError> {
        verify_process(self.launch.pid, self.launch.start_us)?;
        lock(&self.controller).clone().ok_or(BackendError::NoDevice)
    }

    /// Always re-verifies `adb devices -l` + `emu avd name` before starting a
    /// new ADB session (helper or logcat) so a reassigned transport ID cannot
    /// be targeted.
    pub fn verify_fresh_adb_transport(&self) -> Result<u64, BackendError> {
        verify_process(self.launch.pid, self.launch.start_us)?;
        let tid = verify_and_pin_adb_transport(&self.sdk, &self.launch)?;
        *lock(&self.adb_transport) = Some(tid);
        Ok(tid)
    }

    pub fn invalidate_adb_transport(&self) {
        *lock(&self.adb_transport) = None;
    }

    pub fn forget_held(&self) {
        let mut held = lock(&self.held);
        held.fingers.clear();
        held.keys.clear();
        held.uncertain_fingers.clear();
        held.uncertain_keys.clear();
        held.dirty = false;
    }

    pub fn mark_held_dirty(&self) {
        let mut held = lock(&self.held);
        let fingers = held.fingers.clone();
        let keys = held.keys.clone();
        for f in fingers {
            if !held.uncertain_fingers.iter().any(|(id, _)| *id == f.0) {
                held.uncertain_fingers.push(f);
            }
        }
        for k in keys {
            if !held.uncertain_keys.contains(&k) {
                held.uncertain_keys.push(k);
            }
        }
        held.dirty = true;
    }

    /// Reconciles all held and uncertain touch slots/keys under `input_gate`,
    /// retaining any whose lift RPC fails and returning an error so new input
    /// is refused until every uncertain hold is confirmed lifted.
    pub fn release_if_dirty(&self) -> Result<(), BackendError> {
        let _gate = lock(&self.input_gate);
        self.release_if_dirty_locked(None)
    }

    fn release_if_dirty_cancellable(&self, halt: &Halt) -> Result<(), BackendError> {
        let _gate = loop {
            if halt.is_set() {
                return Err(BackendError::Failed("cancelled".to_owned()));
            }
            match self.input_gate.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    halt.wait(Duration::from_millis(5));
                }
            }
        };
        self.release_if_dirty_locked(Some(halt))
    }

    fn release_if_dirty_locked(&self, halt: Option<&Halt>) -> Result<(), BackendError> {
        if !lock(&self.held).dirty {
            return Ok(());
        }
        self.reconcile_held_locked(halt)
    }

    fn reconcile_held_locked(&self, halt: Option<&Halt>) -> Result<(), BackendError> {
        let controller = self.require_controller()?;
        let (fingers_to_lift, keys_to_lift) = {
            let held = lock(&self.held);
            let mut fingers = held.fingers.clone();
            for &(id, pt) in &held.uncertain_fingers {
                if !fingers.iter().any(|(fid, _)| *fid == id) {
                    fingers.push((id, pt));
                }
            }
            let mut keys = held.keys.clone();
            for &k in &held.uncertain_keys {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            (fingers, keys)
        };

        let mut first_err: Option<BackendError> = None;
        if !fingers_to_lift.is_empty() {
            let touches = fingers_to_lift
                .iter()
                .map(|&(finger, (x, y))| Touch {
                    x,
                    y,
                    identifier: i32::from(finger),
                    pressure: 0,
                })
                .collect();
            match timed_rpc_cancellable(
                controller.send_touch(TouchEvent {
                    touches,
                    display: 0,
                }),
                INPUT_RPC_TIMEOUT,
                halt,
            ) {
                Ok(()) => {
                    let mut held = lock(&self.held);
                    held.fingers.clear();
                    held.uncertain_fingers.clear();
                }
                Err(e) => {
                    first_err = Some(e);
                }
            }
        }

        let mut remaining_keys = Vec::new();
        for code in keys_to_lift {
            if let Err(e) = timed_rpc_cancellable(
                controller.send_key(KeyboardEvent {
                    code_type: EVDEV,
                    event_type: KEY_UP,
                    key_code: code,
                    key: String::new(),
                    text: String::new(),
                }),
                INPUT_RPC_TIMEOUT,
                halt,
            ) {
                remaining_keys.push(code);
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        {
            let mut held = lock(&self.held);
            held.keys.retain(|k| remaining_keys.contains(k));
            held.uncertain_keys = remaining_keys;
            held.dirty = !held.uncertain_fingers.is_empty()
                || !held.uncertain_keys.is_empty()
                || first_err.is_some();
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn release_all_held(&self) {
        let _gate = lock(&self.input_gate);
        self.mark_held_dirty();
        let _ = self.reconcile_held_locked(None);
    }

    /// Routes observation loss immediately to both `Guard` and the active
    /// recorder so undecided buffered frames are discarded right away.
    pub fn on_observation_lost(&self) {
        let at = now();
        let _ = lock(&self.guard).observation_lost(at);
        self.observation_lost_flag.store(true, Ordering::Release);
        self.set_mmap_allowed(false);
        #[cfg(target_os = "macos")]
        if let Some(capture) = self.capture.get() {
            *lock(&self.gap) = Some(GapCause::Unknown);
            drop(capture.stop_recording());
            capture.nudge();
        }
    }

    fn input(self: &Arc<Self>, event: &InputEvent) -> Result<(), BackendError> {
        // Snapshot focus and invalidate BEFORE dispatch so a concurrent tap
        // during delivery never reuses a stale `Plain` verdict.
        let before = now();
        let focus = {
            let mut guard = lock(&self.guard);
            let focus = match event {
                InputEvent::Key { .. } | InputEvent::Text { .. } => guard.typing(before),
                _ => guard.touching(before),
            };
            guard.invalidate(before);
            focus
        };

        let delivered = self.deliver(event);

        let after = now();
        let mut guard = lock(&self.guard);
        guard.input(event, &focus, after);
        if matches!(event, InputEvent::Rotate { .. }) {
            guard.invalidate(after);
        }
        drop(guard);

        #[cfg(target_os = "macos")]
        if let Some(capture) = self.capture.get() {
            capture.nudge();
        }
        delivered
    }

    fn deliver(&self, event: &InputEvent) -> Result<(), BackendError> {
        let _gate = lock(&self.input_gate);
        let controller = self.require_controller()?;
        self.release_if_dirty_locked(None)?;
        match event {
            InputEvent::Touch {
                finger, phase, at, ..
            } => {
                let d = *lock(&self.display);
                let (px, py) =
                    convert::dp_to_panel_px(*at, (d.panel_w, d.panel_h), d.dpi, d.orientation);

                // Build TouchEvent without mutating `held` until the RPC succeeds.
                let (touches, next_fingers) = {
                    let held = lock(&self.held);
                    let mut next = held.fingers.clone();
                    let list = match phase {
                        TouchPhase::Down | TouchPhase::Move => {
                            if let Some(slot) = next.iter_mut().find(|(f, _)| *f == *finger) {
                                slot.1 = (px, py);
                            } else {
                                next.push((*finger, (px, py)));
                            }
                            next.iter()
                                .map(|(f, (x, y))| Touch {
                                    x: *x,
                                    y: *y,
                                    identifier: i32::from(*f),
                                    pressure: 1,
                                })
                                .collect()
                        }
                        TouchPhase::Up | TouchPhase::Cancel => {
                            let last = next
                                .iter()
                                .position(|(f, _)| *f == *finger)
                                .map(|idx| next.remove(idx).1)
                                .unwrap_or((px, py));
                            let (lx, ly) = if *phase == TouchPhase::Cancel {
                                last
                            } else {
                                (px, py)
                            };
                            let mut list: Vec<Touch> = next
                                .iter()
                                .map(|(f, (x, y))| Touch {
                                    x: *x,
                                    y: *y,
                                    identifier: i32::from(*f),
                                    pressure: 1,
                                })
                                .collect();
                            list.push(Touch {
                                x: lx,
                                y: ly,
                                identifier: i32::from(*finger),
                                pressure: 0,
                            });
                            list
                        }
                    };
                    (list, next)
                };

                match timed_rpc(
                    controller.send_touch(TouchEvent {
                        touches,
                        display: 0,
                    }),
                    INPUT_RPC_TIMEOUT,
                ) {
                    Ok(()) => {
                        lock(&self.held).fingers = next_fingers;
                        Ok(())
                    }
                    Err(e) => {
                        // Record the possibly-applied finger in uncertain_fingers
                        // so reconciliation lifts it before accepting new input.
                        let mut held = lock(&self.held);
                        if !held.uncertain_fingers.iter().any(|(f, _)| *f == *finger) {
                            held.uncertain_fingers.push((*finger, (px, py)));
                        }
                        held.dirty = true;
                        Err(e)
                    }
                }
            }
            InputEvent::Key { usage, phase } => {
                let code = android_input::evdev(*usage).ok_or_else(|| {
                    BackendError::Unavailable(format!("unmapped USB HID usage {usage:#x}"))
                })?;
                self.send_evdev_key(&controller, code, *phase == Press::Down)
            }
            InputEvent::Button { button, phase } => {
                let code = convert::button_to_evdev(*button)?;
                self.send_evdev_key(&controller, code, *phase == Press::Down)
            }
            InputEvent::Rotate { to } => {
                let deg = convert::orientation_to_z_degrees(*to);
                timed_rpc(
                    controller.set_physical_model(PhysicalModelValue {
                        target: ROTATION,
                        status: 0,
                        value: Some(ParameterValue {
                            data: vec![0.0, 0.0, deg],
                        }),
                        interpolation: STEP,
                    }),
                    INPUT_RPC_TIMEOUT,
                )?;
                self.set_orientation(convert::protocol_to_android_orientation(*to));
                Ok(())
            }
            InputEvent::Fold { .. } => {
                Err(BackendError::Unavailable("this device doesn't fold".into()))
            }
            InputEvent::Text { .. } => Ok(()),
        }
    }

    fn send_evdev_key(
        &self,
        controller: &Controller,
        code: i32,
        down: bool,
    ) -> Result<(), BackendError> {
        let res = timed_rpc(
            controller.send_key(KeyboardEvent {
                code_type: EVDEV,
                event_type: if down { KEY_DOWN } else { KEY_UP },
                key_code: code,
                key: String::new(),
                text: String::new(),
            }),
            INPUT_RPC_TIMEOUT,
        );
        let mut held = lock(&self.held);
        match res {
            Ok(()) => {
                if down {
                    if !held.keys.contains(&code) {
                        held.keys.push(code);
                    }
                } else {
                    held.keys.retain(|&k| k != code);
                }
                Ok(())
            }
            Err(e) => {
                if !held.uncertain_keys.contains(&code) {
                    held.uncertain_keys.push(code);
                }
                held.dirty = true;
                Err(e)
            }
        }
    }

    pub fn ensure_guest_async(self: &Arc<Self>) {
        if self.guest_starting.swap(true, Ordering::AcqRel) {
            return;
        }
        let device = self.clone();
        thread::spawn(move || {
            let res = device
                .verify_fresh_adb_transport()
                .and_then(|tid| GuestClient::start(&device.sdk, &device.launch, tid));
            match res {
                Ok(client) => {
                    *lock(&device.guest) = Some(client);
                    let mut status = lock(&device.status);
                    status.guest_ready = true;
                    status.no_tree = None;
                    drop(status);
                    supervise::publish(&device);
                }
                Err(e) => {
                    let mut status = lock(&device.status);
                    status.guest_ready = false;
                    status.no_tree = Some(e.to_string());
                    drop(status);
                    supervise::publish(&device);
                }
            }
            device.guest_starting.store(false, Ordering::Release);
        });
    }

    /// Ensures the guest helper is connected before entering the shim's
    /// control gate for `Steps::text`.
    pub fn ensure_guest_ready(&self) -> Result<(), BackendError> {
        if lock(&self.guest).is_some() {
            return verify_process(self.launch.pid, self.launch.start_us);
        }
        let tid = self.verify_fresh_adb_transport()?;
        let client = GuestClient::start(&self.sdk, &self.launch, tid)?;
        *lock(&self.guest) = Some(client);
        let mut status = lock(&self.status);
        status.guest_ready = true;
        status.no_tree = None;
        Ok(())
    }

    pub fn drop_guest(&self) {
        if let Some(client) = lock(&self.guest).take() {
            client.shutdown();
        }
    }

    fn with_guest<T>(
        &self,
        allow_start: bool,
        halt: Option<&Halt>,
        f: impl FnOnce(&mut GuestClient) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        verify_process(self.launch.pid, self.launch.start_us)?;
        let mut guard = match halt {
            None => lock(&self.guest),
            Some(halt) => loop {
                if halt.is_set() {
                    return Err(BackendError::Failed("cancelled".to_owned()));
                }
                match self.guest.try_lock() {
                    Ok(g) => break g,
                    Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        halt.wait(Duration::from_millis(5));
                    }
                }
            },
        };
        if guard.is_none() {
            if !allow_start {
                return Err(BackendError::Failed(
                    "guest helper disconnected before text entry".to_owned(),
                ));
            }
            drop(guard);
            let tid = self.verify_fresh_adb_transport()?;
            let client = GuestClient::start(&self.sdk, &self.launch, tid)?;
            guard = lock(&self.guest);
            *guard = Some(client);
            let mut status = lock(&self.status);
            status.guest_ready = true;
            status.no_tree = None;
        }
        let client = guard.as_mut().expect("just ensured");
        match f(client) {
            Ok(v) => Ok(v),
            Err(e) => {
                // Stop recording and drop undecided frames BEFORE detached cleanup
                // so adb rm / child wait never blocks the shim control gate.
                let dead = guard.take();
                drop(guard);
                lock(&self.status).guest_ready = false;
                self.invalidate_adb_transport();
                self.on_observation_lost();
                if let Some(dead) = dead {
                    thread::spawn(move || dead.shutdown());
                }
                Err(e)
            }
        }
    }

    /// Sends text using ONLY an already-prepared guest helper, cancelling
    /// promptly if `halt` is set (e.g. on user takeover), after confirming any
    /// uncertain held keys/touches have been lifted.
    pub fn set_text_prepared(
        &self,
        text: &str,
        replace: bool,
        target: Option<(u64, u64)>,
        allow_secret: bool,
        halt: &Halt,
    ) -> Result<(), BackendError> {
        self.release_if_dirty_cancellable(halt)?;
        self.with_guest(false, Some(halt), |g| {
            g.set_text_cancellable(text, replace, target, allow_secret, Some(halt))
        })
    }

    /// Reads the full UI tree + focus + explicit IME state from the guest helper,
    /// returning the post-invalidation timestamp `at` so callers never reject
    /// this observation as stale.
    pub fn read_observation(
        &self,
        fresh: bool,
    ) -> Result<(tree::UiTree, Focus, Keyboard, u64), BackendError> {
        let at = now();
        let reply = self.with_guest(true, None, |g| g.tree(fresh))?;
        let prev_seq = self.last_event_seq.swap(reply.event_seq, Ordering::AcqRel);
        if reply.event_seq != prev_seq {
            lock(&self.guard).invalidate(at);
        }
        let d = *lock(&self.display);
        let rotation = convert::android_to_rotation(d.orientation);
        let (tree, focus, keyboard) =
            lock(&self.session_map).map_tree(&reply, (d.panel_w, d.panel_h), d.dpi, rotation, at);
        Ok((tree, focus, keyboard, at))
    }

    /// Lightweight focus + explicit IME read via `OP_FOCUS` (avoiding the
    /// 1500-node `OP_TREE` walk on the hot `text_focus()` path), returning the
    /// post-invalidation timestamp `at`.
    pub fn read_focus(&self) -> Result<(Focus, Keyboard, u64), BackendError> {
        let at = now();
        let reply = self.with_guest(true, None, |g| g.focus())?;
        let prev_seq = self.last_event_seq.swap(reply.event_seq, Ordering::AcqRel);
        if reply.event_seq != prev_seq {
            lock(&self.guard).invalidate(at);
        }
        let dpi = lock(&self.display).dpi;
        let (focus, keyboard) = lock(&self.session_map).map_focus(&reply, dpi, at);
        Ok((focus, keyboard, at))
    }

    pub fn read_tree(&self) -> Result<tree::UiTree, BackendError> {
        let (tree, focus, keyboard, at) = self.read_observation(true)?;
        let mut guard = lock(&self.guard);
        guard.note_tree_with_keyboard(&tree, keyboard, at);
        guard.note_focus(focus, at);
        Ok(tree)
    }

    pub fn report(&self, tree: &tree::UiTree) -> UiTree {
        let mut tree = tree.clone();
        let guard = lock(&self.guard);
        tree.nodes.iter_mut().for_each(|node| guard.conceal(node));
        drop(guard);
        let app = lock(&self.session_map).app_name(tree.process);
        convert::ui_tree(&tree, app)
    }

    /// Demands a brand-new focus/tree observation started at or after this call
    /// within `limit`, returning `false` on timeout so callers fail closed.
    fn refresh_focus_bounded(&self, limit: Duration) -> bool {
        let begun = Instant::now();
        let asked = now();
        loop {
            if self.focus.answered.load(Ordering::Acquire) >= asked {
                return true;
            }
            let left = limit.saturating_sub(begun.elapsed());
            if left.is_zero() {
                return false;
            }
            *lock(&self.focus.asked) = true;
            self.focus.changed.notify_all();
            let answered = || self.focus.answered.load(Ordering::Acquire) >= asked;
            drop(
                self.focus
                    .changed
                    .wait_timeout_while(lock(&self.focus.asked), left, |_| !answered()),
            );
        }
    }

    /// Where text goes, requiring a fresh observation within `limit` and
    /// failing closed on timeout.
    pub fn typing(&self, limit: Duration) -> TextFocus {
        if !self.refresh_focus_bounded(limit) {
            return TextFocus::Unknown;
        }
        lock(&self.guard).typing(now())
    }
}

fn answer_focus(device: &Arc<Inner>) {
    let requests = &device.focus;
    while !device.halt.is_set() {
        let waited = requests.changed.wait_timeout_while(
            lock(&requests.asked),
            Duration::from_secs(1),
            |asked| !*asked,
        );
        let mut asked = waited.unwrap_or_else(|e| e.into_inner()).0;
        if !std::mem::take(&mut *asked) {
            continue;
        }
        drop(asked);
        let answered_at = match device.read_focus() {
            Ok((focus, keyboard, at)) => {
                lock(&device.guard).note_focus_with_keyboard(focus, keyboard, at);
                at
            }
            Err(_) => now(),
        };
        let asked = lock(&requests.asked);
        requests.answered.store(answered_at, Ordering::Release);
        drop(asked);
        requests.changed.notify_all();
    }
}

/// Streams clipboard updates in the background without ever blocking startup.
/// Establishes a baseline via `getClipboard` so an initial replay isn't
/// double-counted while the first real copy on an empty clipboard is counted.
fn clipboard_watch(device: &Arc<Inner>) {
    while !device.halt.is_set() {
        let Some(controller) = lock(&device.controller).clone() else {
            device.halt.wait(Duration::from_secs(1));
            continue;
        };
        let mut baseline = timed_rpc(controller.get_clipboard(), INPUT_RPC_TIMEOUT)
            .ok()
            .map(|c| c.text);

        let stream = block_on(async {
            let sub = async { controller.stream_clipboard().await.ok() };
            let cancel = async {
                device.halt.until_set().await;
                None
            };
            futures_lite::future::or(sub, cancel).await
        });
        let Some(mut stream) = stream else {
            device.halt.wait(Duration::from_secs(1));
            continue;
        };

        let mut first = true;
        while !device.halt.is_set() {
            let next = block_on(async {
                let read = async { stream.next().await };
                let cancel = async {
                    device.halt.until_set().await;
                    Ok(None)
                };
                futures_lite::future::or(read, cancel).await
            });
            match next {
                Ok(Some(clip)) => {
                    if first {
                        first = false;
                        // If the first stream message differs from the initial
                        // baseline (e.g. clipboard was empty when subscribed
                        // and this is the first real copy), count it!
                        if baseline.as_deref() != Some(clip.text.as_str()) {
                            device.clipboard_copies.fetch_add(1, Ordering::AcqRel);
                        }
                        baseline = Some(clip.text);
                    } else {
                        baseline = Some(clip.text);
                        device.clipboard_copies.fetch_add(1, Ordering::AcqRel);
                    }
                }
                _ => break,
            }
        }
        device.halt.wait(Duration::from_secs(1));
    }
}
