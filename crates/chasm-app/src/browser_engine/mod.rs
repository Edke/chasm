//! A local page rendered offscreen on Linux, for a pane that paints it
//! itself. `helper.c` runs WebKitGTK in its own process on a private
//! broadway display, with WebKit's sandbox on, and streams the page's pixels
//! back; this module owns that process and forwards input to it. The pages
//! that share cookies and site data share a process ([`store`]). It mirrors `shell/browser/native.rs`: statuses,
//! the committed address, the local-only rule and `freeze` mean the same.
//!
//! Positions and sizes are in points, which are the page's CSS pixels. The
//! page draws at the scale `show` asks for, so a bitmap has that many
//! pixels to the point. Its pixels are tightly packed premultiplied BGRA,
//! which `capture::Frame::new` and GPUI's `RenderImage` take.
mod check;
mod protocol;
mod store;
#[cfg(test)]
mod tests;

pub(crate) use check::check;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use chasm_protocol::BrowserUrl;
use protocol::{Command as Cmd, Message};
use store::Store;

/// The status of a page on its way, as `helper.c` and `WebView.m` send it.
pub(crate) const LOADING: &str = "Loading…";

/// What Annotate reads of a page's layout, for checks that freeze one.
const LAYOUT: &str = include_str!("../shell/browser/layout.js");

/// The SHA-256, in hex, of the helper `build.rs` compiled, when WebKitGTK 4.1
/// was there to build it. The installer checks the helper it installs
/// against it.
const HELPER_SHA256: Option<&str> = option_env!("CHASM_WEBKIT_HELPER_SHA256");

/// The helper's name beside chasm-app in an installation.
const HELPER_NAME: &str = "chasm-webkit";

/// The most of the helper's startup errors a status shows.
const STARTUP_ERROR_BYTES: usize = 4096;

/// The helper `build.rs` compiled for this build of chasm-app, which an
/// installation puts beside it as `chasm-webkit`. Only chasm-app in the Cargo
/// profile directory that built it finds one.
pub(crate) fn built_helper() -> io::Result<PathBuf> {
    let exe = chasm_core::executable()?;
    find_built(&exe, built_helper_sha256()?).ok_or_else(|| {
        io::Error::other(format!(
            "the page helper built with {} isn't in its build directory",
            exe.display()
        ))
    })
}

/// The SHA-256, in hex, of the helper built with this chasm-app.
pub(crate) fn built_helper_sha256() -> io::Result<&'static str> {
    HELPER_SHA256.ok_or_else(|| {
        io::Error::other("this build has no WebKitGTK 4.1 2.42 or later, which the page needs")
    })
}

/// The helper with this digest in the build tree `exe` is in. Its directory,
/// `<profile>/build/chasm-app/<hash>/out`, can't be known when chasm-app
/// compiles, and helpers of earlier builds stay in others like it.
fn find_built(exe: &Path, sha256: &str) -> Option<PathBuf> {
    use sha2::Digest;
    let package = Path::new("build/chasm-app");
    let dir = exe.parent()?;
    // Tests run from a directory like the helper's.
    let builds = match dir.parent().and_then(Path::parent) {
        Some(builds) if builds.ends_with(package) => builds.to_path_buf(),
        _ => dir.join(package),
    };
    std::fs::read_dir(builds)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("out").join(HELPER_NAME))
        .find(|helper| {
            std::fs::read(helper).is_ok_and(|bytes| {
                let digest = sha2::Sha256::digest(&bytes);
                let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                hex == sha256
            })
        })
}

/// The helper to run: the one built with chasm-app while chasm-app runs from
/// the Cargo profile directory that built it, and otherwise only the
/// `chasm-webkit` beside chasm-app, as installed. A moved app never runs a
/// helper from the build tree or from PATH.
fn helper_path() -> io::Result<PathBuf> {
    resolve_helper(&chasm_core::executable()?, built_helper_sha256()?)
}

/// Whether the helper can show a page with the libraries installed here.
/// The first call runs it to see, so [`warm`] makes that one off the main
/// thread; a WebKitGTK installed later counts after a restart.
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| helper_path().is_ok_and(|helper| passes_check(&helper)))
}

/// Finds out whether pages can show, for [`available`] to tell at once.
pub(crate) fn warm() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("browser-engine-check".into())
            .spawn(available);
    });
}

