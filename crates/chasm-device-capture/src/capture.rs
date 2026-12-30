//! Following one device's screen and handing its pictures out.

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained, DispatchTime};
use objc2::rc::autoreleasepool;

use crate::clock::now_ns;
use crate::external::ExternalFrame;
use crate::geometry::{Geometry, Orientation};
use crate::gpu::{Canvas, Gpu, Layout, Size, Source};
use crate::lit;
use crate::mach::{PortError, ReceiveRight, ReceiveSource, Received};
use crate::motion::{self, Motion};
use crate::peer;
use crate::record::{Recorder, RecordingConfig, RecordingEvent};
use crate::simulator::{
    Device, DeviceState, Framebuffer, Frameworks, Missing, Screen, ScreenEvent,
};
use crate::still::{Drawn, Still, StillError};
use crate::viewer::{Pool, Viewer, refuse};
use crate::wire::{self, Message as _, ScreenState};

/// Viewers at once. Each has surfaces of its own, some 80 MB for a phone.
const MAX_VIEWERS: usize = 8;
/// The encoder holds a few pictures while it works on them; this many leaves
/// one free to draw into.
const RECORDING_SLOTS: usize = 6;
const RECORDING: Layout = Layout::Nv12 { luma_scale: 1 };
/// How soon to look again for a free surface when all are in use. Nothing
/// tells when a surface's use count drops, and an eighth of a frame's time
/// goes unnoticed.
const STARVED: Duration = Duration::from_millis(2);

/// What to capture and where to offer it.
#[derive(Clone, Debug)]
pub struct CaptureConfig {
    /// The simulator, by the UDID `simctl list` shows.
    pub udid: String,
    /// The device set it is in, as `simctl --set` takes it. `None` is the
    /// user's own.
    pub device_set: Option<PathBuf>,
    /// The Xcode to use, as `xcode-select -p` prints it.
    pub developer_dir: PathBuf,
    /// The name viewers look up. Any program of the user can list the names
    /// in use, and only one process can hold one, so make it unique to the
    /// launch.
    pub service: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    #[error("screen capture is unavailable: {0}")]
    Unavailable(#[from] Missing),
    #[error("no simulator {0} in this device set")]
    NoDevice(String),
    #[error(transparent)]
    Service(#[from] PortError),
    #[error("a recording is already running")]
    Recording,
}

/// What happens to a capture, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    /// Whether there are pictures. Known only while something follows the
    /// screen; until then a booted device is [`ScreenState::Starting`].
    State(ScreenState),
    /// Why the state is [`ScreenState::Unsupported`].
    Unavailable(Missing),
    /// The device turned, folded or unfolded, or shows its first picture.
    Geometry(Geometry),
    Recording(RecordingEvent),
}

/// A device's screen, shared with any number of viewers and recorded on
/// request.
///
/// The device needn't be booted: the capture waits for it, and carries on
/// through shutdowns and boots. The screen is followed only while a viewer is
/// visible, a recording runs or a still is asked for. Dropping the capture
/// ends a recording and disconnects the viewers.
pub struct Capture {
    shared: Arc<Shared>,
}

/// Thread-safe handle for an external producer to push screen state and frames
/// into a [`Capture`] started with [`Capture::start_external`].
///
/// Cheaply cloneable and safe to use after the [`Capture`] is dropped (calls
/// become no-ops).
#[derive(Clone)]
pub struct FrameSink {
    shared: Weak<Shared>,
}

impl FrameSink {
    /// Updates the screen's state (`Off`, `Starting`, `Live`).
    pub fn set_state(&self, state: ScreenState) {
        if let Some(shared) = self.shared.upgrade() {
            shared.run(|engine| engine.set_external_state(state));
        }
    }

