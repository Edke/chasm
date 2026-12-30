//! What an agent did on its worktree's device, as its command's card tells
//! it: what came of it with a picture of the screen then, which leads to
//! that moment on the device's timeline.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use chasm_client::{TimelineView, View};
use chasm_model::{Item, ItemBody, ItemId, ToolKind};
use chasm_protocol::{Topic, device_marked};
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, ObjectFit, RenderImage,
    SharedString, div, img, prelude::*, px,
};

use super::ChatView;
use crate::icons::{Icon, icon};
use crate::style::{self, Pressable as _, Typed as _};
use crate::sync::{Lease, SyncHub};

/// The card's height, in design pixels: the same before its picture comes.
const HEIGHT: f32 = 84.;

/// Whether this platform can show a device's screen.
pub fn has_devices(cx: &App) -> bool {
    cfg!(target_os = "macos") || cx.is_test()
}

/// What is known of a moment.
#[derive(Clone, Default)]
pub struct Then {
    pub still: MomentPicture,
    /// The crash that the last thing done by then led to, in words. The
    /// system reports it seconds late.
    pub crash: Option<gpui::SharedString>,
}

/// The picture of a moment.
#[derive(Clone, Default)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum MomentPicture {
    There(Arc<RenderImage>),
    /// It was left out of the recording on purpose, and why.
    KeptOut(gpui::SharedString),
    /// There is none, or not yet.
    #[default]
    None,
}

/// How it was on the device of the worktree at a path at a time of day, as
/// the app finds it. The windows are drawn again once more is known.
#[derive(Clone, Copy)]
pub struct DeviceMoments(pub fn(&str, u64, &mut App) -> Then);

impl gpui::Global for DeviceMoments {}

fn then(path: &str, wall_ms: u64, cx: &mut App) -> Then {
    match cx.try_global::<DeviceMoments>().copied() {
        Some(DeviceMoments(then)) => then(path, wall_ms, cx),
        None => Then::default(),
    }
}

/// The chat asks its host to show its worktree's device as it was at a time
/// of day, in milliseconds since the Unix epoch.
pub struct ShowOnDevice(pub u64);

impl EventEmitter<ShowOnDevice> for ChatView {}

/// Whether devices are turned on. While they are off nothing in a chat leads
/// to them, and no turn is searched for what was done on one. They always
/// are for a chat on a server: devices are of the machine Chasm runs on.
pub(super) struct Devices {
    topic: Option<Lease>,
    on: bool,
    /// When the turn of each reply that was asked for last used the device,
    /// until the chat's items change.
    moments: RefCell<HashMap<ItemId, Option<u64>>>,
}

impl Devices {
    /// Those of the machine of `hub`, the chat's own.
    pub fn follow(hub: &Entity<SyncHub>, cx: &mut Context<ChatView>) -> Self {
        let here = hub.read(cx).host().is_local();
        let topic = (here && has_devices(cx))
            .then(|| hub.update(cx, |hub, cx| hub.acquire(Topic::Devices {}, cx)));
        if let Some(topic) = &topic {
            cx.observe(topic.cell(), |chat, _, cx| {
                if chat.devices.read(&chat.hub, cx) {
                    // Cards take the place of what the commands printed.
                    chat.list.remeasure();
                    cx.notify();
                }
            })
            .detach();
        }
        let mut devices = Self {
            topic,
            on: false,
            moments: RefCell::default(),
        };
        devices.read(hub, cx);
        devices
    }

    /// The chat's items changed.
    pub fn items_changed(&mut self) {
        self.moments.get_mut().clear();
    }

    /// Hears chasmd's word on it. Whether it is another.
    fn read(&mut self, hub: &Entity<SyncHub>, cx: &App) -> bool {
        let view = (self.topic.as_ref()).and_then(|topic| hub.read(cx).view(topic));
        let on = matches!(view, Some((View::Devices(all), _)) if all.enabled);
        std::mem::replace(&mut self.on, on) != on
    }
}

/// The commands of `chasm device` after which the screen says something.
const SEEN: [&str; 18] = [
    "look",
    "screenshot",
    "tap",
    "type",
    "press",
    "scroll",
    "swipe",
    "back",
    "home",
    "rotate",
    "fold",
    "unfold",
    "open-url",
    "wait",
    "launch",
    "reset",
    "install",
    "open",
];

/// Those of them that only show what is there.
const LOOKS: [&str; 4] = ["look", "screenshot", "install", "open"];

/// The exit code of a command that found no device to use.
const NO_DEVICE: u8 = 7;

/// Whether `command` has one of them in it. Whether that ran, only its
/// answer tells.
fn uses_device(command: &str) -> bool {
    runs(command, |verb| SEEN.contains(&verb))
}

/// Whether `command` does something to an app.
fn acts(command: &str) -> bool {
    runs(command, |verb| {
        SEEN.contains(&verb) && !LOOKS.contains(&verb)
    })
}