fn passes_check(helper: &Path) -> bool {
    let mut command = Command::new(helper);
    // The dynamic loader sees the environment pages run with.
    command.arg("--check").env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let quiet = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    quiet.status().is_ok_and(|status| status.success())
}

fn resolve_helper(exe: &Path, sha256: &str) -> io::Result<PathBuf> {
    if let Some(built) = find_built(exe, sha256) {
        return Ok(built);
    }
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other(format!("no directory holds {}", exe.display())))?;
    let sibling = dir.join(HELPER_NAME);
    // As installed: a file, not a link to one elsewhere.
    match std::fs::symlink_metadata(&sibling) {
        Ok(meta) if meta.is_file() => Ok(sibling),
        _ => Err(io::Error::other(format!(
            "{} is missing; reinstall Chasm",
            sibling.display()
        ))),
    }
}

/// How long the helper gets to exit once told to, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// A page's pixels.
pub(crate) struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// A live page's pixels, of a page `width` by `height` points.
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub bitmap: Bitmap,
}

/// A frozen page: the pixels and `layout.js`'s reading of them, taken
/// together while the layout held still.
pub(crate) struct Capture {
    pub bitmap: Bitmap,
    pub layout: String,
}

/// The outcome of a freeze attempt from the helper.
pub(crate) enum Freeze {
    Ready(Capture),
    /// The page changed while it was being captured; trying again may work.
    Changed,
    Failed,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub platform: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pointer {
    Move,
    Down(Button),
    Up(Button),
    /// The pointer left the page, so hover ends.
    Leave,
}

/// What the page did to its history or asked for, as `WebView.m`
/// reports it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Nav {
    /// Whether the page's history has a page before this one, and after.
    History { back: bool, forward: bool },
    /// The page was to go to `url`, which the rules of [`Engine::guard`]
    /// stopped, `sent` with a form's content.
    Moved { url: String, sent: bool },
    /// The page asked for this address in a new window.
    Open(String),
    /// A page with rules called this port of its server's, or for 0, it is
    /// a new document.
    Called(u16),
    /// Where the user selected text on the page, as `selection.js` says
    /// it, or nowhere if empty.
    Selected(String),
    /// The page called alert, confirm or prompt, and its script waits
    /// until [`Engine::answer`] answers `id`.
    Dialog {
        id: u32,
        kind: DialogKind,
        message: String,
        default: String,
    },
    /// The page asks for a file, or several, as a file input clicked
    /// does, and waits until [`Engine::choose`] answers `id`.
    Files { id: u32, multiple: bool },
    /// The page copied or cut this text to its clipboard.
    Clipboard(String),
    /// Outcome of a find-in-page search.
    Found {
        matched: bool,
        total: u32,
        capped: bool,
    },
}

/// Which of the page's dialogs a [`Nav::Dialog`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DialogKind {
    Alert,
    Confirm,
    Prompt,
}

/// The local page `text` names, reading a bare `host:port` as HTTP.
pub(crate) fn address(text: &str) -> Option<BrowserUrl> {
    let text = text.trim();
    let url = if text.contains("://") {
        text.to_owned()
    } else {
        format!("http://{text}")
    };
    BrowserUrl::try_from(url).ok()
}

/// One page in the helper process of its store, opened by the first `load`
/// and again by a `load` after it stopped. Dropping it closes the page, and
/// ends the helper with its last page, without waiting for it. Every method
/// only queues work for the helper, so none blocks on the page.
pub(crate) struct Engine {
    status: async_channel::Sender<Option<String>>,
    frames: async_channel::Sender<()>,
    nav: async_channel::Sender<Nav>,
    /// Where the page's cookies and site data are kept, if not in memory.
    store: RefCell<Option<PathBuf>>,
    process: RefCell<Option<Process>>,
    /// The last address `load` was given.
    address: RefCell<Option<BrowserUrl>>,
    /// The rules the page is kept to, for a helper that starts again.
    rules: RefCell<Option<String>>,
    /// Whether the page is dark, for a helper that starts again.
    dark: Cell<bool>,
    /// The page's own dark or light, for a helper that starts again.
    theme: Cell<Option<bool>>,
    shown: Cell<Option<(u32, u32, f32)>>,
    focused: Cell<bool>,
}

