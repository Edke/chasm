//! The device of a worktree, live beside its chats: its screen as the
//! device's shim draws it, and the user's touches and keys on their way
//! back.
//!
//! The pane talks to the shim directly ([`link`]) and gets its picture from
//! the shim's frame service ([`frames`]). Which device a worktree has, and
//! whether it is still to start, is told to it as a [`Lease`].
//!
//! The picture is an iOS Simulator's, so only macOS has the pane.

mod beside;
mod fitting;
mod follow;
mod frames;
mod geometry;
mod gesture;
#[cfg(target_os = "macos")]
mod glass;
mod inspect;
mod kept;
mod keys;
mod lease;
mod line;
mod link;
mod links;
mod make;
mod marks;
mod opened;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod over;
mod own;
#[cfg(all(test, unix))]
mod own_tests;
mod phase;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod relay;
mod replace;
mod rim;
mod still;
#[cfg(all(test, unix))]
mod tests;
mod text;
mod timeline;
mod unasked;
mod view;
mod way;
#[cfg(all(test, unix))]
mod way_tests;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::Read as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chasm_core::channel::ChannelPaths;
use chasm_device_protocol::{
    Actor, Availability, Button, Capabilities, DeviceState, Features, Fold, InputEvent, MAX_TEXT,
    Orientation, Press, Refusal, Request, TypedText, run,
};
use chasm_model::SessionId;
use chasm_protocol::{DevicePlatform, WorktreeRef};
use gpui::{
    App, ClipboardItem, Context, EventEmitter, FocusHandle, KeyBinding, KeyDownEvent, KeyUpEvent,
    ModifiersChangedEvent, RenderImage, SharedString, Subscription, Task, Window, actions,
};

pub(super) use beside::Devices;
use fitting::Fitting;
use frames::Frames;
use geometry::{Placed, Shape};
use gesture::Gestures;
use inspect::Inspector;
use kept::Kept;
use keys::Keys;
use lease::{Card, Lease, Offer, Told, Tone};
pub(crate) use lease::{Kind, Mark as DeviceMark};
use line::Following;
use link::{Link, News};
pub(super) use opened::Opened;
pub(crate) use own::has_devices;
use phase::{Connection, Phase};
pub(crate) use replace::{ReplaceDevice, ReplaceEvent, Replaced, init as init_replace};
use rim::Seen;
use text::Preedit;
pub(crate) use timeline::then;
use timeline::{MomentNote, Timeline};
use way::Way;

actions!(device, [Leave, SendNote]);

/// The pane's key context.
pub(super) const KEY_CONTEXT: &str = "Device";
/// Gives the device back to agents, if the user has control, and the keyboard
/// back to the chat. Esc alone is the device's.
const LEAVE_KEY: &str = "shift-escape";
/// How long a button of the pane holds the device's.
const PRESS: Duration = Duration::from_millis(60);
/// How long a complaint about input isn't repeated.
const COMPLAINT: Duration = Duration::from_secs(4);

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(LEAVE_KEY, Leave, Some(KEY_CONTEXT)),
        KeyBinding::new("enter", SendNote, Some("DeviceNoteCard > Editor")),
    ]);
}

/// What the pane asks of the window.
#[derive(Clone, Debug, PartialEq)]
enum DeviceEvent {
    /// Puts the pane away. The device stays as it is.
    Hide,
    Take(Offer),
    /// The keyboard goes back to the chat.
    Leave,
    /// A screenshot for the next message of the chat it was taken for: a PNG,
    /// and its file's name.
    Attach(Option<SessionId>, Vec<u8>, String),
    /// The user keeps the control an agent asked for.
    Decline,
    /// Asks to show it over the tabs, or back beside the chat.
    Maximise(bool),
    /// Something the user asked for is done.
    Done(SharedString),
    Failed(SharedString),
    /// Shows the turn of an agent of `session` that was going on at a time
    /// of day, or the files it changed.
    Turn {
        session: String,
        wall_ms: u64,
        files: bool,
    },
    /// A moment for the next message of the chat it was chosen for.
    Send(Option<SessionId>, Box<MomentNote>),
    /// Shows a file of the worktree's in Chasm's viewer, at a line.
    Source(String, Option<u32>),
    /// The note on what was inspected is in the chat.
    NoteSent,
}