/// Whether `command` runs a command of `chasm device` that is `one`.
fn runs(command: &str, one: impl Fn(&str) -> bool) -> bool {
    // Quoted text may look like more commands, which does no harm: they
    // have no answer.
    command.split(['|', ';', '&', '\n']).any(|part| {
        let mut words = part.split_whitespace();
        words
            .by_ref()
            .find(|word| *word == "chasm" || word.ends_with("/chasm"))
            .is_some()
            && words.next() == Some("device")
            && words.next().is_some_and(&one)
    })
}

/// Whether what was expected came, from the line that tells of it, such as
/// `Expected "Home": yes.` `within` is how long was waited for it, such as
/// `3 s`.
fn came(line: &str, within: Option<&str>) -> String {
    let what = |end: &str| line.strip_prefix("Expected ")?.strip_suffix(end);
    let (what, held) = match (what(": yes."), what(": no.")) {
        (Some(what), _) => (what, true),
        (_, Some(what)) => (what, false),
        _ => return line.to_owned(),
    };
    let limit = |word: &str| within.map_or(String::new(), |time| format!(" {word} {time}"));
    match (what.strip_suffix("\" gone"), held) {
        (Some(what), true) => format!("{what}\" is gone"),
        (Some(what), false) => format!("{what}\" is still there{}", limit("after")),
        (None, true) => format!("{what} appeared"),
        (None, false) => format!("{what} didn't appear{}", limit("within")),
    }
}

/// Takes from `says` the sentence that tells an agent that what it expected
/// didn't come, for [`came`] tells the user. Gives how long was waited.
fn take_wait(says: &mut String) -> Option<String> {
    let (before, after) = says.split_once(" didn't come within ")?;
    let (time, rest) = after.split_once(" s.")?;
    let begins = before.rfind(". ").map_or(0, |at| at + 2);
    let time = format!("{time} s");
    *says = format!("{}{}", &before[..begins], rest.trim_start())
        .trim_end()
        .to_owned();
    Some(time)
}

/// When the last device command that `item` ran was done, if one was.
fn done_at(item: &Item) -> Option<u64> {
    done(item).map(|(at, ..)| at)
}

/// The same, whether it [`acts`], and what was said of it.
fn done(item: &Item) -> Option<(u64, bool, Report)> {
    let ItemBody::ToolCall {
        tool: ToolKind::Bash,
        input,
        result: Some(result),
        ended_ms: Some(ended),
        ..
    } = &item.body
    else {
        return None;
    };
    let command = input.get("command")?.as_str()?;
    if !uses_device(command) {
        return None;
    }
    let report = Report::of(&result.preview)?;
    Some(((*ended).max(0) as u64, acts(command), report))
}

/// When the last device command of the turn that `reply` ends was done.
fn last_of_turn(view: &TimelineView, reply: &Item) -> Option<u64> {
    let turn = reply.turn?;
    let pos = view.get(&reply.id)?.pos;
    (view.rows.range(..pos).rev())
        .map(|(_, row)| &row.item)
        .take_while(|item| item.turn.is_none_or(|t| t == turn))
        .find_map(done_at)
}

/// What a device command said, in short.
#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    says: String,
    failed: bool,
    /// What was expected, and whether it came.
    expected: Option<(String, bool)>,
    /// How long was waited in vain for that.
    waited: Option<String>,
    /// The first error logged since.
    error: Option<String>,
}

impl Report {
    /// The last there is in what a script printed: the screen is shown as
    /// it was at the end. `None` if no command in it had a device.
    fn of(output: &str) -> Option<Self> {
        let mut lines = output.lines();
        let mut last = None;
        while let Some(line) = lines.next() {
            if let Some(marked) = device_marked(line) {
                last = Some((marked, lines.clone()));
            }
        }
        let ((exit, says), lines) = last.filter(|((exit, _), _)| *exit != NO_DEVICE)?;
        let mut lines = lines.map(str::trim).filter(|l| !l.is_empty());
        let mut report = Report {
            says: says.trim().to_owned(),
            failed: exit != 0,
            ..Self::default()
        };
        // A look begins with the app and how to read what follows.
        if let Some((app, _)) = report.says.split_once(". Quoted text is the app's") {
            report.says = format!("Looked at {app}");
        }
        while let Some(line) = lines.next() {
            if line.starts_with("Expected ") && report.expected.is_none() {
                report.expected = Some((line.to_owned(), line.ends_with(": yes.")));
            } else if line == "Errors since the action began:" {
                report.error = lines.next().map(|l| l.trim_matches('"').to_owned());
                break;
            }
        }
        if report.expected.is_some() {
            report.waited = take_wait(&mut report.says);
        }
        Some(report)
    }

    /// Has the crash the command led to take the place of what it said.
    fn crashed(&mut self, crash: &str) {
        self.says = crash.to_owned();
        self.failed = true;
        // It is among the errors where the report came in time.
        self.error.take_if(|e| e.contains(" crashed: "));
    }
}

