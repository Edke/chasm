//! The page on Linux: WebKitGTK offscreen in a helper process of its own
//! (`crate::browser_engine`). The pane draws the frames the page streams
//! and forwards GPUI's pointer, wheel and keys to it. The page has its own
//! focus handle inside the browser's: while that is focused, the page has
//! the keys, as a WKWebView that is first responder has them on macOS.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use chasm_protocol::PageSize;
use gpui::{
    App, Context, DispatchPhase, FocusHandle, KeyDownEvent, KeyUpEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, RenderImage, ScrollEvent, Window, img,
};

use super::capture::{self, Frame};
use super::find::{Found, MAX_MATCHES};
use super::selection::Place;
use super::store::Store;
use super::{Browser, Event, Mode, Rect};
use crate::browser_engine::{Button, DialogKind, Engine, Modifiers, Nav, Pointer};
use crate::dev_control::maybe_target;
use gpui::prelude::*;
use gpui::{Div, Pixels, Point, Size, Stateful, div, px};

pub(super) use crate::browser_engine::address;

pub(super) struct Host {
    engine: Engine,
    /// The page's own place in GPUI's focus.
    pub(super) focus: FocusHandle,
    shown: Cell<bool>,
    /// Dark or light as an agent chose, until the page shows.
    theme: Cell<Option<bool>>,
    /// The page's width and height in points: as last shown, or as an agent
    /// chose since.
    size: Cell<(u32, u32)>,
    /// Whether the page was told it has the keys.
    keys: Cell<bool>,
    /// The newest frame, drawn from the page's top left at the size of
    /// the page it shows, which can lag the pane's. Released when the page
    /// hides so hidden tabs don't pin GPU atlas textures.
    pub(super) frame: RefCell<Option<(Arc<RenderImage>, Size<Pixels>)>>,
    /// Buttons pressed on the page: their moves and release go to it
    /// wherever the pointer is, and no other press's do.
    pub(super) pressed: Cell<u8>,
    /// Keys that went down to the page, whose release it alone hears,
    /// with the text each typed, which names the key it releases.
    pub(super) down: RefCell<HashMap<String, Option<String>>>,
}

