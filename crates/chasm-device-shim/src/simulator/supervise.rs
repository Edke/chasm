//! Follows the device through starts, stops, folds and losses, and tells
//! the shim what it is.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_capture::{
    self as capture, Capture, CaptureConfig, CaptureEvent, RecordingEvent, StopReason,
};
use chasm_device_input::capability::{self, Capability};
use chasm_device_input::simulator::{self, developer_dir};
use chasm_device_protocol::journal::{DeviceEntry, MediaEntry};
use chasm_device_protocol::{Availability, Capabilities, FrameService, Orientation, Power, Screen};
use chasm_run::session_dir::new_run_token;

use super::convert;
use super::crashes::Crashes;
use super::device::{Inner, now};
use crate::backend::{BackendError, Host};
use crate::clock::lock;

const TICK: Duration = Duration::from_secs(1);
/// By when a device that was turned on has started, however busy the Mac.
const STARTED: Duration = Duration::from_secs(120);
/// How long to wait for the end of the recording once everything stops.
const DRAIN: Duration = Duration::from_secs(3);

/// What the device is, as last reported.
#[derive(Default)]
pub struct Status {
    entry: DeviceEntry,
    reported: Option<DeviceEntry>,
    /// What the input crate found works, once it was tried.
    probed: Option<capability::Capabilities>,
    /// It needn't be tried again.
    tried: bool,
    on_since: Option<Instant>,
    /// What the capture lacks.
    no_frames: Option<String>,
    no_video: Option<String>,
    pub no_logs: Option<String>,
    geometry: Option<capture::Geometry>,
    drained: Option<mpsc::Receiver<()>>,
}

impl Status {
    pub fn is_on(&self) -> bool {
        self.entry.power == Power::On && self.probed.is_some()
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
        let input = |capability| match &self.probed {
            None => missing(waiting),
            Some(probed) => match probed.get(capability) {
                Some(capability::Availability::Available) => Availability::Available,
                Some(capability::Availability::Unavailable(why)) => missing(why),
                None => missing("not tried"),
            },
        };
        let frames = match self.entry.power {
            Power::On => or_missing(&self.no_frames),
            _ => missing(waiting),
        };
        let touch = input(Capability::Input);
        let tree = input(Capability::Tree);
        let video = match (&frames, &tree) {
            (Availability::Unavailable { .. }, _) => frames.clone(),
            // What can't be told from a secret isn't recorded.
            (_, Availability::Unavailable { .. }) => tree.clone(),
            _ => or_missing(&self.no_video),
        };
        let fold = match self.entry.power {
            Power::On => match self.entry.screen.and_then(|s| s.fold) {
                Some(_) => Availability::Available,
                None if self.probed.is_some() => missing("this device doesn't fold"),
                None => missing(waiting),
            },
            _ => missing(waiting),
        };
        Capabilities {
            screenshots: frames.clone(),
            frames,
            keys: touch.clone(),
            buttons: touch.clone(),
            touch,
            text: input(Capability::Text),
            rotation: input(Capability::Rotation),
            fold,
            tree,
            video,
            logs: match self.entry.power {
                Power::On => or_missing(&self.no_logs),
                _ => missing(waiting),
            },
            crashes: Availability::Available,
        }
    }
}

/// Starts the capture and the thread that follows the device.
pub fn start(device: &Arc<Inner>) -> Result<(), BackendError> {
    let dir = developer_dir()?.to_owned();
    let (events, happened) = mpsc::channel();
    // Nobody can guess it.
    let token = new_run_token().map_err(|e| BackendError::Failed(e.to_string()))?;
    let service = format!("fi.zendit.chasm.frames.{token}");
    let config = CaptureConfig {
        udid: device.sim.udid().to_owned(),
        device_set: device.set.clone(),
        developer_dir: dir.clone(),
        service: service.clone(),
    };
    let host = device.host.get().expect("set before this");
    match Capture::start(&config, events) {
        Ok(started) => {
            let _ = device.capture.set(started);
            host.frames(Some(FrameService {
                name: service,
                version: capture::PROTOCOL,
            }));
            if let Err(missing) = capture::probe_recording() {
                lock(&device.status).no_video = Some(missing.to_string());
            }
        }
        Err(e) => lock(&device.status).no_frames = Some(e.to_string()),
    }
    let (model, system) = device.sim.names();
    {
        let mut status = lock(&device.status);
        status.entry.model = model;
        status.entry.system = system;
    }
    refresh(device);
    publish(device);
    let (done, drained) = mpsc::channel();
    lock(&device.status).drained = Some(drained);
    let device = device.clone();
    thread::spawn(move || {
        follow(&device, &happened);
        let _ = done.send(());
    });
    Ok(())
}

/// Waits until everything the capture said before the halt is reported.
pub fn drain(device: &Inner) {
    let drained = lock(&device.status).drained.take();
    if let Some(drained) = drained {
        let _ = drained.recv_timeout(DRAIN);
    }
}