    /// Uploads a frame, updates motion detection and geometry, and draws for
    /// any active viewers, recordings, or pending stills.
    ///
    /// Returns `false` if the capture has been dropped, the frame dimensions
    /// or stride are invalid, or GPU upload failed.
    pub fn push_frame(&self, frame: ExternalFrame<'_>) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        shared.run(|engine| engine.push_external_frame(frame))
    }
}

type WantedCallback = Box<dyn Fn(bool) + Send>;

struct WantedNotifier {
    callback: WantedCallback,
    last_delivered: bool,
}

struct Shared {
    engine: Mutex<Engine>,
    signal: Mutex<Signal>,
    signalled: Condvar,
    on_wanted: Option<Mutex<WantedNotifier>>,
}

/// For whoever waits in [`Capture::wait_for_change`], which holds up no work
/// on the engine.
#[derive(Default)]
struct Signal {
    change: u64,
    nudged: bool,
}

/// A recording that takes no more pictures. Dropping it completes its last
/// file, which waits for the encoder.
#[must_use = "dropping it waits for the encoder"]
pub struct Ending(#[expect(dead_code, reason = "held for its drop")] Recorder);

enum Producer {
    Simulator {
        device: Device,
        screens: Vec<Watched>,
        /// The screen in use, an index into `screens`.
        active: usize,
        /// Counts the times `screens` was filled, so a late callback of an
        /// earlier filling isn't taken for one of this.
        watch: u64,
        /// More than one screen was lit when last looked at.
        contested: bool,
    },
    External {
        last_wanted: bool,
        wanted_dirty: bool,
        screen: u32,
        already_upright: bool,
    },
}

struct Engine {
    me: Weak<Shared>,
    queue: DispatchRetained<DispatchQueue>,
    events: Sender<CaptureEvent>,
    gpu: Gpu,
    producer: Producer,
    service: Option<ReceiveSource>,

    source: Option<Source>,
    orientation: Orientation,
    state: ScreenState,
    geometry: Option<Geometry>,

    /// Counts the changes of the screen; a taker is owed a picture while the
    /// change it was last given isn't this one.
    change: u64,
    changed_ns: u64,
    /// The framebuffer's seed as of `change`.
    seed: u32,
    motion: Motion,
    /// Counts the changes of `source` and `orientation`: a picture drawn
    /// across one isn't of the size its takers expect.
    layout: u64,
    drawing: bool,
    retrying: bool,

    viewers: Vec<Viewer>,
    next_viewer: u64,
    recording: Option<Recording>,
    next_recording: u64,
    stills: Vec<StillRequest>,
    next_still: u64,
}

// SAFETY: the objects in it (of Metal, IOSurface and SimulatorKit) may be
// used from any thread, one at a time, which the mutex around it ensures.
unsafe impl Send for Engine {}

struct Watched {
    screen: Screen,
    framebuffer: Option<Framebuffer>,
}

struct Recording {
    id: u64,
    recorder: Recorder,
    pool: Option<Pool>,
    shown: u64,
}

struct StillRequest {
    id: u64,
    reply: Sender<Drawn>,
}

/// Who a picture being drawn is for.
enum Taker {
    Viewer { id: u64, slot: usize },
    Recording(u64),
    Still(u64),
}

/// A picture being drawn.
struct Pass {
    takers: Vec<(Taker, Arc<Canvas>)>,
    change: u64,
    captured_ns: u64,
    layout: u64,
    seed: u32,
    geometry: Geometry,
}

impl Capture {
    /// Starts capturing. Events arrive on `events`, which may be dropped.
    pub fn start(
        config: &CaptureConfig,
        events: Sender<CaptureEvent>,
    ) -> Result<Self, CaptureError> {
        autoreleasepool(|_| {
            let frameworks = Frameworks::load(&config.developer_dir)?;
            let gpu = Gpu::new()?;
            let device = Device::find(
                frameworks,
                &config.developer_dir,
                config.device_set.as_deref(),
                &config.udid,
            )?
            .ok_or_else(|| CaptureError::NoDevice(config.udid.clone()))?;
            let port = ReceiveRight::check_in(&config.service)?;
            // Pictures are awaited by a person's eyes.
            let attributes =
                DispatchQueueAttr::with_qos_class(None, DispatchQoS::UserInteractive, 0);
            let queue = DispatchQueue::new("chasm.device-capture", Some(&attributes));
            let shared = Arc::new_cyclic(|me| Shared {
                engine: Mutex::new(Engine::new(
                    me.clone(),
                    queue,
                    events,
                    gpu,
                    Producer::Simulator {
                        device,
                        screens: Vec::new(),
                        active: 0,
                        watch: 0,
                        contested: false,
                    },
                )),
                signal: Mutex::default(),
                signalled: Condvar::new(),
                on_wanted: None,
            });
            shared.run(|engine| engine.begin(port));
            Ok(Self { shared })
        })
    }

    /// Starts capturing frames pushed by an external producer (such as an
    /// Android emulator) without loading CoreSimulator or SimulatorKit.
    ///
    /// `on_wanted` is called whenever demand for frames transitions between
    /// idle (`false`) and active (`true`: a visible viewer, an active
    /// recording, or a pending still).
    pub fn start_external(
        service: &str,
        events: Sender<CaptureEvent>,
        on_wanted: impl Fn(bool) + Send + 'static,
    ) -> Result<(Self, FrameSink), CaptureError> {
        autoreleasepool(|_| {
            let gpu = Gpu::new()?;
            let port = ReceiveRight::check_in(service)?;
            let attributes =
                DispatchQueueAttr::with_qos_class(None, DispatchQoS::UserInteractive, 0);
            let queue = DispatchQueue::new("chasm.device-capture", Some(&attributes));
            let shared = Arc::new_cyclic(|me| Shared {
                engine: Mutex::new(Engine::new(
                    me.clone(),
                    queue,
                    events,
                    gpu,
                    Producer::External {
                        last_wanted: false,
                        wanted_dirty: false,
                        screen: 0,
                        already_upright: true,
                    },
                )),
                signal: Mutex::default(),
                signalled: Condvar::new(),
                on_wanted: Some(Mutex::new(WantedNotifier {
                    callback: Box::new(on_wanted),
                    last_delivered: false,
                })),
            });
            shared.run(|engine| engine.begin(port));
            let sink = FrameSink {
                shared: Arc::downgrade(&shared),
            };
            Ok((Self { shared }, sink))
        })
    }

    /// Counts the changes of the screen while something follows it.
    pub fn changes(&self) -> u64 {
        self.shared.signal().change
    }

    /// Whether nothing on the screen is on its way to somewhere, such as a
    /// sheet that slides in, during which apps take no touches. What moves all
    /// the time doesn't count. Not known, and `true`, while nothing follows
    /// the screen.
    pub fn is_at_rest(&self) -> bool {
        self.shared.run(|engine| engine.motion.is_at_rest(now_ns()))
    }

    /// Waits until [`changes`](Self::changes) isn't `seen`, a
    /// [`nudge`](Self::nudge) or the `timeout`, and returns the changes. For
    /// one thread at a time.
    pub fn wait_for_change(&self, seen: u64, timeout: Duration) -> u64 {
        let waited =
            self.shared
                .signalled
                .wait_timeout_while(self.shared.signal(), timeout, |signal| {
                    signal.change == seen && !signal.nudged
                });
        let mut signal = waited.unwrap_or_else(PoisonError::into_inner).0;
        signal.nudged = false;
        signal.change
    }

    /// Ends the wait for a change, or the next one if there is none now.
    pub fn nudge(&self) {
        self.shared.signal().nudged = true;
        self.shared.signalled.notify_all();
    }

    /// The screen as it is now, waiting up to `timeout` for a picture of a
    /// device that is still starting. One that is off is an error at once.
    pub fn still(&self, timeout: Duration) -> Result<Still, StillError> {
        let (reply, drawn) = mpsc::channel();
        let id = self
            .shared
            .run(|engine| engine.request_still(reply))
            .map_err(StillError::NoPicture)?;
        if let Ok(drawn) = drawn.recv_timeout(timeout) {
            return drawn.encode();
        }
        Err(StillError::NoPicture(self.shared.run(|engine| {
            engine.stills.retain(|request| request.id != id);
            engine.follow();
            engine.state
        })))
    }

    /// Records from now on, starting with the picture on the screen.
    pub fn start_recording(&self, config: RecordingConfig) -> Result<(), CaptureError> {
        self.shared.run(|engine| {
            if engine
                .recording
                .as_ref()
                .is_some_and(|recording| !recording.recorder.stopped())
            {
                return Err(CaptureError::Recording);
            }
            let events = engine.events.clone();
            let recorder = Recorder::new(config, move |event| {
                let _ = events.send(CaptureEvent::Recording(event));
            });
            engine.next_recording += 1;
            engine.recording = Some(Recording {
                id: engine.next_recording,
                recorder,
                pool: None,
                shown: 0,
            });
            engine.follow();
            Ok(())
        })
    }

    /// Lets a [reviewed](RecordingConfig::reviewed) recording write the
    /// pictures captured up to `until_ns`.
    pub fn clear_recording(&self, until_ns: u64) {
        self.shared.run(|engine| {
            if let Some(recording) = &engine.recording {
                recording.recorder.clear(until_ns);
            }
        });
    }

    /// Ends the recording, if there is one. What the screen shows from here
    /// on isn't in it.
    pub fn stop_recording(&self) -> Option<Ending> {
        let recording = self.shared.run(|engine| {
            let recording = engine.recording.take();
            engine.follow();
            recording
        });
        recording.map(|recording| Ending(recording.recorder))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        drop(self.stop_recording());
        // A callback in progress may hold `shared` a little longer; with
        // these gone it has nothing to do.
        self.shared.run(|engine| {
            engine.viewers.clear();
            engine.stills.clear();
            engine.service = None;
            engine.stop_watching();
            engine.notify_wanted();
        });
    }
}

impl Shared {
    /// Runs `work` on the engine. It may be called on any thread; CoreSimulator,
    /// Metal and Mach call in on its queue.
    fn run<T>(&self, work: impl FnOnce(&mut Engine) -> T) -> T {
        autoreleasepool(|_| {
            let (result, check_wanted) = {
                let mut engine = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
                let before = engine.change;
                let result = work(&mut engine);
                if engine.change != before {
                    self.signal().change = engine.change;
                    self.signalled.notify_all();
                }
                let check_wanted = engine.take_wanted_transition();
                (result, check_wanted)
            };
            if check_wanted {
                self.flush_wanted();
            }
            result
        })
    }

    /// Serializes `on_wanted` delivery against the live `engine.wanted()` state
    /// so concurrent transitions cannot deliver callbacks out of order.
    fn flush_wanted(&self) {
        let Some(on_wanted) = &self.on_wanted else {
            return;
        };
        let mut notifier = on_wanted.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let current = {
                let engine = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
                engine.wanted()
            };
            if current == notifier.last_delivered {
                break;
            }
            notifier.last_delivered = current;
            (notifier.callback)(current);
        }
    }

    fn signal(&self) -> MutexGuard<'_, Signal> {
        self.signal.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A callback that runs `work` on the engine while there is one.
fn on_engine(
    me: &Weak<Shared>,
    work: impl Fn(&mut Engine) + Clone + Send + 'static,
) -> impl Fn() + Clone + Send + 'static {
    let me = me.clone();
    move || {
        if let Some(shared) = me.upgrade() {
            shared.run(&work);
        }
    }
}

impl Engine {
    fn new(
        me: Weak<Shared>,
        queue: DispatchRetained<DispatchQueue>,
        events: Sender<CaptureEvent>,
        gpu: Gpu,
        producer: Producer,
    ) -> Self {
        Self {
            me,
            queue,
            events,
            gpu,
            producer,
            service: None,
            source: None,
            orientation: Orientation::default(),
            state: ScreenState::Off,
            geometry: None,
            change: 0,
            changed_ns: 0,
            seed: 0,
            motion: Motion::default(),
            layout: 0,
            drawing: false,
            retrying: false,
            viewers: Vec::new(),
            next_viewer: 0,
            recording: None,
            next_recording: 0,
            stills: Vec::new(),
            next_still: 0,
        }
    }

