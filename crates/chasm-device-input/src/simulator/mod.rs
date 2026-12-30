//! A booted iOS simulator, driven in the background.
//!
//! [`Simulator`] needs no window, focus or macOS permission. It holds up to
//! four connections into the device (input, turning, screen state and the
//! guest helper), each made when first used and made again after the device
//! rebooted or the other side ended.
//!
//! All methods block, take `&self` and may be called from several threads, so
//! a user's touches go through while an agent's action reads the tree.
//!
//! Input never waits for the device to come up: touches, keys, buttons and
//! turning fail with [`SimulatorError::NotConnected`] until
//! [`Simulator::connect`] has connected, which takes from a quarter of a
//! second to half a minute, and has to be called again after a reboot.

mod core_device;
mod core_simulator;
mod error;
mod helper;
mod hid;
mod purple;
mod screens;
mod touch;
mod xpc;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub use core_simulator::{Power, developer_dir};
pub use error::{Result, SimulatorError};
pub use helper::Entry;
pub use touch::TouchStream;

use core_simulator::SimDevice;
use helper::Helper;
use hid::Hid;
use screens::Screens;
use touch::Fingers;

use crate::capability::{Availability, Capabilities, Capability};
use crate::geometry::{Fold, Screen, Size};
use crate::input::Orientation;
use crate::keys::{Button, Key};
use crate::tree::{Focus, Scope, UiTree};
use crate::typing::KeyLayout;

/// Where a device is and where to keep the helper's file.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// A device set as for `simctl --set`; `None` is the user's own.
    pub device_set: Option<PathBuf>,
    /// A directory for the helper's executable, private to the user. `None`
    /// is one in the user's temporary directory.
    pub helper_dir: Option<PathBuf>,
}

/// One simulator device. See the [module](self) for how it behaves.
#[derive(Debug)]
pub struct Simulator {
    link: Arc<Link>,
    helper: Mutex<Helper>,
    /// Since when a menu has been folding back in each tree that was read.
    closing_since: Mutex<Option<Instant>>,
}

/// What input needs of the device, shared with the touch streams.
#[derive(Debug)]
struct Link {
    device: SimDevice,
    input: Mutex<Input>,
    /// Held while connecting, which must not hold up `input`.
    connecting: Mutex<()>,
    screens: Mutex<Option<Arc<Screens>>>,
}

/// The input connection and what is held down through it.
#[derive(Debug, Default)]
struct Input {
    hid: Option<Hid>,
    /// `None` until it is known, which a device that has just started may not
    /// tell yet.
    turning: Option<Turning>,
    fingers: Fingers,
    keys: Vec<Key>,
    buttons: Vec<Button>,
}

/// How the device is turned.
#[derive(Debug, PartialEq)]
enum Turning<Motion = Hid> {
    /// Through the motion state its runtime keeps.
    Motion(Motion),
    /// With the older message to its shell.
    Purple,
}

impl Turning {
    fn find(device: &SimDevice) -> Result<Self> {
        Self::choose(
            core_device::has_motion_state(device),
            || Hid::vendor(device),
            || purple::probe(device),
        )
    }

    fn is_valid(&self) -> bool {
        match self {
            Turning::Motion(hid) => hid.is_valid(),
            Turning::Purple => true,
        }
    }
}

impl<Motion> Turning<Motion> {
    /// A device that didn't say whether it keeps a motion state isn't one that
    /// keeps none: the older message would be sent, and change nothing.
    fn choose(
        has_motion: Result<bool>,
        motion: impl FnOnce() -> Result<Motion>,
        purple: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        match has_motion? {
            true => motion().map(Turning::Motion),
            false => purple().map(|()| Turning::Purple),
        }
    }
}

/// How long reading the state of the screen may take.
const SCREEN_LIMIT: Duration = Duration::from_secs(5);
/// How long a menu may take to fold back.
const CLOSING: Duration = Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Everything kept here is valid after a panic part of the way through.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Input {
    fn hid(&self, device: &SimDevice) -> Result<&Hid> {
        device.require_booted()?;
        let hid = self.hid.as_ref().filter(|hid| hid.is_valid());
        hid.ok_or(SimulatorError::NotConnected)
    }
}

impl Link {
    fn screen(&self, limit: Duration) -> Result<Screen> {
        self.device.require_booted()?;
        let started = Instant::now();
        // Not held during the request, so that a slow one delays no other.
        let open = lock(&self.screens).clone();
        // A connection that outlived its service answers one request with an
        // error, so a failure is tried once more on a new one.
        if let Some(open) = open.filter(|s| s.is_valid()) {
            match open.current(&self.device, limit) {
                Err(_) if started.elapsed() < limit => {}
                other => return other,
            }
        }
        let fresh = Arc::new(Screens::connect(&self.device)?);
        *lock(&self.screens) = Some(Arc::clone(&fresh));
        fresh.current(&self.device, limit)
    }

