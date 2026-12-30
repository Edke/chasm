//! Subset of emulator/lib/emulator_controller.proto (Emulator 37.1).
//! Unused fields are skipped. The deprecated hardwareConfig still carries
//! the AVD identity on builds with an empty platformConfig.

pub const ROTATION: i32 = 1;
pub const STEP: i32 = 1;
pub const RGBA8888: i32 = 1;
pub const MMAP: i32 = 1;
pub const EVDEV: i32 = 1;
pub const KEY_DOWN: i32 = 0;
pub const KEY_UP: i32 = 1;
pub const KEY_PRESS: i32 = 2;
pub const SHUTDOWN: i32 = 5;

#[derive(Clone, PartialEq, prost::Message)]
pub struct EmulatorStatus {
    #[prost(string, tag = "1")]
    pub version: String,
    #[prost(uint64, tag = "2")]
    pub uptime: u64,
    #[prost(bool, tag = "3")]
    pub booted: bool,
    #[prost(message, optional, tag = "5")]
    pub hardware_config: Option<EntryList>,
    #[prost(map = "string, string", tag = "8")]
    pub platform_config: std::collections::HashMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct EntryList {
    #[prost(message, repeated, tag = "1")]
    pub entry: Vec<Entry>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Entry {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplayConfigurations {
    #[prost(message, repeated, tag = "1")]
    pub displays: Vec<DisplayConfiguration>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplayConfiguration {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
    #[prost(uint32, tag = "3")]
    pub dpi: u32,
    #[prost(uint32, tag = "4")]
    pub flags: u32,
    #[prost(uint32, tag = "5")]
    pub display: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PhysicalModelValue {
    #[prost(int32, tag = "1")]
    pub target: i32,
    #[prost(int32, tag = "2")]
    pub status: i32,
    #[prost(message, optional, tag = "3")]
    pub value: Option<ParameterValue>,
    #[prost(int32, tag = "4")]
    pub interpolation: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ParameterValue {
    #[prost(float, repeated, tag = "1")]
    pub data: Vec<f32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ImageFormat {
    #[prost(int32, tag = "1")]
    pub format: i32,
    #[prost(message, optional, tag = "2")]
    pub rotation: Option<Rotation>,
    #[prost(uint32, tag = "3")]
    pub width: u32,
    #[prost(uint32, tag = "4")]
    pub height: u32,
    #[prost(uint32, tag = "5")]
    pub display: u32,
    #[prost(message, optional, tag = "6")]
    pub transport: Option<ImageTransport>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ImageTransport {
    #[prost(int32, tag = "1")]
    pub channel: i32,
    #[prost(string, tag = "2")]
    pub handle: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Rotation {
    #[prost(int32, tag = "1")]
    pub rotation: i32,
    #[prost(double, tag = "2")]
    pub x_axis: f64,
    #[prost(double, tag = "3")]
    pub y_axis: f64,
    #[prost(double, tag = "4")]
    pub z_axis: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Image {
    #[prost(message, optional, tag = "1")]
    pub format: Option<ImageFormat>,
    #[prost(bytes = "bytes", tag = "4")]
    pub image: bytes::Bytes,
    #[prost(uint32, tag = "5")]
    pub seq: u32,
    #[prost(uint64, tag = "6")]
    pub timestamp_us: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TouchEvent {
    #[prost(message, repeated, tag = "1")]
    pub touches: Vec<Touch>,
    #[prost(int32, tag = "2")]
    pub display: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Touch {
    #[prost(int32, tag = "1")]
    pub x: i32,
    #[prost(int32, tag = "2")]
    pub y: i32,
    #[prost(int32, tag = "3")]
    pub identifier: i32,
    #[prost(int32, tag = "4")]
    pub pressure: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KeyboardEvent {
    #[prost(int32, tag = "1")]
    pub code_type: i32,
    #[prost(int32, tag = "2")]
    pub event_type: i32,
    #[prost(int32, tag = "3")]
    pub key_code: i32,
    #[prost(string, tag = "4")]
    pub key: String,
    #[prost(string, tag = "5")]
    pub text: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ClipData {
    #[prost(string, tag = "1")]
    pub text: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct VmRunState {
    #[prost(int32, tag = "1")]
    pub state: i32,
}
