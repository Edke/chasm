//! Main-thread ownership of the WebKit child. AppKit callbacks only enqueue
//! results, so none can re-enter a GPUI render or borrow the shell.
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use super::capture::{self, Frame, Freeze};
use super::find::{Found, MAX_MATCHES};
use super::selection::Place;
use super::store::Store;
use super::{Ask, Browser, Event, Rect};
use chasm_protocol::PageSize;
use gpui::{App, Context, FocusHandle, Window};

type Events = async_channel::Sender<Event>;
type Reply = async_channel::Sender<Freeze>;
type Answer = async_channel::Sender<Result<String, String>>;

unsafe extern "C" {
    fn chasm_browser_local(url: *const c_char) -> bool;
    fn chasm_browser_new(
        ctx: *const c_void,
        status: unsafe extern "C" fn(*const c_void, *const c_char),
        focused: unsafe extern "C" fn(*const c_void),
        history: unsafe extern "C" fn(*const c_void, bool, bool),
        moved: unsafe extern "C" fn(*const c_void, *const c_char, bool),
        open: unsafe extern "C" fn(*const c_void, *const c_char),
        ask: unsafe extern "C" fn(*const c_void, u32, c_int, *const c_char, *const c_char),
        pick: unsafe extern "C" fn(*const c_void, u32, bool, bool),
        selected: unsafe extern "C" fn(*const c_void, *const c_char),
        found: unsafe extern "C" fn(*const c_void, bool, bool, u32, i32, bool),
        console: *const c_char,
        selection: *const c_char,
        store: *const c_char,
        sessions: *const c_char,
    ) -> *mut c_void;
    fn chasm_browser_watch(
        web: *mut c_void,
        ctx: *const c_void,
        called: unsafe extern "C" fn(*const c_void, u16),
        in_page: *const c_char,
        own: *const c_char,
    );
    fn chasm_browser_dark(web: *mut c_void, dark: bool);
    fn chasm_browser_set_active(web: *mut c_void, active: bool);
    fn chasm_browser_clear(
        store: *const c_char,
        sessions: *const c_char,
        token: *mut c_void,
        cleared: unsafe extern "C" fn(*mut c_void),
    );
    fn chasm_browser_go(web: *mut c_void, forward: bool);
    fn chasm_browser_answer(web: *mut c_void, id: u32, text: *const c_char);
    fn chasm_browser_choose(web: *mut c_void, id: u32, paths: *const *const c_char, count: usize);
    fn chasm_browser_drop(web: *mut c_void);
    fn chasm_browser_guard(web: *mut c_void, rules: *const c_char);
    fn chasm_browser_load(web: *mut c_void, address: *const c_char);
    fn chasm_browser_url(web: *mut c_void, buf: *mut c_char, len: usize) -> bool;
    fn chasm_browser_show(web: *mut c_void, view: *const c_void, x: f32, y: f32, w: f32, h: f32);
    fn chasm_browser_hide(web: *mut c_void);
    fn chasm_browser_sync_cursor(web: *mut c_void);
    fn chasm_browser_lay_out(web: *mut c_void, w: u32, h: u32);
    fn chasm_browser_holes(web: *mut c_void, rects: *const f32, count: usize);
    fn chasm_browser_shadows(web: *mut c_void, shadows: *const f32, count: usize);
    fn chasm_browser_take_input(web: *mut c_void, takes: bool);
    fn chasm_browser_focus(web: *mut c_void);
    fn chasm_browser_has_focus(web: *mut c_void) -> bool;
    fn chasm_browser_focus_when_shown(web: *mut c_void);
    fn chasm_browser_hold_keys(web: *mut c_void, hold: bool);
    fn chasm_browser_edit(web: *mut c_void, op: c_int) -> bool;
    fn chasm_browser_find(
        web: *mut c_void,
        query: *const c_char,
        backwards: bool,
        keep_index: bool,
        max_count: u32,
    );
    fn chasm_browser_find_clear(web: *mut c_void);
    fn chasm_browser_freeze(
        web: *mut c_void,
        script: *const c_char,
        token: *mut c_void,
        receive: unsafe extern "C" fn(
            *mut c_void,
            *const u8,
            usize,
            usize,
            *const c_char,
            *const c_char,
            bool,
        ),
    );
    fn chasm_browser_call(
        web: *mut c_void,
        body: *const c_char,
        page: bool,
        token: *mut c_void,
        answer: unsafe extern "C" fn(*mut c_void, bool, *const c_char),
    );
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edit {
    Undo = 0,
    Redo = 1,
    Cut = 2,
    Copy = 3,
    Paste = 4,
    PasteAsPlainText = 5,
    Delete = 6,
    SelectAll = 7,
}

pub(super) struct Host {
    web: std::cell::Cell<Option<*mut c_void>>,
    store: std::cell::RefCell<Option<Store>>,
    events: Box<Events>,
    /// The rules the page is kept to, for one that doesn't exist yet.
    rules: std::cell::RefCell<Option<CString>>,
    /// Whether the page is dark, for one that doesn't exist yet.
    dark: std::cell::Cell<bool>,
    /// Dark or light as an agent chose, until the page shows.
    theme: std::cell::Cell<Option<bool>>,
    /// Whether an agent is actively driving the page out of view.
    active: std::cell::Cell<bool>,
}

unsafe extern "C" fn status(ctx: *const c_void, message: *const c_char) {
    // SAFETY: Host keeps the sender alive until the delegate is detached.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let message = (!message.is_null()).then(|| {
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    });
    let _ = tx.try_send(Event::Status(message));
}