    /// Connects what touches, keys and buttons go through.
    fn connect(&self) -> Result<()> {
        let is_connected = || lock(&self.input).hid(&self.device).is_ok();
        if is_connected() {
            return Ok(());
        }
        let _one = lock(&self.connecting);
        if is_connected() {
            return Ok(());
        }
        let hid = Hid::digitizer(&self.device)?;
        let mut input = lock(&self.input);
        // What was held went with the connection.
        *input = Input {
            fingers: std::mem::take(&mut input.fingers).forgotten(),
            hid: Some(hid),
            ..Input::default()
        };
        Ok(())
    }

    /// Finds out how the device is turned, unless that is known.
    fn connect_turning(&self) -> Result<()> {
        self.connect()?;
        let _one = lock(&self.connecting);
        if lock(&self.input)
            .turning
            .as_ref()
            .is_some_and(Turning::is_valid)
        {
            return Ok(());
        }
        let turning = Turning::find(&self.device)?;
        lock(&self.input).turning = Some(turning);
        Ok(())
    }
}

impl Simulator {
    /// Finds the device. It need not be booted yet.
    pub fn open(udid: &str, options: Options) -> Result<Self> {
        let helper_dir = options
            .helper_dir
            .unwrap_or_else(|| std::env::temp_dir().join("chasm-device-input"));
        Ok(Self {
            link: Arc::new(Link {
                device: SimDevice::find(udid, options.device_set.as_deref())?,
                input: Mutex::default(),
                connecting: Mutex::default(),
                screens: Mutex::default(),
            }),
            helper: Mutex::new(Helper::new(helper_dir)),
            closing_since: Mutex::default(),
        })
    }

    pub fn udid(&self) -> &str {
        self.link.device.udid()
    }

    pub fn power(&self) -> Power {
        self.link.device.power()
    }

    /// The names of its model and its system, such as `iPhone 17` and
    /// `iOS 27.3`.
    pub fn names(&self) -> (String, String) {
        self.link.device.names()
    }

    /// The bundle identifier of the app a process of the device runs.
    pub fn app(&self, process: i32) -> Option<String> {
        core_simulator::app(process)
    }

    /// Connects to the device's input service, unless it is connected.
    pub fn connect(&self) -> Result<()> {
        self.link.connect()?;
        // Touches work without it, and the next call tries again.
        let _ = self.link.connect_turning();
        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        lock(&self.link.input).hid(&self.link.device).is_ok()
    }

    /// The screen in use, with its current rotation.
    pub fn screen(&self) -> Result<Screen> {
        self.link.screen(SCREEN_LIMIT)
    }

    /// The panel's size and scale from the device's type, known without
    /// booting it. A device with two screens has its main one here.
    pub fn main_panel(&self) -> Result<(Size, f64)> {
        self.link.device.main_screen()
    }

    /// Reads the UI tree of what is in front.
    pub fn tree(&self, scope: Scope) -> Result<UiTree> {
        let screen = self.screen()?;
        let mut tree = lock(&self.helper).tree(&self.link.device, screen)?;
        let mut since = lock(&self.closing_since);
        *since = since.filter(|_| tree.closing);
        // What an app always shows holds nothing up.
        tree.closing = tree.closing && since.get_or_insert_with(Instant::now).elapsed() < CLOSING;
        drop(since);
        Ok(tree.scoped(scope))
    }

    /// What takes the keys that are pressed. It costs a fraction of reading
    /// the tree, whatever the app shows.
    pub fn focus(&self) -> Result<Focus> {
        lock(&self.helper).focus(&self.link.device)
    }

    pub fn key_layout(&self) -> Result<KeyLayout> {
        lock(&self.helper).key_layout(&self.link.device)
    }

    /// How many times something was put on the device's clipboard. Only the
    /// difference between two counts says anything.
    pub fn copies(&self) -> Result<u64> {
        lock(&self.helper).copies(&self.link.device)
    }

    /// A stream of touches to be sent as they happen, such as a drag in the
    /// pane.
    pub fn touches(&self) -> TouchStream {
        TouchStream::new(Arc::clone(&self.link))
    }

    pub fn key(&self, key: Key, down: bool) -> Result<()> {
        let mut input = lock(&self.link.input);
        input.hid(&self.link.device)?.key(key, down);
        hold(&mut input.keys, key, down);
        Ok(())
    }

    pub fn button(&self, button: Button, down: bool) -> Result<()> {
        let Some(usage) = button.usage() else {
            return Err(SimulatorError::Unavailable(format!(
                "simulators have no {button:?} button"
            )));
        };
        let mut input = lock(&self.link.input);
        input.hid(&self.link.device)?.button(usage, down);
        hold(&mut input.buttons, button, down);
        Ok(())
    }