impl ChatView {
    /// When the turn that `reply` ends last used the device, if it did.
    pub(super) fn device_moment(&self, reply: &Item, cx: &App) -> Option<u64> {
        if !self.devices.on {
            return None;
        }
        if let Some(at) = self.devices.moments.borrow().get(&reply.id) {
            return *at;
        }
        let at = last_of_turn(self.view(self.hub.read(cx), &reply.scope)?, reply);
        let mut moments = self.devices.moments.borrow_mut();
        moments.insert(reply.id.clone(), at);
        at
    }

    /// The result of the device command that `item` is, above its output if
    /// that is open.
    pub(super) fn device_result(&self, item: &Item, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.devices.on {
            return None;
        }
        let (at, acted, mut report) = done(item)?;
        let then = self
            .worktree()
            .map(|w| then(&w.path, at, cx))
            .unwrap_or_default();
        // The system's report can come after the command's answer.
        let crash = then.crash.filter(|_| acted);
        if let Some(crash) = &crash {
            report.crashed(crash);
        }
        // The action went as asked where only what was expected of it didn't
        // come.
        let failed = crash.is_some() || report.failed && report.waited.is_none();
        let tip: SharedString = match &then.still {
            MomentPicture::KeptOut(why) => {
                format!("{why}. Click to look back at this moment").into()
            }
            _ => "Look back at this moment on the device".into(),
        };
        let picture = match then.still {
            MomentPicture::There(image) => img(image)
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            other => icon(
                match other {
                    MomentPicture::KeptOut(_) => Icon::Lock,
                    _ => Icon::Device,
                },
                style::icon::I14,
            )
            .text_color(style::faint())
            .into_any_element(),
        };
        let line = |text: String, color| {
            div()
                .w_full()
                .truncate()
                .text_color(color)
                .child(SharedString::from(text))
        };
        let good = |good| if good { style::run() } else { style::fail() };
        Some(
            div()
                .id("device-result")
                .debug_selector(|| "device-result".into())
                .h(style::r(HEIGHT))
                .px(style::space::S10)
                .py(style::space::S6)
                .flex()
                .items_center()
                .gap(style::space::S12)
                .border_t_1()
                .border_color(style::border())
                .cursor_pointer()
                .tinted()
                .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| cx.emit(ShowOnDevice(at))))
                .child(
                    div()
                        .flex_none()
                        .h_full()
                        .w(style::r(56.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(style::radius::R4)
                        .overflow_hidden()
                        .border(px(1.))
                        .border_color(style::border())
                        .bg(style::well())
                        .child(picture),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .ty(style::ty::LABEL)
                        .children((!report.says.is_empty()).then(|| {
                            let color = if failed { style::fail() } else { style::text() };
                            line(report.says, color)
                        }))
                        .children(report.expected.map(|(says, held)| {
                            line(came(&says, report.waited.as_deref()), good(held))
                        }))
                        .children(report.error.map(|says| line(says, style::fail()))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(command: &str, output: &str) -> Option<String> {
        let item = Item {
            body: ItemBody::ToolCall {
                tool: ToolKind::Bash,
                name: "Bash".into(),
                input: serde_json::json!({ "command": command }),
                result: Some(chasm_model::ToolResult {
                    outcome: chasm_model::ToolOutcome::Success,
                    preview: output.into(),
                    full: None,
                    patch: Vec::new(),
                    exit_code: None,
                    images: Vec::new(),
                }),
                ended_ms: Some(1000),
                live_tail: None,
            },
            ..super::super::tests::reply(1, "", chasm_model::ItemStatus::Complete).item
        };
        done(&item).map(|(.., report)| report.says)
    }

    #[test]
    fn a_card_tells_what_the_last_device_command_said() {
        let both = "chasm device install \"$app\" && chasm device launch X; echo \"exit $?\"";
        let out = "[device] Installed X\n[device 11] X crashed.\nexit 11\n";
        assert_eq!(ran(both, out).as_deref(), Some("X crashed."));
        assert!(Report::of(out).unwrap().failed);
        // The install failed, and said so in its own way.
        assert_eq!(ran(both, "Error: the app isn't signed\nexit 1\n"), None);
        for (command, output) in [
            ("chasm device tap --help", "Tap an element\n"),
            (
                "echo 'now; chasm device tap e1'",
                "now; chasm device tap e1\n",
            ),
            ("chasm device tap e1 | tail -1", "The keyboard is gone.\n"),
            // There was no device to show.
            ("chasm device look", "[device 7] It is closed.\n"),
            // Another's answer, read from a file.
            ("cat log", "[device] Done.\n"),
        ] {
            assert_eq!(ran(command, output), None, "{command}");
        }
        let each = "for e in e1 e2; do chasm device tap $e; done | tail -20";
        assert_eq!(
            ran(each, "[device] Done.\n[device 4] Gone.\n").as_deref(),
            Some("Gone.")
        );
    }
}