impl Engine {
    /// `status` gets what `WebView.m` reports: `Some(LOADING)` as a page
    /// starts, `None` once it has loaded, or a line of trouble. `frames`
    /// gets a nudge when `take_frame` has a new frame, and `nav` what the
    /// page did to its history or asked to open.
    pub fn new(
        status: async_channel::Sender<Option<String>>,
        frames: async_channel::Sender<()>,
        nav: async_channel::Sender<Nav>,
    ) -> Self {
        Self {
            status,
            frames,
            nav,
            store: RefCell::new(None),
            process: RefCell::new(None),
            address: RefCell::new(None),
            rules: RefCell::new(None),
            dark: Cell::new(false),
            theme: Cell::new(None),
            shown: Cell::new(None),
            focused: Cell::new(false),
        }
    }

    /// Keeps the cookies and site data of the pages it opens from now on in
    /// `dir`, shared with every page kept there; `None` keeps them in memory,
    /// for the page alone.
    pub fn keep_in(&self, dir: Option<PathBuf>) {
        *self.store.borrow_mut() = dir;
    }

    /// Closes the page. A `load` opens it again.
    pub fn close(&self) {
        self.process.borrow_mut().take();
    }

    /// Whether the page is open.
    pub fn has_page(&self) -> bool {
        self.process.borrow().as_ref().is_some_and(Process::alive)
    }

    /// Opens `address`, or retries the last address that didn't finish
    /// loading, or reloads the page. After the helper stopped, `None` opens
    /// the address it last showed, or else the last address asked for.
    pub fn load(&self, address: Option<&BrowserUrl>) {
        if let Some(address) = address {
            *self.address.borrow_mut() = Some(address.clone());
        }
        if self.has_page() {
            return self.send(Cmd::Load(address.map(BrowserUrl::as_str)));
        }
        let last = self.url().and_then(|url| BrowserUrl::try_from(url).ok());
        let Some(target) = address
            .cloned()
            .or(last)
            .or_else(|| self.address.borrow().clone())
        else {
            return;
        };
        let process = match Process::open(
            self.store.borrow().as_deref(),
            self.status.clone(),
            self.frames.clone(),
            self.nav.clone(),
        ) {
            Ok(process) => process,
            Err(e) => {
                let _ = self
                    .status
                    .force_send(Some(format!("Cannot start the page: {e}.")));
                return;
            }
        };
        if let Some((w, h, scale)) = self.shown.get() {
            process.send(Cmd::Show(w, h, scale.into()));
        }
        if self.focused.get() {
            process.send(Cmd::Focus(true));
        }
        process.send(Cmd::Dark(self.dark.get()));
        if let Some(dark) = self.theme.get() {
            process.send(Cmd::Theme(Some(dark)));
        }
        process.send(Cmd::Scripts {
            in_page: include_str!("../shell/browser/console.js"),
            own: include_str!("../shell/browser/selection.js"),
        });
        if let Some(rules) = &*self.rules.borrow() {
            process.send(Cmd::Watch {
                in_page: include_str!("../shell/browser/calls_page.js"),
                own: include_str!("../shell/browser/calls.js"),
            });
            process.send(Cmd::Guard(rules));
        }
        process.send(Cmd::Load(Some(target.as_str())));
        *self.process.borrow_mut() = Some(process);
    }

    /// Keeps the page to WebKit content rules `rules`, in place of any
    /// before them. What is loaded after this waits for them.
    pub fn guard(&self, rules: &str) {
        if self.rules.borrow().as_deref() != Some(rules) {
            self.send(Cmd::Guard(rules));
            *self.rules.borrow_mut() = Some(rules.to_owned());
        }
    }

    /// Has the page prefer dark or light, as every page in its helper does.
    pub fn set_dark(&self, dark: bool) {
        if self.dark.replace(dark) != dark {
            self.send(Cmd::Dark(dark));
        }
    }

    /// Has this page alone prefer dark or light, whatever `set_dark` says,
    /// until `None`, after which no frame has it any more. It takes a
    /// moment, and is lost if the page's process stops: `matchMedia` tells.
    pub fn set_theme(&self, dark: Option<bool>) {
        let had = self.theme.replace(dark);
        if dark.is_none() {
            if had.is_none() {
                return;
            }
            let process = self.process.borrow();
            let Some(process) = process.as_ref().filter(|p| p.alive()) else {
                return;
            };
            let mut state = process.shared.state.lock().unwrap();
            state.frame = None;
            state.unthemed_due += 1;
        }
        self.send(Cmd::Theme(dark));
    }