/// The most read of a screenshot's file.
const MAX_SHOT: u64 = 64 * 1024 * 1024;
const SHOT_LOST: &str = "The screenshot couldn't be read. Take it again.";

/// What a screenshot is taken for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shot {
    /// For the chat beside the pane when it was asked for.
    Attach(Option<SessionId>),
    Copy,
}

/// The menu that is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Menu {
    More,
    /// The features that are off, a level into it.
    Off,
}

/// A device that the side button put to sleep.
struct Locked {
    /// Since when the pictures are counted, and how many there were by then.
    since: Instant,
    pictures: u64,
    /// It has gone dark.
    settled: bool,
}

impl Locked {
    /// How long iOS takes at most to go dark.
    const SETTLES: Duration = Duration::from_millis(2000);
    /// While it sleeps no more than its clock changes, now and then. This many
    /// pictures within this time are of a screen in use.
    const MOVES: (u64, Duration) = (8, Duration::from_millis(1000));

    fn new(pictures: u64) -> Self {
        Self {
            since: Instant::now(),
            pictures,
            settled: false,
        }
    }

    /// Whether it is awake, as there were so many `pictures` by `now`.
    fn wakes(&mut self, pictures: u64, now: Instant) -> bool {
        let over = now.saturating_duration_since(self.since);
        if !self.settled {
            if over >= Self::SETTLES {
                (self.since, self.pictures, self.settled) = (now, pictures, true);
            }
            return false;
        }
        if over > Self::MOVES.1 {
            (self.since, self.pictures) = (now, pictures);
            return false;
        }
        pictures - self.pictures >= Self::MOVES.0
    }
}

/// Only the shell of the machine Chasm runs on has these, so the hub and the
/// actions they use are the local ones.
struct DevicePane {
    paths: ChannelPaths,
    /// Whose device it is.
    worktree: WorktreeRef,
    focus: FocusHandle,
    lease: Lease,
    told: Told,
    link: Option<Link>,
    connection: Connection,
    features: Features,
    state: Option<DeviceState>,
    /// Requests for what the user copies.
    copies: Vec<u64>,
    timeline: Timeline,
    frames: Frames,
    fitting: Fitting,
    /// What the screen shows until there is what is to be shown.
    kept: Option<Kept>,
    /// Until when that may be waited for.
    waits: Option<Task<()>>,
    inspector: Inspector,
    /// The last shape known, kept so the outline stays as it is while
    /// nothing says what the screen is.
    shape: Shape,
    /// The known upright shapes of this device's screens, by screen ID.
    screens: HashMap<u32, Shape>,
    /// The model that is of.
    shape_of: SharedString,
    way: Way,
    /// Where the screen was painted last.
    placed: Rc<Cell<Option<Placed>>>,
    gestures: Gestures,
    keys: Keys,
    preedit: Option<Preedit>,
    /// What agents do on it.
    following: Following,
    /// Whether the pane is laid out in a window that can be seen.
    shown: bool,
    menu: Option<Menu>,
    shots: HashMap<u64, Shot>,
    next_req: u64,
    /// The side button put it to sleep, and nothing woke it since.
    locked: Option<Locked>,
    /// The name of the agent in control.
    agent: Option<SharedString>,
    /// The chat beside the pane, which notes go to, and its title.
    chat: Option<(SessionId, SharedString)>,
    /// Whether the chat beside the pane currently has a running turn.
    chat_working: bool,
    /// The name of the agent that asks for control.
    asks: Option<SharedString>,
    /// The news of the device are shown.
    newsy: bool,
    /// The run whose news the user has read.
    read: Option<String>,
    /// It covers the tabs.
    maximised: bool,
    /// The window draws something over it that no layer may be over.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    covered: bool,
    complained: Option<(SharedString, Instant)>,
    hears: Option<Task<()>>,
    wheel: Option<Task<()>>,
    /// Draws now and then while time alone changes what is said.
    ticks: Option<Task<()>>,
    _draws: Task<()>,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<DeviceEvent> for DevicePane {}

impl DevicePane {
    fn new(
        paths: ChannelPaths,
        worktree: WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let path = worktree.path.clone();
        // One is enough: drawing takes the newest there is.
        let (changed, heard) = async_channel::bounded(1);
        let draws = cx.spawn(async move |this, cx| {
            while heard.recv().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        });
        let subscriptions = [
            cx.on_blur(&focus, window, |this, window, cx| {
                this.let_go(cx);
                // Told before the frame is over, when a notification asks
                // for no other.
                cx.defer_in(window, |_, _, cx| cx.notify());
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.let_go(cx)
                }
            }),
        ];
        cx.on_release(|this, cx| {
            this.inspector.release(cx);
            this.frames.leave(cx);
        })
        .detach();
        Self {
            paths,
            worktree,
            focus,
            lease: Lease::Held(Card::default()),
            told: Told::default(),
            link: None,
            connection: Connection::Connecting,
            features: Features::EMPTY,
            state: None,
            copies: Vec::new(),
            timeline: Timeline::new(changed.clone(), path),
            frames: Frames::new(changed),
            fitting: Fitting::default(),
            kept: None,
            waits: None,
            inspector: Inspector::new(cx),
            shape: Shape::PHONE,
            screens: HashMap::new(),
            shape_of: SharedString::default(),
            way: Way::default(),
            placed: Rc::default(),
            gestures: Gestures::default(),
            keys: Keys::default(),
            preedit: None,
            following: Following::default(),
            shown: false,
            menu: None,
            shots: HashMap::new(),
            next_req: 1,
            locked: None,
            agent: None,
            chat: None,
            chat_working: false,
            asks: None,
            newsy: false,
            read: None,
            maximised: false,
            covered: false,
            complained: None,
            hears: None,
            wheel: None,
            ticks: None,
            _draws: draws,
            _subscriptions: subscriptions,
        }
    }