impl Host {
    /// A host whose page tells `Browser` what it does. Its helper starts
    /// with the first `load`.
    pub fn new(window: &mut Window, cx: &mut Context<Browser>) -> Rc<Self> {
        // Every status counts: a page that loaded stays so through the
        // refusals after it. A frame waits in the engine until taken, so a
        // nudge holds no pixels.
        let (status_tx, status) = async_channel::unbounded();
        let (frames_tx, frames) = async_channel::bounded(1);
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(message) = status.recv().await {
                let heard = this.update_in(cx, |b, window, cx| {
                    b.hear(Event::Status(message), window, cx)
                });
                if heard.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while frames.recv().await.is_ok() {
                let heard = this.update_in(cx, |b, window, cx| b.hear(Event::Frame, window, cx));
                if heard.is_err() {
                    break;
                }
            }
        })
        .detach();
        let (nav_tx, nav) = async_channel::unbounded();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(nav) = nav.recv().await {
                if let Nav::Clipboard(text) = nav {
                    if this
                        .update_in(cx, |_, _, cx| {
                            cx.write_clipboard(
                                gpui::ClipboardKind::Standard,
                                gpui::ClipboardItem::new_string(text),
                            )
                        })
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let event = match nav {
                    Nav::History { back, forward } => Event::History { back, forward },
                    Nav::Moved { url, sent } => Event::Moved { url, sent },
                    Nav::Open(url) => Event::Open(url),
                    Nav::Called(port) => Event::Called(port),
                    Nav::Selected(place) => Event::Selected(Place::read(&place)),
                    Nav::Dialog {
                        id,
                        kind,
                        message,
                        default,
                    } => Event::Dialog {
                        id,
                        ask: match kind {
                            DialogKind::Alert => super::Ask::Alert,
                            DialogKind::Confirm => super::Ask::Confirm,
                            DialogKind::Prompt => super::Ask::Prompt,
                        },
                        message,
                        default,
                    },
                    // WebKitGTK's requests are for files alone.
                    Nav::Files { id, multiple } => Event::Files {
                        id,
                        multiple,
                        directories: false,
                    },
                    Nav::Found {
                        matched,
                        total,
                        capped,
                    } => Event::Found(Found {
                        matched,
                        current: None,
                        total: matched.then_some(total as usize),
                        capped,
                    }),
                    Nav::Clipboard(_) => unreachable!(),
                };
                if this
                    .update_in(cx, |b, window, cx| b.hear(event, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let focus = cx.focus_handle();
        cx.on_blur(&focus, window, |b, _, _| b.host.return_focus())
            .detach();
        Rc::new(Self {
            engine: Engine::new(status_tx, frames_tx, nav_tx),
            focus,
            shown: Cell::new(false),
            theme: Cell::new(None),
            // As helper.c lays out a page before it is first shown.
            size: Cell::new((1280, 800)),
            keys: Cell::new(false),
            frame: RefCell::new(None),
            pressed: Cell::new(0),
            down: RefCell::new(HashMap::new()),
        })
    }

    /// Keeps the cookies and site data of the page the next `load` opens in
    /// `store`; `None` keeps them in memory, for that page alone.
    pub fn keep_in(&self, store: Option<Store>) {
        self.engine.keep_in(store.map(|s| site(&s)))
    }

    /// Lets go of the page and its history; its last frame stays. A `load`
    /// opens another.
    pub fn close(&self) {
        self.engine.close();
        self.pressed.set(0);
        self.down.borrow_mut().clear();
    }

    pub fn load(&self, address: Option<&chasm_protocol::BrowserUrl>) {
        self.engine.load(address)
    }

    /// Keeps the page to WebKit content rules `rules`, in place of any
    /// before them. What is loaded after this waits for them.
    pub fn guard(&self, rules: &str) {
        self.engine.guard(rules)
    }

    /// Has the page prefer dark or light.
    pub fn set_dark(&self, dark: bool) {
        self.engine.set_dark(dark)
    }

    /// Has a page out of view prefer dark or light, whatever `set_dark`
    /// says, until `None` or until it shows. It takes a moment.
    pub fn set_theme(&self, dark: Option<bool>) {
        self.theme.set(dark);
        self.engine.set_theme(dark);
    }

    pub fn theme(&self) -> Option<bool> {
        self.theme.get()
    }

    /// Goes one page back in the page's history, or forward.
    pub fn go(&self, forward: bool) {
        self.engine.go(forward)
    }

    /// The address of the page that is loaded, once one is.
    pub fn url(&self) -> Option<String> {
        self.engine.url()
    }

    /// Answers the page's dialog `id`: `None` cancels it, and `Some` is
    /// OK, with the text a prompt answers.
    pub fn answer(&self, id: u32, text: Option<&str>) {
        self.engine.answer(id, text)
    }

    /// Gives the page's request `id` these files, or cancels it with none.
    pub fn choose(&self, id: u32, paths: &[std::path::PathBuf]) {
        let paths: Vec<&str> = paths.iter().filter_map(|p| p.to_str()).collect();
        self.engine.choose(id, &paths)
    }

    /// Searches the page for `query`, highlighting matches and scrolling
    /// the active one into view.
    pub fn find(&self, query: &str, _keep_index: bool) {
        self.engine.find(query, MAX_MATCHES);
    }

    /// Moves to the next or previous match in the page.
    pub fn find_step(&self, _query: &str, forward: bool) {
        self.engine.find_step(forward);
    }

    /// Clears find highlights in the page.
    pub fn find_clear(&self) {
        self.engine.find_clear();
    }

    /// Lays the page out at `r`'s size, drawn at the window's scale, and
    /// gives it the keys if it takes `input` and its handle has GPUI's in
    /// the active window.
    pub fn show(&self, r: Rect, input: bool, window: &Window) {
        let side = |p: Pixels| f32::from(p).round().max(1.) as u32;
        let scale = window.scale_factor();
        let (width, height) = (side(r.size.width), side(r.size.height));
        self.size.set((width, height));
        if self.theme.get().is_some() {
            self.set_theme(None);
        }
        self.engine.show(width, height, scale);
        self.shown.set(true);
        self.set_keys(input && window.is_window_active() && self.focus.is_focused(window));
    }

    /// Stops the page painting, releases its cached GPU frame, and lets go
    /// of what it held: its buttons, keys and the keyboard.
    pub fn hide(&self, cx: &mut App) {
        if self.shown.replace(false) {
            self.engine.hide();
        } else if self.keys.get() {
            self.engine.focus(false);
        }
        self.keys.set(false);
        self.pressed.set(0);
        self.down.borrow_mut().clear();
        self.drop_frame(cx);
    }

    /// Readies a page out of view for a capture, laid out at `size`, which
    /// it keeps until it shows, or else at the size it has. The helper has
    /// it paint meanwhile, unseen: `take_frame` lets go of what it sends.
    /// [`Self::unstage`] ends it.
    pub fn stage(&self, size: Option<PageSize>, window: &Window) {
        if let Some(size) = size {
            self.size.set(size.into());
        }
        let (width, height) = self.size.get();
        self.engine.show(width, height, window.scale_factor());
    }

    /// Stops a staged page painting, unless it came into view meanwhile.
    pub fn unstage(&self) {
        if !self.shown.get() {
            self.engine.hide();
        }
    }

    /// Lets go of the last frame, as the browser hides or closes.
    pub fn drop_frame(&self, cx: &mut App) {
        if let Some((frame, _)) = self.frame.borrow_mut().take() {
            // Run on the foreground executor so `drop_image` executes after any
            // in-progress `update_window` / paint has returned the window to
            // `app.windows`.
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.drop_image(frame, None));
            })
            .detach();
        }
    }