    /// Goes one page back in the page's history, or forward.
    pub fn go(&self, forward: bool) {
        self.send(Cmd::Go(forward));
    }

    /// Answers the page's dialog `id`: `None` cancels it, and `Some` is
    /// OK, with the text a prompt answers.
    pub fn answer(&self, id: u32, text: Option<&str>) {
        self.send(Cmd::Answer(id, text));
    }

    /// Gives the page's request `id` these files, or cancels it with none.
    pub fn choose(&self, id: u32, paths: &[&str]) {
        self.send(Cmd::Choose(id, paths));
    }

    /// The last local address the page showed, once it has shown one.
    pub fn url(&self) -> Option<String> {
        let process = self.process.borrow();
        process.as_ref()?.shared.state.lock().unwrap().url.clone()
    }

    /// Lays the page out at `width` by `height` points and lets it paint
    /// at `scale` pixels to the point, or fewer for a page too large.
    pub fn show(&self, width: u32, height: u32, scale: f32) {
        let shown = Some((width, height, scale));
        if self.shown.replace(shown) != shown {
            self.send(Cmd::Show(width, height, scale.into()));
        }
    }

    /// Lets a shown page paint at `scale` pixels to the point, at the size
    /// last shown.
    pub fn rescale(&self, scale: f32) {
        if let Some((w, h, _)) = self.shown.get() {
            self.show(w, h, scale);
        }
    }

    /// Stops painting, drops an unread frame, releases held buttons and
    /// fails pending freezes.
    pub fn hide(&self) {
        self.shown.set(None);
        self.focused.set(false);
        if let Some(process) = self.process.borrow().as_ref() {
            process.shared.state.lock().unwrap().frame = None;
            process.send(Cmd::Hide);
        }
    }

    /// Whether keys go to the page, as when its pane has the keyboard.
    pub fn focus(&self, focused: bool) {
        self.focused.set(focused);
        self.send(Cmd::Focus(focused));
    }

    /// A pointer event at `x`, `y` points from the page's top left.
    pub fn pointer(&self, pointer: Pointer, x: f32, y: f32, modifiers: Modifiers) {
        let (kind, button) = match pointer {
            Pointer::Move => (0, Button::Left),
            Pointer::Down(button) => (1, button),
            Pointer::Up(button) => (2, button),
            Pointer::Leave => (3, Button::Left),
        };
        let button = match button {
            Button::Left => 1,
            Button::Middle => 2,
            Button::Right => 3,
        };
        self.send(Cmd::Pointer {
            kind,
            button,
            mods: protocol::modifiers(modifiers),
            x: x.into(),
            y: y.into(),
        });
    }

    /// Scrolls the page under `x`, `y` by `dx`, `dy` points; positive `dy`
    /// shows what is further down.
    pub fn scroll(&self, x: f32, y: f32, dx: f32, dy: f32, modifiers: Modifiers) {
        self.send(Cmd::Scroll {
            mods: protocol::modifiers(modifiers),
            x: x.into(),
            y: y.into(),
            dx: dx.into(),
            dy: dy.into(),
        });
    }

    /// Puts `text` on the helper's clipboard, or clears it when empty.
    pub fn set_clipboard(&self, text: &str) {
        self.send(Cmd::Clipboard(text));
    }

    /// Searches the page for `query`, counting up to `max_count` matches.
    pub fn find(&self, query: &str, max_count: u32) {
        self.send(Cmd::Find { query, max_count });
    }

    /// Moves to the next (`true`) or previous (`false`) match.
    pub fn find_step(&self, forward: bool) {
        self.send(Cmd::FindStep(forward));
    }

    /// Clears find highlights in the page.
    pub fn find_clear(&self) {
        self.send(Cmd::FindClear);
    }

    /// A key going down or up. `key` is a GPUI key name such as `enter`,
    /// `left` or `a`, and `text` what it types, such as `A` with shift.
    /// Returns false for a key the page can't be given.
    pub fn key(&self, key: &str, text: Option<&str>, modifiers: Modifiers, down: bool) -> bool {
        let Some(keyval) = protocol::keyval(key, text) else {
            return false;
        };
        self.send(Cmd::Key {
            down,
            keyval,
            mods: protocol::modifiers(modifiers),
        });
        true
    }