unsafe extern "C" fn focused(ctx: *const c_void) {
    // SAFETY: as for `status`.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let _ = tx.try_send(Event::Focused);
}

unsafe extern "C" fn history(ctx: *const c_void, back: bool, forward: bool) {
    // SAFETY: as for `status`.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let _ = tx.try_send(Event::History { back, forward });
}

unsafe extern "C" fn moved(ctx: *const c_void, url: *const c_char, sent: bool) {
    // SAFETY: as for `status`, with a NUL-terminated address it owns.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let url = unsafe { CStr::from_ptr(url) }
        .to_string_lossy()
        .into_owned();
    let _ = tx.try_send(Event::Moved { url, sent });
}

unsafe extern "C" fn open(ctx: *const c_void, url: *const c_char) {
    // SAFETY: as for `status`, with a NUL-terminated address it owns.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let url = unsafe { CStr::from_ptr(url) }
        .to_string_lossy()
        .into_owned();
    let _ = tx.try_send(Event::Open(url));
}

unsafe extern "C" fn called(ctx: *const c_void, port: u16) {
    // SAFETY: as for `status`.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let _ = tx.try_send(Event::Called(port));
}

unsafe extern "C" fn selected(ctx: *const c_void, place: *const c_char) {
    // SAFETY: as for `status`, with a NUL-terminated text it owns.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let place = unsafe { CStr::from_ptr(place) }.to_string_lossy();
    let _ = tx.try_send(Event::Selected(Place::read(&place)));
}

unsafe extern "C" fn found(
    ctx: *const c_void,
    matched: bool,
    has_total: bool,
    total: u32,
    current: i32,
    capped: bool,
) {
    // SAFETY: as for `status`.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let _ = tx.try_send(Event::Found(Found {
        matched,
        total: (matched && has_total).then_some(total as usize),
        current: (matched && current >= 0).then_some(current as usize),
        capped,
    }));
}

unsafe extern "C" fn ask(
    ctx: *const c_void,
    id: u32,
    kind: c_int,
    message: *const c_char,
    default: *const c_char,
) {
    // SAFETY: as for `status`, with NUL-terminated texts it owns.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let text = |p| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    let ask = match kind {
        0 => Ask::Alert,
        1 => Ask::Confirm,
        _ => Ask::Prompt,
    };
    let _ = tx.try_send(Event::Dialog {
        id,
        ask,
        message: text(message),
        default: text(default),
    });
}

unsafe extern "C" fn pick(ctx: *const c_void, id: u32, multiple: bool, directories: bool) {
    // SAFETY: as for `status`.
    let tx = unsafe { &*ctx.cast::<Events>() };
    let _ = tx.try_send(Event::Files {
        id,
        multiple,
        directories,
    });
}

