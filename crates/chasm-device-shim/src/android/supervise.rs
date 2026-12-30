//! Supervises Android emulator ownership, gRPC connection, external capture,
//! and `DeviceEntry` status publishing through lifecycle transitions.

use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::Ordering;
#[cfg(not(target_os = "macos"))]
use std::sync::mpsc;
#[cfg(target_os = "macos")]
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_android::controller::Controller;
use chasm_device_android::proto::{PhysicalModelValue, ROTATION};
#[cfg(target_os = "macos")]
use chasm_device_capture::{
    self as capture, Capture, CaptureEvent, RecordingEvent, ScreenState, StopReason,
};
#[cfg(not(target_os = "macos"))]
use chasm_device_protocol::journal::DeviceEntry;
#[cfg(target_os = "macos")]
use chasm_device_protocol::journal::{DeviceEntry, MediaEntry};
use chasm_device_protocol::{Availability, Capabilities, Power, Screen};
#[cfg(target_os = "macos")]
use chasm_device_protocol::{FrameService, Orientation};
#[cfg(target_os = "macos")]
use chasm_run::session_dir::new_run_token;
use futures_lite::future::block_on;

use super::convert;
#[cfg(not(target_os = "macos"))]
use super::device::Inner;
#[cfg(target_os = "macos")]
use super::device::{Inner, now};
use super::ownership::{verify_and_pin_adb_transport, verify_discovery, verify_process};
#[cfg(not(target_os = "macos"))]
use crate::backend::BackendError;
#[cfg(target_os = "macos")]
use crate::backend::{BackendError, Host};
use crate::clock::lock;

