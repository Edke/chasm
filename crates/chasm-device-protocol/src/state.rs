//! What a device is, can do and is doing now.

use serde::{Deserialize, Serialize};

use crate::journal::DeviceEntry;
use crate::{Actor, Fold, Orientation, is_default};

/// All of a device's state, always sent whole.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceState {
    pub power: Power,
    /// The model's name, such as `iPhone 17`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The system's name and version, such as `iOS 27.3`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<Screen>,
    #[serde(default)]
    pub capabilities: Capabilities,
    /// Who has control, or nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Actor>,
    /// The user didn't give up the control that nobody has now: it lapsed.
    #[serde(default, skip_serializing_if = "is_default")]
    pub lapsed: bool,
    /// An action is in progress.
    #[serde(default, skip_serializing_if = "is_default")]
    pub acting: bool,
    /// Whether some viewer shows the device.
    #[serde(default, skip_serializing_if = "is_default")]
    pub watched: bool,
    /// Whether video is being recorded at this moment. It isn't while the
    /// screen may show a secret.
    #[serde(default, skip_serializing_if = "is_default")]
    pub recording: bool,
    /// The user paused the recording of the run.
    #[serde(default, skip_serializing_if = "is_default")]
    pub paused: bool,
    /// Nobody may use the device yet. See [`crate::Request::Lock`].
    #[serde(default, skip_serializing_if = "is_default")]
    pub locked: bool,
    /// Where apps that are launched from now on should print to, for the
    /// journal to have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<AppOutput>,
}

/// Paths of terminals, for an app's standard output and errors.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppOutput {
    pub stdout: String,
    pub stderr: String,
}

impl DeviceState {
    pub fn set_device(&mut self, device: &DeviceEntry) {
        let DeviceEntry {
            power,
            model,
            system,
            screen,
            capabilities,
        } = device.clone();
        self.power = power;
        self.model = model;
        self.system = system;
        self.screen = screen;
        self.capabilities = capabilities;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Power {
    #[default]
    Off,
    Booting,
    On,
    ShuttingDown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    /// Which of the device's own screens is lit. A device that folds has
    /// several and goes from one to the other while it runs.
    #[serde(default, skip_serializing_if = "is_default")]
    pub id: u32,
    /// Size in points with the device upright.
    pub width: f32,
    pub height: f32,
    /// Pixels per point.
    pub scale: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub orientation: Orientation,
    /// Whether a folding device is closed or open. Absent on devices that
    /// don't fold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold: Option<Fold>,
}

/// What works on this device, each found out by trying it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub frames: Availability,
    #[serde(default)]
    pub touch: Availability,
    #[serde(default)]
    pub keys: Availability,
    #[serde(default)]
    pub buttons: Availability,
    #[serde(default)]
    pub text: Availability,
    #[serde(default)]
    pub rotation: Availability,
    #[serde(default)]
    pub fold: Availability,
    #[serde(default)]
    pub tree: Availability,
    #[serde(default)]
    pub screenshots: Availability,
    #[serde(default)]
    pub video: Availability,
    #[serde(default)]
    pub logs: Availability,
    #[serde(default)]
    pub crashes: Availability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Availability {
    Available,
    Unavailable { why: String },
}

/// What a peer that doesn't know a capability leaves out reads as this.
impl Default for Availability {
    fn default() -> Self {
        Availability::Unavailable {
            why: "not reported".to_owned(),
        }
    }
}

/// Where to get the device's picture. The name is a secret between the shim
/// and its viewers: whoever has it can ask to watch. It is never recorded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameService {
    /// The Mach bootstrap name, new each time the service starts.
    pub name: String,
    /// The version of the frame transport the shim speaks.
    pub version: u32,
}

impl std::fmt::Debug for FrameService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameService")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}