unsafe extern "C" fn receive(
    ctx: *mut c_void,
    data: *const u8,
    w: usize,
    h: usize,
    before: *const c_char,
    after: *const c_char,
    changed: bool,
) {
    // SAFETY: freeze calls back once, with null on failure or a borrowed
    // tightly packed BGRA buffer and NUL-terminated before/after layout JSON.
    let tx = unsafe { Box::from_raw(ctx.cast::<Reply>()) };
    let freeze = if data.is_null() || before.is_null() || after.is_null() {
        if changed {
            Freeze::Changed
        } else {
            Freeze::Failed
        }
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(data, w * h * 4) };
        let before = unsafe { CStr::from_ptr(before) }.to_str().ok();
        let after = unsafe { CStr::from_ptr(after) }.to_str().ok();
        match before
            .zip(after)
            .and_then(|(b, a)| capture::reconcile(b, a))
        {
            Some(layout) => Frame::new(w as u32, h as u32, bytes.to_owned(), layout.as_bytes())
                .map_or(Freeze::Failed, Freeze::Ready),
            None => Freeze::Changed,
        }
    };
    let _ = tx.try_send(freeze);
}

unsafe extern "C" fn answer(ctx: *mut c_void, ok: bool, text: *const c_char) {
    // SAFETY: call answers once, with a NUL-terminated string it owns.
    let tx = unsafe { Box::from_raw(ctx.cast::<Answer>()) };
    let text = unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned();
    let _ = tx.try_send(if ok { Ok(text) } else { Err(text) });
}