    fn begin(&mut self, port: ReceiveRight) {
        let greet = on_engine(&self.me, Self::greet);
        self.service = Some(ReceiveSource::new(port, &self.queue, greet));
        if let Producer::Simulator { device, .. } = &mut self.producer {
            device.watch(&self.queue, on_engine(&self.me, Self::follow));
            if device.state() == DeviceState::Booted {
                self.state = ScreenState::Starting;
            }
        }
        self.send(CaptureEvent::State(self.state));
        self.follow();
    }

    fn take_wanted_transition(&mut self) -> bool {
        match &mut self.producer {
            Producer::External { wanted_dirty, .. } => std::mem::take(wanted_dirty),
            Producer::Simulator { .. } => false,
        }
    }

    fn notify_wanted(&mut self) -> bool {
        let wanted = self.wanted();
        if let Producer::External {
            last_wanted,
            wanted_dirty,
            ..
        } = &mut self.producer
            && *last_wanted != wanted
        {
            *last_wanted = wanted;
            *wanted_dirty = true;
        }
        wanted
    }

    fn send(&self, event: CaptureEvent) {
        // The owner may not be listening.
        let _ = self.events.send(event);
    }

    // The device and its screens.

    fn wanted(&self) -> bool {
        self.viewers.iter().any(|viewer| viewer.visible)
            || !self.stills.is_empty()
            || self
                .recording
                .as_ref()
                .is_some_and(|recording| !recording.recorder.stopped())
    }