    #[cfg(test)]
    pub fn shown(&self) -> bool {
        self.shown.get()
    }

    pub fn return_focus(&self) {
        self.set_keys(false);
        self.down.borrow_mut().clear();
    }

    /// A page that has the keys keeps them while held, but GPUI forwards
    /// keys only to a live page, so there is nothing more to do.
    pub fn hold_keys(&self, _hold: bool) {}

    /// Whether the page has the keys.
    pub fn has_focus(&self) -> bool {
        self.keys.get()
    }

    /// Gives the page the keys once it shows next, unless they go
    /// elsewhere first.
    pub fn focus_when_shown(&self, _pane: &FocusHandle, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    /// Runs `body` as an async function in the page's world, or in
    /// Chasm's own, for its string result.
    pub fn run(
        &self,
        body: &str,
        page: bool,
    ) -> impl Future<Output = Result<String, String>> + use<> {
        let answer = self.engine.run(body, page);
        async move {
            answer
                .recv()
                .await
                .unwrap_or_else(|_| Err("The page stopped.".into()))
        }
    }

    /// The page's pixels and what `script`, which ends in a NUL, reads of
    /// its layout, reconciled between before and after the picture, held
    /// still at `window`'s scale.
    pub fn freeze(
        &self,
        window: &Window,
        script: &'static str,
    ) -> impl Future<Output = capture::Freeze> + use<> {
        self.engine.rescale(window.scale_factor());
        let capture = self.engine.freeze(script.trim_end_matches('\0'));
        async move {
            match capture.recv().await {
                Ok(crate::browser_engine::Freeze::Ready(capture)) => {
                    let bitmap = capture.bitmap;
                    Frame::new(
                        bitmap.width,
                        bitmap.height,
                        bitmap.bgra,
                        capture.layout.as_bytes(),
                    )
                    .map_or(capture::Freeze::Failed, capture::Freeze::Ready)
                }
                Ok(crate::browser_engine::Freeze::Changed) => capture::Freeze::Changed,
                Ok(crate::browser_engine::Freeze::Failed) | Err(_) => capture::Freeze::Failed,
            }
        }
    }

    /// Takes the page's newest frame to draw, and whether there was one to
    /// draw. One that comes after the page hid is let go unseen.
    pub fn take_frame(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(frame) = self.engine.take_frame() else {
            return false;
        };
        if !self.shown.get() {
            return false;
        }
        let bitmap = frame.bitmap;
        let Some(image) = capture::page_image(bitmap.width, bitmap.height, bitmap.bgra) else {
            return false;
        };
        let size = gpui::size(px(frame.width as f32), px(frame.height as f32));
        if let Some((old, _)) = self.frame.borrow_mut().replace((image, size)) {
            cx.drop_image(old, Some(window));
        }
        true
    }

    fn set_keys(&self, keys: bool) {
        if self.keys.replace(keys) != keys {
            self.engine.focus(keys)
        }
    }

    /// Moves and the release of a press on the page go to it wherever the
    /// pointer goes, as a drag that selects text needs, `origin` being
    /// the page's top left in the window.
    fn follow_presses(self: &Rc<Self>, origin: Point<Pixels>, window: &mut Window) {
        let host = Rc::downgrade(self);
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, _| {
            if let Some(host) = host.upgrade()
                && phase == DispatchPhase::Capture
                && host.pressed.get() != 0
            {
                host.pointer(Pointer::Move, e.position - origin, e.modifiers)
            }
        });
        let host = Rc::downgrade(self);
        window.on_mouse_event(move |e: &MouseUpEvent, phase, _, _| {
            if let Some(host) = host.upgrade()
                && phase == DispatchPhase::Capture
                && let Some(button) = button(e.button)
                && host.pressed.get() & bit(button) != 0
            {
                host.pressed.set(host.pressed.get() & !bit(button));
                host.pointer(Pointer::Up(button), e.position - origin, e.modifiers)
            }
        });
    }