    fn set_lease(&mut self, lease: Lease, cx: &mut Context<Self>) {
        let lease = match (lease, self.lease.target()) {
            // chasmd looks at a device that runs once more, and hasn't found
            // its shim yet. This window has.
            (Lease::Held(card), Some(_))
                if card.tone == Tone::Busy
                    && matches!(self.lease, Lease::Running(_))
                    && self.connection == Connection::Up =>
            {
                self.lease.clone()
            }
            // Its picture stays.
            (Lease::Held(card), Some(target)) if card.tone == Tone::Busy => {
                Lease::Early(target.clone(), card)
            }
            (lease, _) => lease,
        };
        if self.lease == lease {
            return;
        }
        let (before, target) = (self.lease.target().cloned(), lease.target().cloned());
        let running = self.target().cloned();
        self.lease = lease;
        if before != target {
            self.end_inspection(cx);
            self.disconnect(cx);
            if let Some(target) = target {
                match Link::open(&self.paths, &target, self.shown) {
                    Ok((link, news)) => {
                        self.link = Some(link);
                        self.hears = Some(cx.spawn(async move |this, cx| {
                            while let Ok(news) = news.recv().await {
                                if this.update(cx, |this, cx| this.hear(news, cx)).is_err() {
                                    return;
                                }
                            }
                        }));
                    }
                    Err(why) => self.connection = Connection::Unfit(why.into()),
                }
            }
        }
        // There is nothing to look back on before it can be used, and no run
        // left of one that is called off.
        let run = self.target().cloned();
        if run != running {
            self.follow_run(run.as_ref(), cx);
        }
        cx.notify();
    }

    fn chat_id(&self) -> Option<SessionId> {
        self.chat.as_ref().map(|(id, _)| *id)
    }

    /// Its model, and the system it runs.
    fn kind(&self) -> (SharedString, SharedString) {
        (self.state.as_ref())
            .map(|s| (s.model.clone().into(), s.system.clone().into()))
            .filter(|(model, _): &(SharedString, SharedString)| !model.is_empty())
            .or_else(|| self.told.kind.clone())
            .unwrap_or_else(|| ("Device".into(), SharedString::default()))
    }

    /// The model whose frame is drawn, which is there before a device is.
    fn drawn_model(&self) -> SharedString {
        let known = self.state.is_some() || self.told.kind.is_some();
        (self.told.likely.clone().filter(|_| !known)).unwrap_or_else(|| self.kind().0)
    }