    /// Watches the screens if the device is on and someone wants pictures,
    /// and only then. Called again whenever either may have changed.
    fn follow(&mut self) {
        match &self.producer {
            Producer::Simulator {
                device, screens, ..
            } => {
                let device_off = device.state() == DeviceState::Off;
                let has_screens = !screens.is_empty();
                if device_off {
                    self.stop_watching();
                    self.geometry = None;
                    self.set_state(ScreenState::Off);
                    return;
                }
                if self.state == ScreenState::Off {
                    self.set_state(ScreenState::Starting);
                }
                if !self.wanted() {
                    self.stop_watching();
                } else if !has_screens {
                    self.start_watching();
                } else {
                    self.draw();
                }
            }
            Producer::External { .. } => {
                let wanted = self.notify_wanted();
                if !wanted {
                    self.stop_watching();
                } else if self.source.is_some() {
                    self.draw();
                }
            }
        }
    }

    fn start_watching(&mut self) {
        let Producer::Simulator {
            device,
            screens,
            active,
            watch,
            ..
        } = &mut self.producer
        else {
            return;
        };
        match device.screens() {
            // There are none for a moment in a device's first boot, whose
            // progress `Device::watch` reports.
            Ok(found) if found.is_empty() => return,
            Ok(found) => {
                let watched = found.into_iter().map(|screen| Watched {
                    screen,
                    framebuffer: None,
                });
                *screens = watched.collect();
            }
            Err(missing) => return self.unsupported(missing),
        }
        *watch += 1;
        *active = 0;
        let current_watch = *watch;
        let count = screens.len();
        for (index, screen) in screens.iter_mut().enumerate() {
            let (me, watch) = (self.me.clone(), current_watch);
            let watched = screen.screen.watch(&self.queue, move |event| {
                if let Some(shared) = me.upgrade() {
                    shared.run(|engine| engine.screen_event(watch, index, event));
                }
            });
            if let Err(missing) = watched {
                return self.unsupported(missing);
            }
        }
        for index in 0..count {
            self.read_framebuffer(index);
        }
        self.choose_screen();
        self.read_orientation();
        self.use_active();
    }

    fn stop_watching(&mut self) {
        if let Producer::Simulator { screens, .. } = &mut self.producer {
            screens.clear();
        }
        self.source = None;
        self.motion = Motion::default();
        self.layout += 1;
        for viewer in &mut self.viewers {
            viewer.drop_pool();
        }
        if let Some(recording) = &mut self.recording {
            recording.pool = None;
        }
    }

    fn screen_event(&mut self, watch: u64, index: usize, event: ScreenEvent) {
        let Producer::Simulator {
            screens,
            active,
            watch: current_watch,
            contested,
            ..
        } = &self.producer
        else {
            return;
        };
        if watch != *current_watch || screens.is_empty() {
            return;
        }
        let is_active = index == *active;
        let is_contested = *contested;
        match event {
            ScreenEvent::Drew => {
                if (!is_active || is_contested) && self.choose_screen() {
                    self.use_active();
                } else if is_active {
                    self.drew();
                }
            }
            ScreenEvent::SurfaceChanged => {
                self.read_framebuffer(index);
                if self.choose_screen() || is_active {
                    self.use_active();
                }
            }
            ScreenEvent::PropertiesChanged if is_active => {
                if self.read_orientation() {
                    self.layout += 1;
                    self.note_change();
                    self.announce_geometry();
                    self.draw();
                }
            }
            ScreenEvent::PropertiesChanged => {}
        }
    }

    fn read_framebuffer(&mut self, index: usize) {
        let Producer::Simulator { screens, .. } = &mut self.producer else {
            return;
        };
        match screens[index].screen.surface() {
            Ok(framebuffer) => screens[index].framebuffer = framebuffer,
            Err(missing) => self.unsupported(missing),
        }
    }

    /// Looks at which screen is lit. True if another one is in use now.
    fn choose_screen(&mut self) -> bool {
        let Producer::Simulator {
            screens,
            active,
            contested,
            ..
        } = &mut self.producer
        else {
            return false;
        };
        if screens.len() < 2 {
            return false;
        }
        let lit: Vec<bool> = screens
            .iter()
            .map(|watched| {
                watched
                    .framebuffer
                    .as_ref()
                    .is_some_and(Framebuffer::is_lit)
            })
            .collect();
        *contested = lit.iter().filter(|lit| **lit).count() > 1;
        let chosen = lit::choose(*active, lit);
        if chosen == *active {
            return false;
        }
        *active = chosen;
        self.read_orientation();
        true
    }

    /// True if it changed.
    fn read_orientation(&mut self) -> bool {
        let Producer::Simulator {
            screens, active, ..
        } = &self.producer
        else {
            return false;
        };
        let Some(watched) = screens.get(*active) else {
            return false;
        };
        let orientation = watched.screen.orientation();
        std::mem::replace(&mut self.orientation, orientation) != orientation
    }