    fn pointer(&self, pointer: Pointer, at: Point<Pixels>, modifiers: gpui::Modifiers) {
        let modifiers = keys(modifiers);
        self.engine
            .pointer(pointer, at.x.into(), at.y.into(), modifiers)
    }
}

fn site(store: &Store) -> std::path::PathBuf {
    store.dir.join("site")
}

/// Deletes the cookies and site data in `store`, ending its pages.
pub(super) fn clear(store: &Store) -> impl Future<Output = Result<(), String>> + use<> {
    let done = crate::browser_engine::clear(&site(store));
    async move {
        let result = done.recv().await.map_err(|e| e.to_string())?;
        result.map_err(|e| e.to_string())
    }
}

fn button(button: MouseButton) -> Option<Button> {
    match button {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Right => Some(Button::Right),
        _ => None,
    }
}

fn bit(button: Button) -> u8 {
    match button {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 4,
    }
}

fn keys(m: gpui::Modifiers) -> Modifiers {
    Modifiers {
        shift: m.shift,
        control: m.control,
        alt: m.alt,
        platform: m.platform,
    }
}

impl Browser {
    /// Whether the page takes input: live, loaded or not, with no overlay
    /// that has it, and not waiting for its dialog.
    fn page_live(&self) -> bool {
        matches!(self.mode, Mode::Live) && self.takes_input() && self.dialog.is_none()
    }