impl Host {
    /// A host whose page tells `Browser` what it does. No page exists
    /// until the first `load`.
    pub fn new(window: &mut Window, cx: &mut Context<Browser>) -> std::rc::Rc<Self> {
        let (tx, rx) = async_channel::unbounded();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                if this
                    .update_in(cx, |b, window, cx| b.hear(event, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        std::rc::Rc::new(Self {
            web: Default::default(),
            rules: Default::default(),
            dark: Default::default(),
            theme: Default::default(),
            active: Default::default(),
            store: Default::default(),
            events: Box::new(tx),
        })
    }

    /// Keeps the cookies and site data of the page the next `load` makes in
    /// `store`; `None` keeps them in memory, for that page alone.
    pub fn keep_in(&self, store: Option<Store>) {
        *self.store.borrow_mut() = store;
    }

    /// Lets go of the page and its history. A `load` makes another.
    pub fn close(&self) {
        if let Some(web) = self.web.take() {
            // SAFETY: consumes the retain from new, detaching before status drops.
            unsafe { chasm_browser_drop(web) }
        }
    }

    pub fn load(&self, address: Option<&CStr>) {
        // A test's thread isn't the main thread WebKit needs.
        if cfg!(test) {
            return;
        }
        let web = self.web.get().unwrap_or_else(|| {
            let store = self.store.borrow();
            let kept = store.as_ref().map(names);
            let (store, sessions) = (kept.as_ref()).map_or((ptr::null(), ptr::null()), |(s, f)| {
                (s.as_ptr(), f.as_ptr())
            });
            // SAFETY: the box keeps the sender at a stable address on GPUI's
            // main thread, and the strings are copied before the call returns.
            let web = unsafe {
                chasm_browser_new(
                    ptr::from_ref(&*self.events).cast(),
                    status,
                    focused,
                    history,
                    moved,
                    open,
                    ask,
                    pick,
                    selected,
                    found,
                    concat!(include_str!("console.js"), "\0").as_ptr().cast(),
                    concat!(include_str!("selection.js"), "\0").as_ptr().cast(),
                    store,
                    sessions,
                )
            };
            // SAFETY: the view is live.
            unsafe { chasm_browser_dark(web, self.sees_dark()) }
            if self.active.get() {
                // SAFETY: the view is live.
                unsafe { chasm_browser_set_active(web, true) }
            }
            // Only a server's page has rules.
            if let Some(rules) = &*self.rules.borrow() {
                // SAFETY: as for `chasm_browser_new`; the scripts are copied.
                unsafe {
                    chasm_browser_watch(
                        web,
                        ptr::from_ref(&*self.events).cast(),
                        called,
                        concat!(include_str!("calls_page.js"), "\0").as_ptr().cast(),
                        concat!(include_str!("calls.js"), "\0").as_ptr().cast(),
                    )
                }
                // SAFETY: the view is live, and copies the rules at once.
                unsafe { chasm_browser_guard(web, rules.as_ptr()) }
            }
            self.web.set(Some(web));
            web
        });
        // SAFETY: all calls borrow the live retained view and copy strings immediately.
        unsafe { chasm_browser_load(web, address.map_or(ptr::null(), CStr::as_ptr)) }
    }

    /// Keeps the page to WebKit content rules `rules`, in place of any
    /// before them. What is loaded after this waits for them.
    pub fn guard(&self, rules: &str) {
        let Ok(rules) = CString::new(rules) else {
            return;
        };
        if self.rules.borrow().as_ref() == Some(&rules) {
            return;
        }
        if let Some(web) = self.web.get() {
            // SAFETY: Host owns the view, which copies the rules at once.
            unsafe { chasm_browser_guard(web, rules.as_ptr()) }
        }
        *self.rules.borrow_mut() = Some(rules);
    }

    /// Keeps timers unthrottled while an agent drives a hidden page; restores
    /// WebKit's inactive throttling once idle.
    pub fn set_active(&self, active: bool) {
        if self.active.replace(active) != active
            && let Some(web) = self.web.get()
        {
            // SAFETY: Host owns the view.
            unsafe { chasm_browser_set_active(web, active) }
        }
    }

    /// Has the page prefer dark or light, whatever the window around it is.
    pub fn set_dark(&self, dark: bool) {
        let had = self.sees_dark();
        self.dark.set(dark);
        self.apply_dark(had);
    }

    /// Has a page out of view prefer dark or light, whatever `set_dark`
    /// says, until `None` or until it shows.
    pub fn set_theme(&self, dark: Option<bool>) {
        let had = self.sees_dark();
        self.theme.set(dark);
        self.apply_dark(had);
    }

    pub fn theme(&self) -> Option<bool> {
        self.theme.get()
    }

    fn sees_dark(&self) -> bool {
        self.theme.get().unwrap_or(self.dark.get())
    }

    fn apply_dark(&self, had: bool) {
        let dark = self.sees_dark();
        if had != dark
            && let Some(web) = self.web.get()
        {
            // SAFETY: Host owns the view.
            unsafe { chasm_browser_dark(web, dark) }
        }
    }

    /// Goes one page back in the page's history, or forward.
    pub fn go(&self, forward: bool) {
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_go(web, forward) }
    }

    /// Answers the page's dialog `id`: `None` cancels it, and `Some` is
    /// OK, with the text a prompt answers.
    pub fn answer(&self, id: u32, text: Option<&str>) {
        let Some(web) = self.web.get() else { return };
        let text = text.map(|t| CString::new(t.replace('\0', "")).unwrap_or_default());
        // SAFETY: Host owns the view, which copies the text at once.
        unsafe { chasm_browser_answer(web, id, text.as_deref().map_or(ptr::null(), CStr::as_ptr)) }
    }

    /// Gives the page's request `id` these files, or cancels it with none.
    pub fn choose(&self, id: u32, paths: &[std::path::PathBuf]) {
        use std::os::unix::ffi::OsStrExt;
        let Some(web) = self.web.get() else { return };
        let paths: Vec<CString> = (paths.iter())
            .filter_map(|p| CString::new(p.as_os_str().as_bytes()).ok())
            .collect();
        let ptrs: Vec<*const c_char> = paths.iter().map(|p| p.as_ptr()).collect();
        // SAFETY: Host owns the view, which copies the paths at once.
        unsafe { chasm_browser_choose(web, id, ptrs.as_ptr(), ptrs.len()) }
    }

    /// The address of the page that is loaded, once one is.
    pub fn url(&self) -> Option<String> {
        let web = self.web.get()?;
        let mut buf = [0 as c_char; 2048];
        // SAFETY: the live view writes at most the buffer's length, NUL included.
        if !unsafe { chasm_browser_url(web, buf.as_mut_ptr(), buf.len()) } {
            return None;
        }
        // SAFETY: a true result left a NUL-terminated string in the buffer.
        let url = unsafe { CStr::from_ptr(buf.as_ptr()) };
        Some(url.to_string_lossy().into_owned())
    }

    /// Shows the page at `r`, cut away under GPUI's floating layers over
    /// it, which would be drawn under it, and shaded by their shadows:
    /// called in a paint, once the frame's layers are placed. Without
    /// `input` it gives back the keys and leaves presses to GPUI.
    pub fn show(&self, r: Rect, input: bool, window: &gpui::Window) {
        let Some(web) = self.web.get() else { return };
        let Ok(view) = crate::macos::ns_view(window) else {
            return;
        };
        let layers = chasm_ui::float::holes(r, window);
        let holes: Vec<f32> = (layers.iter())
            .flat_map(|h| {
                let b = h.bounds;
                [
                    b.origin.x,
                    b.origin.y,
                    b.size.width,
                    b.size.height,
                    h.radius,
                ]
            })
            .map(f32::from)
            .collect();
        let shadows: Vec<f32> = (layers.iter())
            .flat_map(|h| h.casts().map(|(cast, shadow)| (cast, h.radius, shadow)))
            .flat_map(|(cast, radius, shadow)| {
                let color = gpui::Rgba::from(shadow.color);
                [
                    cast.origin.x.into(),
                    cast.origin.y.into(),
                    cast.size.width.into(),
                    cast.size.height.into(),
                    radius.into(),
                    shadow.blur_radius.into(),
                    color.r,
                    color.g,
                    color.b,
                    color.a,
                ]
            })
            .collect();
        self.set_theme(None);
        // SAFETY: the live GPUI parent and its child are on the main
        // thread, and the holes and shadows are copied before the calls
        // return.
        unsafe {
            // First, as a page that takes none isn't given the keys.
            chasm_browser_take_input(web, input);
            chasm_browser_show(
                web,
                ptr::from_ref(view).cast(),
                r.origin.x.into(),
                r.origin.y.into(),
                r.size.width.into(),
                r.size.height.into(),
            );
            chasm_browser_holes(web, holes.as_ptr(), holes.len() / 5);
            chasm_browser_shadows(web, shadows.as_ptr(), shadows.len() / 10);
        }
    }

    pub fn hide(&self, _: &mut App) {
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_hide(web) }
    }