    /// Captures the active screen's framebuffer from here on.
    fn use_active(&mut self) {
        let framebuffer = match &self.producer {
            Producer::Simulator {
                screens, active, ..
            } => screens
                .get(*active)
                .and_then(|watched| watched.framebuffer.clone()),
            Producer::External { .. } => return,
        };
        self.layout += 1;
        self.source = framebuffer.and_then(|framebuffer| self.gpu.source(framebuffer));
        if self.source.is_none() {
            if self.state == ScreenState::Live {
                self.set_state(ScreenState::Starting);
            }
            return;
        }
        self.set_state(ScreenState::Live);
        self.note_change();
        self.announce_geometry();
        self.draw();
    }

    fn set_external_state(&mut self, state: ScreenState) {
        if state == ScreenState::Off {
            self.stop_watching();
            self.geometry = None;
        }
        self.set_state(state);
    }

    fn push_external_frame(&mut self, frame: ExternalFrame<'_>) -> bool {
        if !frame.is_valid() {
            return false;
        }
        let prev_layout_key = match &self.producer {
            Producer::External {
                screen,
                already_upright,
                ..
            } => (*screen, *already_upright, self.orientation),
            Producer::Simulator { .. } => return false,
        };
        let geometry = frame.geometry();
        let geometry_changed = self.current_geometry() != Some(geometry);
        let prev_size = self.source.as_ref().map(Source::size);
        let size = (frame.width, frame.height);
        let existing = self.source.take();
        let Some(source) =
            self.gpu
                .upload(existing, frame.pixels, size, frame.stride, frame.format)
        else {
            self.layout += 1;
            return false;
        };
        self.source = Some(source);
        self.orientation = frame.orientation;
        if let Producer::External {
            screen,
            already_upright,
            ..
        } = &mut self.producer
        {
            *screen = frame.screen;
            *already_upright = frame.already_upright;
        }
        if prev_size != Some(size)
            || prev_layout_key != (frame.screen, frame.already_upright, frame.orientation)
            || geometry_changed
        {
            self.layout += 1;
        }
        self.set_state(ScreenState::Live);
        self.change += 1;
        self.changed_ns = frame.captured_ns.unwrap_or_else(now_ns);
        if let Some(source) = &self.source {
            self.seed = source.seed();
        }
        let colors = frame.sample_motion(motion::COLUMNS, motion::ROWS);
        self.motion.see(&colors, self.changed_ns);
        self.announce_geometry();
        self.draw();
        true
    }

    fn unsupported(&mut self, missing: Missing) {
        self.stop_watching();
        self.set_state(ScreenState::Unsupported);
        self.send(CaptureEvent::Unavailable(missing));
    }

    fn set_state(&mut self, state: ScreenState) {
        if std::mem::replace(&mut self.state, state) == state {
            return;
        }
        self.send(CaptureEvent::State(state));
        self.viewers
            .retain(|viewer| viewer.send_state(state).is_ok());
    }

    fn announce_geometry(&mut self) {
        if let Some(geometry) = self.current_geometry()
            && self.geometry.replace(geometry) != Some(geometry)
        {
            self.send(CaptureEvent::Geometry(geometry));
        }
    }

    fn current_geometry(&self) -> Option<Geometry> {
        let (width, height) = self.source.as_ref()?.size();
        match &self.producer {
            Producer::Simulator {
                screens, active, ..
            } => {
                let (width, height) = self.orientation.upright(width, height);
                Some(Geometry {
                    screen: screens.get(*active)?.screen.id(),
                    width,
                    height,
                    orientation: self.orientation,
                })
            }
            Producer::External {
                screen,
                already_upright,
                ..
            } => {
                let (width, height) = if *already_upright {
                    (width, height)
                } else {
                    self.orientation.upright(width, height)
                };
                Some(Geometry {
                    screen: *screen,
                    width,
                    height,
                    orientation: self.orientation,
                })
            }
        }
    }

    fn draw_orientation(&self) -> Orientation {
        match &self.producer {
            Producer::External {
                already_upright: true,
                ..
            } => Orientation::Portrait,
            _ => self.orientation,
        }
    }

    // Pictures.

    fn drew(&mut self) {
        let Some(source) = &self.source else { return };
        if source.seed() == self.seed {
            return;
        }
        self.note_change();
        self.draw();
    }

    fn note_change(&mut self) {
        self.change += 1;
        self.changed_ns = now_ns();
        if let Some(Source::Surface { framebuffer, .. }) = &self.source {
            self.seed = framebuffer.seed();
            let colors = framebuffer.sample(motion::COLUMNS, motion::ROWS);
            self.motion.see(&colors, self.changed_ns);
        }
    }