fn follow(device: &Arc<Inner>, events: &Receiver<CaptureEvent>) {
    let host = device.host.get().expect("set before this");
    let place = place(device);
    let mut crashes = Crashes::new(device.sim.udid());
    let mut ticked = Instant::now();
    let mut last_end = None;
    loop {
        let halted = device.halt.is_set();
        let wait = match halted {
            true => Duration::ZERO,
            false => TICK.saturating_sub(ticked.elapsed()),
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
        if place.as_ref().is_some_and(|p| is_gone(p)) {
            host.gone();
            return;
        }
        refresh(device);
        publish(device);
        crashes.look(|crash| host.crash(crash));
    }
}

/// The device's directory.
fn place(device: &Inner) -> Option<PathBuf> {
    let set = match &device.set {
        Some(set) => set.clone(),
        None => {
            PathBuf::from(std::env::var_os("HOME")?).join("Library/Developer/CoreSimulator/Devices")
        }
    };
    let place = set.join(device.sim.udid());
    // One that is elsewhere can't be told to be gone.
    place.exists().then_some(place)
}

fn is_gone(place: &Path) -> bool {
    matches!(place.join("device.plist").try_exists(), Ok(false))
}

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

/// Tells the journal of the recording's files.
fn recording(device: &Inner, host: &Host, event: RecordingEvent, last_end: &mut Option<u64>) {
    let name = |path: PathBuf| {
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
            // Of a file that was cut off.
            host.video(MediaEntry::Video(Availability::Unavailable { why }));
            device.recording_failed.store(true, Ordering::Release);
        }
    }
}

fn upright(orientation: capture::Orientation) -> Orientation {
    match orientation {
        capture::Orientation::Portrait => Orientation::Portrait,
        capture::Orientation::PortraitUpsideDown => Orientation::PortraitUpsideDown,
        capture::Orientation::LandscapeLeft => Orientation::LandscapeLeft,
        capture::Orientation::LandscapeRight => Orientation::LandscapeRight,
    }
}

/// Finds out what the device is now, and connects to it if it has started.
pub(super) fn refresh(device: &Arc<Inner>) {
    let power = match device.sim.power() {
        simulator::Power::Off => Power::Off,
        simulator::Power::Booting => Power::Booting,
        simulator::Power::On => Power::On,
        simulator::Power::ShuttingDown => Power::ShuttingDown,
    };
    let screen = match power {
        Power::On => device.sim.screen().ok(),
        _ => None,
    };
    {
        let mut status = lock(&device.status);
        let before = std::mem::replace(&mut status.entry.power, power);
        if power != Power::On && before == Power::On {
            status.probed = None;
            status.tried = false;
            status.on_since = None;
            status.geometry = None;
            device.forget_fingers();
            lock(&device.guard).restarted();
        }
        if power == Power::On {
            status.on_since.get_or_insert_with(Instant::now);
        }
        let id = status.geometry.map_or(0, |g| g.screen);
        if let Some(screen) = screen {
            status.entry.screen = Some(Screen {
                id,
                width: screen.panel.width as f32,
                height: screen.panel.height as f32,
                scale: screen.scale as f32,
                orientation: convert::orientation(screen.rotation),
                fold: screen.fold.map(convert::fold_back),
            });
        } else if status.entry.screen.is_none()
            && let Ok((size, scale)) = device.sim.main_panel()
        {
            status.entry.screen = Some(Screen {
                id,
                width: size.width as f32,
                height: size.height as f32,
                scale: scale as f32,
                orientation: Orientation::default(),
                fold: None,
            });
        }
    }
    if power == Power::On && (!device.sim.is_connected() || !lock(&device.status).tried) {
        connect(device);
    }
}

/// Tells the shim if anything changed.
pub fn publish(device: &Inner) {
    let mut status = lock(&device.status);
    status.entry.capabilities = status.capabilities();
    // Reported with the lock, so that the last report is the latest state.
    if let Some(host) = device.host.get()
        && status.reported.as_ref() != Some(&status.entry)
    {
        host.device(status.entry.clone());
        status.reported = Some(status.entry.clone());
    }
}

/// Connects to the device's input and finds out what works, on a thread of
/// its own: a device that starts takes its time.
pub fn connect(device: &Arc<Inner>) {
    if device.connecting.swap(true, Ordering::AcqRel) {
        return;
    }
    let device = device.clone();
    thread::spawn(move || {
        if device.sim.connect().is_ok() {
            // What it had down went with the connection.
            device.forget_fingers();
            if !lock(&device.status).tried {
                let probed = device.sim.probe();
                let mut status = lock(&device.status);
                // Nothing that has a tree is in front until it has started, and
                // what turns it may be slow to answer until then.
                status.tried = probed.has(Capability::Tree) && probed.has(Capability::Rotation)
                    || status.on_since.is_some_and(|on| on.elapsed() > STARTED);
                // Unless it went off meanwhile.
                if status.entry.power == Power::On {
                    status.probed = Some(probed);
                }
            }
            publish(&device);
        }
        device.connecting.store(false, Ordering::Release);
    });
}