    /// The live page, as its newest frame shows it. A press on it gives
    /// it the keys, and a press anywhere else in the window takes them
    /// back for GPUI.
    pub(super) fn page(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let frame = self.host.frame.borrow().clone();
        let painted = frame.is_some();
        let host = Rc::downgrade(&self.host);
        div()
            .id("browser-page")
            .key_context(super::PAGE_CONTEXT)
            .absolute()
            .inset_0()
            .track_focus(&self.host.focus)
            .children(frame.map(|(image, size)| {
                img(image)
                    .object_fit(gpui::ObjectFit::Fill)
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(size.width)
                    .h(size.height)
            }))
            .when(painted, |d| d.children(maybe_target(|| "browser-page")))
            .child(
                gpui::canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        if let Some(host) = host.upgrade() {
                            host.follow_presses(bounds.origin, window)
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .on_any_mouse_down(cx.listener(Self::page_pressed))
            .on_mouse_down_out(cx.listener(|b, _: &MouseDownEvent, window, cx| {
                if b.host.focus.is_focused(window) {
                    window.focus(&b.focus, cx)
                }
            }))
            .on_mouse_move(cx.listener(|b, e: &MouseMoveEvent, _, cx| {
                // A press elsewhere, as on the divider, isn't the page's.
                if b.page_live() && e.pressed_button.is_none() && !cx.has_active_drag() {
                    b.host
                        .pointer(Pointer::Move, b.on_live_page(e.position), e.modifiers)
                }
            }))
            .on_hover(cx.listener(|b, hovered: &bool, _, _| {
                if !hovered && b.host.pressed.get() == 0 {
                    b.host
                        .pointer(Pointer::Leave, Point::default(), Default::default())
                }
            }))
            .on_scroll(cx.listener(|b, e: &ScrollEvent, window, cx| {
                if !b.page_live() || cx.has_active_drag() {
                    return;
                }
                cx.stop_propagation();
                let at = b.on_live_page(e.position);
                // GPUI's positive delta shows what is above; the page's
                // what is below.
                let delta = e
                    .delta
                    .pixel_delta(window.line_height(), b.bounds.get().size);
                let modifiers = keys(e.modifiers);
                b.host.engine.scroll(
                    at.x.into(),
                    at.y.into(),
                    -f32::from(delta.x),
                    -f32::from(delta.y),
                    modifiers,
                )
            }))
            .on_key_down(cx.listener(|b, e: &KeyDownEvent, window, cx| {
                if !b.page_live() || !b.host.focus.is_focused(window) {
                    return;
                }
                let key = &e.keystroke;
                // Sync the host clipboard into Broadway before a paste shortcut
                // so WebKitGTK pastes what the user copied outside the page.
                let paste = (key.modifiers.control
                    && !key.modifiers.alt
                    && !key.modifiers.platform
                    && key.key.eq_ignore_ascii_case("v"))
                    || (key.modifiers.shift
                        && !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                        && key.key == "insert");
                if paste {
                    let text = cx
                        .read_clipboard(gpui::ClipboardKind::Standard)
                        .and_then(|item| item.text())
                        .unwrap_or_default();
                    b.host.engine.set_clipboard(&text);
                }
                let sent =
                    b.host
                        .engine
                        .key(&key.key, key.key_char.as_deref(), keys(key.modifiers), true);
                if sent {
                    let text = key.key_char.clone();
                    b.host.down.borrow_mut().insert(key.key.clone(), text);
                    cx.stop_propagation()
                }
            }))
            .on_key_up(cx.listener(|b, e: &KeyUpEvent, _, cx| {
                let key = &e.keystroke;
                let Some(text) = b.host.down.borrow_mut().remove(&key.key) else {
                    return;
                };
                let modifiers = keys(key.modifiers);
                b.host
                    .engine
                    .key(&key.key, text.as_deref(), modifiers, false);
                cx.stop_propagation()
            }))
    }

    fn on_live_page(&self, at: Point<Pixels>) -> Point<Pixels> {
        at - self.bounds.get().origin
    }

    fn page_pressed(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The page waits for its dialog, which keeps the keys.
        if self.dialog.is_some() && self.takes_input() {
            window.prevent_default();
            return self.focus_dialog(window, cx);
        }
        if !self.page_live() || cx.has_active_drag() {
            return;
        }
        let Some(pressed) = button(e.button) else {
            return;
        };
        // The keys first, so the page sees the press land in a focused
        // document.
        window.focus(&self.host.focus, cx);
        window.prevent_default();
        self.host.set_keys(true);
        let host = &self.host;
        host.pressed.set(host.pressed.get() | bit(pressed));
        host.pointer(
            Pointer::Down(pressed),
            self.on_live_page(e.position),
            e.modifiers,
        );
    }
}
