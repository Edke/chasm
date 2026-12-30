//! Which screen is in use, its size and how the interface is turned on it,
//! asked of the device's CoreDevice services.
//!
//! The requests are adapted from Meta's idb (FBSimulatorControl/CoreDevice),
//! MIT licence, Copyright (c) Meta Platforms, Inc. and affiliates.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use super::core_device::{CoreDevice, REPLY_LIMIT};
use super::core_simulator::{self, SimDevice};
use super::error::{Result, SimulatorError};
use super::lock;
use super::xpc::{Connection, Xpc};
use crate::geometry::{Fold, Rotation, Screen, Size};

const DISPLAY_INFO: &str = "com.apple.coredevice.feature.getdisplayinfo";
const HID_SERVICES: &str = "com.apple.coredevice.feature.remote.universalhidservice";
const READ_DISPLAYS: &str = "com.apple.coredevice.action.displayinfo";

#[derive(Debug, Deserialize)]
struct Report {
    displays: Vec<Display>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Display {
    unique_id: Option<String>,
    /// Whether the system lays out on it. Older versions leave it out.
    active: Option<bool>,
    backlight_state: Option<String>,
    primary: bool,
    /// Origin and size of the unrotated panel, in pixels.
    bounds: [[f64; 2]; 2],
    point_scale: f64,
    current_orientation: String,
    #[serde(rename = "type")]
    kind: serde_json::Map<String, Value>,
}

impl Display {
    fn is_built_in(&self) -> bool {
        self.kind.contains_key("integrated")
    }

    fn is_lit(&self) -> bool {
        self.active.unwrap_or(false)
            || self.active.is_none()
                && self
                    .backlight_state
                    .as_deref()
                    .is_some_and(|s| s.starts_with("active"))
    }
}

/// Reads the state of the device's screens over a connection it keeps.
#[derive(Debug)]
pub(crate) struct Screens {
    service: CoreDevice,
    /// The digitizer of each screen by the screen's ID, read when a device
    /// turns out to have more than one.
    digitizers: Mutex<Vec<(String, u32)>>,
    /// The screen of a device that has one, once it was found.
    only: OnceLock<core_simulator::Display>,
}

impl Screens {
    pub(crate) fn connect(device: &SimDevice) -> Result<Self> {
        Ok(Self {
            service: CoreDevice::connect(device, DISPLAY_INFO)?,
            digitizers: Mutex::default(),
            only: OnceLock::new(),
        })
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.service.is_valid()
    }

    pub(crate) fn count(&self) -> Result<usize> {
        let Report { displays } = self.service.perform(READ_DISPLAYS, REPLY_LIMIT)?;
        Ok(displays.iter().filter(|d| d.is_built_in()).count())
    }

    pub(crate) fn current(&self, device: &SimDevice, limit: Duration) -> Result<Screen> {
        let Report { displays } = self.service.perform(READ_DISPLAYS, limit)?;
        let built_in: Vec<&Display> = displays.iter().filter(|d| d.is_built_in()).collect();
        let display = match built_in.as_slice() {
            [] => return Err(SimulatorError::Malformed("no built-in screen".into())),
            [only] => {
                let reported = screen(only, 0, None)?;
                return Ok(Screen {
                    rotation: rotation(self.turned(device), reported.rotation),
                    ..reported
                });
            }
            several => several
                .iter()
                .find(|d| d.is_lit())
                .or_else(|| several.iter().find(|d| d.primary))
                .unwrap_or(&several[0]),
        };
        let id = display.unique_id.as_deref().unwrap_or_default();
        let mut known = lock(&self.digitizers);
        if !known.iter().any(|(d, _)| d == id) {
            *known = digitizers(device, limit)?;
        }
        let digitizer = known
            .iter()
            .find(|(d, _)| d == id)
            .map(|(_, target)| *target)
            .ok_or_else(|| SimulatorError::Unavailable(format!("a digitizer for screen {id}")))?;
        screen(display, digitizer, fold_of(display, &built_in))
    }

