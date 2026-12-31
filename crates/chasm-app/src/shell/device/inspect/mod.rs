//! Pointing at something on the device's screen to get the code that made
//! it. The picture is held still while the user looks for it and writes a
//! note, and the app goes on: nothing here reaches the device, or takes
//! control of it, but for launching an app again when the user says so.

mod note;
mod sending;
#[cfg(all(test, unix))]
mod tests;
mod view;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chasm_protocol::ctl::{Request, Response};
use chasm_protocol::{
    DeviceInput, DeviceInspection, DeviceOutcome, DevicePlace, DeviceReport, DeviceUse, DeviceVerb,
    SendMode, WorktreeRef,
};
use gpui::{
    App, AppContext as _, Bounds, Context, Focusable as _, KeyDownEvent, Pixels, Point,
    RenderImage, SharedString, Task, Window,
};

use chasm_core::channel::ChannelPaths;

use super::geometry::Shape;
use super::still::Still;
use super::{DeviceEvent, DevicePane};
use crate::style;
use sending::Note;

/// How long the app's screen may take to be told.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long an app may take to be launched and come to rest.
const LAUNCH: Duration = Duration::from_secs(90);
/// How often it is asked again because the screen moved meanwhile.
const TRIES: u8 = 3;

pub(super) struct Inspector {
    on: Option<Inspection>,
    /// It is to begin with the next picture.
    pub soon: bool,
    note: Note,
    /// Counts what is asked, so that a late answer isn't taken for another's.
    asked: u64,
    /// Where the pane draws the screen, in the window.
    room: Rc<Cell<Bounds<Pixels>>>,
}

/// What is looked at.
struct Inspection {
    still: Still,
    shape: Shape,
    screen: Screen,
    /// The part the pointer is on.
    hovered: Option<usize>,
    chosen: Option<Chosen>,
    /// Things were elsewhere each time the app told what is on the screen.
    moving: bool,
}

enum Screen {
    Reading {
        tries: u8,
        pictures: u64,
        /// What was told the time before.
        before: Option<Box<DeviceInspection>>,
    },
    Read(Box<DeviceInspection>),
    /// Its app is launched again.
    Launching,
    Failed(SharedString),
}

struct Chosen {
    part: usize,
    /// Its place in the picture, in the picture's pixels.
    area: [u32; 4],
    /// Its picture as it is drawn, once it is made.
    crop: Option<Arc<RenderImage>>,
    /// Makes it, unless another part is chosen before.
    _crops: Task<()>,
}

impl Inspector {
    pub fn new(cx: &mut App) -> Self {
        Self {
            on: None,
            soon: false,
            note: Note::new(super::super::browser::editor(3, style::ty::UI, cx)),
            asked: 0,
            room: Rc::default(),
        }
    }

    /// Lets go of what the window keeps for it, as the pane goes.
    pub fn release(&mut self, cx: &mut App) {
        drop_crop(self.on.take().and_then(|on| on.chosen), cx);
    }
}

impl Inspection {
    /// Whether what is on the screen is about to be known.
    fn is_reading(&self) -> bool {
        matches!(self.screen, Screen::Reading { .. } | Screen::Launching)
    }

    /// The app whose views would be linked to code if Chasm launched it.
    /// Those that come with the system have none in a project.
    fn launchable(&self) -> Option<&str> {
        let screen = self.screen().filter(|screen| screen.outside)?;
        (screen.app.as_deref()).filter(|app| !app.starts_with("com.apple."))
    }

    fn screen(&self) -> Option<&DeviceInspection> {
        match &self.screen {
            Screen::Read(screen) => Some(screen),
            _ => None,
        }
    }
}

/// Lets go of a crop's place in the window's atlas.
fn drop_crop(chosen: Option<Chosen>, cx: &mut App) {
    if let Some(image) = chosen.and_then(|c| c.crop) {
        // A window being updated rejoins the app's window list after dispatch.
        cx.defer(move |cx| cx.drop_image(image, None));
    }
}

/// Has chasmd do `verb` for the user, on the device of `worktree`.
fn ask(
    paths: &ChannelPaths,
    worktree: WorktreeRef,
    verb: DeviceVerb,
    patience: Duration,
) -> Result<Box<DeviceReport>, String> {
    let ask = Request::Device(Box::new(DeviceUse {
        worktree: Some(worktree),
        from: None,
        verb,
    }));
    let session = chasm_client::ctl::Session::connect(paths)
        .and_then(|session| session.request_with_timeout(&ask, patience));
    match session {
        Ok(Response::Device(report)) => Ok(report),
        Ok(Response::Error(why)) => Err(why),
        Ok(_) => Err("chasmd gave another answer.".to_owned()),
        Err(why) => Err(format!("chasmd didn't answer: {why}")),
    }
}

impl DevicePane {
    /// Whether the pane holds the screen still for the user to point at. No
    /// input reaches the device meanwhile.
    pub(super) fn inspecting(&self) -> bool {
        self.inspector.on.is_some()
    }