    /// Re-applies GPUI's cursor rect if WebKit overwrote `NSCursor` after
    /// the page hid.
    pub fn sync_cursor(&self) {
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_sync_cursor(web) }
    }

    /// Readies a page out of view for a capture, laid out at `size`, which
    /// it keeps until it shows, or else at the size it has.
    /// [`Self::unstage`] ends it.
    pub fn stage(&self, size: Option<PageSize>, _: &Window) {
        let (Some(web), Some(size)) = (self.web.get(), size) else {
            return;
        };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_lay_out(web, size.width(), size.height()) }
    }

    /// WebKit captures a hidden page, so there is nothing to put back.
    pub fn unstage(&self) {}

    pub fn return_focus(&self) {
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_focus(web) }
    }

    /// Whether the page has the keys natively.
    pub fn has_focus(&self) -> bool {
        let Some(web) = self.web.get() else {
            return false;
        };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_has_focus(web) }
    }

    /// While `hold`, a page that has the keys natively keeps them, and
    /// its focus, but what is typed goes to GPUI. Giving the keys away or
    /// hiding the page ends it.
    pub fn hold_keys(&self, hold: bool) {
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_hold_keys(web, hold) }
    }

    /// Runs an Edit command on the page while it has the keys natively and
    /// isn't holding them for GPUI. Returns whether the page took it.
    pub fn edit(&self, op: Edit) -> bool {
        let Some(web) = self.web.get() else {
            return false;
        };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_edit(web, op as c_int) }
    }

    /// Searches the page for `query`, highlighting matches and scrolling
    /// the active one into view. When `keep_index` is set, an ongoing search
    /// stays at the current match instead of advancing to the next one.
    pub fn find(&self, query: &str, keep_index: bool) {
        let Some(web) = self.web.get() else { return };
        let Ok(query) = CString::new(query.replace('\0', "")) else {
            return;
        };
        // SAFETY: Host owns the view, which copies the query at once.
        unsafe { chasm_browser_find(web, query.as_ptr(), false, keep_index, MAX_MATCHES) }
    }

    /// Moves to the next or previous match of `query` in the page.
    pub fn find_step(&self, query: &str, forward: bool) {
        let Some(web) = self.web.get() else { return };
        let Ok(query) = CString::new(query.replace('\0', "")) else {
            return;
        };
        // SAFETY: Host owns the view, which copies the query at once.
        unsafe { chasm_browser_find(web, query.as_ptr(), !forward, false, MAX_MATCHES) }
    }

    /// Clears find highlights in the page.
    pub fn find_clear(&self) {
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_find_clear(web) }
    }

    /// Gives the page the keys natively once it shows next, unless it
    /// hides first, with GPUI's on `pane`, the browser's own.
    pub fn focus_when_shown(&self, pane: &FocusHandle, window: &mut Window, cx: &mut App) {
        window.focus(pane, cx);
        let Some(web) = self.web.get() else { return };
        // SAFETY: Host owns the view.
        unsafe { chasm_browser_focus_when_shown(web) }
    }

    /// Runs `body` as an async function in the page's world, or in
    /// Chasm's own, for its string result.
    pub fn run(
        &self,
        body: &str,
        page: bool,
    ) -> impl Future<Output = Result<String, String>> + use<> {
        let (tx, rx) = async_channel::bounded(1);
        let result = async move {
            rx.recv()
                .await
                .unwrap_or_else(|_| Err("The page stopped.".into()))
        };
        let Some(web) = self.web.get() else {
            let _ = tx.try_send(Err("The browser shows no page.".into()));
            return result;
        };
        let Ok(body) = CString::new(body) else {
            let _ = tx.try_send(Err("The script holds a NUL character.".into()));
            return result;
        };
        // SAFETY: the completion owns the sender independently of Host, and
        // the body is copied before the call returns.
        unsafe {
            chasm_browser_call(
                web,
                body.as_ptr(),
                page,
                Box::into_raw(Box::new(tx)).cast(),
                answer,
            )
        }
        result
    }

    /// The page's pixels and what `script`, which must end in a NUL,
    /// reads of its layout, reconciled between before and after the picture.
    pub fn freeze(
        &self,
        _window: &Window,
        script: &'static str,
    ) -> impl Future<Output = Freeze> + use<> {
        let (tx, rx) = async_channel::bounded(1);
        let frame = async move { rx.recv().await.unwrap_or(Freeze::Failed) };
        let Some(web) = self.web.get() else {
            return frame;
        };
        // SAFETY: the completion owns the sender independently of Host.
        unsafe {
            chasm_browser_freeze(
                web,
                CStr::from_bytes_with_nul(script.as_bytes())
                    .expect("a NUL-terminated script")
                    .as_ptr(),
                Box::into_raw(Box::new(tx)).cast(),
                receive,
            )
        }
        frame
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.close()
    }
}

