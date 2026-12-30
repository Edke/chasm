//! Maps Android guest helper responses into `chasm_device_input::tree` types,
//! dp/point coordinates, collision-free session element IDs, synthetic process
//! IDs (never guest PIDs), and explicit [`Keyboard`] states.

use std::collections::HashMap;

use chasm_device_input::geometry::{Rect, Rotation, Screen, Size};
use chasm_device_input::tree::{
    ElementRef, Fingerprint, Focus, Kind, Node, Taker, UiTree, Unseen, UnseenReason,
};
use chasm_device_protocol::Rect as ProtocolRect;

use super::protocol::{GuestFocusNode, GuestFocusReply, GuestIme, GuestNode, GuestTreeReply};
use crate::backend::Keyboard;

/// Android `AccessibilityWindowInfo` type constants.
pub const WINDOW_TYPE_APPLICATION: i32 = 1;
pub const WINDOW_TYPE_INPUT_METHOD: i32 = 2;
#[allow(dead_code)]
pub const WINDOW_TYPE_SYSTEM: i32 = 3;

/// Android `InputType` masks & password variations.
const TYPE_MASK_CLASS: i32 = 0x0f;
const TYPE_MASK_VARIATION: i32 = 0xff0;
const TYPE_CLASS_TEXT: i32 = 1;
const TYPE_CLASS_NUMBER: i32 = 2;
const TYPE_TEXT_VARIATION_PASSWORD: i32 = 0x80;
const TYPE_TEXT_VARIATION_VISIBLE_PASSWORD: i32 = 0x90;
const TYPE_TEXT_VARIATION_WEB_PASSWORD: i32 = 0xe0;
const TYPE_NUMBER_VARIATION_PASSWORD: i32 = 0x10;

/// Returns `true` if `input_type` is any Android password variation (including
/// visible password and web/number password).
pub const fn is_password_input_type(input_type: i32) -> bool {
    let cls = input_type & TYPE_MASK_CLASS;
    let variation = input_type & TYPE_MASK_VARIATION;
    (cls == TYPE_CLASS_TEXT
        && matches!(
            variation,
            TYPE_TEXT_VARIATION_PASSWORD
                | TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                | TYPE_TEXT_VARIATION_WEB_PASSWORD
        ))
        || (cls == TYPE_CLASS_NUMBER && variation == TYPE_NUMBER_VARIATION_PASSWORD)
}

/// Converts a pixel rectangle `[l, t, r, b]` into logical dp/points by
/// dividing both corners by `scale = dpi / 160` before subtracting.
pub fn px_rect_to_dp([l, t, r, b]: [i32; 4], scale: f64) -> Option<Rect> {
    if scale <= 0.0 || r <= l || b <= t {
        return None;
    }
    let x0 = f64::from(l) / scale;
    let y0 = f64::from(t) / scale;
    let x1 = f64::from(r) / scale;
    let y1 = f64::from(b) / scale;
    Some(Rect {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0.0),
        height: (y1 - y0).max(0.0),
    })
}

/// Intersects two rectangles, returning `None` if empty.
fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some(Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        })
    }
}

/// Per-session identity tables mapping guest helper node keys and Android
/// package names to collision-free `u32` element numbers and synthetic `i32`
/// process IDs (never raw guest PIDs).
#[derive(Default)]
pub struct SessionMap {
    generation: u64,
    next_element: u32,
    elements: HashMap<(u64, u64), u32>,
    reverse_elements: HashMap<u32, u64>,
    next_process: i32,
    processes: HashMap<String, i32>,
    process_names: HashMap<i32, String>,
    /// Last observed IME rect and timestamp (ns) to detect moving keyboards.
    last_ime: Option<(ProtocolRect, u64)>,
}

/// How long an IME rectangle must remain unchanged after moving before we
/// treat it as settled (`Keyboard::At`).
const IME_SETTLE_NS: u64 = 120_000_000;

impl SessionMap {
    pub fn new() -> Self {
        Self {
            generation: 0,
            next_element: 1,
            elements: HashMap::new(),
            reverse_elements: HashMap::new(),
            next_process: 1,
            processes: HashMap::new(),
            process_names: HashMap::new(),
            last_ime: None,
        }
    }

    /// Resets transient IME settle state on emulator restart.
    pub fn reset(&mut self) {
        self.generation = 0;
        self.elements.clear();
        self.reverse_elements.clear();
        self.processes.clear();
        self.process_names.clear();
        self.last_ime = None;
    }

