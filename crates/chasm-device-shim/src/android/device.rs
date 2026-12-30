//! Android Emulator [`Backend`] implementation.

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
use super::ownership::{AndroidLaunch, verify_process};
use super::tree::SessionMap;
use super::{convert, logs, supervise, watch};
use crate::backend::{Backend, BackendError, Host, Keyboard, Outcome, TextFocus};
use crate::clock::{Clock, Halt, lock};
use crate::guard::{FOCUS_ANSWERS, FOCUS_ANSWERS_COPY, Guard};
use crate::steps::{StepError, Steps};

#[cfg(target_os = "macos")]
const STILL: Duration = Duration::from_secs(5);
const PNG_FORMAT: i32 = 0;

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

/// The backend for a Chasm-owned Android Emulator.
pub struct AndroidDevice(Arc<Inner>);

pub(super) struct Inner {
    pub launch: AndroidLaunch,
    pub sdk: Sdk,
    pub controller: Mutex<Option<Controller>>,
    pub guest: Mutex<Option<GuestClient>>,
    guest_starting: AtomicBool,
    pub session_map: Mutex<SessionMap>,
    pub guard: Mutex<Guard>,
    display: Mutex<DisplayState>,
    held: Mutex<HeldState>,
    focus: FocusRequests,
    #[cfg(target_os = "macos")]
    pub capture: OnceLock<Capture>,
    #[cfg(target_os = "macos")]
    pub frame_sink: OnceLock<FrameSink>,
    pub frames_wanted: AtomicBool,
    pub stream_wake: (Mutex<()>, Condvar),
    pub host: OnceLock<Host>,
    pub logcat_pid: Mutex<Option<u32>>,
    pub status: Mutex<supervise::Status>,
    pub gap: Mutex<Option<GapCause>>,
    pub paused: AtomicBool,
    pub pause_began: AtomicBool,
    pub recording_failed: AtomicBool,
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
}

#[derive(Default)]
struct FocusRequests {
    asked: Mutex<bool>,
    changed: Condvar,
    answered: AtomicU64,
}