    fn disconnect(&mut self, cx: &App) {
        self.way.leave();
        self.menu = None;
        self.link = None;
        self.hears = None;
        self.connection = Connection::Connecting;
        self.features = Features::EMPTY;
        self.state = None;
        self.screens.clear();
        self.frames.clear(cx);
        self.kept = None;
        self.forget_input();
        self.shots.clear();
    }

    /// Forgets what is held on a device that no longer holds it: a shim
    /// lets go of everything a viewer held once that is gone.
    fn forget_input(&mut self) {
        self.gestures.forget();
        self.keys.forget();
        self.preedit = None;
        self.following.forget();
        self.wheel = None;
        self.locked = None;
    }

    fn hear(&mut self, news: News, cx: &mut Context<Self>) {
        match news {
            News::Up(welcome) => {
                self.forget_input();
                self.connection = Connection::Up;
                self.features = welcome.features;
                self.set_state(welcome.state);
            }
            News::State(state) => self.set_state(*state),
            News::Frames(service) => self.frames.set_service(service.as_ref()),
            News::Pressed(buttons) => {
                for button in buttons {
                    let sleeps = match button {
                        // It wakes one that sleeps.
                        Button::Lock => !self.is_locked(),
                        Button::Home => false,
                        _ => continue,
                    };
                    self.locked = sleeps.then(|| Locked::new(self.frames.pictures()));
                }
            }
            // Also while it isn't shown, to know then what goes on.
            News::Done(entries) => {
                // One after another, for what came first to be told.
                for (t, entry) in (self.following.now()..).zip(entries) {
                    self.following.deeds.note(t, &entry);
                }
            }
            News::Screenshot { req, file } => return self.shot(req, &file, cx),
            News::Copied { req, text } => {
                let asked = self.copies.contains(&req);
                self.copies.retain(|r| *r != req);
                if asked && !text.0.is_empty() {
                    cx.write_clipboard(
                        gpui::ClipboardKind::Standard,
                        ClipboardItem::new_string(text.0),
                    );
                }
                return;
            }
            News::Refused {
                req: Some(req),
                detail,
                ..
            } => {
                if self.shots.remove(&req).is_some() {
                    eprintln!("chasm-app: no screenshot of the device: {detail}");
                    self.fail("The device couldn't take a screenshot. Try again.", cx);
                } else if self.copies.contains(&req) {
                    self.copies.retain(|r| *r != req);
                    self.fail(format!("Not copied to the Mac: {detail}."), cx);
                }
                return;
            }
            News::Refused { reason, detail, .. } => {
                // A finger the shim has already lifted, as on taking over.
                if reason != Refusal::BadRequest {
                    self.complain(detail.into(), cx);
                }
                return;
            }
            News::Down => {
                self.connection = Connection::Lost;
                self.lose(cx);
            }
            News::Ended(reason) => {
                self.connection = Connection::Ended(reason);
                self.lose(cx);
            }
            News::Unfit(why) => {
                self.connection = Connection::Unfit(why.into());
                self.lose(cx);
            }
        }
        cx.notify();
    }

    fn lose(&mut self, cx: &mut Context<Self>) {
        self.way.had = Some(self.who());
        // It is drawn only while the device runs, and would come back.
        self.menu = None;
        self.forget_input();
        self.frames.set_service(None);
        self.copies.clear();
        if !self.shots.is_empty() {
            self.shots.clear();
            self.fail("No screenshot: the device went away.", cx);
        }
        if let Some(state) = &mut self.state {
            state.control = None;
            state.acting = false;
        }
    }

    fn set_state(&mut self, state: DeviceState) {
        if let Some(screen) = state.screen.as_ref()
            && let Some(shape) = Shape::of(screen)
        {
            self.shape = shape;
            self.screens.insert(screen.id, shape);
            self.shape_of = state.model.clone().into();
        }
        self.state = Some(state);
    }

    fn phase(&self) -> Phase {
        Phase::of(
            &self.lease,
            &self.connection,
            self.state.as_ref(),
            &self.frames.picture(),
            &self.kind().0,
        )
    }