    /// Maps an Android package name to a stable synthetic process ID (`>= 1`).
    pub fn process_id(&mut self, package: Option<&str>) -> i32 {
        let Some(pkg) = package.filter(|p| !p.is_empty()) else {
            return 0;
        };
        if let Some(&id) = self.processes.get(pkg) {
            return id;
        }
        let id = self.next_process;
        self.next_process = self.next_process.saturating_add(1);
        self.processes.insert(pkg.to_owned(), id);
        self.process_names.insert(id, pkg.to_owned());
        id
    }

    pub fn app_name(&self, process: i32) -> Option<String> {
        self.process_names.get(&process).cloned()
    }

    /// Maps `(generation, guest_key)` to a collision-free `u32` element number.
    pub fn element_number(&mut self, generation: u64, key: u64) -> u32 {
        if generation != 0 && generation != self.generation {
            self.generation = generation;
            self.reverse_elements.clear();
        }
        if let Some(&num) = self.elements.get(&(generation, key)) {
            self.reverse_elements.insert(num, key);
            return num;
        }
        let num = self.next_element;
        self.next_element = self.next_element.saturating_add(1);
        self.elements.insert((generation, key), num);
        self.reverse_elements.insert(num, key);
        num
    }

    /// Looks up `(generation, guest_node_key)` for an element number (for `ACTION_SET_TEXT`).
    pub fn guest_target(&self, element_number: u32) -> Option<(u64, u64)> {
        let key = self.reverse_elements.get(&element_number).copied()?;
        (self.generation != 0).then_some((self.generation, key))
    }

    /// Converts a guest IME observation into an explicit [`Keyboard`] state,
    /// returning [`Keyboard::Unknown`] on initial appearance and while moving
    /// until the rectangle settles for [`IME_SETTLE_NS`].
    pub fn keyboard(&mut self, ime: &GuestIme, scale: f64, now_ns: u64) -> Keyboard {
        match ime.state.as_str() {
            "hidden" => {
                self.last_ime = None;
                Keyboard::Hidden
            }
            "at" => {
                let Some(rect) = ime.rect.and_then(|r| px_rect_to_dp(r, scale)) else {
                    self.last_ime = None;
                    return Keyboard::Unknown;
                };
                let area = ProtocolRect {
                    x: rect.x as f32,
                    y: rect.y as f32,
                    width: rect.width as f32,
                    height: rect.height as f32,
                };
                match self.last_ime {
                    Some((prev, since)) if same_rect(prev, area) => {
                        if now_ns.saturating_sub(since) >= IME_SETTLE_NS {
                            Keyboard::At(area)
                        } else {
                            Keyboard::Unknown
                        }
                    }
                    _ => {
                        self.last_ime = Some((area, now_ns));
                        Keyboard::Unknown
                    }
                }
            }
            _ => {
                self.last_ime = None;
                Keyboard::Unknown
            }
        }
    }

    /// Maps a [`GuestFocusReply`] into `(Focus, Keyboard)`.
    #[allow(dead_code)]
    pub fn map_focus(
        &mut self,
        reply: &GuestFocusReply,
        dpi: u32,
        now_ns: u64,
    ) -> (Focus, Keyboard) {
        let scale = f64::from(dpi.max(160)) / 160.0;
        let keyboard = self.keyboard(&reply.ime, scale, now_ns);
        let focus = self.focus_from_parts(reply.focused.as_ref(), reply.top_package.as_deref());
        (focus, keyboard)
    }