    /// The newest frame since the last call. Taking it lets the helper send
    /// the next, so an unread page costs nothing.
    pub fn take_frame(&self) -> Option<Frame> {
        let process = self.process.borrow();
        let process = process.as_ref()?;
        let frame = process.shared.state.lock().unwrap().frame.take();
        if frame.is_some() {
            process.send(Cmd::Ack);
        }
        frame
    }

    /// The shown page's pixels and layout, or `None` when it is hidden,
    /// loading, not local or wouldn't hold still, or a script outlasts the
    /// helper's five-second limit. It is of the page at the size and
    /// scale last shown. One asked for while an earlier freeze still waits on the
    /// page starts once that one is answered, and fails if a newer one is
    /// asked for first.
    pub fn freeze(&self, script: &str) -> async_channel::Receiver<Freeze> {
        let (tx, rx) = async_channel::bounded(1);
        let process = self.process.borrow();
        let Some(process) = process.as_ref() else {
            let _ = tx.try_send(Freeze::Failed);
            return rx;
        };
        let id = process.shared.next_freeze.fetch_add(1, Ordering::Relaxed);
        {
            // The reader marks the helper stopped before it fails the
            // freezes under this lock, so none is left waiting.
            let mut state = process.shared.state.lock().unwrap();
            if !process.alive() {
                let _ = tx.try_send(Freeze::Failed);
                return rx;
            }
            state.freezes.insert(id, tx);
        }
        process.send(Cmd::Freeze(id, script));
        rx
    }

    /// Runs `body` as an async function in the page's world, or in
    /// Chasm's own, for its string result. The helper answers once the
    /// script settles, or with an error; nothing answers if it never
    /// settles, so a caller bounds its wait.
    pub fn run(&self, body: &str, page: bool) -> async_channel::Receiver<Result<String, String>> {
        let (tx, rx) = async_channel::bounded(1);
        let process = self.process.borrow();
        let Some(process) = process.as_ref() else {
            let _ = tx.try_send(Err("The browser shows no page.".into()));
            return rx;
        };
        let id = process.shared.next_run.fetch_add(1, Ordering::Relaxed);
        {
            let mut state = process.shared.state.lock().unwrap();
            if !process.alive() {
                let _ = tx.try_send(Err("The page stopped.".into()));
                return rx;
            }
            state.runs.insert(id, tx);
        }
        process.send(Cmd::Run { id, page, body });
        rx
    }

    fn send(&self, command: Cmd) {
        if let Some(process) = self.process.borrow().as_ref() {
            process.send(command);
        }
    }
}

impl Drop for Engine {
    /// Ends the channels here, so that what waits on them is woken by the
    /// thread that drops the page. The reader thread would otherwise do it
    /// later, and waking tasks from another thread while a headless app quits
    /// can deadlock GPUI's test scheduler.
    fn drop(&mut self) {
        self.status.close();
        self.frames.close();
        self.nav.close();
    }
}

struct Shared {
    state: Mutex<State>,
    /// The process is gone or going.
    stopped: AtomicBool,
    next_freeze: AtomicU32,
    next_run: AtomicU32,
}

#[derive(Default)]
struct State {
    url: Option<String>,
    frame: Option<Frame>,
    /// How often the page's own theme ended without the helper saying so
    /// yet: its frames until then can have it.
    unthemed_due: u32,
    freezes: HashMap<u32, async_channel::Sender<Freeze>>,
    runs: HashMap<u32, async_channel::Sender<Result<String, String>>>,
}

/// Deletes the cookies and site data kept in `dir`, ending the pages that
/// use them first.
pub(crate) fn clear(dir: &Path) -> async_channel::Receiver<io::Result<()>> {
    Store::kept(dir).map_or_else(
        |e| {
            let (tx, rx) = async_channel::bounded(1);
            let _ = tx.try_send(Err(e));
            rx
        },
        |store| store.clear(),
    )
}

/// A page in a helper: a writer thread feeds it commands, and a reader
/// thread takes its messages.
struct Process {
    commands: mpsc::Sender<Vec<u8>>,
    socket: UnixStream,
    shared: Arc<Shared>,
    store: Store,
    id: u64,
}