    /// Prepares to enter text, so that doing it takes no time. Reads of the
    /// tree wait until the entry is finished or dropped.
    pub fn entry(&self) -> Result<Entry<'_>> {
        Entry::new(lock(&self.helper), &self.link.device)
    }

    /// Turns the device. Apps that support the orientation follow in about
    /// half a second.
    pub fn rotate(&self, orientation: Orientation) -> Result<()> {
        let input = lock(&self.link.input);
        input.hid(&self.link.device)?;
        match &input.turning {
            Some(Turning::Motion(hid)) if hid.is_valid() => hid.rotate(orientation),
            Some(Turning::Purple) => purple::rotate(&self.link.device, orientation),
            Some(Turning::Motion(_)) | None => Err(SimulatorError::NotConnected),
        }
    }

    /// Opens or closes a folding device: 0 degrees is closed and 180 is flat.
    /// [`Self::screen`] is another one afterwards, once the system has moved
    /// to it, which takes about a second. It ignores touches meanwhile.
    pub fn set_hinge(&self, degrees: f64) -> Result<()> {
        self.link.device.require_booted()?;
        if Screens::connect(&self.link.device)?.count()? < 2 {
            return Err(SimulatorError::Unavailable("a hinge".into()));
        }
        let hid = Hid::vendor(&self.link.device)?;
        hid.hinge(degrees.clamp(0.0, 180.0))?;
        hid.check()
    }

    /// Folds a folding device closed or opens it flat. No error if it is
    /// already there. Fails with [`SimulatorError::Unavailable`] on a device
    /// that doesn't fold.
    pub fn fold(&self, to: Fold) -> Result<()> {
        let screen = self.link.screen(SCREEN_LIMIT)?;
        let Some(now) = screen.fold else {
            return Err(SimulatorError::Unavailable(
                "this device doesn't fold".into(),
            ));
        };
        if now == to {
            return Ok(());
        }
        let degrees = match to {
            Fold::Closed => 0.0,
            Fold::Open => 180.0,
        };
        let input = lock(&self.link.input);
        if let Some(Turning::Motion(hid)) = &input.turning
            && hid.is_valid()
        {
            hid.hinge(degrees)?;
            return hid.check();
        }
        drop(input);
        let hid = Hid::vendor(&self.link.device)?;
        hid.hinge(degrees)?;
        hid.check()
    }

    /// Lifts every finger, key and button that is down, whoever put it down.
    /// A [`TouchStream`] in progress finds out with
    /// [`SimulatorError::TouchTaken`].
    pub fn release(&self) -> Result<()> {
        let mut input = lock(&self.link.input);
        let keys = std::mem::take(&mut input.keys);
        let buttons = std::mem::take(&mut input.buttons);
        let touch = input.fingers.take();
        if keys.is_empty() && buttons.is_empty() && touch.is_none() {
            return Ok(());
        }
        let hid = input.hid(&self.link.device)?;
        if let Some(touch) = touch {
            touch.lift(hid);
        }
        keys.into_iter().rev().for_each(|k| hid.key(k, false));
        buttons
            .into_iter()
            .filter_map(Button::usage)
            .for_each(|usage| hid.button(usage, false));
        Ok(())
    }

    /// Finds out what works, by using each part.
    pub fn probe(&self) -> Capabilities {
        let answer = |result: Result<()>| match result {
            Ok(()) => Availability::Available,
            Err(SimulatorError::Unavailable(what)) => Availability::Unavailable(what),
            Err(error) => Availability::Unavailable(error.to_string()),
        };
        let probe = |capability| {
            answer(match capability {
                Capability::Input => self.connect().and_then(|()| {
                    lock(&self.link.input)
                        .hid(&self.link.device)
                        .and_then(Hid::check)
                }),
                Capability::Screen => self.screen().map(drop),
                Capability::Rotation => self.link.connect_turning(),
                Capability::Tree => self
                    .helper_has("tree")
                    .and_then(|()| self.tree(Scope::Everything))
                    .map(drop),
                Capability::Text => self.helper_has("text"),
            })
        };
        Capabilities(Capability::ALL.map(|c| (c, probe(c))).to_vec())
    }

    fn helper_has(&self, capability: &str) -> Result<()> {
        let mut helper = lock(&self.helper);
        let missing: Vec<&str> = helper
            .missing(&self.link.device)?
            .iter()
            .filter(|m| m.capability == capability || m.capability == "helper")
            .map(|m| m.name.as_str())
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(SimulatorError::Unavailable(missing.join(", ")))
        }
    }
}

fn hold<T: PartialEq>(held: &mut Vec<T>, item: T, down: bool) {
    held.retain(|h| *h != item);
    if down {
        held.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_did_not_answer_is_not_turned_the_old_way() {
        let slow = SimulatorError::Unresponsive("the device");
        let choose = |has_motion, motion: Result<&'static str>| {
            Turning::choose(has_motion, || motion, || Ok(()))
        };
        assert_eq!(choose(Err(slow.clone()), Ok("hid")), Err(slow.clone()));
        assert_eq!(choose(Ok(true), Err(slow.clone())), Err(slow));
        assert_eq!(choose(Ok(true), Ok("hid")), Ok(Turning::Motion("hid")));
        assert_eq!(choose(Ok(false), Ok("hid")), Ok(Turning::Purple));
    }
}