    /// Maps a [`GuestTreeReply`] into `(UiTree, Focus, Keyboard)`.
    pub fn map_tree(
        &mut self,
        reply: &GuestTreeReply,
        panel_px: (u32, u32),
        dpi: u32,
        rotation: Rotation,
        now_ns: u64,
    ) -> (UiTree, Focus, Keyboard) {
        let scale = f64::from(dpi.max(160)) / 160.0;
        let keyboard = self.keyboard(&reply.ime, scale, now_ns);
        let focus = self.focus_from_parts(reply.focused.as_ref(), reply.top_package.as_deref());

        let (disp_w_px, disp_h_px) = if reply.display_w > 0 && reply.display_h > 0 {
            (reply.display_w as f64, reply.display_h as f64)
        } else if matches!(rotation, Rotation::Clockwise | Rotation::Counterclockwise) {
            (f64::from(panel_px.1), f64::from(panel_px.0))
        } else {
            (f64::from(panel_px.0), f64::from(panel_px.1))
        };
        let display_rect = Rect {
            x: 0.0,
            y: 0.0,
            width: disp_w_px / scale,
            height: disp_h_px / scale,
        };
        let screen = Screen {
            panel: Size {
                width: f64::from(panel_px.0) / scale,
                height: f64::from(panel_px.1) / scale,
            },
            rotation,
            scale,
            digitizer: 0,
            fold: None,
        };

        // Precompute window rects and occluding higher-layer windows.
        let win_rects: HashMap<i32, Rect> = reply
            .windows
            .iter()
            .filter_map(|w| px_rect_to_dp(w.bounds, scale).map(|r| (w.id, r)))
            .collect();

        let mut nodes = Vec::with_capacity(reply.nodes.len());
        let mut unseen = Vec::new();
        if reply.unseen_other {
            unseen.push(Unseen {
                element: None,
                frame: Some(display_rect),
                reason: UnseenReason::OtherProcess,
            });
        }
        if reply.windows.is_empty() {
            unseen.push(Unseen {
                element: None,
                frame: Some(display_rect),
                reason: UnseenReason::NothingExposed,
            });
        }

        let focused_key = reply.focused.as_ref().map(|f| f.key);

        for raw in &reply.nodes {
            let number = self.element_number(reply.generation, raw.key);
            let secure = raw.password || is_password_input_type(raw.input_type);
            let class = raw.class.clone().unwrap_or_default();
            let identifier = raw.view_id.clone().filter(|s| !s.is_empty());
            let kind = classify_node(raw, &class, identifier.as_deref());

            let (label, value, placeholder, secret_len) = if secure {
                (None, None, None, raw.secret_len)
            } else {
                let raw_text = raw
                    .text
                    .as_deref()
                    .filter(|t| !t.is_empty() && !raw.showing_hint);
                let hint = raw.hint.as_deref().filter(|h| !h.is_empty()).or_else(|| {
                    raw.showing_hint
                        .then_some(raw.text.as_deref())
                        .flatten()
                        .filter(|t| !t.is_empty())
                });
                let desc = raw.content_desc.as_deref().filter(|d| !d.is_empty());

                let (label, value) = if kind.is_text_input() {
                    let label = desc.or(hint).map(str::to_owned);
                    let value = raw_text.map(str::to_owned);
                    (label, value)
                } else if raw.checkable {
                    let label = desc.or(raw_text).map(str::to_owned);
                    let value = Some(if raw.checked { "on" } else { "off" }.to_owned());
                    (label, value)
                } else {
                    let label = desc.or(raw_text).map(str::to_owned);
                    (label, None)
                };
                (label, value, hint.map(str::to_owned), None)
            };

            let frame = px_rect_to_dp(raw.bounds, scale);
            let mut visible = if raw.visible {
                frame
                    .and_then(|f| intersect(f, display_rect))
                    .and_then(|f| {
                        win_rects
                            .get(&raw.window_id)
                            .map_or(Some(f), |wr| intersect(f, *wr))
                    })
            } else {
                None
            };

            // Check if a higher-layer application/IME window completely covers this node.
            let mut behind = None;
            if let Some(vis) = visible {
                for w in &reply.windows {
                    if w.id == raw.window_id || w.layer <= raw.window_layer {
                        continue;
                    }
                    if w.kind != WINDOW_TYPE_APPLICATION && w.kind != WINDOW_TYPE_INPUT_METHOD {
                        continue;
                    }
                    if let Some(wr) = win_rects.get(&w.id)
                        && contains_rect(*wr, vis)
                    {
                        visible = None;
                        behind = Some(
                            w.title
                                .clone()
                                .unwrap_or_else(|| "an overlapping window".to_owned()),
                        );
                        break;
                    }
                }
            }

            let editing = (raw.focused || focused_key == Some(raw.key)) && kind.is_text_input();
            let fingerprint = Fingerprint::of(&class, identifier.as_deref(), label.as_deref());

            nodes.push(Node {
                element: ElementRef {
                    number,
                    fingerprint,
                },
                parent: raw.parent,
                kind,
                class,
                identifier,
                label,
                value,
                placeholder,
                frame,
                visible,
                point: None,
                behind,
                secure,
                secret_len,
                editing,
                selected: raw.selected,
                disabled: !raw.enabled,
            });
        }

        let process = if focus.process != 0 {
            focus.process
        } else {
            self.process_id(reply.top_package.as_deref())
        };

        let tree = UiTree {
            process,
            screen,
            nodes,
            unseen,
            truncated: reply.truncated,
            closing: false,
        };
        (tree, focus, keyboard)
    }

