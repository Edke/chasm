//! Both trees are in drawing order, parents before children. Parent indices
//! are local to the containing list. All frames are in screen pixels, with
//! the window offset already applied.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RawAndroidScreen {
    pub app: String,
    pub density: f32,
    pub width: i32,
    pub height: i32,
    pub compose_enabled: bool,
    pub windows: Vec<RawWindow>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RawWindow {
    pub offset: [i32; 2],
    pub views: Vec<RawView>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RawView {
    pub parent: Option<u32>,
    pub class: String,
    pub id: Option<String>,
    pub layout: Option<String>,
    pub frame: [i32; 4],
    pub draws: bool,
    pub text: Option<String>,
    pub activity: Option<String>,
    pub fragment: Option<String>,
    pub compose: Vec<RawComposeGroup>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RawComposeGroup {
    pub parent: Option<u32>,
    pub source_info: Option<String>,
    pub frame: Option<[i32; 4]>,
    pub text: Option<String>,
    pub draws: bool,
}