/// What WebKit knows `store` by, and the file for its session's cookies.
fn names(store: &Store) -> (CString, CString) {
    use std::os::unix::ffi::OsStrExt;
    let sessions = store.dir.join("session-cookies");
    (
        CString::new(store.id.as_str()).unwrap_or_default(),
        CString::new(sessions.as_os_str().as_bytes()).unwrap_or_default(),
    )
}

/// Deletes the cookies and site data in `store`, whose pages are closed.
pub(super) fn clear(store: &Store) -> impl Future<Output = Result<(), String>> + use<> {
    unsafe extern "C" fn cleared(token: *mut c_void) {
        // SAFETY: called once, with the sender leaked below.
        let tx = unsafe { Box::from_raw(token.cast::<async_channel::Sender<()>>()) };
        let _ = tx.try_send(());
    }
    let (tx, rx) = async_channel::bounded(1);
    // A test's thread isn't the main thread WebKit needs.
    if cfg!(test) {
        let _ = tx.try_send(());
    } else {
        let (id, sessions) = names(store);
        // SAFETY: the strings are copied before the call returns, and the
        // sender is the callback's.
        unsafe {
            chasm_browser_clear(
                id.as_ptr(),
                sessions.as_ptr(),
                Box::into_raw(Box::new(tx)).cast(),
                cleared,
            )
        }
    }
    async move { rx.recv().await.map_err(|e| e.to_string()) }
}