    /// Draws the screen for every taker that is owed a picture and ready for
    /// one. Called again whenever either may have become true.
    fn draw(&mut self) {
        if self.drawing {
            return;
        }
        let (Some(geometry), Some(source)) = (self.current_geometry(), &self.source) else {
            return;
        };
        let size: Size = (geometry.width, geometry.height);
        let change = self.change;
        let mut takers = Vec::new();
        let mut starved = false;
        for viewer in &mut self.viewers {
            if !viewer.is_ready() || viewer.shown == change {
                continue;
            }
            match viewer.canvas(&self.gpu, size) {
                Some((slot, canvas)) => {
                    let id = viewer.id;
                    takers.push((Taker::Viewer { id, slot }, canvas));
                }
                None => starved = true,
            }
        }
        if let Some(recording) = &mut self.recording
            && recording.shown != change
            && !recording.recorder.stopped()
        {
            if recording.pool.as_ref().is_none_or(|p| p.size() != size) {
                recording.pool = Pool::new(&self.gpu, RECORDING, size, RECORDING_SLOTS);
            }
            match recording.pool.as_ref().and_then(Pool::free) {
                Some((_, canvas)) => takers.push((Taker::Recording(recording.id), canvas)),
                None => starved = true,
            }
        }
        for request in &self.stills {
            if let Some(canvas) = self.gpu.canvas(Layout::Bgra, size) {
                takers.push((Taker::Still(request.id), Arc::new(canvas)));
            }
        }
        if takers.is_empty() {
            if starved {
                self.draw_soon();
            }
            return;
        }
        let draw_orientation = self.draw_orientation();
        let pass = Pass {
            takers,
            change,
            captured_ns: self.changed_ns,
            layout: self.layout,
            // Read before drawing, so a change from here on shows.
            seed: source.seed(),
            geometry,
        };
        let pass = Arc::new(Mutex::new(Some(pass)));
        let (me, queue) = (self.me.clone(), self.queue.clone());
        let drawn = {
            let pass = pass.clone();
            move |completed: bool| {
                let taken = pass.lock().unwrap_or_else(PoisonError::into_inner).take();
                let (me, Some(pass)) = (me.clone(), taken) else {
                    return;
                };
                queue.exec_async(move || {
                    if let Some(shared) = me.upgrade() {
                        shared.run(|engine| engine.finish(pass, completed));
                    }
                });
            }
        };
        let guard = pass.lock().unwrap_or_else(PoisonError::into_inner);
        let canvases = guard
            .iter()
            .flat_map(|pass| pass.takers.iter().map(|(_, canvas)| &**canvas));
        self.drawing = self.gpu.draw(source, draw_orientation, canvases, drawn);
        // A starved taker's turn comes when this pass is finished.
    }

    fn draw_soon(&mut self) {
        if std::mem::replace(&mut self.retrying, true) {
            return;
        }
        let again = on_engine(&self.me, |engine| {
            engine.retrying = false;
            engine.draw();
        });
        let when = DispatchTime::try_from(STARVED).unwrap_or(DispatchTime::NOW);
        // Only a time too far ahead to represent is refused.
        let _ = self.queue.after(when, again);
    }

    fn finish(&mut self, pass: Pass, completed: bool) {
        self.drawing = false;
        let current = self.source.as_ref().filter(|_| pass.layout == self.layout);
        match (current, completed) {
            // Turned, folded or shut down meanwhile.
            (None, _) => {}
            (Some(_), false) => {
                // Not again until the screen changes, or it might fail for
                // ever.
                self.settle(&pass);
            }
            // The screen was redrawn while it was read, so the picture may
            // mix two of its frames.
            (Some(source), true) if source.torn(pass.seed) => {
                if self.change == pass.change {
                    self.note_change();
                }
            }
            (Some(_), true) => {
                self.settle(&pass);
                self.hand_out(pass);
            }
        }
        self.draw();
    }

    /// Notes that the pass's takers are owed nothing for its change.
    fn settle(&mut self, pass: &Pass) {
        for (taker, _) in &pass.takers {
            match taker {
                Taker::Viewer { id, .. } => {
                    if let Some(viewer) = self.viewers.iter_mut().find(|v| v.id == *id) {
                        viewer.shown = pass.change;
                    }
                }
                Taker::Recording(id) => {
                    if let Some(recording) = self.recording.as_mut().filter(|r| r.id == *id) {
                        recording.shown = pass.change;
                    }
                }
                Taker::Still(_) => {}
            }
        }
    }

    fn hand_out(&mut self, pass: Pass) {
        let (mut left, mut still) = (false, false);
        for (taker, canvas) in pass.takers {
            match taker {
                Taker::Viewer { id, slot } => {
                    let found = self.viewers.iter_mut().position(|v| v.id == id);
                    if let Some(index) = found
                        && let viewer = &mut self.viewers[index]
                        && viewer.visible
                        && viewer
                            .send_frame(slot, &pass.geometry, pass.captured_ns)
                            .is_err()
                    {
                        // Gone, or no longer reading; it connects again if it
                        // wakes up.
                        self.viewers.remove(index);
                        left = true;
                    }
                }
                Taker::Recording(id) => {
                    if let Some(recording) = self.recording.as_ref().filter(|r| r.id == id)
                        && let Some(picture) = canvas.pixel_buffer()
                    {
                        recording
                            .recorder
                            .add(picture, pass.geometry, pass.captured_ns);
                    }
                }
                Taker::Still(id) => {
                    if let Some(index) = self.stills.iter().position(|s| s.id == id) {
                        let drawn = Drawn {
                            canvas,
                            geometry: pass.geometry,
                            captured_ns: pass.captured_ns,
                        };
                        // The caller may have given up.
                        let _ = self.stills.remove(index).reply.send(drawn);
                        still = true;
                    }
                }
            }
        }
        if left || still {
            self.follow();
        }
    }

    fn request_still(&mut self, reply: Sender<Drawn>) -> Result<u64, ScreenState> {
        if !matches!(self.state, ScreenState::Live | ScreenState::Starting) {
            return Err(self.state);
        }
        self.next_still += 1;
        self.stills.push(StillRequest {
            id: self.next_still,
            reply,
        });
        self.follow();
        Ok(self.next_still)
    }

    // Viewers.

    /// Reads what was sent to the service.
    fn greet(&mut self) {
        while let Some(service) = &self.service
            && let Some(message) = crate::mach::receive(service.port())
        {
            self.hello(message);
        }
    }