    /// Whose screen is drawn.
    fn seen(&self) -> Seen {
        if let Some(kept) = &self.kept {
            return kept.seen.clone();
        }
        if self.looking_back() {
            return self.past_seen();
        }
        let shown = self.inspector.still().or_else(|| self.frames.still());
        let screen = self.state.as_ref().and_then(|s| s.screen);
        let (screen, orientation) = match shown.and_then(|still| still.turned()) {
            Some((screen, orientation)) => (screen, Some(orientation)),
            None => (screen.map_or(0, |s| s.id), None),
        };
        Seen {
            model: self.drawn_model(),
            screen,
            orientation,
        }
    }

    /// The shape to draw: the screen's, turned as the picture shown is.
    fn drawn_shape(&self) -> Shape {
        if let Some(shape) = self.inspector.shape() {
            return shape;
        }
        if let Some(still) = self.frames.still() {
            let (width, height) = (still.width, still.height);
            if let Some((screen, _)) = still.turned() {
                if let Some(shape) = self.screens.get(&screen) {
                    return shape.turned_as(width, height);
                }
                if width > 0 && height > 0 {
                    let density = self.shape.density.max(1.);
                    return Shape {
                        width: width as f32 / density,
                        height: height as f32 / density,
                        density,
                    };
                }
            }
            return self.shape.turned_as(width, height);
        }
        self.shape
    }

    fn control(&self) -> Option<&Actor> {
        self.state.as_ref()?.control.as_ref()
    }

    /// The session in control of the device.
    fn controlling_session(&self) -> Option<&str> {
        match self.control()? {
            Actor::Agent { session, .. } => Some(session),
            Actor::User => None,
        }
    }

