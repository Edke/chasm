//! Devices: the simulators chasmd owns and leases to worktrees.
//!
//! [`Topic::Devices`](crate::Topic::Devices) carries a whole
//! [`DevicesSnapshot`] on every change, and
//! [`Action::Device`](crate::Action::Device) asks for something. A client
//! that shows or drives a device talks to its shim itself, over the socket
//! `chasm_device_protocol::run::socket_path` names for the row's
//! [`DeviceRow::id`] and [`DeviceRun::id`].

use chasm_model::SessionId;
use serde::{Deserialize, Serialize};

use crate::{ProjectId, WorktreeRef};

/// The minutes after which a device that nobody uses or shows closes.
pub const DEVICE_UNUSED_MINS: u32 = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DevicePlatform {
    #[default]
    Ios,
    Android,
}

impl DevicePlatform {
    fn is_ios(&self) -> bool {
        *self == Self::Ios
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePlatformStatus {
    pub platform: DevicePlatform,
    /// CoreSimulator device set or ANDROID_AVD_HOME.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub looked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<DeviceProblem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outage: Option<DeviceOutage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProject {
    pub project: ProjectId,
    pub platforms: Vec<DevicePlatform>,
}

/// All chasmd knows of its devices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicesSnapshot {
    /// `devices.enabled`. While off, chasmd looks at no simulator, and
    /// there are only the devices and bases that are still on the disk.
    pub enabled: bool,
    /// Availability is independent per platform. The top-level device_set,
    /// looked, problem and outage fields describe iOS alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<DevicePlatformStatus>,
    /// Targets detected for each project. Older snapshots list only iOS
    /// projects in projects and omit this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_platforms: Vec<DeviceProject>,
    /// The simulator device set Chasm's devices are in, for
    /// `xcrun simctl --set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
    pub pool: DevicePool,
    /// One for each worktree that has or waits for a device.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bases: Vec<DeviceBaseRow>,
    /// The systems a base can be prepared with, the newest last. Empty until
    /// chasmd has [looked](Self::looked).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub installed: Vec<DeviceSystem>,
    /// chasmd knows what is installed, if anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub looked: bool,
    /// The projects that are for devices, as far as chasmd has looked: what
    /// they build runs on one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectId>,
    /// Simulators in Chasm's device set that no record of chasmd's names.
    /// It never touches them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unrecorded: Vec<UnrecordedDevice>,
    /// The last time every simulator on the machine stopped at once, while
    /// devices are brought back and for a while after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outage: Option<DeviceOutage>,
    /// What keeps every iOS device from working, such as a missing Xcode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<DeviceProblem>,
}

/// A version of the system that is installed, and what it runs on. The names
/// are those [`DeviceCommand::AddBase`] takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSystem {
    #[serde(default, skip_serializing_if = "DevicePlatform::is_ios")]
    pub platform: DevicePlatform,
    /// Such as `iOS 27.3`.
    pub system: String,
    /// Such as `iPhone 17`.
    pub models: Vec<String>,
}

/// The system's simulator service failed and took every booted simulator
/// with it. Leases are kept and their devices started again, one by one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceOutage {
    /// They all run again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub over: bool,
    pub problem: DeviceProblem,
}

/// How many devices may run, and do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePool {
    /// How many of Chasm's may be booted at once: what the user set, or
    /// how many the memory now free has room for.
    pub limit: u32,
    /// The user set `limit`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixed: bool,
    /// The memory the device that starts next is expected to take: the
    /// first that waits, if one does. It is from what those with the same
    /// system took on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_bytes: Option<u64>,
    /// The same of a device that [`DeviceCommand::Open`] makes without
    /// being told of a kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_bytes: Option<u64>,
    /// How many simulators may be booted at once in all.
    pub total: u32,
    /// Chasm's that are booted, booting or shutting down.
    pub booted: u32,
    /// Those Chasm didn't boot, as last counted.
    pub elsewhere: u32,
}

/// A worktree's device. The row stays while the device is shut down, so
/// what is installed on it is there when it is opened again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRow {
    #[serde(default, skip_serializing_if = "DevicePlatform::is_ios")]
    pub platform: DevicePlatform,
    /// Names the device among Chasm's, and its directory. Stays the same
    /// for the worktree when its simulator is made anew.
    pub id: String,
    pub worktree: WorktreeRef,
    /// The [`DeviceBaseRow::id`] it is a clone of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Such as `iPhone 17`.
    pub model: String,
    /// Such as `iOS 27.3`.
    pub system: String,
    /// The simulator's own ID, once there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udid: Option<String>,
    pub phase: DevicePhase,
    /// It stopped by itself, and chasmd is finding out why. Its phase is
    /// [`DevicePhase::Stopping`] meanwhile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lost: bool,
    /// It is off because nobody used it for [`DEVICE_UNUSED_MINS`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unused: bool,
    /// Features of the system that don't work on it, because Chasm runs it
    /// without their services to save memory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<DeviceFeature>,
    /// The physical memory it takes, as last measured while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// The worktree's claim on it. Without one a running device shuts down
    /// soon after it was last used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<DeviceLease>,
    /// The shim serving it, while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<DeviceRun>,
    /// Why it last stopped or failed to start, if not as asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<DeviceProblem>,
}