    /// How the screen of a device that has one says it is turned.
    fn turned(&self, device: &SimDevice) -> Option<u32> {
        if self.only.get().is_none()
            && let Some(display) = device.only_display()
        {
            let _ = self.only.set(display);
        }
        self.only.get()?.orientation()
    }
}

/// How the interface is turned, from the `UIInterfaceOrientation` of the
/// screen that shows it and from what the service `reported`. The service can
/// stay a turn behind for as long as the device isn't turned again, while the
/// screen is what the pictures are turned by.
fn rotation(shown: Option<u32>, reported: Rotation) -> Rotation {
    match shown {
        Some(1) => Rotation::Upright,
        Some(2) => Rotation::UpsideDown,
        Some(3) => Rotation::Counterclockwise,
        Some(4) => Rotation::Clockwise,
        _ => reported,
    }
}

/// Whether `display` is the outer (closed) or inner (open) screen of a
/// folding device. `None` when the device has only one built-in screen.
fn fold_of(display: &Display, built_in: &[&Display]) -> Option<Fold> {
    if built_in.len() < 2 {
        return None;
    }
    let area = |d: &Display| {
        let [_, [w, h]] = d.bounds;
        let s = d.point_scale.max(1.0);
        (w / s) * (h / s)
    };
    let mine = area(display);
    let largest = built_in.iter().map(|d| area(d)).fold(0.0_f64, f64::max);
    let smallest = built_in
        .iter()
        .map(|d| area(d))
        .fold(f64::INFINITY, f64::min);
    let open = if (largest - smallest).abs() > 1.0 {
        (largest - mine).abs() <= 1.0
    } else {
        !display.primary
    };
    Some(if open { Fold::Open } else { Fold::Closed })
}

fn screen(display: &Display, digitizer: u32, fold: Option<Fold>) -> Result<Screen> {
    let rotation = match display.current_orientation.as_str() {
        "rot0" => Rotation::Upright,
        "rot90" => Rotation::Counterclockwise,
        "rot180" => Rotation::UpsideDown,
        "rot270" => Rotation::Clockwise,
        other => return Err(SimulatorError::Malformed(format!("orientation {other}"))),
    };
    let [_, [width, height]] = display.bounds;
    let scale = display.point_scale;
    if !(width > 0.0 && height > 0.0 && scale > 0.0) {
        return Err(SimulatorError::Malformed(format!(
            "a screen of {width} x {height} at {scale}"
        )));
    }
    Ok(Screen {
        panel: Size {
            width: width / scale,
            height: height / scale,
        },
        scale,
        rotation,
        digitizer,
        fold,
    })
}

/// The touch digitizers of the device by the ID of the screen each is on.
fn digitizers(device: &SimDevice, limit: Duration) -> Result<Vec<(String, u32)>> {
    let connection = Connection::open(device, HID_SERVICES)?;
    let request = Xpc::Dict(vec![
        ("isBarrier", Xpc::Bool(false)),
        (
            "payload",
            Xpc::Dict(vec![("connectedServices", Xpc::Dict(vec![]))]),
        ),
    ]);
    let reply = connection.request(&request, limit)?;
    Ok(parse_digitizers(&reply))
}

fn parse_digitizers(reply: &Value) -> Vec<(String, u32)> {
    const DIGITIZER_PAGE: u64 = 0x0d;
    const TOUCH_SCREEN: u64 = 0x04;
    let services = reply["connectedServices"].as_array();
    services
        .into_iter()
        .flatten()
        .filter(|s| s["PrimaryUsagePage"] == DIGITIZER_PAGE && s["PrimaryUsage"] == TOUCH_SCREEN)
        .filter_map(|s| {
            // Touch screens are numbered from 0x101, and events name them by
            // the low byte.
            let target = s["_ServiceID"].as_u64()? & 0xff;
            Some((s["displayUUID"].as_str()?.to_owned(), target as u32))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_itself_says_how_it_is_turned_and_the_service_only_if_it_does_not() {
        let stale = Rotation::Upright;
        assert_eq!(rotation(Some(3), stale), Rotation::Counterclockwise);
        assert_eq!(rotation(Some(4), stale), Rotation::Clockwise);
        assert_eq!(rotation(Some(1), Rotation::Clockwise), Rotation::Upright);
        for unsaid in [None, Some(0), Some(9)] {
            assert_eq!(rotation(unsaid, Rotation::Clockwise), Rotation::Clockwise);
        }
    }

    #[test]
    fn fold_state_comes_from_built_in_screens() {
        let display = |w, h, primary| Display {
            unique_id: None,
            active: Some(true),
            backlight_state: None,
            primary,
            bounds: [[0.0, 0.0], [w, h]],
            point_scale: 3.0,
            current_orientation: "rot0".into(),
            kind: serde_json::Map::new(),
        };
        let outer = display(1398.0, 2034.0, true);
        let inner = display(2007.0, 2853.0, false);
        assert_eq!(fold_of(&outer, &[&outer]), None);
        assert_eq!(fold_of(&outer, &[&outer, &inner]), Some(Fold::Closed));
        assert_eq!(fold_of(&inner, &[&outer, &inner]), Some(Fold::Open));
    }
}