    fn hello(&mut self, mut message: Received) {
        if message.id != wire::Hello::ID || message.ports.len() != 1 {
            return;
        }
        let Some(to) = message.ports.pop() else {
            return;
        };
        let Some(hello) = wire::Hello::decode(&message.payload) else {
            return;
        };
        if peer::check(&message.sender).is_err() {
            return refuse(&to, wire::REFUSED_PEER);
        }
        if hello.protocol != wire::PROTOCOL {
            return refuse(&to, wire::REFUSED_PROTOCOL);
        }
        if self.viewers.len() >= MAX_VIEWERS {
            return refuse(&to, wire::REFUSED_FULL);
        }
        self.next_viewer += 1;
        let id = self.next_viewer;
        let spoke = on_engine(&self.me, move |engine| engine.viewer_spoke(id));
        let gone = on_engine(&self.me, move |engine| {
            engine.viewers.retain(|viewer| viewer.id != id);
            engine.follow();
        });
        let welcomed = Viewer::welcome(id, &hello, to, &self.queue, spoke, gone);
        // One that is gone already needs nothing.
        if let Ok(viewer) = welcomed
            && viewer.send_state(self.state).is_ok()
        {
            self.viewers.push(viewer);
            self.follow();
        }
    }

    fn viewer_spoke(&mut self, id: u64) {
        let Some(viewer) = self.viewers.iter_mut().find(|v| v.id == id) else {
            return;
        };
        let visible = viewer.visible;
        let acknowledged = viewer.read();
        if viewer.visible != visible {
            if !viewer.visible {
                viewer.drop_pool();
            }
            self.follow();
        } else if acknowledged {
            self.draw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::FrameClient;
    use crate::external::PixelFormat;
    use crate::record::RecordingEvent;

    fn solid_rgba(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
        let mut buf = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            buf.extend_from_slice(&pixel);
        }
        buf
    }

    fn decode_png_rgb(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().expect("valid PNG header");
        let mut buf = vec![0u8; reader.output_buffer_size().expect("PNG buffer size")];
        let info = reader.next_frame(&mut buf).expect("PNG frame");
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn external_capture_rgba_still_client_recording_and_wanted() {
        let service = format!("chasm.test.external.{}.{}", std::process::id(), now_ns());
        let (events_tx, events_rx) = mpsc::channel();
        let (wanted_tx, wanted_rx) = mpsc::channel();
        let (capture, sink) = Capture::start_external(&service, events_tx, move |wanted| {
            let _ = wanted_tx.send(wanted);
        })
        .expect("start_external should succeed without CoreSimulator");

        // No spurious on_wanted on startup.
        assert!(wanted_rx.try_recv().is_err());

        // Invalid frames are rejected cleanly.
        assert!(!sink.push_frame(ExternalFrame {
            screen: 0,
            width: 0,
            height: 32,
            stride: 0,
            format: PixelFormat::Rgba8,
            orientation: Orientation::Portrait,
            already_upright: true,
            pixels: &[],
            captured_ns: None,
        }));
        assert_eq!(capture.changes(), 0);

        // Push a solid red upright landscape RGBA frame.
        let red = solid_rgba(64, 32, [255, 0, 0, 255]);
        assert!(sink.push_frame(ExternalFrame {
            screen: 0,
            width: 64,
            height: 32,
            stride: 64 * 4,
            format: PixelFormat::Rgba8,
            orientation: Orientation::LandscapeRight,
            already_upright: true,
            pixels: &red,
            captured_ns: Some(now_ns()),
        }));
        assert_eq!(capture.changes(), 1);

        // Verify State(Live) and logical Geometry event.
        let mut saw_live = false;
        let mut saw_geometry = None;
        while let Ok(event) = events_rx.try_recv() {
            match event {
                CaptureEvent::State(ScreenState::Live) => saw_live = true,
                CaptureEvent::Geometry(g) => saw_geometry = Some(g),
                _ => {}
            }
        }
        assert!(saw_live);
        assert_eq!(
            saw_geometry,
            Some(Geometry {
                screen: 0,
                width: 64,
                height: 32,
                orientation: Orientation::LandscapeRight,
            })
        );

        // Take a still: triggers on_wanted(true) -> on_wanted(false) and preserves RGBA red channel.
        let still = capture
            .still(Duration::from_secs(5))
            .expect("still from pushed external frame");
        assert_eq!(
            still.geometry,
            Geometry {
                screen: 0,
                width: 64,
                height: 32,
                orientation: Orientation::LandscapeRight,
            }
        );
        let (pw, ph, rgb) = decode_png_rgb(&still.png);
        assert_eq!((pw, ph), (64, 32));
        assert_eq!(
            &rgb[0..3],
            &[255, 0, 0],
            "RGBA red must not be swapped to blue"
        );
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(2)), Ok(true));
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(2)), Ok(false));

