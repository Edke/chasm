//! Touches, buttons and keys, through CoreSimulator's HID daemon.
//!
//! `dtuhidd` is part of the host's CoreSimulator and is started in every
//! booted device, whatever its iOS version. Its messages are adapted from
//! Meta's idb (FBSimulatorControl/HID), MIT licence, Copyright (c) Meta
//! Platforms, Inc. and affiliates.

use std::thread;
use std::time::{Duration, Instant};

use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSNumber, NSString};

use super::core_simulator::{SimDevice, io_serialize};
use super::error::{Result, SimulatorError};
use super::xpc::{Connection, Xpc};
use crate::geometry::{Edge, PanelPoint, Screen};
use crate::input::{Contacts, Orientation};
use crate::keys::Key;

const DIGITIZER: &str = "com.apple.coredevice.feature.remote.hid.digitizer";
const VENDOR: &str = "com.apple.coredevice.feature.remote.hid.vendordefined";

/// How long one attempt to reach the daemon waits. The first message starts
/// it.
const ATTEMPT: Duration = Duration::from_secs(4);
/// The daemon crashes when it starts before the device's display does, and
/// launchd then holds back its restart for some seconds. idb measured 19 s
/// until it answered after a slow boot.
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(2);
/// The daemon answers before the devices it creates are open in the guest, and
/// input sent in between is lost without a sign. The figure is idb's.
const DEVICES_OPEN: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
enum TouchPhase {
    Down = 0,
    Move = 1,
    Up = 2,
}

/// A connection to one of the daemon's services, known to answer.
#[derive(Debug)]
pub(crate) struct Hid {
    connection: Connection,
    service: &'static str,
    /// The connection's interruptions once it answered. The daemon that
    /// starts after another one knows nothing of the devices and touches of
    /// the first, and loses what it is sent before it is ready.
    interruptions: u64,
}

impl Hid {
    pub(crate) fn digitizer(device: &SimDevice) -> Result<Self> {
        Self::connect(device, DIGITIZER)
    }

    pub(crate) fn vendor(device: &SimDevice) -> Result<Self> {
        Self::connect(device, VENDOR)
    }