    fn focus_from_parts(
        &mut self,
        focused: Option<&GuestFocusNode>,
        top_package: Option<&str>,
    ) -> Focus {
        let Some(node) = focused else {
            return Focus {
                process: self.process_id(top_package),
                taker: Taker::Nothing,
            };
        };
        let process = self.process_id(node.package.as_deref().or(top_package));
        let secure = node.password || is_password_input_type(node.input_type);
        let taker = if secure {
            Taker::SecureField
        } else if node.editable || is_edit_class(node.class.as_deref().unwrap_or_default()) {
            Taker::Field
        } else if node.focused {
            Taker::Other
        } else {
            Taker::Nothing
        };
        Focus { process, taker }
    }
}

fn same_rect(a: ProtocolRect, b: ProtocolRect) -> bool {
    (a.x - b.x).abs() < 1.0
        && (a.y - b.y).abs() < 1.0
        && (a.width - b.width).abs() < 1.0
        && (a.height - b.height).abs() < 1.0
}

fn contains_rect(outer: Rect, inner: Rect) -> bool {
    outer.x <= inner.x + 0.5
        && outer.y <= inner.y + 0.5
        && outer.x + outer.width >= inner.x + inner.width - 0.5
        && outer.y + outer.height >= inner.y + inner.height - 0.5
}

fn is_edit_class(class: &str) -> bool {
    class.ends_with("EditText")
        || class.ends_with("AutoCompleteTextView")
        || class.ends_with("MultiAutoCompleteTextView")
}