impl Process {
    fn open(
        dir: Option<&Path>,
        status: async_channel::Sender<Option<String>>,
        frames: async_channel::Sender<()>,
        nav: async_channel::Sender<Nav>,
    ) -> io::Result<Self> {
        helper_path()?;
        let store = dir.map_or_else(Store::in_memory, Store::kept)?;
        let (socket, theirs) = UnixStream::pair()?;
        let (mut writer, reader) = (socket.try_clone()?, socket.try_clone()?);
        let (commands, queue) = mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("browser-engine-writer".into())
            .spawn(move || {
                use std::io::Write;
                for message in queue {
                    if writer.write_all(&message).is_err() {
                        break;
                    }
                }
                let _ = writer.shutdown(std::net::Shutdown::Write);
            })?;
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            stopped: AtomicBool::new(false),
            next_freeze: AtomicU32::new(1),
            next_run: AtomicU32::new(1),
        });
        let id = store.open(theirs);
        let process = Self {
            commands,
            socket,
            shared: shared.clone(),
            store: store.clone(),
            id,
        };
        let reading = Reader {
            shared,
            status,
            frames,
            nav,
            store,
            id,
        };
        std::thread::Builder::new()
            .name("browser-engine-reader".into())
            .spawn(move || reading.run(reader))?;
        Ok(process)
    }

    fn alive(&self) -> bool {
        !self.shared.stopped.load(Ordering::Acquire)
    }

    fn send(&self, command: Cmd) {
        if self.alive() {
            let _ = self.commands.send(command.encode());
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        self.store.close(self.id);
    }
}