const TICK: Duration = Duration::from_secs(1);
const DRAIN: Duration = Duration::from_secs(3);
const RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounds a supervisor gRPC call so shutdown and liveness checks can never hang.
fn timed<T, E>(
    device: &Inner,
    fut: impl std::future::Future<Output = Result<T, E>>,
    timeout: Duration,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    block_on(async {
        let call = async { fut.await.ok() };
        let timer = async {
            loop {
                if device.halt.is_set() {
                    return None;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                async_io::Timer::after(left.min(Duration::from_millis(100))).await;
            }
        };
        futures_lite::future::or(call, timer).await
    })
}

#[derive(Default)]
pub struct Status {
    pub entry: DeviceEntry,
    reported: Option<DeviceEntry>,
    pub connected: bool,
    pub guest_ready: bool,
    pub no_frames: Option<String>,
    pub no_video: Option<String>,
    pub no_logs: Option<String>,
    pub no_tree: Option<String>,
    #[cfg(target_os = "macos")]
    geometry: Option<capture::Geometry>,
    drained: Option<mpsc::Receiver<()>>,
}

impl Status {
    pub fn is_on(&self) -> bool {
        self.entry.power == Power::On && self.connected
    }

    fn capabilities(&self) -> Capabilities {
        let missing = |why: &str| Availability::Unavailable {
            why: why.to_owned(),
        };
        let or_missing = |why: &Option<String>| match why {
            Some(why) => missing(why),
            None => Availability::Available,
        };
        let waiting = match self.entry.power {
            Power::On | Power::Booting => "the device is starting",
            Power::Off | Power::ShuttingDown => "the device is off",
        };
        let connected = match (self.entry.power, self.connected) {
            (Power::On, true) => Availability::Available,
            _ => missing(waiting),
        };
        let frames = match self.entry.power {
            Power::On if self.connected => or_missing(&self.no_frames),
            _ => missing(waiting),
        };
        let tree = match (self.entry.power, self.guest_ready) {
            (Power::On, true) => Availability::Available,
            (Power::On, false) => match &self.no_tree {
                Some(why) => missing(why),
                None => missing("connecting to guest accessibility helper"),
            },
            _ => missing(waiting),
        };
        let video = match (&frames, &tree) {
            (Availability::Unavailable { .. }, _) => frames.clone(),
            (_, Availability::Unavailable { .. }) => tree.clone(),
            _ => or_missing(&self.no_video),
        };
        Capabilities {
            screenshots: connected.clone(),
            frames,
            keys: connected.clone(),
            buttons: connected.clone(),
            touch: connected.clone(),
            text: tree.clone(),
            rotation: connected,
            fold: missing("this device doesn't fold"),
            tree,
            video,
            logs: match self.entry.power {
                Power::On if self.connected => or_missing(&self.no_logs),
                _ => missing(waiting),
            },
            crashes: Availability::Available,
        }
    }
}

/// Starts external capture (macOS), attempts initial ownership + gRPC
/// connection, publishes initial status, and spawns the supervisor loop.
pub fn start(device: &Arc<Inner>) -> Result<(), BackendError> {
    #[cfg(target_os = "macos")]
    let happened = start_capture(device)?;

    refresh(device);
    publish(device);

    let (done, drained) = mpsc::channel();
    lock(&device.status).drained = Some(drained);
    let device = device.clone();
    thread::spawn(move || {
        #[cfg(target_os = "macos")]
        follow(&device, &happened);
        #[cfg(not(target_os = "macos"))]
        follow(&device);
        let _ = done.send(());
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn start_capture(device: &Arc<Inner>) -> Result<Receiver<CaptureEvent>, BackendError> {
    let (events, happened) = mpsc::channel();
    let token = new_run_token().map_err(|e| BackendError::Failed(e.to_string()))?;
    let service = format!("fi.zendit.chasm.frames.{token}");
    let host = device.host.get().expect("set before this");
    let weak = Arc::downgrade(device);
    match Capture::start_external(&service, events, move |wanted| {
        if let Some(dev) = weak.upgrade() {
            dev.set_frames_wanted(wanted);
        }
    }) {
        Ok((started, sink)) => {
            let _ = device.capture.set(started);
            let _ = device.frame_sink.set(sink.clone());
            host.frames(Some(FrameService {
                name: service,
                version: capture::PROTOCOL,
            }));
            if let Err(missing) = capture::probe_recording() {
                lock(&device.status).no_video = Some(missing.to_string());
            }
            let stream_dev = device.clone();
            thread::spawn(move || super::stream::run(&stream_dev, sink));
        }
        Err(e) => {
            lock(&device.status).no_frames = Some(e.to_string());
        }
    }
    Ok(happened)
}

pub fn drain(device: &Inner) {
    let drained = lock(&device.status).drained.take();
    if let Some(drained) = drained {
        let _ = drained.recv_timeout(DRAIN);
    }
}

#[cfg(target_os = "macos")]
fn follow(device: &Arc<Inner>, events: &Receiver<CaptureEvent>) {
    let host = device.host.get().expect("set before this");
    let mut ticked = Instant::now();
    let mut last_end = None;
    loop {
        let halted = device.halt.is_set();
        let wait = if halted {
            Duration::ZERO
        } else {
            TICK.saturating_sub(ticked.elapsed())
        };
        match events.recv_timeout(wait) {
            Ok(CaptureEvent::Recording(event)) => {
                recording(device, host, event, &mut last_end);
                continue;
            }
            Ok(event) => {
                capture_event(device, event);
                refresh(device);
                publish(device);
                continue;
            }
            Err(RecvTimeoutError::Timeout) if halted => return,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        ticked = Instant::now();
        refresh(device);
        publish(device);
    }
}

#[cfg(not(target_os = "macos"))]
fn follow(device: &Arc<Inner>) {
    while !device.halt.is_set() {
        device.halt.wait(TICK);
        if device.halt.is_set() {
            return;
        }
        refresh(device);
        publish(device);
    }
}

#[cfg(target_os = "macos")]
fn capture_event(device: &Inner, event: CaptureEvent) {
    let mut status = lock(&device.status);
    match event {
        CaptureEvent::Unavailable(missing) => status.no_frames = Some(missing.to_string()),
        CaptureEvent::Geometry(geometry) => {
            status.no_frames = None;
            status.geometry = Some(geometry);
        }
        CaptureEvent::State(_) | CaptureEvent::Recording(_) => {}
    }
}

#[cfg(target_os = "macos")]
fn recording(device: &Inner, host: &Host, event: RecordingEvent, last_end: &mut Option<u64>) {
    let name = |path: std::path::PathBuf| {
        let name = path.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    match event {
        RecordingEvent::FileStarted {
            path,
            clock,
            geometry,
        } => {
            host.video(MediaEntry::VideoStarted {
                file: name(path),
                screen: geometry.screen,
                t0: clock.start_ns,
                width: geometry.width,
                height: geometry.height,
                orientation: upright(geometry.orientation),
            });
        }
        RecordingEvent::FileFinished { path, end_ns } => {
            *last_end = Some(end_ns);
            host.video(MediaEntry::VideoEnded { file: name(path) });
        }
        RecordingEvent::Stopped(reason) => {
            let why = match reason {
                StopReason::Requested => {
                    if let Some(cause) = lock(&device.gap).take() {
                        let since = last_end.take().unwrap_or_else(now);
                        host.video(MediaEntry::VideoGap { cause, since });
                    }
                    return;
                }
                StopReason::Io(error) => format!("the video can't be written: {error}"),
                StopReason::Encoder(status) => format!("the video encoder failed ({status})"),
            };
            host.video(MediaEntry::Video(Availability::Unavailable { why }));
            device.recording_failed.store(true, Ordering::Release);
        }
    }
}

#[cfg(target_os = "macos")]
fn upright(orientation: capture::Orientation) -> Orientation {
    match orientation {
        capture::Orientation::Portrait => Orientation::Portrait,
        capture::Orientation::PortraitUpsideDown => Orientation::PortraitUpsideDown,
        capture::Orientation::LandscapeLeft => Orientation::LandscapeLeft,
        capture::Orientation::LandscapeRight => Orientation::LandscapeRight,
    }
}

/// Checks process ownership + gRPC liveness, connects on boot, and cleans up
/// cleanly when the emulator dies.
fn refresh(device: &Arc<Inner>) {
    if verify_process(device.launch.pid, device.launch.start_us).is_err() {
        mark_off(device);
        return;
    }

    let existing = lock(&device.controller).clone();
    let controller = match existing {
        Some(c) => {
            // Probe liveness with `getStatus`.
            match timed(device, c.get_status(), RPC_TIMEOUT) {
                Some(st) => {
                    update_from_status(device, &st);
                    c
                }
                None => {
                    *lock(&device.controller) = None;
                    // Only forget holds if the emulator process actually died;
                    // on transient gRPC disconnect, mark holds dirty so they
                    // are released upon reconnect.
                    if verify_process(device.launch.pid, device.launch.start_us).is_err() {
                        mark_off(device);
                    } else {
                        device.mark_held_dirty();
                        mark_booting(device);
                    }
                    return;
                }
            }
        }
        None => {
            let Ok(discovery) = verify_discovery(&device.launch) else {
                mark_booting(device);
                return;
            };
            match timed(device, Controller::connect(&discovery), RPC_TIMEOUT) {
                Some(c) => {
                    *lock(&device.controller) = Some(c.clone());
                    let _ = device.release_if_dirty();
                    if let Some(st) = timed(device, c.get_status(), RPC_TIMEOUT) {
                        update_from_status(device, &st);
                    }
                    c
                }
                None => {
                    mark_booting(device);
                    return;
                }
            }
        }
    };

    // Promptly reconcile any uncertain held keys/touches even if no further
    // input arrives.
    let _ = device.release_if_dirty();

    // Refresh physical orientation independently of frame streaming so
    // `tree()` and `sendTouch` stay accurate even when hidden/paused.
    if let Some(rot) = timed(
        device,
        controller.get_physical_model(PhysicalModelValue {
            target: ROTATION,
            ..Default::default()
        }),
        RPC_TIMEOUT,
    ) && let Some(val) = rot.value
        && let Some(&z_deg) = val.data.get(2)
    {
        let ori = convert::z_degrees_to_android_orientation(z_deg);
        if device.set_orientation(ori) {
            lock(&device.guard).invalidate(super::device::now());
        }
    }

    if let Some(cfgs) = timed(device, controller.get_display_configurations(), RPC_TIMEOUT)
        && let Some(primary) = cfgs
            .displays
            .iter()
            .find(|d| d.display == 0)
            .or(cfgs.displays.first())
        && primary.width > 0
        && primary.height > 0
    {
        let dpi = primary.dpi.max(160);
        device.set_display(primary.width, primary.height, dpi);
        let scale = dpi as f32 / 160.0;
        let ori = convert::android_to_protocol_orientation(device.orientation());
        let mut status = lock(&device.status);
        status.entry.screen = Some(Screen {
            id: 0,
            width: primary.width as f32 / scale,
            height: primary.height as f32 / scale,
            scale,
            orientation: ori,
            fold: None,
        });
    }

    // Detect idle guest helper death immediately (even when screen is static).
    {
        let exited = {
            let mut guest = lock(&device.guest);
            if let Some(client) = guest.as_mut()
                && client.has_exited()
            {
                guest.take()
            } else {
                None
            }
        };
        if let Some(dead) = exited {
            lock(&device.status).guest_ready = false;
            device.invalidate_adb_transport();
            device.on_observation_lost();
            thread::spawn(move || dead.shutdown());
        }
    }

    // Re-pin verified ADB transport ID when missing.
    if lock(&device.adb_transport).is_none()
        && lock(&device.status).entry.power == Power::On
        && let Ok(tid) = verify_and_pin_adb_transport(&device.sdk, &device.launch)
    {
        *lock(&device.adb_transport) = Some(tid);
    }

    let guest_ready = lock(&device.guest).is_some();
    let has_transport = lock(&device.adb_transport).is_some();
    {
        let mut status = lock(&device.status);
        status.connected = true;
        status.guest_ready = guest_ready;
    }

    // Lazily start guest helper once booted and ADB transport is pinned.
    if !guest_ready && has_transport && lock(&device.status).entry.power == Power::On {
        device.ensure_guest_async();
    }
}

fn update_from_status(device: &Inner, st: &chasm_device_android::proto::EmulatorStatus) {
    let mut status = lock(&device.status);
    status.entry.power = if st.booted { Power::On } else { Power::Booting };
}

fn mark_booting(device: &Inner) {
    let mut status = lock(&device.status);
    status.entry.power = Power::Booting;
    status.connected = false;
    status.guest_ready = false;
    #[cfg(target_os = "macos")]
    if let Some(sink) = device.frame_sink.get() {
        sink.set_state(ScreenState::Starting);
    }
}

fn mark_off(device: &Inner) {
    let was_on = {
        let mut status = lock(&device.status);
        let was_on = status.entry.power == Power::On || status.connected;
        status.entry.power = Power::Off;
        status.connected = false;
        status.guest_ready = false;
        was_on
    };
    if was_on {
        *lock(&device.controller) = None;
        *lock(&device.adb_transport) = None;
        device.drop_guest();
        device.forget_held();
        lock(&device.session_map).reset();
        lock(&device.guard).restarted();
        #[cfg(target_os = "macos")]
        if let Some(sink) = device.frame_sink.get() {
            sink.set_state(ScreenState::Off);
        }
    }
}

pub fn publish(device: &Inner) {
    let mut status = lock(&device.status);
    status.entry.capabilities = status.capabilities();
    if let Some(host) = device.host.get()
        && status.reported.as_ref() != Some(&status.entry)
    {
        host.device(status.entry.clone());
        status.reported = Some(status.entry.clone());
    }
}