pub(super) fn address(text: &str) -> Option<CString> {
    let text = text.trim();
    let url = if text.contains("://") {
        text.to_owned()
    } else {
        format!("http://{text}")
    };
    let address = CString::new(url).ok()?;
    // SAFETY: borrowed for the synchronous URL check.
    unsafe { chasm_browser_local(address.as_ptr()) }.then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_loopback_web_urls_without_credentials() {
        for url in [
            "localhost:3000",
            "http://127.0.0.2:5173/p?q=1",
            "https://[::1]:8000",
            "HTTPS://LOCALHOST/",
        ] {
            assert!(address(url).is_some(), "{url}");
        }
        for url in [
            "",
            "file:///tmp/foo",
            "https://localhost.example",
            "http://feature-x.demo.localhost:40000",
            "http://feature-x.demo.localhost.example:40000",
            "http://localhost@evil.test/",
            "http://user:pw@localhost",
            "http://0.0.0.0",
            "https://[::2]",
            "http://127.0.0.1.example",
            "javascript:alert(1)",
            "https://example.test/",
        ] {
            assert!(address(url).is_none(), "{url}");
        }
    }

    /// Runs `WebViewTest.m` on a real page, in a process of its own for
    /// AppKit's sake.
    fn web_view_test(args: &[&str]) {
        let dir = tempfile::tempdir().unwrap();
        let test = dir.path().join("web-view-test");
        // Read as the test runs: built in, the path would keep the crate's
        // build from being shared with other checkouts.
        let source =
            std::env::var("CARGO_MANIFEST_DIR").unwrap() + "/src/shell/browser/WebViewTest.m";
        let built = std::process::Command::new("xcrun")
            .args(["clang", "-fobjc-arc", "-fblocks", &source, "-o"])
            .arg(&test)
            .args(["-framework", "AppKit", "-framework", "WebKit"])
            .args(["-framework", "QuartzCore", "-framework", "Carbon"])
            .arg("-lsqlite3")
            .output()
            .unwrap();
        assert!(built.status.success(), "{built:?}");
        let ran = std::process::Command::new(&test)
            .args(args)
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&ran.stderr);
        assert!(ran.status.success(), "{}\n{errors}", ran.status);
    }

    #[test]
    fn a_store_keeps_a_sign_in_for_its_pages_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let ids = [(); 2].map(|_| {
            let id = format!("{:032x}", ulid::Ulid::generate().0);
            [&id[..8], &id[8..12], &id[12..16], &id[16..20], &id[20..]].join("-")
        });
        let files = ["mine", "other"].map(|name| dir.path().join(name).display().to_string());
        let ran = std::panic::catch_unwind(|| {
            for what in ["fill", "kept"] {
                web_view_test(&["store", what, &ids[0], &files[0], &ids[1], &files[1]]);
            }
        });
        // WebKit keeps the stores in the user's own Library.
        let library = std::env::home_dir()
            .unwrap()
            .join("Library/WebKit/web-view-test");
        let stores = library.join("WebsiteDataStore");
        for id in &ids {
            let _ = std::fs::remove_dir_all(stores.join(id));
        }
        let _ = std::fs::remove_dir(stores).and_then(|()| std::fs::remove_dir(library));
        ran.unwrap();
    }

    #[test]
    fn the_page_hears_right_clicks_and_webkits_menu_opens_nothing() {
        web_view_test(&[]);
    }

    #[test]
    fn a_page_out_of_view_is_captured_at_a_size_with_its_fades_ended() {
        web_view_test(&["capture"]);
    }

    #[test]
    fn a_wait_finds_what_the_page_shows() {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap() + "/src/shell/browser/";
        let files = ["wait.js", "wait_page.html", "wait_cases.json"].map(|f| format!("{dir}{f}"));
        web_view_test(&["look", &files[0], &files[1], &files[2]]);
    }

    #[test]
    fn keys_do_in_the_page_what_they_do_in_a_page_alone() {
        web_view_test(&["keys"]);
    }

    #[test]
    fn find_highlights_steps_and_counts_in_the_page() {
        web_view_test(&["find"]);
    }

    #[test]
    fn the_page_is_light_or_dark_apart_from_the_window() {
        web_view_test(&["dark"]);
    }

    #[test]
    fn the_page_reaches_only_the_ports_its_rules_allow() {
        use std::io::{Read, Write};
        let serve = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let _ = stream.read(&mut [0; 2048]);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\n\
                          Connection: close\r\n\r\npage",
                    );
                }
            });
            port
        };
        let (page, other) = (serve(), serve());
        let rules = |ports: &[u16]| {
            let forwarded = (ports.iter())
                .map(|&port| chasm_client::tunnel::Forwarded {
                    remote: port,
                    local: port,
                })
                .collect();
            crate::remote_ports::ServerPorts {
                server: "build-box".into(),
                forwarded,
            }
            .rules()
        };
        web_view_test(&[
            "guard",
            &page.to_string(),
            &other.to_string(),
            &rules(&[page]),
            &rules(&[page, other]),
            include_str!("calls_page.js"),
            include_str!("calls.js"),
            include_str!("calls_test.js"),
        ]);
    }
}