/// Something apps can do that needs services of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceFeature {
    /// As a project names it under `devices.keep`.
    pub name: String,
    /// What fails without it, for people.
    pub what: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DevicePhase {
    Off {},
    /// It starts once there is room. Closing it leaves the queue.
    Queued {
        /// Its place among all that wait, from 1.
        position: u32,
        wait: DeviceWait,
    },
    Starting {
        step: DeviceStep,
        /// When the step began.
        since_ms: i64,
        /// What the system says it is doing, while it boots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Booted and checked. Apps can be installed and launched, also while
    /// its [`DeviceRun`] can't show it.
    Ready {},
    Stopping {},
}

/// What a queued device waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceWait {
    /// Another of Chasm's devices to close.
    Slot {},
    /// Simulators Chasm didn't boot take up the room.
    Elsewhere {},
    /// The machine is short of memory.
    Memory {},
    /// All simulators stopped at once ([`DevicesSnapshot::outage`]); the
    /// next start is at `retry_ms`.
    Outage { retry_ms: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceStep {
    /// Making the base it is cloned from, which takes minutes the first
    /// time.
    Base {},
    Clone {},
    Boot {},
    /// Checking that its apps keep their data on this device and no other.
    Check {},
    /// Starting its shim.
    Connect {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceLease {
    pub since_ms: i64,
    /// The agent that asked for it, unless the user did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    /// The services it is to run with: `stock`, `slim`, or `slim+` and the
    /// features kept, such as `slim+push+storekit`. Two devices of the same
    /// base and profile can be compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// One stretch of a device's use, served by one shim after another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRun {
    pub id: String,
    /// The services it runs with, as [`DeviceLease::profile`]. They differ
    /// if the project's settings changed after it was booted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub link: DeviceLink,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<DeviceControl>,
    /// The agent that waits for the user to hand control over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<DeviceAsk>,
    /// Its screen can be shown, and nobody can use it yet: chasmd is still
    /// starting or checking the device.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
}

/// An agent asked for control the user has. Handing it over answers it, as
/// does [`DeviceCommand::DeclineAsk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAsk {
    pub session: SessionId,
    /// The agent's words, on one line.
    pub why: String,
    pub since_ms: i64,
}

/// chasmd's connection to the device's shim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceLink {
    Connecting {},
    Connected {},
    /// The device runs but can't be shown, driven or recorded.
    Unavailable {
        why: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceControl {
    User {},
    Agent { session: String },
}

/// What clones are made from: a device prepared once and never used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceBaseRow {
    #[serde(default, skip_serializing_if = "DevicePlatform::is_ios")]
    pub platform: DevicePlatform,
    pub id: String,
    pub model: String,
    pub system: String,
    /// The apps every clone starts with, as given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<String>,
    pub state: DeviceBaseState,
    /// How many devices were made from it and are still there.
    pub clones: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<DeviceProblem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceBaseState {
    /// Not prepared; the next device made from it prepares it.
    Unprepared {},
    Queued {
        position: u32,
        wait: DeviceWait,
    },
    Preparing {
        since_ms: i64,
    },
    Ready {
        prepared_ms: i64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnrecordedDevice {
    #[serde(default, skip_serializing_if = "DevicePlatform::is_ios")]
    pub platform: DevicePlatform,
    pub udid: String,
    pub name: String,
}

/// What went wrong, and what to do about it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProblem {
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hint: String,
    /// What a tool said of it, for whoever looks into it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Another device in place of the worktree's may do where this one
    /// failed: [`DeviceCommand::Close`] with `delete`, then `Open`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_over: bool,
}

/// A request about devices. Those that wait, such as an install, are
/// answered when they are done; `Open` is answered once the device is
/// ready or queued, and [`DeviceRow::phase`] tells how it goes on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCall {
    /// Whose device: `None` for that of the worktree `from` works in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    /// The agent that asks. It reaches its own worktree's device only, and
    /// can't change bases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<SessionId>,
    pub command: DeviceCommand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceCommand {
    /// Lease the worktree's device and start it, or queue for a place.
    /// Done at once if it has started. Without a base, the one the
    /// worktree's device has, else the one used last, else one made of the
    /// newest iPhone and iOS there is.
    Open {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        platform: Option<DevicePlatform>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    /// Give the device up, or leave the queue. With `delete`, delete its
    /// simulator and everything on it too. The recordings of its runs stay
    /// for a while.
    Close {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delete: bool,
    },
    /// Install the app bundle at an absolute path.
    Install {
        app: String,
    },
    /// Install the app anew without its data. The keychain stays.
    ResetApp {
        bundle: String,
    },
    /// Prepare a base of a model and system, by default the newest, with
    /// the app bundles `apps`.
    AddBase {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        platform: Option<DevicePlatform>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        apps: Vec<String>,
    },
    /// Make the base anew. Devices already cloned from it stay as they are.
    RefreshBase {
        base: String,
    },
    DeleteBase {
        base: String,
    },
    /// The user keeps the control an agent asked for ([`DeviceRun::ask`]).
    DeclineAsk {},
}

/// What a [`DeviceCall`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceDone {
    /// The [`DeviceRow::id`] or [`DeviceBaseRow::id`] it was about.
    pub id: String,
    /// The app installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
}