impl AndroidDevice {
    pub fn open(launch: AndroidLaunch, fresh: bool) -> Result<Self, BackendError> {
        let sdk = Sdk::discover(Some(&launch.sdk_root)).ok_or_else(|| {
            BackendError::Unavailable(format!(
                "Android SDK not found at {}",
                launch.sdk_root.display()
            ))
        })?;
        Ok(Self(Arc::new(Inner {
            launch,
            sdk,
            controller: Mutex::new(None),
            guest: Mutex::new(None),
            guest_starting: AtomicBool::new(false),
            session_map: Mutex::new(SessionMap::new()),
            guard: Mutex::new(Guard::strict(fresh)),
            display: Mutex::new(DisplayState::default()),
            held: Mutex::new(HeldState::default()),
            focus: FocusRequests::default(),
            #[cfg(target_os = "macos")]
            capture: OnceLock::new(),
            #[cfg(target_os = "macos")]
            frame_sink: OnceLock::new(),
            frames_wanted: AtomicBool::new(false),
            stream_wake: (Mutex::new(()), Condvar::new()),
            host: OnceLock::new(),
            logcat_pid: Mutex::new(None),
            status: Mutex::new(supervise::Status::default()),
            gap: Mutex::new(None),
            paused: AtomicBool::new(false),
            pause_began: AtomicBool::new(false),
            recording_failed: AtomicBool::new(false),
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
        match typing {
            true => self.0.typing(FOCUS_ANSWERS),
            false => lock(&self.0.guard).touching(now()),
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
        let image = block_on(controller.get_screenshot(ImageFormat {
            format: PNG_FORMAT,
            ..Default::default()
        }))
        .map_err(|e| BackendError::Failed(format!("getScreenshot failed: {e}")))?;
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
        let clip = block_on(controller.get_clipboard())
            .map_err(|e| BackendError::Failed(format!("getClipboard failed: {e}")))?;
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
        let _guard = lock(&self.stream_wake.0);
        self.stream_wake.1.notify_all();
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

    pub fn forget_held(&self) {
        let mut held = lock(&self.held);
        held.fingers.clear();
        held.keys.clear();
    }

    fn release_all_held(&self) {
        let (fingers, keys) = {
            let mut held = lock(&self.held);
            (
                std::mem::take(&mut held.fingers),
                std::mem::take(&mut held.keys),
            )
        };
        let Some(controller) = lock(&self.controller).clone() else {
            return;
        };
        if !fingers.is_empty() {
            let touches = fingers
                .into_iter()
                .map(|(finger, (x, y))| Touch {
                    x,
                    y,
                    identifier: i32::from(finger),
                    pressure: 0,
                })
                .collect();
            let _ = block_on(controller.send_touch(TouchEvent {
                touches,
                display: 0,
            }));
        }
        for code in keys {
            let _ = block_on(controller.send_key(KeyboardEvent {
                code_type: EVDEV,
                event_type: KEY_UP,
                key_code: code,
                key: String::new(),
                text: String::new(),
            }));
        }
    }

    fn input(self: &Arc<Self>, event: &InputEvent) -> Result<(), BackendError> {
        let delivered = self.deliver(event);
        let at = now();
        let mut guard = lock(&self.guard);
        let focus = match event {
            InputEvent::Key { .. } | InputEvent::Text { .. } => guard.typing(at),
            _ => guard.touching(at),
        };
        guard.input(event, &focus, at);
        if matches!(event, InputEvent::Rotate { .. }) {
            guard.invalidate(at);
        }
        drop(guard);
        #[cfg(target_os = "macos")]
        if let Some(capture) = self.capture.get() {
            capture.nudge();
        }
        delivered
    }

    fn deliver(&self, event: &InputEvent) -> Result<(), BackendError> {
        let controller = self.require_controller()?;
        match event {
            InputEvent::Touch {
                finger, phase, at, ..
            } => {
                let d = *lock(&self.display);
                let (px, py) =
                    convert::dp_to_panel_px(*at, (d.panel_w, d.panel_h), d.dpi, d.orientation);
                let mut held = lock(&self.held);
                let touches = match phase {
                    TouchPhase::Down | TouchPhase::Move => {
                        if let Some(slot) = held.fingers.iter_mut().find(|(f, _)| *f == *finger) {
                            slot.1 = (px, py);
                        } else {
                            held.fingers.push((*finger, (px, py)));
                        }
                        held.fingers
                            .iter()
                            .map(|(f, (x, y))| Touch {
                                x: *x,
                                y: *y,
                                identifier: i32::from(*f),
                                pressure: 1,
                            })
                            .collect()
                    }
                    TouchPhase::Up | TouchPhase::Cancel => {
                        let last = held
                            .fingers
                            .iter()
                            .position(|(f, _)| *f == *finger)
                            .map(|idx| held.fingers.remove(idx).1)
                            .unwrap_or((px, py));
                        let (lx, ly) = if *phase == TouchPhase::Cancel {
                            last
                        } else {
                            (px, py)
                        };
                        let mut list: Vec<Touch> = held
                            .fingers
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
                drop(held);
                block_on(controller.send_touch(TouchEvent {
                    touches,
                    display: 0,
                }))
                .map_err(|e| BackendError::Failed(format!("sendTouch failed: {e}")))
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
                block_on(controller.set_physical_model(PhysicalModelValue {
                    target: ROTATION,
                    status: 0,
                    value: Some(ParameterValue {
                        data: vec![0.0, 0.0, deg],
                    }),
                    interpolation: STEP,
                }))
                .map_err(|e| BackendError::Failed(format!("setPhysicalModel failed: {e}")))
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
        {
            let mut held = lock(&self.held);
            if down {
                if !held.keys.contains(&code) {
                    held.keys.push(code);
                }
            } else {
                held.keys.retain(|&k| k != code);
            }
        }
        block_on(controller.send_key(KeyboardEvent {
            code_type: EVDEV,
            event_type: if down { KEY_DOWN } else { KEY_UP },
            key_code: code,
            key: String::new(),
            text: String::new(),
        }))
        .map_err(|e| BackendError::Failed(format!("sendKey failed: {e}")))
    }

    pub fn ensure_guest_async(self: &Arc<Self>) {
        if self.guest_starting.swap(true, Ordering::AcqRel) {
            return;
        }
        let device = self.clone();
        thread::spawn(move || {
            let res = GuestClient::start(&device.sdk, &device.launch);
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

    pub fn drop_guest(&self) {
        if let Some(client) = lock(&self.guest).take() {
            client.shutdown();
        }
    }

    fn with_guest<T>(
        &self,
        f: impl FnOnce(&mut GuestClient) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        verify_process(self.launch.pid, self.launch.start_us)?;
        let mut guard = lock(&self.guest);
        if guard.is_none() {
            let client = GuestClient::start(&self.sdk, &self.launch)?;
            *guard = Some(client);
            let mut status = lock(&self.status);
            status.guest_ready = true;
            status.no_tree = None;
        }
        let client = guard.as_mut().expect("just ensured");
        match f(client) {
            Ok(v) => Ok(v),
            Err(e) => {
                // Drop broken helper so the next call reconnects cleanly.
                if let Some(dead) = guard.take() {
                    dead.shutdown();
                }
                lock(&self.status).guest_ready = false;
                lock(&self.guard).observation_lost(now());
                Err(e)
            }
        }
    }

    pub fn set_text(
        &self,
        text: &str,
        replace: bool,
        key: Option<u64>,
    ) -> Result<(), BackendError> {
        self.with_guest(|g| g.set_text(text, replace, key))
    }

    /// Reads the full UI tree + focus + explicit IME state from the guest helper.
    pub fn read_observation(
        &self,
        fresh: bool,
    ) -> Result<(tree::UiTree, Focus, Keyboard), BackendError> {
        let at = now();
        let reply = self.with_guest(|g| g.tree(fresh))?;
        let d = *lock(&self.display);
        let rotation = convert::android_to_rotation(d.orientation);
        let (tree, focus, keyboard) =
            lock(&self.session_map).map_tree(&reply, (d.panel_w, d.panel_h), d.dpi, rotation, at);
        Ok((tree, focus, keyboard))
    }

    pub fn read_tree(&self) -> Result<tree::UiTree, BackendError> {
        let at = now();
        let (tree, focus, keyboard) = self.read_observation(true)?;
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

    /// Where text goes, asking the guest helper for up to `limit` if stale.
    pub fn typing(&self, limit: Duration) -> TextFocus {
        let begun = Instant::now();
        loop {
            let asked = now();
            let left = limit.saturating_sub(begun.elapsed());
            if left.is_zero() || !lock(&self.guard).is_stale(asked) {
                break;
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
        let at = now();
        if let Ok((tree, focus, keyboard)) = device.read_observation(false) {
            let mut guard = lock(&device.guard);
            guard.note_tree_with_keyboard(&tree, keyboard, at);
            guard.note_focus(focus, at);
        }
        let asked = lock(&requests.asked);
        requests.answered.store(at, Ordering::Release);
        drop(asked);
        requests.changed.notify_all();
    }
}

/// Streams clipboard updates in the background without ever blocking startup.
fn clipboard_watch(device: &Arc<Inner>) {
    while !device.halt.is_set() {
        let Some(controller) = lock(&device.controller).clone() else {
            device.halt.wait(Duration::from_secs(1));
            continue;
        };
        let Ok(mut stream) = block_on(controller.stream_clipboard()) else {
            device.halt.wait(Duration::from_secs(2));
            continue;
        };
        let mut first = true;
        while !device.halt.is_set() {
            let next = block_on(async {
                let read = async { stream.next().await };
                let cancel = async {
                    loop {
                        async_io::Timer::after(Duration::from_millis(250)).await;
                        if device.halt.is_set() {
                            return Ok(None);
                        }
                    }
                };
                futures_lite::future::or(read, cancel).await
            });
            match next {
                Ok(Some(_clip)) => {
                    if first {
                        first = false;
                    } else {
                        device.clipboard_copies.fetch_add(1, Ordering::AcqRel);
                    }
                }
                _ => break,
            }
        }
        device.halt.wait(Duration::from_secs(1));
    }
}