fn classify_node(raw: &GuestNode, class: &str, view_id: Option<&str>) -> Kind {
    if raw.window_type == WINDOW_TYPE_INPUT_METHOD {
        if raw.clickable {
            return Kind::Key;
        }
        if raw.parent.is_none() {
            return Kind::Keyboard;
        }
    }
    let short = class.rsplit('.').next().unwrap_or(class);
    if raw.editable || is_edit_class(class) {
        if view_id.is_some_and(|id| id.to_ascii_lowercase().contains("search"))
            || short.to_ascii_lowercase().contains("search")
        {
            return Kind::SearchField;
        }
        if raw.multiline {
            return Kind::TextView;
        }
        return Kind::TextField;
    }
    if raw.checkable
        || matches!(
            short,
            "Switch"
                | "SwitchCompat"
                | "MaterialSwitch"
                | "CheckBox"
                | "ToggleButton"
                | "RadioButton"
        )
    {
        return Kind::Switch;
    }
    match short {
        "Button"
        | "AppCompatButton"
        | "MaterialButton"
        | "ImageButton"
        | "FloatingActionButton" => Kind::Button,
        "SeekBar" | "Slider" => Kind::Slider,
        "ProgressBar" => Kind::Spinner,
        "WebView" => Kind::WebView,
        "ScrollView" | "HorizontalScrollView" | "NestedScrollView" => Kind::ScrollView,
        "RecyclerView" | "ListView" => Kind::Table,
        "GridView" => Kind::Collection,
        "ImageView" | "AppCompatImageView" => Kind::Image,
        "TextView" | "AppCompatTextView" | "MaterialTextView" => {
            if raw.clickable {
                Kind::Button
            } else {
                Kind::Text
            }
        }
        "Toolbar" | "ActionBar" => Kind::Toolbar,
        "TabWidget" | "TabView" => Kind::Tab,
        "Dialog" | "AlertDialog" => Kind::Alert,
        _ => {
            if raw.scrollable {
                Kind::ScrollView
            } else if raw.clickable && (raw.content_desc.is_some() || raw.text.is_some()) {
                Kind::Button
            } else {
                Kind::Other
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::android::protocol::GuestWindow;

    #[test]
    fn password_input_types_detected() {
        assert!(is_password_input_type(0x81)); // TYPE_CLASS_TEXT | TYPE_TEXT_VARIATION_PASSWORD
        assert!(is_password_input_type(0x91)); // TYPE_CLASS_TEXT | TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        assert!(is_password_input_type(0xe1)); // TYPE_CLASS_TEXT | TYPE_TEXT_VARIATION_WEB_PASSWORD
        assert!(is_password_input_type(0x12)); // TYPE_CLASS_NUMBER | TYPE_NUMBER_VARIATION_PASSWORD
        assert!(!is_password_input_type(0x01)); // plain text
        assert!(!is_password_input_type(0x02)); // plain number
        assert!(!is_password_input_type(0x21)); // email
    }

    #[test]
    fn maps_android_tree_dp_scaling_and_password_concealment() {
        let mut map = SessionMap::new();
        let reply = GuestTreeReply {
            generation: 10,
            event_seq: 1,
            guest_mono_ns: 0,
            display_w: 1080,
            display_h: 2400,
            top_package: Some("com.example.app".to_owned()),
            ime: GuestIme {
                state: "at".to_owned(),
                rect: Some([0, 1540, 1080, 2400]),
            },
            focused: Some(GuestFocusNode {
                key: 2,
                package: Some("com.example.app".to_owned()),
                class: Some("android.widget.EditText".to_owned()),
                editable: true,
                password: false,
                input_type: 0x91, // visible password!
                focused: true,
                ..Default::default()
            }),
            windows: vec![GuestWindow {
                id: 1,
                kind: WINDOW_TYPE_APPLICATION,
                layer: 1,
                active: true,
                focused: true,
                bounds: [0, 0, 1080, 2400],
                title: None,
            }],
            nodes: vec![
                GuestNode {
                    key: 1,
                    parent: None,
                    window_id: 1,
                    window_type: WINDOW_TYPE_APPLICATION,
                    window_layer: 1,
                    package: Some("com.example.app".to_owned()),
                    class: Some("android.widget.Button".to_owned()),
                    view_id: Some("com.example.app:id/submit".to_owned()),
                    text: Some("Sign in".to_owned()),
                    bounds: [110, 220, 440, 330],
                    visible: true,
                    enabled: true,
                    clickable: true,
                    ..Default::default()
                },
                GuestNode {
                    key: 2,
                    parent: None,
                    window_id: 1,
                    window_type: WINDOW_TYPE_APPLICATION,
                    window_layer: 1,
                    package: Some("com.example.app".to_owned()),
                    class: Some("android.widget.EditText".to_owned()),
                    text: Some("hunter2".to_owned()),
                    content_desc: Some("Password hunter2".to_owned()),
                    password: false,
                    input_type: 0x91, // visible password must still be concealed!
                    secret_len: Some(7),
                    editable: true,
                    focused: true,
                    bounds: [110, 440, 990, 550],
                    visible: true,
                    enabled: true,
                    ..Default::default()
                },
            ],
            truncated: false,
            unseen_other: false,
        };

        // 440 dpi -> scale = 2.75
        let (tree, focus, keyboard) =
            map.map_tree(&reply, (1080, 2400), 440, Rotation::Upright, 1_000_000_000);
        assert_eq!(focus.taker, Taker::SecureField);
        assert!(focus.process >= 1);
        assert_eq!(keyboard, Keyboard::Unknown);
        let (_, _, settled_kb) =
            map.map_tree(&reply, (1080, 2400), 440, Rotation::Upright, 1_200_000_000);
        assert!(matches!(settled_kb, Keyboard::At(_)));
        assert_eq!(tree.nodes.len(), 2);

        let btn = &tree.nodes[0];
        assert_eq!(btn.kind, Kind::Button);
        assert_eq!(btn.label.as_deref(), Some("Sign in"));
        let frame = btn.frame.unwrap();
        assert!((frame.x - 40.0).abs() < 1e-6);
        assert!((frame.y - 80.0).abs() < 1e-6);
        assert!((frame.width - 120.0).abs() < 1e-6);
        assert!((frame.height - 40.0).abs() < 1e-6);

        let pw = &tree.nodes[1];
        assert!(pw.secure);
        assert!(pw.editing);
        assert_eq!(pw.value, None);
        assert_eq!(pw.label, None);
        assert_eq!(pw.placeholder, None);
        assert_eq!(pw.secret_len, Some(7));
    }

    #[test]
    fn moving_ime_reports_unknown_until_settled() {
        let mut map = SessionMap::new();
        let ime1 = GuestIme {
            state: "at".to_owned(),
            rect: Some([0, 1800, 1080, 2400]),
        };
        let ime2 = GuestIme {
            state: "at".to_owned(),
            rect: Some([0, 1540, 1080, 2400]),
        };
        // First appearance is Unknown until settled.
        assert_eq!(map.keyboard(&ime1, 2.75, 100_000_000), Keyboard::Unknown);
        assert!(matches!(
            map.keyboard(&ime1, 2.75, 250_000_000),
            Keyboard::At(_)
        ));
        // Moved -> Unknown immediately.
        assert_eq!(map.keyboard(&ime2, 2.75, 300_000_000), Keyboard::Unknown);
        // Same position before settle window -> still Unknown.
        assert_eq!(map.keyboard(&ime2, 2.75, 350_000_000), Keyboard::Unknown);
        // Same position after settle window -> Keyboard::At.
        assert!(matches!(
            map.keyboard(&ime2, 2.75, 500_000_000),
            Keyboard::At(_)
        ));
    }

    #[test]
    fn strict_guard_integration_conceals_revealed_password_and_stops_on_loss() {
        use crate::guard::{Guard, Look, Verdict};
        use chasm_device_protocol::journal::GapCause;

        let mut map = SessionMap::new();
        let mut guard = Guard::strict(true);

        // 1. Plain screen with hidden IME clears video.
        let plain_reply = GuestTreeReply {
            generation: 1,
            display_w: 1080,
            display_h: 2400,
            top_package: Some("com.example.app".to_owned()),
            ime: GuestIme {
                state: "hidden".to_owned(),
                rect: None,
            },
            windows: vec![GuestWindow {
                id: 1,
                kind: WINDOW_TYPE_APPLICATION,
                layer: 1,
                active: true,
                focused: true,
                bounds: [0, 0, 1080, 2400],
                title: None,
            }],
            nodes: vec![GuestNode {
                key: 1,
                window_id: 1,
                window_type: WINDOW_TYPE_APPLICATION,
                window_layer: 1,
                package: Some("com.example.app".to_owned()),
                class: Some("android.widget.TextView".to_owned()),
                text: Some("Welcome".to_owned()),
                bounds: [0, 0, 500, 100],
                visible: true,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let t1 = 1_000_000_000;
        let (tree1, focus1, kb1) =
            map.map_tree(&plain_reply, (1080, 2400), 420, Rotation::Upright, t1);
        let look1 = Look {
            at: t1,
            focus: focus1,
            tree: &tree1,
            keyboard: kb1,
        };
        assert!(matches!(
            guard.look(&look1, t1, |_| true),
            Verdict::Clear(_)
        ));

        // 2. Password field appears, then is revealed (isPassword=false, inputType=0x91).
        let pw_reply = GuestTreeReply {
            generation: 1,
            display_w: 1080,
            display_h: 2400,
            top_package: Some("com.example.app".to_owned()),
            ime: GuestIme {
                state: "at".to_owned(),
                rect: Some([0, 1600, 1080, 2400]),
            },
            focused: Some(GuestFocusNode {
                key: 2,
                package: Some("com.example.app".to_owned()),
                class: Some("android.widget.EditText".to_owned()),
                editable: true,
                password: false,
                input_type: 0x91, // visible password
                focused: true,
                ..Default::default()
            }),
            windows: plain_reply.windows.clone(),
            nodes: vec![GuestNode {
                key: 2,
                window_id: 1,
                window_type: WINDOW_TYPE_APPLICATION,
                window_layer: 1,
                package: Some("com.example.app".to_owned()),
                class: Some("android.widget.EditText".to_owned()),
                text: Some("hunter2".to_owned()),
                password: false,
                input_type: 0x91,
                secret_len: Some(7),
                editable: true,
                focused: true,
                bounds: [100, 400, 900, 520],
                visible: true,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let t2 = 2_000_000_000;
        let (mut tree2, focus2, kb2) =
            map.map_tree(&pw_reply, (1080, 2400), 420, Rotation::Upright, t2);
        let look2 = Look {
            at: t2,
            focus: focus2,
            tree: &tree2,
            keyboard: kb2,
        };
        assert_eq!(
            guard.look(&look2, t2, |_| true),
            Verdict::Stop(GapCause::Secret)
        );
        guard.conceal(&mut tree2.nodes[0]);
        assert!(tree2.nodes[0].secure);
        assert_eq!(tree2.nodes[0].value, None);

        // 3. Helper disconnect -> observation_lost stops immediately.
        let t3 = 3_000_000_000;
        assert!(matches!(guard.observation_lost(t3), Verdict::Stop(_)));
        assert_eq!(guard.typing(t3), crate::backend::TextFocus::Unknown);
    }
}