    /// Why the screen can't be inspected now.
    pub(super) fn inspect_blocked(&self) -> Option<&'static str> {
        (!self.inspecting() && !self.phase().is_live())
            .then_some("There is no running device here to inspect.")
    }

    pub(super) fn toggle_inspecting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspecting() {
            return self.stop_inspecting(window, cx);
        }
        // Pressed again before there was a picture to hold.
        if std::mem::take(&mut self.inspector.soon) || self.inspect_blocked().is_some() {
            return;
        }
        if self.looking_back() {
            self.go_live(cx);
        }
        self.leave_live(cx);
        window.focus(&self.focus, cx);
        self.inspector.soon = true;
        self.inspect_soon(cx);
    }

    /// Holds the screen once the picture of it is one of now.
    pub(super) fn inspect_soon(&mut self, cx: &mut Context<Self>) {
        if self.inspector.soon && !self.frames.is_behind() {
            self.inspector.soon = false;
            self.read_screen(1, None, cx);
        }
    }

    /// Holds the newest picture and asks the app what is on it.
    fn read_screen(
        &mut self,
        tries: u8,
        before: Option<Box<DeviceInspection>>,
        cx: &mut Context<Self>,
    ) {
        self.frames.take();
        let Some(still) = self.frames.still() else {
            return;
        };
        let shape = self.drawn_shape();
        self.inspector.asked += 1;
        let asked = self.inspector.asked;
        let screen = Screen::Reading {
            tries,
            pictures: self.frames.pictures(),
            before,
        };
        let last = self.inspector.on.replace(Inspection {
            still,
            shape,
            screen,
            hovered: None,
            chosen: None,
            moving: false,
        });
        self.inspector.note.renew();
        drop_crop(last.and_then(|on| on.chosen), cx);
        cx.notify();
        let (paths, worktree) = (self.paths.clone(), self.worktree.clone());
        let answer = cx.background_spawn(async move {
            let report = ask(&paths, worktree, DeviceVerb::Inspect {}, PATIENCE)?;
            match report.inspection {
                Some(screen) => Ok(screen),
                None => Err(format!("{} {}", report.message, report.next)),
            }
        });
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| this.told_screen(asked, answer, cx));
        })
        .detach();
    }

    fn told_screen(
        &mut self,
        asked: u64,
        answer: Result<Box<DeviceInspection>, String>,
        cx: &mut Context<Self>,
    ) {
        // A picture may wait to be drawn.
        self.frames.take();
        let now = self.frames.pictures();
        let Some(on) = (self.inspector.on.as_mut()).filter(|_| self.inspector.asked == asked)
        else {
            return;
        };
        let Screen::Reading {
            tries,
            pictures,
            before,
        } = &on.screen
        else {
            return;
        };
        match answer {
            Ok(screen) => {
                // Something may turn or blink for ever where all else rests.
                let rests = now == *pictures
                    || (before.as_ref()).is_some_and(|before| before.parts == screen.parts);
                if !rests && *tries < TRIES {
                    let tries = tries + 1;
                    return self.read_screen(tries, Some(screen), cx);
                }
                on.moving = !rests;
                on.screen = Screen::Read(screen);
            }
            Err(why) => {
                on.screen = Screen::Failed(crate::fmt::capitalised(why.trim()).into());
            }
        }
        cx.notify();
    }

    /// Asks again, for what the screen shows by now.
    fn inspect_again(&mut self, cx: &mut Context<Self>) {
        if self.phase().is_live() {
            self.read_screen(1, None, cx);
        }
    }

    /// Whether the user can have the app on the screen launched by Chasm.
    fn can_launch(&self, on: &Inspection) -> bool {
        on.launchable().is_some() && self.phase().is_live() && self.inspector.note.is_idle()
    }

    /// Launches the app on the screen as Chasm does, and inspects it then.
    fn launch_again(&mut self, cx: &mut Context<Self>) {
        if !(self.inspector.on.as_ref()).is_some_and(|on| self.can_launch(on)) {
            return;
        }
        let Some(on) = &mut self.inspector.on else {
            return;
        };
        let Some(bundle) = on.launchable().map(str::to_owned) else {
            return;
        };
        on.screen = Screen::Launching;
        on.hovered = None;
        drop_crop(on.chosen.take(), cx);
        self.inspector.asked += 1;
        let asked = self.inspector.asked;
        cx.notify();
        let (paths, worktree) = (self.paths.clone(), self.worktree.clone());
        let answer = cx.background_spawn(async move {
            let verb = DeviceVerb::Act {
                input: DeviceInput::Launch {
                    bundle,
                    args: Vec::new(),
                    env: Default::default(),
                },
                expect: None,
                limit_ms: None,
            };
            let report = ask(&paths, worktree, verb, LAUNCH)?;
            match report.outcome {
                // One that never rests has been launched all the same.
                DeviceOutcome::Done | DeviceOutcome::Unmet | DeviceOutcome::Unsure => Ok(()),
                _ => Err(report.message),
            }
        });
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| this.told_launch(asked, answer, cx));
        })
        .detach();
    }

    fn told_launch(&mut self, asked: u64, answer: Result<(), String>, cx: &mut Context<Self>) {
        let Some(on) = (self.inspector.on.as_mut()).filter(|_| self.inspector.asked == asked)
        else {
            return;
        };
        match answer {
            Ok(()) => self.read_screen(1, None, cx),
            Err(why) => {
                on.screen = Screen::Failed(crate::fmt::capitalised(why.trim()).into());
                cx.notify();
            }
        }
    }

    pub(super) fn stop_inspecting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_keys = self.focus.contains_focused(window, cx);
        self.end_inspection(cx);
        if had_keys {
            window.focus(&self.focus, cx);
        }
    }

    /// Ends it as the device goes, wherever the keyboard is.
    pub(super) fn end_inspection(&mut self, cx: &mut Context<Self>) {
        self.inspector.soon = false;
        let Some(on) = self.inspector.on.take() else {
            return;
        };
        self.inspector.asked += 1;
        self.inspector.note.renew();
        drop_crop(on.chosen, cx);
        self.inspector.note.editor.update(cx, |e, cx| {
            e.set_read_only(false, cx);
            e.set_text("", cx);
        });
        cx.notify();
    }

    /// Gives the pane the keys of the note's field once that is gone, which
    /// can be ended from where there is no window.
    pub(super) fn keep_keys(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.inspecting()
            && self
                .inspector
                .note
                .editor
                .focus_handle(cx)
                .is_focused(window)
        {
            window.focus(&self.focus, cx);
        }
    }

    /// The part of the screen at a place in the window.
    fn part_at(&self, at: Point<Pixels>) -> Option<usize> {
        let placed = self.placed.get()?;
        let screen = self.inspector.on.as_ref()?.screen()?;
        let on_screen = placed.screen.contains(&at);
        let at = placed.to_device(at);
        on_screen.then(|| screen.at(at.x, at.y)).flatten()
    }

    pub(super) fn inspect_hover(&mut self, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let part = at.and_then(|at| self.part_at(at));
        if let Some(on) = &mut self.inspector.on
            && on.hovered != part
        {
            on.hovered = part;
            cx.notify();
        }
    }

    pub(super) fn inspect_press(
        &mut self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.part_at(at) {
            Some(part) => self.choose_part(part, window, cx),
            None => self.choose_none(window, cx),
        }
    }

    fn choose_part(&mut self, part: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(on) = &mut self.inspector.on else {
            return;
        };
        let Some(screen) = on.screen().filter(|s| part < s.parts.len()) else {
            return;
        };
        if !self.inspector.note.is_idle() {
            return;
        }
        let [wide, _] = screen.size;
        let density = on.still.width as f32 / (wide.max(1) as f32);
        let area = note::region(screen, part).map(|v| (v * density).round() as u32);
        // A whole screen has millions of pixels.
        let still = on.still.clone();
        let drawn = cx.background_spawn(async move { Some(super::drawable(&still.crop(area)?)) });
        let crops = cx.spawn(async move |this, cx| {
            let drawn = drawn.await;
            let _ = this.update(cx, |this, cx| {
                let on = this.inspector.on.as_mut();
                if let Some(chosen) = on.and_then(|on| on.chosen.as_mut()) {
                    chosen.crop = drawn;
                    cx.notify();
                }
            });
        });
        let before = on.chosen.replace(Chosen {
            part,
            area,
            crop: None,
            _crops: crops,
        });
        self.inspector.note.error = None;
        drop_crop(before, cx);
        window.focus(&self.inspector.note.editor.focus_handle(cx), cx);
        cx.notify();
    }

    /// Goes back to pointing. The note's text stays.
    fn choose_none(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(on) = &mut self.inspector.on else {
            return;
        };
        if !self.inspector.note.is_idle() {
            return;
        }
        self.inspector.note.error = None;
        let before = on.chosen.take();
        drop_crop(before, cx);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Takes the keys of the pane while it inspects. Whether `event` is one
    /// of them.
    pub(super) fn inspect_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(on) = &self.inspector.on else {
            return false;
        };
        let key = &event.keystroke;
        let chosen = on.chosen.is_some();
        match key.key.as_str() {
            _ if self.inspector.note.editor.read(cx).is_composing() => return false,
            "escape" if !key.modifiers.modified() => match chosen {
                _ if event.is_held || !self.inspector.note.is_idle() => {}
                true => self.choose_none(window, cx),
                false => self.stop_inspecting(window, cx),
            },
            "enter"
                if chosen
                    && key.modifiers.secondary(cx)
                    && !key.modifiers.shift
                    && !key.modifiers.alt =>
            {
                if !event.is_held {
                    self.send_note(SendMode::Steer, window, cx);
                }
            }
            "enter"
                if chosen
                    && key.modifiers.alt
                    && !key.modifiers.secondary(cx)
                    && !key.modifiers.shift =>
            {
                if !event.is_held {
                    self.send_note(SendMode::Queue, window, cx);
                }
            }
            _ => return false,
        }
        true
    }

    fn open_place(&self, place: &DevicePlace, cx: &mut Context<Self>) {
        cx.emit(DeviceEvent::Source(place.file.clone(), place.line));
    }
}