    /// Whether the pane can be seen now. A device nobody sees makes no
    /// picture.
    fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown == shown {
            return;
        }
        if !shown {
            self.leave_live(cx);
            // Nothing is seen meanwhile of a screen that wakes.
            self.locked = None;
        }
        self.shown = shown;
        self.frames.set_visible(shown, cx);
        if shown {
            self.await_picture(cx);
        }
        self.show_timeline(shown, cx);
        if let Some(link) = &self.link {
            link.show(shown);
        }
    }

    /// Lets go of all the user has on the device while that still reaches it,
    /// as the pane goes on to show something else or nothing.
    fn leave_live(&mut self, cx: &mut Context<Self>) {
        self.let_go(cx);
        self.gestures.cancel();
        self.send_gestures();
        self.wheel = None;
        // They would come back with the pane.
        self.menu = None;
        self.timeline.menu = None;
    }

    /// Lets go of the keys, as the keyboard goes elsewhere.
    fn let_go(&mut self, cx: &mut Context<Self>) {
        let held = self.keys.release();
        self.send(held);
        self.preedit = None;
        cx.notify();
    }

    fn capability(&self, of: impl Fn(&Capabilities) -> &Availability) -> Result<(), SharedString> {
        if !self.phase().is_live() {
            return Err("The device isn't running".into());
        }
        if self.looking_back() {
            return Err("You are looking back. Esc goes back to the device".into());
        }
        if self.inspecting() {
            return Err("You are inspecting the screen. Esc goes back to the device".into());
        }
        let state = self.state.as_ref().map(|s| of(&s.capabilities));
        match state {
            Some(Availability::Available) => Ok(()),
            Some(Availability::Unavailable { why }) => Err(why.clone().into()),
            None => Err("The device isn't running".into()),
        }
    }

    /// Whether the pane shows something else than the device's screen as it
    /// is now.
    fn held_still(&self) -> bool {
        self.looking_back() || self.inspecting() || self.inspector.soon
    }

    /// Sends the user's input, which takes control of the device.
    /// Nothing is sent while the pane looks back or inspects: what the user
    /// sees then is not what it would reach.
    fn send(&self, events: Vec<InputEvent>) {
        if let Some(link) = self.link.as_ref().filter(|_| !self.held_still()) {
            for event in events {
                link.send(Request::Input {
                    actor: Actor::User,
                    event,
                });
            }
        }
    }

    fn send_gestures(&mut self) {
        let events = self.gestures.take();
        self.send(events);
    }

    /// Moves the finger of a wheel, and lifts it once the wheel rests.
    fn drive_wheel(&mut self, cx: &mut Context<Self>) {
        if self.wheel.is_some() {
            return;
        }
        let Some(first) = self.tick_wheel() else {
            return;
        };
        self.wheel = Some(cx.spawn(async move |this, cx| {
            let mut wait = first;
            loop {
                cx.background_executor().timer(wait).await;
                let next = this.update(cx, |this, _| {
                    let next = this.tick_wheel();
                    if next.is_none() {
                        this.wheel = None;
                    }
                    next
                });
                match next {
                    Ok(Some(next)) => wait = next,
                    _ => return,
                }
            }
        }));
    }

    fn tick_wheel(&mut self) -> Option<Duration> {
        let next = match self.placed.get() {
            Some(placed) => self.gestures.tick(Instant::now(), placed.shape),
            None => {
                self.gestures.lift();
                None
            }
        };
        self.send_gestures();
        next
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspector.soon {
            self.inspector.soon = event.keystroke.key != "escape";
            return cx.stop_propagation();
        }
        if self.inspecting() {
            if self.inspect_key(event, window, cx) {
                cx.stop_propagation();
            }
            return;
        }
        // The input method has the keys while it composes.
        if !self.focus.is_focused(window) || self.preedit.is_some() {
            return;
        }
        if self.looking_back() {
            if self.timeline_key(event, cx) {
                cx.stop_propagation();
            }
            return;
        }
        let key = &event.keystroke;
        if key.modifiers.secondary(cx) && !key.modifiers.shift && key.key == "v" {
            cx.stop_propagation();
            return self.paste(cx);
        }
        if !self.phase().is_live() {
            return;
        }
        let mut key = key.clone();
        if self.is_android() && key.modifiers.platform {
            // Android's shortcuts are held with ⌃.
            key.modifiers.platform = false;
            key.modifiers.control = true;
        }
        if let Some(events) = self.keys.down(&key, event.is_held) {
            cx.stop_propagation();
            if !event.is_held {
                self.note_copy(&key);
            }
            self.send(events);
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, _: &mut Context<Self>) {
        let events = self.keys.up(&event.keystroke);
        self.send(events);
    }

    /// Lets go of the keys as ⌘ goes down: macOS doesn't tell of a key let
    /// go of while it is held, and the device would repeat one for ever.
    fn modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if event.modifiers.platform {
            let held = self.keys.release();
            self.send(held);
        }
    }

    /// Sends an edit shortcut using `ctrl-*` on Android and `cmd-*` on iOS.
    fn edit_chord(&mut self, ios: &'static str, android: &'static str) {
        self.chord(if self.is_android() { android } else { ios });
    }

    /// Sends `keys` as a chord, for one a binding has made an action of.
    fn chord(&mut self, keys: &'static str) {
        if self.phase().is_live()
            && !self.held_still()
            && let Ok(key) = gpui::Keystroke::parse(keys)
            && let Some(events) = self.keys.down(&key, false)
        {
            self.note_copy(&key);
            self.send(events);
        }
    }

    /// Asks for what `key` is about to copy on the device, if it does, for
    /// the Mac's clipboard.
    fn note_copy(&mut self, key: &gpui::Keystroke) {
        let copy_mod = key.modifiers == gpui::Modifiers::command()
            || (self.is_android() && key.modifiers == gpui::Modifiers::control());
        let copies = copy_mod && matches!(&*key.key, "c" | "x");
        if !copies || self.held_still() {
            return;
        }
        let req = self.next_req;
        self.next_req += 1;
        if let Some(link) = &self.link
            && link.send(Request::Copy { req })
        {
            self.copies.push(req);
        }
    }

    /// Enters text the Mac's keyboard or input method made.
    fn insert_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.preedit = None;
        cx.notify();
        if text.is_empty() || !self.phase().is_live() {
            return;
        }
        if let Err(why) = self.capability(|c| &c.text) {
            return self.complain(why, cx);
        }
        if text.len() > MAX_TEXT {
            let most = MAX_TEXT / 1024;
            return self.fail(
                format!("Not pasted: a device takes {most} KB of text at a time."),
                cx,
            );
        }
        self.send(vec![InputEvent::Text {
            text: TypedText(text.to_owned()),
        }]);
    }

    /// Enters the text on the Mac's clipboard.
    fn paste(&mut self, cx: &mut Context<Self>) {
        let item = chasm_editor::take_clipboard(cx);
        match item.and_then(|item| item.text()).filter(|t| !t.is_empty()) {
            Some(text) => self.insert_text(&text, cx),
            None => self.fail("Only text can be pasted into a device.", cx),
        }
    }

    /// Whether the side button has put the device to sleep. iOS then takes no
    /// touch, and nothing on it says so: its screen is dark, or shows a dim
    /// clock where it is always on.
    fn is_locked(&self) -> bool {
        self.locked.is_some() && self.phase().is_live()
    }

    /// Notes what woke the device other than its buttons, such as an app that
    /// was launched, as the pane is about to be drawn.
    fn follow_lock(&mut self) {
        let pictures = self.frames.pictures();
        self.locked
            .take_if(|locked| locked.wakes(pictures, Instant::now()));
    }

    pub(super) fn is_android(&self) -> bool {
        match self.told.platform {
            Some(DevicePlatform::Android) => true,
            Some(DevicePlatform::Ios) => false,
            None => self
                .state
                .as_ref()
                .is_some_and(|s| s.system.to_ascii_lowercase().contains("android")),
        }
    }

    pub(super) fn has_android_buttons(&self) -> bool {
        self.is_android()
            && (self.features.is_empty() || self.features.contains(Features::ANDROID_BUTTONS))
    }

    fn press_button(&mut self, button: Button, cx: &mut Context<Self>) {
        if let Err(why) = self.capability(|c| &c.buttons) {
            return self.complain(why, cx);
        }
        if matches!(button, Button::Back | Button::Recents)
            && !self.features.contains(Features::ANDROID_BUTTONS)
        {
            return self.complain("This device doesn't support that button.".into(), cx);
        }
        let press = move |phase| InputEvent::Button { button, phase };
        self.send(vec![press(Press::Down)]);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PRESS).await;
            let _ = this.update(cx, |this, _| this.send(vec![press(Press::Up)]));
        })
        .detach();
    }

    fn rotate(&mut self, to: Orientation, cx: &mut Context<Self>) {
        if let Err(why) = self.capability(|c| &c.rotation) {
            return self.complain(why, cx);
        }
        self.gestures.lift();
        self.send_gestures();
        self.send(vec![InputEvent::Rotate { to }]);
    }

    pub(super) fn can_fold(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.capabilities.fold == Availability::Available)
    }

    pub(super) fn fold_state(&self) -> Option<Fold> {
        self.state.as_ref()?.screen?.fold
    }

    pub(super) fn fold_blocked(&self) -> Option<SharedString> {
        self.capability(|c| &c.fold).err()
    }

    pub(super) fn fold(&mut self, to: Fold, cx: &mut Context<Self>) {
        if let Err(why) = self.capability(|c| &c.fold) {
            return self.complain(why, cx);
        }
        self.gestures.lift();
        self.send_gestures();
        self.send(vec![InputEvent::Fold { to }]);
    }

    pub(super) fn toggle_fold(&mut self, cx: &mut Context<Self>) {
        let to = match self.fold_state() {
            Some(Fold::Open) => Fold::Closed,
            _ => Fold::Open,
        };
        self.fold(to, cx);
    }

    fn orientation(&self) -> Orientation {
        (self.state.as_ref())
            .and_then(|s| s.screen)
            .map(|s| s.orientation)
            .unwrap_or_default()
    }

    /// Gives up the user's control, so agents can act again.
    fn hand_back(&mut self, cx: &mut Context<Self>) {
        self.gestures.lift();
        self.send_gestures();
        self.let_go(cx);
        if let Some(link) = &self.link {
            link.send(Request::Release { actor: Actor::User });
        }
    }

    /// Hears what the daemon says of the device.
    fn tell(&mut self, told: Told, cx: &mut Context<Self>) {
        self.heed_ask(told.ask.as_ref().map(|ask| ask.since_ms as u64), cx);
        self.told = told;
    }

    /// Whether leaving by the key hands the device back too: where the line
    /// under it says that the user has control.
    fn leaving_hands_back(&self) -> bool {
        let shown = !self.looking_back() && !self.inspecting();
        shown && self.phase().is_live() && self.control() == Some(&Actor::User)
    }

    /// Goes back to the chat as the key does.
    fn leave(&mut self, cx: &mut Context<Self>) {
        if self.leaving_hands_back() {
            self.hand_back(cx);
        }
        cx.emit(DeviceEvent::Leave);
    }

    fn screenshot(&mut self, shot: Shot, cx: &mut Context<Self>) {
        if let Err(why) = self.capability(|c| &c.screenshots) {
            return self.fail(format!("No screenshot: {why}"), cx);
        }
        let req = self.next_req;
        self.next_req += 1;
        if let Some(link) = &self.link
            && link.send(Request::Screenshot { req })
        {
            self.shots.insert(req, shot);
        }
    }

    fn shot(&mut self, req: u64, file: &str, cx: &mut Context<Self>) {
        let Some(shot) = self.shots.remove(&req) else {
            return;
        };
        let Lease::Running(target) = &self.lease else {
            return;
        };
        let dir = run::run_dir(&self.paths, &target.device_id, &target.run_id);
        // Opened at once: the shim deletes old pictures to make room, and a
        // run's go with it, but not what is open.
        let opened = match dir {
            Ok(dir) if is_plain(file) => std::fs::File::open(dir.join(run::MEDIA_DIR).join(file)),
            _ => Err(std::io::ErrorKind::InvalidInput.into()),
        };
        let read = cx.background_executor().spawn(async move {
            let mut png = Vec::new();
            opened?.take(MAX_SHOT).read_to_end(&mut png)?;
            match png.starts_with(b"\x89PNG") {
                true => Ok(png),
                false => Err(std::io::ErrorKind::InvalidData.into()),
            }
        });
        let name = file.to_owned();
        cx.spawn(async move |this, cx| {
            let png: std::io::Result<Vec<u8>> = read.await;
            let png = match png {
                Ok(png) => png,
                Err(why) => {
                    eprintln!("chasm-app: cannot read the device's screenshot: {why}");
                    let _ = this.update(cx, |this, cx| this.fail(SHOT_LOST, cx));
                    return;
                }
            };
            if let Shot::Attach(chat) = shot {
                let _ = this.update(cx, |_, cx| cx.emit(DeviceEvent::Attach(chat, png, name)));
                return;
            }
            let copied = cx.update(|cx| crate::image_clipboard::copy_bytes(png, cx));
            let copied = copied.await;
            let _ = this.update(cx, |this, cx| match copied {
                Ok(()) => cx.emit(DeviceEvent::Done("Screenshot copied".into())),
                Err(why) => this.fail(why, cx),
            });
        })
        .detach();
    }

    fn fail(&mut self, why: impl Into<SharedString>, cx: &mut Context<Self>) {
        cx.emit(DeviceEvent::Failed(why.into()));
    }

    /// Says why input did nothing, once for a run of the same.
    fn complain(&mut self, why: SharedString, cx: &mut Context<Self>) {
        let now = Instant::now();
        let said = (self.complained.as_ref())
            .is_some_and(|(said, at)| *said == why && now.duration_since(*at) < COMPLAINT);
        if !said && !why.is_empty() {
            self.complained = Some((why.clone(), now));
            // A shim's reasons go on from another sentence.
            self.fail(crate::fmt::capitalised(&why), cx);
        }
    }
}

/// `picture` for GPUI, which draws blue first whatever the buffer's type says.
fn drawable(picture: &image::RgbImage) -> Arc<RenderImage> {
    let bgra = image::RgbaImage::from_fn(picture.width(), picture.height(), |x, y| {
        let [r, g, b] = picture.get_pixel(x, y).0;
        image::Rgba([b, g, r, 255])
    });
    Arc::new(RenderImage::new([image::Frame::new(bgra)]))
}

/// Whether `file` names a file in a directory, and not one elsewhere.
fn is_plain(file: &str) -> bool {
    !file.is_empty() && !file.starts_with('.') && !file.contains(['/', '\\', ':'])
}