    /// Connects and has the daemon answer. Only the answer shows that it runs:
    /// looking it up and sending to it succeed regardless.
    fn connect(device: &SimDevice, service: &'static str) -> Result<Self> {
        let started = Instant::now();
        loop {
            // A failed connection can't be used again, so each attempt has its
            // own.
            let mut hid = Self {
                connection: Connection::open(device, service)?,
                service,
                interruptions: 0,
            };
            match hid.check() {
                Ok(()) => {
                    hid.interruptions = hid.connection.interruptions();
                    thread::sleep(DEVICES_OPEN);
                    return Ok(hid);
                }
                Err(error) if started.elapsed() + RETRY >= CONNECT_LIMIT => return Err(error),
                Err(_) => thread::sleep(RETRY),
            }
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.connection.is_valid() && self.connection.interruptions() == self.interruptions
    }

    /// Has the daemon answer a message that does nothing: the release of usage
    /// 0, which is no key.
    pub(crate) fn check(&self) -> Result<()> {
        let message = self.message(
            "IndigoKeyboardButtonEvent",
            key_payload(Key(0), false),
            true,
        );
        self.connection.request(&message, ATTEMPT).map(drop)
    }

    fn message(&self, kind: &str, payload: Xpc, barrier: bool) -> Xpc {
        Xpc::Dict(vec![
            ("messageType", kind.into()),
            ("isBarrier", Xpc::Bool(barrier)),
            ("featureIdentifier", self.service.into()),
            ("payload", payload),
        ])
    }

    fn send(&self, kind: &str, payload: Xpc) {
        self.connection.send(&self.message(kind, payload, false));
    }

    pub(crate) fn touch_down(&self, screen: &Screen, contacts: Contacts, edge: Option<Edge>) {
        self.touch(TouchPhase::Down, screen, contacts, edge);
    }

    pub(crate) fn touch_move(&self, screen: &Screen, contacts: Contacts, edge: Option<Edge>) {
        self.touch(TouchPhase::Move, screen, contacts, edge);
    }

    pub(crate) fn touch_up(&self, screen: &Screen, contacts: Contacts, edge: Option<Edge>) {
        self.touch(TouchPhase::Up, screen, contacts, edge);
    }

    fn touch(&self, phase: TouchPhase, screen: &Screen, contacts: Contacts, edge: Option<Edge>) {
        let point =
            |PanelPoint { x, y }| Xpc::Dict(vec![("x", Xpc::Double(x)), ("y", Xpc::Double(y))]);
        let edge = match edge.map(|e| screen.to_panel_edge(e)) {
            None => 0,
            Some(Edge::Top) => 1,
            Some(Edge::Left) => 2,
            Some(Edge::Bottom) => 3,
            Some(Edge::Right) => 4,
        };
        let (one, two) = match contacts {
            Contacts::One(a) => (a, None),
            Contacts::Two(a, b) => (a, Some(b)),
        };
        let mut payload = vec![
            ("pointOne", point(screen.to_panel(one))),
            ("eventType", Xpc::Uint(phase as u64)),
            ("edge", Xpc::Uint(edge)),
            ("target", Xpc::Uint(screen.digitizer.into())),
        ];
        if let Some(two) = two {
            payload.push(("pointTwo", point(screen.to_panel(two))));
        }
        self.send("IndigoDigitizerEvent", Xpc::Dict(payload));
    }

    pub(crate) fn key(&self, key: Key, down: bool) {
        self.send("IndigoKeyboardButtonEvent", key_payload(key, down));
    }

    pub(crate) fn button(&self, usage: u16, down: bool) {
        const CONSUMER_PAGE: u64 = 0x0c;
        let payload = Xpc::Dict(vec![
            ("usagePage", Xpc::Uint(CONSUMER_PAGE)),
            ("usageCode", Xpc::Uint(usage.into())),
            ("state", button_state(down)),
        ]);
        self.send("IndigoButtonEvent", payload);
    }

    /// Turns the device through the orientation control of its virtual
    /// machine, on a connection from [`Self::vendor`].
    pub(crate) fn rotate(&self, orientation: Orientation) -> Result<()> {
        let value = match orientation {
            Orientation::Portrait => "portrait",
            Orientation::PortraitUpsideDown => "pud",
            Orientation::LandscapeLeft => "landscape-left",
            Orientation::LandscapeRight => "landscape-right",
        };
        self.control(
            "orientation-picker-control",
            "enum",
            &NSString::from_str(value),
        )
    }

    /// Opens or closes a folding device, from 0 for closed to 180 for flat, on
    /// a connection from [`Self::vendor`].
    pub(crate) fn hinge(&self, degrees: f64) -> Result<()> {
        self.control("hinge-slider-control", "range", &NSNumber::new_f64(degrees))
    }

    /// Reports a new value from one of the virtual machine's controls.
    fn control(&self, source: &str, kind: &str, value: &AnyObject) -> Result<()> {
        let provider = "com.apple.Virtualization.VirtualMachines";
        let keys = ["provider", "source", "type", "value"].map(NSString::from_str);
        let texts = [provider, source, kind].map(NSString::from_str);
        let values: [&AnyObject; 4] = [&texts[0], &texts[1], &texts[2], value];
        let keys: [&NSString; 4] = std::array::from_fn(|i| &*keys[i]);
        let report = io_serialize(&NSDictionary::from_slices(&keys, &values))
            .ok_or_else(|| SimulatorError::Unavailable("IOCFSerialize".into()))?;
        let payload = Xpc::Dict(vec![
            ("usagePage", Xpc::Uint(0xff61)),
            ("usage", Xpc::Uint(0x5b)),
            ("version", Xpc::Uint(0)),
            ("data", Xpc::Data(report)),
        ]);
        self.send("IndigoVendorDefinedEvent", payload);
        Ok(())
    }
}

fn button_state(down: bool) -> Xpc {
    Xpc::Uint(if down { 1 } else { 2 })
}

fn key_payload(key: Key, down: bool) -> Xpc {
    Xpc::Dict(vec![
        ("usageCode", Xpc::Uint(key.0.into())),
        ("state", button_state(down)),
    ])
}