fn helper_command(
    helper: &Path,
    dir: &Path,
    theirs: UnixStream,
    stderr: std::fs::File,
) -> io::Result<Command> {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    let home = dir.join("home");
    std::fs::create_dir(&home)?;
    let mut command = Command::new(helper);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .env("CHASM_WEBKIT_BUILD", chasm_build::BUILD_ID)
        .env("HOME", &home)
        .env("TMPDIR", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("GDK_BACKEND", "broadway")
        .env("BROADWAY_DISPLAY", ":0")
        .env("GDK_SCALE", "1")
        .env("GDK_DPI_SCALE", "1")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        // Desktop input methods need the session's daemons, which the
        // helper doesn't reach; GTK's own composes keys into text.
        .env("GTK_IM_MODULE", "gtk-im-context-simple")
        .env("GSETTINGS_BACKEND", "memory")
        .env("GIO_USE_VFS", "local");
    for name in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "LANGUAGE", "TZ"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let fd = OwnedFd::from(theirs);
    // SAFETY: dup2 and fcntl are async-signal-safe. The child gets the
    // socket as fd 3 without close-on-exec; `fd` stays open until spawn
    // returns because the closure owns it.
    unsafe {
        command.pre_exec(move || {
            let raw = fd.as_raw_fd();
            let ok = if raw == 3 {
                libc::fcntl(raw, libc::F_SETFD, 0) == 0
            } else {
                libc::dup2(raw, 3) == 3
            };
            if ok {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    Ok(command)
}

/// The helper's private directory: its `XDG_RUNTIME_DIR`, `HOME` and
/// broadway sockets, readable only by the user. The helper removes it as
/// it exits, and its store does once the helper is gone, in case it was
/// killed. `helper.c` relies on the `chasm-webkit-` prefix.
struct Runtime(PathBuf);

impl Runtime {
    fn create() -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("chasm-webkit-{}-{n}", std::process::id()));
            match builder.create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Reader {
    shared: Arc<Shared>,
    status: async_channel::Sender<Option<String>>,
    frames: async_channel::Sender<()>,
    nav: async_channel::Sender<Nav>,
    store: Store,
    id: u64,
}

impl Reader {
    fn run(self, mut socket: UnixStream) {
        let mut ready = false;
        let ended = loop {
            match protocol::read(&mut socket) {
                Ok(Some(Message::Ready)) => ready = true,
                Ok(Some(message)) => self.handle(message),
                Ok(None) => break None,
                Err(e) => break Some(e),
            }
        };
        let deliberate = self.shared.stopped.swap(true, Ordering::AcqRel);
        let _ = socket.shutdown(std::net::Shutdown::Both);
        {
            let mut state = self.shared.state.lock().unwrap();
            state.freezes.clear();
            state.runs.clear();
            state.frame = None;
        }
        if deliberate {
            return;
        }
        // Asked before the news, which can end a process that is only
        // waiting for it, as `check` does: the store has cleaned up by then.
        let failure = self.store.failure(self.id);
        let message = match ended {
            Some(e) if e.kind() == io::ErrorKind::Other => format!("Cannot start the page: {e}."),
            _ if !ready => match failure {
                Some(why) => format!("Cannot start the page: {why}."),
                None => "Cannot start the page.".to_owned(),
            },
            _ => "Page stopped. Reload to try again.".to_owned(),
        };
        let _ = self.status.force_send(Some(message));
    }

    fn handle(&self, message: Message) {
        match message {
            Message::Ready => {}
            Message::Status(status) => {
                let _ = self.status.force_send(status);
            }
            Message::Url(url) => self.shared.state.lock().unwrap().url = url,
            Message::History { back, forward } => {
                let _ = self.nav.force_send(Nav::History { back, forward });
            }
            Message::Moved { url, sent } => {
                let _ = self.nav.force_send(Nav::Moved { url, sent });
            }
            Message::Open(url) => {
                let _ = self.nav.force_send(Nav::Open(url));
            }
            Message::Called(port) => {
                let _ = self.nav.force_send(Nav::Called(port));
            }
            Message::Selected(place) => {
                let _ = self.nav.force_send(Nav::Selected(place));
            }
            Message::Dialog {
                id,
                kind,
                message,
                default,
            } => {
                let _ = self.nav.force_send(Nav::Dialog {
                    id,
                    kind,
                    message,
                    default,
                });
            }
            Message::Files { id, multiple } => {
                let _ = self.nav.force_send(Nav::Files { id, multiple });
            }
            Message::Clipboard(text) => {
                let _ = self.nav.force_send(Nav::Clipboard(text));
            }
            Message::Found {
                matched,
                total,
                capped,
            } => {
                let _ = self.nav.force_send(Nav::Found {
                    matched,
                    total,
                    capped,
                });
            }
            Message::Frame(frame) => {
                let mut state = self.shared.state.lock().unwrap();
                if state.unthemed_due > 0 {
                    return;
                }
                state.frame = Some(frame);
                drop(state);
                // The helper sends a frame only after the last was taken
                // or the page hidden, so these nudges stay few.
                let _ = self.frames.try_send(());
            }
            Message::Unthemed => {
                let mut state = self.shared.state.lock().unwrap();
                state.unthemed_due = state.unthemed_due.saturating_sub(1);
            }
            Message::Answer(id, answer) => {
                let tx = self.shared.state.lock().unwrap().runs.remove(&id);
                if let Some(tx) = tx {
                    let _ = tx.try_send(answer);
                }
            }
            Message::Frozen(id, capture) => {
                let tx = self.shared.state.lock().unwrap().freezes.remove(&id);
                if let Some(tx) = tx {
                    let _ = tx.try_send(capture);
                }
            }
        }
    }
}

/// Waits for the helper to exit, killing it once `EXIT_GRACE` runs out.
fn reap(child: &mut Child) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Err(_) => return None,
            Ok(None) if start.elapsed() > EXIT_GRACE => {
                let _ = child.kill();
                return child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Why a helper ended before it was ready: the last line it wrote to
/// stderr, which is the dynamic loader's for a missing library, or else how
/// it exited. Only the end of a long stderr is read.
fn startup_failure(stderr: &mut std::fs::File, exit: Option<std::process::ExitStatus>) -> String {
    use std::io::{Seek, SeekFrom};
    let mut text = Vec::new();
    let _ = stderr.seek(SeekFrom::End(0)).and_then(|len| {
        stderr.seek(SeekFrom::Start(
            len.saturating_sub(STARTUP_ERROR_BYTES as u64),
        ))?;
        stderr.read_to_end(&mut text)
    });
    let text = String::from_utf8_lossy(&text);
    if let Some(line) = text.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        return format!("the page helper stopped as it started: {line}");
    }
    match exit {
        Some(status) => format!("the page helper stopped as it started ({status})"),
        None => "the page helper stopped as it started".to_owned(),
    }
}

/// Reads exactly `n` bytes, or `None` at a clean end before the first.
fn read_exact_or_end(socket: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match socket.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}