        // Connect a visible FrameClient over Mach and verify green RGBA frame round-trips via NV12.
        let (frame_tx, frame_rx) = mpsc::channel();
        let client = FrameClient::connect(&service, true, move |pictures| {
            if let Some(frame) = pictures.take() {
                let _ = frame_tx.send(frame);
            }
        });
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(5)), Ok(true));

        let green = solid_rgba(64, 32, [0, 255, 0, 255]);
        assert!(sink.push_frame(ExternalFrame {
            screen: 0,
            width: 64,
            height: 32,
            stride: 64 * 4,
            format: PixelFormat::Rgba8,
            orientation: Orientation::LandscapeRight,
            already_upright: true,
            pixels: &green,
            captured_ns: Some(now_ns()),
        }));
        let frame = frame_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("FrameClient receives NV12 frame");
        assert_eq!((frame.width, frame.height), (64, 32));
        assert_eq!(frame.orientation, Orientation::LandscapeRight);
        let sample = frame.rgb([0, 0, 4, 4]).expect("sample NV12 RGB");
        assert!(
            sample[1] > 230 && sample[0] < 25 && sample[2] < 25,
            "expected green pixel, got {:?}",
            &sample[0..3]
        );

        // Hiding the viewer releases the client's IOSurface pool and drops demand.
        assert!(client.has_pool());
        client.set_visible(false);
        assert!(!client.has_pool());
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(5)), Ok(false));

        // Re-showing receives a fresh Pool generation and delivers new frames.
        client.set_visible(true);
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(5)), Ok(true));
        let yellow = solid_rgba(64, 32, [255, 255, 0, 255]);
        assert!(sink.push_frame(ExternalFrame {
            screen: 0,
            width: 64,
            height: 32,
            stride: 64 * 4,
            format: PixelFormat::Rgba8,
            orientation: Orientation::LandscapeRight,
            already_upright: true,
            pixels: &yellow,
            captured_ns: Some(now_ns()),
        }));
        let reshow = frame_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("FrameClient receives frame after re-show");
        assert!(client.has_pool());
        let sample = reshow.rgb([0, 0, 4, 4]).expect("sample reshow NV12 RGB");
        assert!(
            sample[0] > 230 && sample[1] > 230 && sample[2] < 25,
            "expected yellow pixel after re-show, got {:?}",
            &sample[0..3]
        );
        client.set_visible(false);
        assert!(!client.has_pool());
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(5)), Ok(false));
        drop(client);

        // Start a VideoToolbox HEVC recording, push two frames, stop, and verify file written.
        let dir = tempfile::tempdir().expect("tempdir");
        capture
            .start_recording(RecordingConfig::new(dir.path().to_path_buf()))
            .expect("start_recording");
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(2)), Ok(true));

        let blue = solid_rgba(64, 32, [0, 0, 255, 255]);
        assert!(sink.push_frame(ExternalFrame {
            screen: 0,
            width: 64,
            height: 32,
            stride: 64 * 4,
            format: PixelFormat::Rgba8,
            orientation: Orientation::LandscapeRight,
            already_upright: true,
            pixels: &blue,
            captured_ns: Some(now_ns()),
        }));
        std::thread::sleep(Duration::from_millis(50));
        assert!(sink.push_frame(ExternalFrame {
            screen: 0,
            width: 64,
            height: 32,
            stride: 64 * 4,
            format: PixelFormat::Rgba8,
            orientation: Orientation::LandscapeRight,
            already_upright: true,
            pixels: &red,
            captured_ns: Some(now_ns()),
        }));
        std::thread::sleep(Duration::from_millis(100));
        drop(capture.stop_recording());
        assert_eq!(wanted_rx.recv_timeout(Duration::from_secs(2)), Ok(false));

        let mut recorded_path = None;
        while let Ok(event) = events_rx.try_recv() {
            if let CaptureEvent::Recording(RecordingEvent::FileStarted { path, .. }) = event {
                recorded_path = Some(path);
            }
        }
        let recorded_path = recorded_path.expect("recording should emit FileStarted");
        let meta = std::fs::metadata(&recorded_path).expect("recorded MP4 exists");
        assert!(meta.len() > 0, "recorded MP4 should be non-empty");

        // Dropping Capture makes FrameSink a safe no-op.
        drop(capture);
        sink.set_state(ScreenState::Off);
        assert!(!sink.push_frame(ExternalFrame {
            screen: 0,
            width: 64,
            height: 32,
            stride: 64 * 4,
            format: PixelFormat::Rgba8,
            orientation: Orientation::Portrait,
            already_upright: true,
            pixels: &red,
            captured_ns: None,
        }));
    }

    #[test]
    fn external_on_wanted_delivery_is_serialized_under_concurrent_transitions() {
        let service = format!("chasm.test.wanted_race.{}.{}", std::process::id(), now_ns());
        let (events_tx, _events_rx) = mpsc::channel();
        let delivered = Arc::new(Mutex::new(Vec::<bool>::new()));
        let delivered_cb = delivered.clone();
        let (capture, _sink) = Capture::start_external(&service, events_tx, move |wanted| {
            // Yield inside the callback to widen the window where a concurrent
            // transition could race if delivery were not serialized.
            std::thread::yield_now();
            delivered_cb.lock().unwrap().push(wanted);
        })
        .expect("start_external should succeed");
        let capture = Arc::new(capture);
        let dir = tempfile::tempdir().expect("tempdir");

        // Rapidly toggle demand from multiple threads using still requests and
        // recordings, then end with an active recording so wanted MUST be true.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let cap = capture.clone();
            let path = dir.path().to_path_buf();
            handles.push(std::thread::spawn(move || {
                for _ in 0..10 {
                    let _ = cap.start_recording(RecordingConfig::new(path.clone()));
                    drop(cap.stop_recording());
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // After all threads stop recording, final delivered state must be false
        // (or never transitioned if all collapsed), never stuck true.
        {
            let log = delivered.lock().unwrap();
            if let Some(&last) = log.last() {
                assert!(!last, "wanted must end false when idle, got {log:?}");
            }
            // No duplicate consecutive values should ever be delivered.
            for pair in log.windows(2) {
                assert_ne!(
                    pair[0], pair[1],
                    "on_wanted delivered duplicate consecutive value: {log:?}"
                );
            }
        }

        // Starting a recording now must leave the last delivered value true.
        capture
            .start_recording(RecordingConfig::new(dir.path().to_path_buf()))
            .expect("start_recording");
        assert_eq!(delivered.lock().unwrap().last().copied(), Some(true));

        drop(capture.stop_recording());
        assert_eq!(delivered.lock().unwrap().last().copied(), Some(false));
    }
}
