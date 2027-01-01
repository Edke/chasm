//! A local browser beside the initiating session, or one of its server's
//! pages ([`server`]). Only the page itself is
//! the platform's: a native WKWebView on macOS, an offscreen WebKitGTK
//! page that GPUI paints on Linux. Selection, editing and sending all
//! belong to GPUI.
mod agent;
mod appearance;
pub(crate) mod capture;
mod divider;
pub(super) mod find;
#[cfg(target_os = "macos")]
#[path = "native.rs"]
mod host;
#[cfg(target_os = "linux")]
#[path = "offscreen.rs"]
mod host;
#[cfg(windows)]
#[path = "windows.rs"]
mod host;
mod notes;
mod selection;
mod server;
#[cfg(test)]
mod server_tests;
mod store;
#[cfg(test)]
mod tests;
mod view;

use super::toasts::ToastAction;
use super::*;
use crate::actions::Busy;
use crate::chat::attachments::{self, Pending};
pub(super) use appearance::PageAppearance;
use capture::{Crop, Frame};
use chasm_protocol::layout::Direction;
use chasm_protocol::{SendMode, SessionStatus};
pub(super) use divider::{Beside, Divider};
use gpui::{Bounds, EventEmitter, Size};
use host::Host;
use std::cell::Cell;
pub(super) use view::{QUEUE_KEY, SEND_KEY, comment_field, note_shadows, trouble, veil};

type Rect = Bounds<Pixels>;

actions!(
    browser,
    [
        OpenAddress,
        SaveNote,
        SendNote,
        Reload,
        FocusAddress,
        GoBack,
        GoForward,
        AcceptDialog,
        CancelDialog
    ]
);

/// The pane's own context, around the page and its toolbar's fields.
pub(super) const KEY_CONTEXT: &str = "Browser";
/// The page's own context where GPUI hands it its keys.
#[cfg(not(target_os = "macos"))]
pub(super) const PAGE_CONTEXT: &str = "BrowserPage";
/// The keys that reload the page while the pane has the keyboard, as a
/// browser's do, over the window's: ⌘R restarts the app elsewhere.
pub(super) const RELOAD_KEYS: &[&str] = chasm_editor::by_platform!(&["cmd-r"], &["ctrl-r", "f5"]);
/// The key that moves the keyboard to the address, as a browser's does.
pub(super) const ADDRESS_KEY: &str = chasm_editor::by_platform!("cmd-l", "ctrl-l");
/// The keys that go back and forward in the page's history, as a
/// browser's do, over the window's: ⌘[ and ⌘] go back and forward
/// through chats elsewhere.
pub(super) const BACK_KEY: &str = chasm_editor::by_platform!("cmd-[", "alt-left");
pub(super) const FORWARD_KEY: &str = chasm_editor::by_platform!("cmd-]", "alt-right");

/// The status of a page on its way, here and from `WebView.m`: the
/// address's ring turns for it, where any other status is a line of
/// trouble under the toolbar.
const LOADING: &str = "Loading…";
/// The status of a navigation the page was refused, from either host.
const NOT_LOCAL: &str = "Only local web pages can open here.";

/// How many times to try capturing again when the page changed mid-capture.
const CAPTURE_RETRIES: u8 = 3;
/// Pause before retrying a capture after the page changed.
const CAPTURE_RETRY_WAIT: Duration = Duration::from_millis(100);

/// What Annotate reads of the page's layout, which a capture holds still.
/// Each script a host freezes with ends in a NUL.
const LAYOUT: &str = concat!(include_str!("layout.js"), "\0");
/// The same with the text selected on the page and what is around it, as
/// `selection.js` reads them.
const SELECTED: &str = concat!(
    "(() => {\nconst page = JSON.parse(\n",
    include_str!("layout.js"),
    ");\npage.selection = globalThis.chasmSelection?.() ?? null;\n",
    "return JSON.stringify(page);\n})()\0"
);

/// What the page's host tells the browser.
#[cfg(any(unix, test))]
enum Event {
    /// What the page is doing: [`LOADING`], trouble, or `None` once loaded.
    Status(Option<String>),
    /// The page took the keyboard, natively, from a click into it.
    #[cfg(target_os = "macos")]
    Focused,
    /// The page painted a new frame for the pane to draw.
    #[cfg(target_os = "linux")]
    Frame,
    /// Whether the page's history has pages before and after this one.
    History { back: bool, forward: bool },
    /// The page was to go to `url`, which its rules stopped, `sent` with a
    /// form's content.
    Moved { url: String, sent: bool },
    /// The page asked for `url` in a new window, as a link with
    /// `target="_blank"` or `window.open` does.
    Open(String),
    /// A server's page called this loopback port, or for 0, it is a new
    /// document. The page can make it say anything.
    Called(u16),
    /// Where the user selected text on the page, or that none is any more.
    Selected(Option<selection::Place>),
    /// Outcome of a find-in-page search from the web engine.
    Found(find::Found),
    /// The page called alert, confirm or prompt, `default` being a
    /// prompt's text, and its script waits until the host answers `id`.
    Dialog {
        id: u32,
        ask: Ask,
        message: String,
        default: String,
    },
    /// The page asks for files, as a file input clicked does, and waits
    /// until the host is given them for `id`.
    Files {
        id: u32,
        multiple: bool,
        directories: bool,
    },
}

/// Which of the page's dialogs it opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Alert,
    Confirm,
    Prompt,
}

impl Ask {
    fn name(self) -> &'static str {
        match self {
            Ask::Alert => "alert",
            Ask::Confirm => "confirm",
            Ask::Prompt => "prompt",
        }
    }
}

/// A dialog the page opened, shown under the toolbar until answered.
struct Dialog {
    id: u32,
    ask: Ask,
    message: String,
}

/// How long after a `chasm browser` call ends the page's dialogs are
/// still taken to be the agent's doing, as one a timer it started opens.
const AGENT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
/// How many of the page's dialogs and windows a call tells the agent of;
/// past that it says only how many more there were.
const MAX_TOLD: usize = 10;

/// Whether a page can show here: this build has a browser and the
/// libraries it needs are installed.
#[cfg(not(test))]
pub(super) fn available() -> bool {
    #[cfg(target_os = "linux")]
    return crate::browser_engine::available();
    #[cfg(not(target_os = "linux"))]
    cfg!(target_os = "macos")
}

#[cfg(test)]
pub(super) fn available() -> bool {
    !cfg!(windows)
}

pub(super) fn bind_keys(cx: &mut App) {
    find::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("enter", OpenAddress, Some("BrowserAddress > Editor")),
        KeyBinding::new("enter", SaveNote, Some("BrowserNoteField > Editor")),
        KeyBinding::new("enter", SendNote, Some("BrowserNoteCard > Editor")),
        KeyBinding::new("enter", AcceptDialog, Some("BrowserDialog")),
        KeyBinding::new("enter", AcceptDialog, Some("BrowserDialog > Editor")),
        KeyBinding::new("escape", CancelDialog, Some("BrowserDialog")),
        KeyBinding::new("escape", CancelDialog, Some("BrowserDialog > Editor")),
    ]);
    // On macOS the native web view takes Edit commands only through AppKit
    // actions, not keyDown:. Binding the editor's actions on the pane lets
    // both the keys and Edit menu items reach the page when it has native
    // focus, while the pane's own Editor fields (more specific context) keep
    // them for themselves. Undo and Redo are already bound globally.
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-c", chasm_editor::Copy, Some(KEY_CONTEXT)),
        KeyBinding::new("cmd-x", chasm_editor::Cut, Some(KEY_CONTEXT)),
        KeyBinding::new("cmd-v", chasm_editor::Paste, Some(KEY_CONTEXT)),
        KeyBinding::new("cmd-shift-v", chasm_editor::PasteAsText, Some(KEY_CONTEXT)),
        KeyBinding::new("cmd-a", chasm_editor::SelectAll, Some(KEY_CONTEXT)),
    ]);
}

/// Binds the page's keys, but none the config gives a command: that
/// command keeps its key in the pane too. The history keys give way only
/// to the config's own file, not to the built-in commands on them. A
/// binding outside every context ranks as deep as the focused element, so
/// the pane's fields bind them again to rank over the window's. The
/// history keys bind again only in the address: in the pane's other
/// fields they stay the text's, moving by word or indenting.
pub(super) fn bind_page_keys(
    taken: impl Fn(&str) -> bool,
    own: impl Fn(&str) -> bool,
    cx: &mut App,
) {
    let field = format!("{KEY_CONTEXT} > Editor");
    let address = "BrowserAddress > Editor";
    let mut bindings = Vec::new();
    for ctx in [KEY_CONTEXT, field.as_str()] {
        for &key in RELOAD_KEYS.iter().filter(|key| !taken(key)) {
            bindings.push(KeyBinding::new(key, Reload, Some(ctx)));
        }
        if !taken(ADDRESS_KEY) {
            bindings.push(KeyBinding::new(ADDRESS_KEY, FocusAddress, Some(ctx)));
        }
    }
    for ctx in [KEY_CONTEXT, address] {
        if !own(BACK_KEY) {
            bindings.push(KeyBinding::new(BACK_KEY, GoBack, Some(ctx)));
        }
        if !own(FORWARD_KEY) {
            bindings.push(KeyBinding::new(FORWARD_KEY, GoForward, Some(ctx)));
        }
    }
    cx.bind_keys(bindings);
}

impl Shell {
    fn create_browser(
        &mut self,
        id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Browser> {
        let owner_host = self.host.clone();
        let browser = cx.new(|cx| Browser::new_for_host(owner_host, id, window, cx));
        cx.subscribe(&browser, move |shell, _, _: &Close, cx| {
            if shell
                .beside_max
                .as_ref()
                .is_some_and(|m| m.owner == Beside::Browser(id))
            {
                shell.beside_max = None;
            }
            shell.browsers.remove(&id);
            shell.focus_selected = true;
            cx.notify();
        })
        .detach();
        cx.subscribe_in(&browser, window, |shell, _, &Maximise(max), window, cx| {
            shell.maximise_beside(Some(max), window, cx)
        })
        .detach();
        // Keep a maximised browser open and confirm where the notes went.
        cx.subscribe(&browser, move |shell, _, NotesSent(count), cx| {
            if shell
                .beside_max
                .as_ref()
                .is_some_and(|m| m.owner == Beside::Browser(id))
            {
                let name = sidebar::model::agent_name(shell.all.agent(id));
                let text = match count {
                    1 => format!("Sent note to {name}"),
                    n => format!("Sent {n} notes to {name}"),
                };
                shell.toast(text, Some(ToastAction::OpenChat(id)), cx);
            }
        })
        .detach();
        cx.subscribe(&browser, move |shell, _, NotesRemoved(count), cx| {
            let text = match count {
                1 => "Note removed".to_owned(),
                n => format!("{n} notes removed"),
            };
            shell.toast(text, Some(ToastAction::RestoreNotes(id)), cx)
        })
        .detach();
        cx.subscribe(&browser, move |shell, _, ClearData(project), cx| {
            shell.clear_browser_data_for(project.clone(), cx);
        })
        .detach();
        self.browsers.insert(id, browser.clone());
        self.settle_browser_store(&browser, cx);
        browser
    }

    /// A request can reveal a split without switching chats, taking
    /// the keyboard, closing a diff or toggling an open pane off. One of
    /// an agent's is answered before anything loads.
    pub(super) fn request_browser(
        &mut self,
        open: &chasm_protocol::OpenBrowser,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(call) = open.call {
            let answer = match cfg!(windows) {
                true => Err(agent::NOT_HERE.to_owned()),
                false => Ok(Default::default()),
            };
            self.hub
                .update(cx, |hub, _| hub.browser_reply(call, answer));
        }
        if cfg!(windows) {
            return;
        }
        let browser = self
            .browsers
            .get(&open.session)
            .cloned()
            .unwrap_or_else(|| {
                let browser = self.create_browser(open.session, window, cx);
                // Until this shell is drawn with the chat in view.
                browser.read(cx).over.set(Over::Whole);
                browser
            });
        let worktree = self.browser_worktree(open.session);
        browser.update(cx, |b, cx| {
            b.worktree = worktree;
            b.request(open.url.clone(), open.split, cx)
        });
        cx.notify();
    }

    /// The worktree of `id`'s chat, whose ports its page may call.
    fn browser_worktree(&self, id: SessionId) -> Option<WorktreeRef> {
        self.all.agent(id)?.worktree.clone()
    }

    /// Takes the pages off the window, as another machine's chats show in
    /// it instead and this shell isn't drawn.
    pub(super) fn hide_browsers(&self, cx: &mut App) {
        for browser in self.browsers.values() {
            let host = browser.read(cx).host.clone();
            browser.read(cx).over.set(Over::Whole);
            host.hide(cx);
        }
    }

    pub(super) fn open_browser(
        &mut self,
        id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cfg!(windows) {
            return;
        }
        self.unmaximise_beside(cx);
        let replacing_changes = self.shown_changes().is_some();
        self.close_changes(cx);
        let worktree = self.browser_worktree(id);
        if let Some(browser) = self.browsers.get(&id).cloned() {
            self.focus_selected = browser.update(cx, |b, cx| {
                b.worktree = worktree;
                b.collapsed = !replacing_changes && !b.collapsed;
                if !b.collapsed {
                    b.open_or_focus(window, cx);
                }
                b.collapsed
            });
        } else {
            let browser = self.create_browser(id, window, cx);
            browser.update(cx, |b, cx| {
                b.worktree = worktree;
                b.open_or_focus(window, cx);
            });
            self.focus_selected = false;
        }
        if !self.focus_selected {
            self.browser_owner = Some(id);
        }
        cx.notify();
    }

    /// Hides `id`'s browser, which keeps its page.
    pub(super) fn collapse_browser(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.unmaximise_beside(cx);
        if let Some(browser) = self.browsers.get(&id) {
            browser.update(cx, |b, _| b.collapsed = true);
        }
        cx.notify();
    }

    /// Whether `id`'s browser is open beside its chat.
    pub(super) fn browser_open(&self, id: SessionId, cx: &App) -> bool {
        (self.browsers.get(&id)).is_some_and(|browser| !browser.read(cx).collapsed)
    }

    /// The browser open beside `id`'s chat, as another window can open it.
    pub(super) fn open_page(&self, id: SessionId, cx: &App) -> Option<crate::last_place::Page> {
        let browser = self.browsers.get(&id)?.read(cx);
        let address = browser
            .page
            .as_ref()
            .map(|page| match page.contains("://") {
                true => page.clone(),
                false => format!("http://{page}"),
            });
        (!browser.collapsed).then(|| crate::last_place::Page {
            session: id,
            split: browser.split,
            url: (browser.pending.clone())
                .or_else(|| chasm_protocol::BrowserUrl::try_from(address?).ok()),
        })
    }

    /// The chat whose browser shows beside it, if it is open: the
    /// selected agent's, or the browser's chat sharing the tab with a
    /// selected terminal. History and the changes panel take its place.
    pub(super) fn browser_shown_for(&self, cx: &App) -> Option<SessionId> {
        let owner = self.chat_in_view().or_else(|| match self.selected() {
            // A terminal can share the tab with the browser's chat.
            Some(Selection::Terminal(_)) if self.loose.is_none() => {
                self.tab.as_ref().and_then(|tab| {
                    self.browser_owner.filter(|&owner| {
                        tab.visible()
                            .iter()
                            .any(|(_, b)| Selection::from(b).agent() == Some(owner))
                    })
                })
            }
            _ => None,
        });
        owner
            .filter(|_| !self.page_open() && self.shown_changes().is_none())
            .filter(|id| self.browser_open(*id, cx))
    }

    /// Why `annotate-page` can't run now: the browser beside the chat
    /// must show a page that has loaded, and not be marking one already.
    pub(super) fn annotate_blocked(&self, cx: &App) -> Option<&'static str> {
        let Some(id) = self.browser_shown_for(cx) else {
            return Some("No local page is open beside the chat.");
        };
        self.browsers[&id].read(cx).annotate_blocked()
    }

    /// Whether `annotate-page`'s key has a page to act on: one that
    /// shows beside the chat, loaded, with nothing over it.
    pub(in crate::shell) fn annotate_key_applies(&self, cx: &App) -> bool {
        !self.keys_taken()
            && self.annotate_blocked(cx).is_none()
            && self
                .browser_shown_for(cx)
                .is_some_and(|id| self.browsers[&id].read(cx).takes_input())
    }

    /// Freezes the page beside the chat to mark an area of it.
    pub(super) fn annotate_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.browser_shown_for(cx) {
            let browser = self.browsers[&id].clone();
            browser.update(cx, |b, cx| b.annotate(window, cx));
        }
    }

    /// Opens the kept notes' tray beside the chat and gives the keyboard
    /// to its first row.
    pub(super) fn show_browser_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.browser_shown_for(cx) {
            let browser = self.browsers[&id].clone();
            browser.update(cx, |b, cx| b.show_notes(window, cx));
        }
    }

    /// Why `toggle-browser-notes` can't run now: the browser beside the
    /// chat must have notes kept.
    pub(super) fn browser_notes_blocked(&self, cx: &App) -> Option<&'static str> {
        let Some(id) = self.browser_shown_for(cx) else {
            return Some("No local page is open beside the chat.");
        };
        (self.browsers[&id].read(cx).notes.notes.is_empty())
            .then_some("No notes are kept for this page; Add note in Annotate keeps one.")
    }

    /// The chat whose browser `toggle-browser` opens or hides: the one
    /// shown beside the chat, else the selected agent's, else the chat
    /// sharing the tab with a selected terminal.
    fn browser_toggle_target(&self, cx: &App) -> Option<SessionId> {
        if cfg!(windows) {
            return None;
        }
        self.browser_shown_for(cx).or_else(|| {
            if self.page_open() {
                return None;
            }
            self.chat_in_view().or_else(|| self.tab_chat_for_terminal())
        })
    }

    /// A chat sharing the current tab with a selected terminal, preferring
    /// the last browser owner in the tab.
    fn tab_chat_for_terminal(&self) -> Option<SessionId> {
        if !matches!(self.selected(), Some(Selection::Terminal(_))) || self.loose.is_some() {
            return None;
        }
        let tab = self.tab.as_ref()?;
        let agents: Vec<SessionId> = (tab.visible().iter())
            .filter_map(|(_, b)| Selection::from(b).agent())
            .collect();
        self.browser_owner
            .filter(|o| agents.contains(o))
            .or_else(|| agents.first().copied())
    }

    /// Why `toggle-browser` can't run now: it needs an agent's chat.
    pub(super) fn browser_toggle_blocked(&self, cx: &App) -> Option<&'static str> {
        self.browser_toggle_target(cx)
            .is_none()
            .then_some("Select an agent's chat to open a local page beside it.")
    }

    /// Opens or hides the local page beside the chat, as the globe in
    /// the chat's header does.
    pub(super) fn toggle_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.browser_toggle_target(cx) {
            self.open_browser(id, window, cx)
        }
    }

    /// Whether the browser beside the chat has the keyboard, in its page
    /// or one of its fields.
    pub(super) fn browser_has_keys(&self, window: &Window, cx: &App) -> bool {
        self.browser_shown_for(cx).is_some_and(|id| {
            self.browsers[&id]
                .read(cx)
                .focus
                .contains_focused(window, cx)
        })
    }

    /// Closes the browser shown, as its × does, which asks first while
    /// notes are kept. A page being marked waits for its note.
    pub(super) fn close_shown_browser(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.browser_shown_for(cx) {
            self.browsers[&id].clone().update(cx, |b, cx| {
                if matches!(b.mode, Mode::Address | Mode::Live) {
                    b.close(cx)
                }
            });
        }
    }

    /// Whether a browser or a device covers the tabs.
    pub(super) fn beside_maximised(&self) -> bool {
        self.beside_max.is_some()
    }

    /// The browser that covers the tabs.
    pub(super) fn maximised_browser(&self) -> Option<&Entity<Browser>> {
        match self.beside_max.as_ref()?.owner {
            Beside::Browser(id) => self.browsers.get(&id),
            Beside::Device => None,
        }
    }

    /// Why `maximise-browser` can't run now: without a device beside what
    /// is selected it needs an agent's chat,
    /// and a page being marked keeps its size until its note is done.
    pub(super) fn beside_maximise_blocked(&self, cx: &App) -> Option<&'static str> {
        if self.beside_maximised() || self.device_shown(cx) {
            return None;
        }
        let marking = (self.browser_shown_for(cx)).is_some_and(|id| {
            let mode = &self.browsers[&id].read(cx).mode;
            matches!(mode, Mode::Capturing | Mode::Frozen { .. })
        });
        match marking {
            true => Some("An area of the page is being marked; send or cancel its note first."),
            false => self.browser_toggle_blocked(cx),
        }
    }

    /// Shows the local page or the device over the tabs, the sidebar
    /// staying, or back beside its chat as wide as it was; `None` toggles.
    /// The page opens if neither shows.
    pub(super) fn maximise_beside(
        &mut self,
        max: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !max.unwrap_or(!self.beside_maximised()) {
            // What has the keys keeps them.
            if self.beside_maximised()
                && !self.browser_has_keys(window, cx)
                && !self.device_has_keys(window, cx)
            {
                self.focus_selected = true;
            }
            return self.unmaximise_beside(cx);
        }
        if self.device_shown(cx) {
            self.cover_tabs(Beside::Device);
            self.focus_device(window, cx);
            return cx.notify();
        }
        let Some(owner) = self.browser_toggle_target(cx) else {
            return;
        };
        if self.browser_shown_for(cx) != Some(owner) {
            self.open_browser(owner, window, cx);
        }
        self.cover_tabs(Beside::Browser(owner));
        // What had the keys is covered.
        if let Some(browser) = self.maximised_browser().cloned() {
            browser.update(cx, |b, cx| b.take_keys(window, cx));
        }
        cx.notify();
    }

    fn cover_tabs(&mut self, owner: Beside) {
        self.drop_browser_divider();
        self.beside_max = Some(Maximised {
            owner,
            beside: self.selected(),
        });
    }

    /// `content` over the tabs, in place of the panes.
    pub(super) fn over_tabs(
        &self,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The pane isn't laid out under it.
        self.main_edge.set(None);
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .children(self.title_row(cx))
            .children(self.crash_banner(cx))
            .children(self.banner(cx))
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }

    /// Puts a maximised browser or device back beside its chat, so what's
    /// selected shows.
    pub(super) fn unmaximise_beside(&mut self, cx: &mut Context<Self>) {
        if self.beside_max.take().is_some() {
            cx.notify();
        }
    }

    /// Puts a maximised browser or device back once something else is selected, or
    /// it no longer shows. A page such as History only covers it.
    pub(super) fn settle_beside(&mut self, cx: &mut Context<Self>) {
        let Some(max) = &self.beside_max else {
            return;
        };
        let shows = self.page_open() || self.shown_beside(cx) == Some(max.owner);
        if !shows || self.selected() != max.beside {
            self.unmaximise_beside(cx);
        }
    }

    /// Puts back the notes `id`'s browser last removed, from the toast.
    pub(super) fn restore_browser_notes(&mut self, id: SessionId, cx: &mut Context<Self>) {
        if let Some(browser) = self.browsers.get(&id) {
            browser.update(cx, |b, cx| b.restore_notes(cx));
        }
    }

    /// What is over the page beside the chat, or over the tabs. Hover
    /// cards, tooltips and toasts are nothing: the page is only cut away
    /// under them.
    fn over_page(&self, cx: &App) -> Over {
        if self.dims_window() || self.viewer_covers(cx) {
            Over::Whole
        } else if self.sidebar_covered() {
            Over::Part
        } else {
            Over::Nothing
        }
    }

    pub(super) fn browser_split(
        &mut self,
        pane: AnyElement,
        toasts: Option<Div>,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<Div>) {
        let shares = !self.browser_divider.shares.is_empty();
        if (shares || !self.browsers.is_empty()) && self.index_current(cx) {
            self.browsers.retain(|id, _| self.all.agent(*id).is_some());
            self.forget_browser_shares();
        }
        if self.browsers.is_empty() {
            return (pane, toasts);
        }
        if let Some(id) = self.chat_in_view() {
            self.browser_owner = Some(id);
        }
        for browser in self.browsers.values().cloned().collect::<Vec<_>>() {
            self.settle_browser_store(&browser, cx);
        }
        let owner = self.browser_shown_for(cx);
        let over = self.over_page(cx);
        let mut shown = None;
        let mut hidden = Vec::new();
        for (&id, browser) in &self.browsers {
            let b = browser.read(cx);
            let visible = owner == Some(id);
            let over = if visible { over } else { Over::Whole };
            if over == Over::Whole {
                hidden.push(b.host.clone())
            }
            if !visible {
                b.annotate_when_shown.set(false);
            }
            b.over.set(over);
            if visible {
                shown = Some(browser.clone())
            }
        }
        for host in hidden {
            host.hide(cx)
        }
        let Some(browser) = shown else {
            return (pane, toasts);
        };
        let owner = browser.read(cx).owner;
        let row = self.all.agent(owner);
        let title = sidebar::model::agent_name(row);
        let working = row.is_some_and(|r| r.status == SessionStatus::Working {})
            && !self.hub.read(cx).as_of().lost();
        let worktree = row.and_then(|r| r.worktree.as_ref());
        let maximised =
            (self.beside_max.as_ref()).is_some_and(|m| m.owner == Beside::Browser(owner));
        browser.update(cx, |b, cx| {
            b.title = title;
            if b.working != working {
                b.working = working;
                cx.notify();
            }
            b.maximised = maximised;
            b.worktree = worktree.cloned();
            if over != Over::Whole
                && let Some(url) = b.pending.take()
            {
                b.navigate(url.as_str(), cx);
            }
        });
        if maximised {
            let over = self.over_tabs(browser, cx);
            // The page is cut away under the toasts over it.
            return (over, toasts);
        }
        // Toasts show over the chat, clear of the page.
        let chat = div().relative().flex().child(pane).children(toasts);
        let direction = browser.read(cx).split;
        let split = self
            .browser_layout(
                Beside::Browser(owner),
                direction,
                chat,
                div().child(browser),
                cx,
            )
            .into_any_element();
        (split, None)
    }
}

/// A browser or a device shown over the tabs.
pub(super) struct Maximised {
    owner: Beside,
    /// What was selected then: it goes back once that changes.
    beside: Option<Selection>,
}

struct Close;
impl EventEmitter<Close> for Browser {}

/// The toolbar asks to show the browser over the tabs, or back beside
/// the chat.
struct Maximise(bool);
impl EventEmitter<Maximise> for Browser {}

/// The chat took this many notes sent to it.
struct NotesSent(usize);
impl EventEmitter<NotesSent> for Browser {}

/// Kept notes were removed, this many: a toast offers to put them back.
struct NotesRemoved(usize);
impl EventEmitter<NotesRemoved> for Browser {}

struct ClearData(ProjectId);
impl EventEmitter<ClearData> for Browser {}

/// What of GPUI's is over the page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Over {
    /// Nothing that takes the page's input.
    Nothing,
    /// A menu, a popover or another overlay that has the keys, and that a
    /// press outside it closes. The page stays in view, cut away under it,
    /// and takes no input.
    Part,
    /// What covers or dims all of the window, or another chat: the page
    /// is hidden.
    Whole,
}

enum Mode {
    Address,
    Live,
    Capturing,
    Frozen {
        frame: Frame,
        size: Size<Pixels>,
        drag: Option<(Point<Pixels>, Point<Pixels>)>,
        crop: Option<Crop>,
    },
}

/// Where the keys were when Annotate began.
#[derive(PartialEq)]
enum Restore {
    /// The page itself, natively.
    Page,
    /// A field or pane of GPUI's, as a chat's composer.
    Field(FocusHandle),
}

#[derive(PartialEq)]
enum Delivery {
    Idle,
    Encoding,
    Sending(ActionId, usize),
}

pub(super) struct Browser {
    owner_host: crate::hosts::HostHandle,
    owner: SessionId,
    split: Direction,
    /// Whether the page is told that dark is preferred.
    dark: bool,
    /// The toolbar's page actions menu is open.
    page_menu: bool,
    title: String,
    /// Whether the owning chat's agent is currently working on a turn.
    working: bool,
    worktree: Option<WorktreeRef>,
    /// The project whose cookies and site data the page has.
    project: Option<ProjectId>,
    project_name: Option<String>,
    host: Rc<Host>,
    collapsed: bool,
    /// Whether it covers the tabs, as last drawn.
    maximised: bool,
    /// As last drawn.
    over: Cell<Over>,
    /// Annotate was asked for while something was over the page: it
    /// starts once the page takes input again, unless the chat changes first.
    annotate_when_shown: Cell<bool>,
    bounds: Rc<Cell<Rect>>,
    /// How much smaller than captured the frozen page is drawn, to fit
    /// the pane, as last rendered.
    scale: Cell<f32>,
    address: Entity<Editor>,
    /// The page's address as the toolbar shows it, once one was opened.
    page: Option<String>,
    /// The server the chat is on; `None` for this machine.
    server: Option<server::Server>,
    /// An agent's destination waits for the owning chat to be visible.
    pending: Option<chasm_protocol::BrowserUrl>,
    editor: Entity<Editor>,
    focus: FocusHandle,
    /// Where the keyboard was when Annotate began, to go back to once
    /// the note is sent or put away.
    restore: Option<Restore>,
    mode: Mode,
    epoch: u64,
    status: Option<String>,
    /// The page loaded, and since then only navigations it was refused
    /// came, which leave it as it was.
    loaded: bool,
    /// Whether the page's history has a page before this one, and after.
    back: bool,
    forward: bool,
    /// What became of a page the page opened in a new window, or of a
    /// dialog answered for an agent, until the page does something else.
    notice: Option<String>,
    error: Option<String>,
    delivery: Delivery,
    /// The highest element reference `chasm browser` has given out on any
    /// of this browser's pages; a new page's start above it, so an old
    /// one never names an element of the new.
    refs_given: u64,
    /// The notes kept to send together, and the tray that lists them.
    notes: notes::Tray,
    /// Where text is selected on the page, for a button to comment on it.
    selected: Option<selection::Place>,
    /// Find-on-page bar state while open.
    find: Option<find::FindState>,
    /// The field a kept note's text turns into, to edit it.
    row_editor: Entity<Editor>,
    /// The tray's, while the keyboard moves between its rows.
    tray_focus: FocusHandle,
    /// Closing the pane would discard kept notes, and asks first.
    confirm_close: bool,
    /// The pane's height as last laid out, which the open tray takes a
    /// share of.
    pane_height: Rc<Cell<Pixels>>,
    /// The page's alert, confirm or prompt, waiting for the user.
    dialog: Option<Dialog>,
    /// A prompt's answer.
    dialog_field: Entity<Editor>,
    dialog_focus: FocusHandle,
    /// `chasm browser` calls under way, and when the last one ended:
    /// while an agent acts, the page's dialogs are answered for it.
    agent_calls: usize,
    agent_ended: Option<std::time::Instant>,
    /// Those of them that wait for something on the page, by call. A wait
    /// ends as its sender is dropped.
    waits: std::collections::HashMap<u64, async_channel::Sender<()>>,
    /// Stands in for what `wait.js` answers.
    #[cfg(test)]
    sight: Option<&'static str>,
    /// What the page asked while the agent acted, and how it was
    /// answered, to tell the agent with the call's answer: the first
    /// [`MAX_TOLD`], and how many more came.
    answered: Vec<String>,
    answered_more: usize,
}

/// A field's editor, `rows` tall, its text in `role`.
pub(super) fn editor(rows: usize, role: style::ty::Type, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        chasm_ui::theme::editor(
            "",
            move |_| {
                let field = chasm_ui::theme::Palette::current().inline_editor_style(role);
                chasm_editor::EditorStyle {
                    grow_rows: Some((rows, rows)),
                    font: gpui::Font {
                        features: role.features(),
                        ..gpui::font(role.family())
                    },
                    ..field
                }
            },
            cx,
        )
    })
}

/// `url` if the system browser can open it (an `http` or `https` address).
pub(super) fn web_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.into())
}

/// Tooltip label for opening the current page in the system's default browser.
pub(super) fn open_external_tooltip(browser: Option<&str>) -> String {
    match browser.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("Open in {name}"),
        None => "Open in default browser".to_owned(),
    }
}

/// `url` as the toolbar shows it: without the scheme nearly every local
/// page has, or a path that is only the root's slash.
fn shown_address(url: &str) -> String {
    let url = url.trim();
    let shown = match url.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("http://") => &url[7..],
        _ => url,
    };
    match shown.strip_suffix('/') {
        Some(host) if !host.contains('/') => host.to_owned(),
        _ => shown.to_owned(),
    }
}

impl Browser {
    #[cfg(test)]
    fn new(owner: SessionId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let owner_host = crate::hosts::HostRegistry::global(cx).read(cx).local();
        Self::new_for_host(owner_host, owner, window, cx)
    }

    fn new_for_host(
        owner_host: crate::hosts::HostHandle,
        owner: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host = Host::new(window, cx);
        let focus = cx.focus_handle();
        // GPUI's keys and the page's go together: a page keeping the
        // keyboard natively would take what was typed for elsewhere. A
        // Linux page's own handle, inside this one, decides alone.
        #[cfg(target_os = "macos")]
        cx.on_blur(&focus, window, |b, _, _| b.host.return_focus())
            .detach();
        cx.subscribe_in(
            owner_host.hub(),
            window,
            |b, _, acked: &Acked, window, cx| {
                let Delivery::Sending(id, count) = b.delivery else {
                    return;
                };
                if id != acked.id {
                    return;
                }
                b.delivery = Delivery::Idle;
                match &acked.result {
                    ActResult::Done { .. } => {
                        // Every kept note went with it.
                        b.notes.clear(cx);
                        if b.focus.contains_focused(window, cx) {
                            b.stop_annotating(window, cx)
                        } else {
                            b.restore = None;
                            b.resume(cx)
                        }
                        cx.emit(NotesSent(count))
                    }
                    ActResult::Rejected { reason } => b.failed(describe(reason).to_string(), cx),
                }
            },
        )
        .detach();
        // Leaving the field, other than by opening what it holds, leaves
        // the page where it was and shows its address again.
        let address = editor(1, style::ty::LABEL, cx);
        let note_editor = editor(3, style::ty::UI, cx);
        note_editor.update(cx, |editor, _| editor.continue_lists());
        address.update(cx, |e, _| e.set_select_all_on_focus_click(true));
        cx.on_blur(&address.focus_handle(cx), window, |b, window, cx| {
            b.revert_address(cx);
            // Told before the frame is over, when a notification asks for
            // no other.
            cx.defer_in(window, |_, _, cx| cx.notify());
        })
        .detach();
        let server = server::Server::new(owner_host.id(), cx);
        if server.is_some() {
            // Hears of the server's status and its forwarded ports.
            let registry = crate::hosts::HostRegistry::global(cx);
            cx.observe(&registry, |b, _, cx| b.follow(cx)).detach();
        }
        cx.on_release(|b, cx| {
            b.host.hide(cx);
            #[cfg(target_os = "linux")]
            b.host.drop_frame(cx);
            b.discard(cx);
            b.notes.clear(cx)
        })
        .detach();
        let mut this = Self {
            owner_host,
            owner,
            split: Direction::Right,
            dark: false,
            page_menu: false,
            title: String::new(),
            working: false,
            worktree: None,
            project: None,
            project_name: None,
            host,
            collapsed: false,
            maximised: false,
            over: Cell::new(Over::Nothing),
            annotate_when_shown: Cell::new(false),
            bounds: Default::default(),
            scale: Cell::new(1.),
            address,
            page: None,
            server,
            pending: None,
            editor: note_editor,
            focus,
            restore: None,
            mode: Mode::Address,
            epoch: 0,
            status: None,
            loaded: false,
            back: false,
            forward: false,
            notice: None,
            refs_given: 0,
            error: None,
            delivery: Delivery::Idle,
            notes: Default::default(),
            selected: None,
            find: None,
            row_editor: cx.new(|cx| {
                let mut editor = chasm_ui::theme::editor(
                    "",
                    |_| {
                        let role = style::ty::UI;
                        chasm_editor::EditorStyle {
                            grow_rows: Some((1, 4)),
                            font: gpui::Font {
                                features: role.features(),
                                ..gpui::font(role.family())
                            },
                            ..chasm_ui::theme::Palette::current().inline_editor_style(role)
                        }
                    },
                    cx,
                );
                editor.continue_lists();
                editor
            }),
            tray_focus: cx.focus_handle(),
            confirm_close: false,
            pane_height: Default::default(),
            dialog: None,
            dialog_field: editor(1, style::ty::UI, cx),
            dialog_focus: cx.focus_handle(),
            agent_calls: 0,
            agent_ended: None,
            waits: Default::default(),
            #[cfg(test)]
            sight: None,
            answered: Vec::new(),
            answered_more: 0,
        };
        this.follow_appearance(cx);
        this
    }

    #[cfg(target_os = "macos")]
    pub(super) fn return_focus(&self) {
        self.host.return_focus()
    }

    #[cfg(any(unix, test))]
    fn hear(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        let _ = window;
        match event {
            Event::Status(message) => {
                let message = match self.server {
                    Some(_) => self.hear_there(message, cx),
                    None => message,
                };
                // A page that finished loading may have moved on from the
                // address typed.
                if message.is_none()
                    && self.server.is_none()
                    && let Some(url) = self.host.url()
                {
                    self.now_at(shown_address(&url), cx);
                }
                match message.as_deref() {
                    None => {
                        self.loaded = true;
                        self.on_page_loaded();
                    }
                    Some(NOT_LOCAL) => {}
                    Some(_) => {
                        self.loaded = false;
                        self.on_page_loading();
                    }
                }
                if message.is_some() {
                    self.notice = None;
                }
                self.status = message;
                cx.notify();
            }
            Event::History { back, forward } => {
                self.back = back;
                self.forward = forward;
                cx.notify();
            }
            Event::Moved { url, sent } => self.moved(&url, sent, cx),
            Event::Open(url) => self.open_new_window(&url, cx),
            Event::Called(port) => self.called(port, cx),
            Event::Selected(place) => {
                self.selected = place;
                cx.notify();
            }
            Event::Found(found) => self.hear_found(found, cx),
            Event::Dialog {
                id,
                ask,
                message,
                default,
            } => self.ask(id, ask, message, default, window, cx),
            Event::Files {
                id,
                multiple,
                directories,
            } => self.choose_files(id, multiple, directories, cx),
            // GPUI saw nothing of the click, and its keys would still go
            // to where they went before it, a chat's composer perhaps.
            // Unless the keys went elsewhere since.
            #[cfg(target_os = "macos")]
            Event::Focused if !self.host.has_focus() => {}
            // The page waits for its dialog, which keeps the keys.
            #[cfg(target_os = "macos")]
            Event::Focused if self.dialog.is_some() && self.takes_input() => {
                self.host.return_focus();
                self.focus_dialog(window, cx)
            }
            #[cfg(target_os = "macos")]
            Event::Focused if matches!(self.mode, Mode::Live) && self.takes_input() => {
                window.focus(&self.focus, cx)
            }
            #[cfg(target_os = "macos")]
            Event::Focused => self.host.return_focus(),
            #[cfg(target_os = "linux")]
            Event::Frame => {
                if self.host.take_frame(window, cx) {
                    cx.notify()
                }
            }
        }
    }

    /// Whether the page is out of view, or would be were it live.
    fn hidden(&self) -> bool {
        self.over.get() == Over::Whole
    }

    /// Whether the page takes the keys and the pointer, or would were it
    /// live, as no overlay has them.
    fn takes_input(&self) -> bool {
        self.over.get() == Over::Nothing && !self.page_menu
    }

    /// Whether an agent is acting on the page through `chasm browser`,
    /// or did a moment ago.
    fn agent_acting(&self) -> bool {
        self.agent_calls > 0
            || (self.agent_ended).is_some_and(|ended| ended.elapsed() < AGENT_GRACE)
    }

    /// Shows the page's dialog under the toolbar, with the keys if the
    /// pane had them. While an agent acts, it is answered at once as
    /// though cancelled, and the agent told.
    fn ask(
        &mut self,
        id: u32,
        ask: Ask,
        message: String,
        default: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One at a time: the page waits on the first.
        if self.dialog.is_some() {
            return self.host.answer(id, None);
        }
        if self.agent_acting() {
            self.host.answer(id, None);
            self.notice = Some(match ask {
                Ask::Alert => "Chasm closed the page's alert for the agent.".into(),
                _ => format!("Chasm cancelled the page's {} for the agent.", ask.name()),
            });
            cx.notify();
            let answer = match ask {
                Ask::Alert => "Chasm closed it.",
                Ask::Confirm => {
                    "Chasm answered Cancel. To answer OK, run `chasm browser eval \
                     'window.confirm = () => true'` first."
                }
                Ask::Prompt => {
                    "Chasm answered Cancel. To answer it, run `chasm browser eval \
                     'window.prompt = () => \"text\"'` first."
                }
            };
            let article = if ask == Ask::Alert { "an" } else { "a" };
            self.tell_agent(format!(
                "the page opened {article} {} dialog ({message:?}); {answer}",
                ask.name()
            ));
            return;
        }
        let keys = self.focus.contains_focused(window, cx) || self.host.has_focus();
        let text = if ask == Ask::Prompt {
            default.as_str()
        } else {
            ""
        };
        self.dialog_field.update(cx, |e, cx| {
            e.set_text(text, cx);
            e.select_range(0..text.len(), cx)
        });
        self.dialog = Some(Dialog { id, ask, message });
        // What became of earlier ones is old news by this one.
        self.notice = None;
        if keys && self.takes_input() {
            self.host.return_focus();
            self.focus_dialog(window, cx);
        }
        cx.notify();
    }

    /// Keeps `line`, which starts in lower case, to tell the agent with
    /// its call's answer, or its next call's if none is under way.
    fn tell_agent(&mut self, line: String) {
        if self.answered.len() >= MAX_TOLD {
            self.answered_more += 1;
            return;
        }
        let line = if self.agent_calls == 0 {
            format!("After your previous call ended, {line}")
        } else {
            let mut chars = line.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        };
        self.answered.push(line)
    }

    /// What to tell the agent of what the page asked since last told.
    fn take_answered(&mut self) -> Vec<String> {
        let mut told = std::mem::take(&mut self.answered);
        match std::mem::take(&mut self.answered_more) {
            0 => {}
            more => told.push(format!("…and {more} more the same way.")),
        }
        told
    }

    /// Gives the keys to the dialog: a prompt's field, or its buttons.
    fn focus_dialog(&self, window: &mut Window, cx: &mut App) {
        match &self.dialog {
            Some(Dialog {
                ask: Ask::Prompt, ..
            }) => window.focus(&self.dialog_field.focus_handle(cx), cx),
            Some(_) => window.focus(&self.dialog_focus, cx),
            None => {}
        }
    }

    /// Answers the dialog, OK or Cancel, and gives the page back the keys
    /// if the dialog had them.
    fn answer_dialog(&mut self, ok: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        let text = match dialog.ask {
            Ask::Prompt => self.dialog_field.read(cx).text().to_owned(),
            Ask::Alert | Ask::Confirm => String::new(),
        };
        self.host.answer(dialog.id, ok.then_some(text.as_str()));
        if self.dialog_has_keys(window, cx) && self.takes_input() {
            self.host.focus_when_shown(&self.focus, window, cx);
        }
        cx.notify();
    }

    /// Cancels a dialog the page waits on, as leaving or reloading the
    /// page must not wait for it.
    /// The keys it had go back to the page once drawn, see
    /// [`Browser::return_dialog_keys`].
    fn drop_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.take() {
            self.host.answer(dialog.id, None);
            cx.notify();
        }
    }

    /// Whether the dialog, or its prompt's field, has the keys.
    fn dialog_has_keys(&self, window: &Window, cx: &App) -> bool {
        self.dialog_focus.contains_focused(window, cx)
            || self
                .dialog_field
                .focus_handle(cx)
                .contains_focused(window, cx)
    }

    /// Gives the page the keys a dialog no longer shown kept, as one
    /// dropped by leaving or reloading the page.
    pub(super) fn return_dialog_keys(&self, window: &mut Window, cx: &mut App) {
        if self.dialog.is_none() && self.dialog_has_keys(window, cx) {
            if !self.takes_input() {
                window.focus(&self.focus, cx)
            } else {
                self.host.focus_when_shown(&self.focus, window, cx)
            }
        }
    }

    /// Asks the user for the files the page wants, with the system's
    /// chooser, unless an agent is acting or the app is a controlled
    /// demo, which never shows the system's windows: then the request is
    /// cancelled.
    fn choose_files(&mut self, id: u32, multiple: bool, directories: bool, cx: &mut Context<Self>) {
        if self.agent_acting() || crate::dev_control::enabled() {
            if self.agent_acting() {
                self.notice = Some("Chasm cancelled the page's file chooser for the agent.".into());
                self.tell_agent("the page asked for a file; Chasm cancelled the chooser.".into());
                cx.notify();
            }
            return self.host.choose(id, &[]);
        }
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories,
            multiple,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let paths = match chosen.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Err(e)) => {
                    eprintln!("chasm-app: the file chooser failed: {e:#}");
                    Vec::new()
                }
                _ => Vec::new(),
            };
            let _ = this.update(cx, |b, _| b.host.choose(id, &paths));
        })
        .detach();
    }

    /// Why Annotate can't start: it needs a page that has loaded, and no
    /// area being marked. A navigation the page was refused leaves it as
    /// it was, to be marked still.
    fn annotate_blocked(&self) -> Option<&'static str> {
        if self.dialog.is_some() {
            return Some("The page waits for its dialog to be answered.");
        }
        match (&self.mode, self.status.as_deref()) {
            (Mode::Address, _) => Some("No local page is open beside the chat."),
            (Mode::Live, None) => None,
            (Mode::Live, Some(NOT_LOCAL)) if self.loaded => None,
            (Mode::Live, Some(LOADING)) => Some("The page is still loading."),
            (Mode::Live, Some(_)) => Some("The page didn't load; reload it first."),
            (Mode::Capturing | Mode::Frozen { .. }, _) => {
                Some("An area of the page is being marked already.")
            }
        }
    }

    /// Freezes the page to mark an area of it, or to write a note on the
    /// text the button is beside, now or, if something over it has the
    /// keys, once that is gone.
    fn annotate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotate_blocked().is_some() {
            return;
        }
        if !self.takes_input() {
            self.annotate_when_shown.set(true);
            cx.notify();
        } else {
            self.freeze(window, cx)
        }
    }

    /// Gives up a capture under way, quietly: what it would show is of
    /// the page as it was.
    fn cancel_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Capturing) {
            self.stop_annotating(window, cx)
        }
    }

    /// Puts the marked area away, and the keyboard back where it was
    /// when Annotate began.
    fn stop_annotating(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.resume(cx);
        self.refocus(window, cx)
    }

    /// Puts the keyboard back where it was when Annotate began, if that
    /// is still on screen, or on the browser.
    fn refocus(&mut self, window: &mut Window, cx: &mut App) {
        match self.restore.take() {
            Some(Restore::Field(handle)) if self.takes_input() => window.focus(&handle, cx),
            Some(Restore::Page) if self.takes_input() => {
                self.host.focus_when_shown(&self.focus, window, cx)
            }
            _ => window.focus(&self.focus, cx),
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        match self.mode {
            Mode::Address => window.focus(&self.address.focus_handle(cx), cx),
            Mode::Live => self.host.focus_when_shown(&self.focus, window, cx),
            Mode::Frozen { crop: Some(_), .. } => window.focus(&self.editor.focus_handle(cx), cx),
            Mode::Capturing | Mode::Frozen { crop: None, .. } => window.focus(&self.focus, cx),
        }
    }

    /// The previewable servers listening in the chat's worktree or started
    /// by its agent, as the start page lists them.
    pub(super) fn own_servers<'a>(
        &self,
        jobs: &'a chasm_protocol::JobsSnapshot,
    ) -> Vec<(crate::resources::LinePort, &'a chasm_protocol::Job, String)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (p, job) in crate::resources::Ports::every(jobs) {
            if !self.is_own(job) {
                continue;
            }
            let Some(url) = p.preview_url() else { continue };
            if !seen.insert(p.scope_key()) {
                continue;
            }
            out.push((p, job, url));
        }
        out
    }

    /// Opens the sole server running in the chat's worktree when the pane
    /// has no page of its own, else gives focus to what is already here.
    fn open_or_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Address)
            && self.page.is_none()
            && self.pending.is_none()
            && !self.address_edited(cx)
            && let Some(url) = self.sole_server_url(cx)
            && self.navigate(&url, cx)
        {
            self.focus(window, cx);
            return;
        }
        self.focus(window, cx);
    }

    fn sole_server_url(&self, cx: &App) -> Option<String> {
        let jobs = crate::resources::Latest::get_for(self.owner_host.id(), cx)?;
        let mut servers = self.own_servers(&jobs);
        (servers.len() == 1).then(|| servers.pop().unwrap().2)
    }

    /// Takes the keyboard, unless the page or a field here has it.
    pub(super) fn take_keys(&self, window: &mut Window, cx: &mut App) {
        if !self.focus.contains_focused(window, cx) {
            self.focus(window, cx)
        }
    }

    /// Loads the page again.
    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.server.is_some() {
            return self.reload_there(cx);
        }
        self.drop_dialog(cx);
        self.on_page_loading();
        self.error = None;
        self.host.load(None);
        // Until the page says it is loading.
        self.status = Some(LOADING.into());
        self.loaded = false;
        cx.notify();
    }

    /// Goes one page back in the page's history, or forward, while the
    /// page shows and has somewhere to go.
    fn go(&mut self, forward: bool, cx: &mut Context<Self>) {
        let can = if forward { self.forward } else { self.back };
        if matches!(self.mode, Mode::Live) && can {
            self.drop_dialog(cx);
            self.turn_back();
            self.error = None;
            self.notice = None;
            self.host.go(forward);
            cx.notify();
        }
    }

    /// Where a page the page opened in a new window goes: a local one
    /// replaces it here, and any other web page opens in the system
    /// browser, as a terminal's link does, unless an agent is acting,
    /// which is told its address instead.
    fn open_new_window(&mut self, url: &str, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Live) {
            return;
        }
        if self.new_window_there(url, cx) {
            return;
        }
        if chasm_protocol::BrowserUrl::try_from(url.to_owned()).is_ok() {
            self.navigate(url, cx);
            return;
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return;
        }
        let host = parsed.host_str().unwrap_or(url);
        // What an agent's action opens stays off the user's screen.
        if self.agent_acting() {
            self.notice = Some(format!("Didn't open {host} for the agent."));
            self.tell_agent(format!(
                "the page asked to open {url} in a new window; Chasm didn't open it."
            ));
        } else {
            crate::dev_control::open_url(url, cx);
            self.notice = Some(format!("Opened {host} in the system browser."));
        }
        cx.notify();
    }

    /// Moves the keyboard to the address with its text selected, as a
    /// browser's key does, while the page shows.
    fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Address | Mode::Live) {
            self.address
                .update(cx, |e, cx| e.focus_and_select_all(window, cx))
        }
    }

    /// The address on this machine for the current page, if the system browser
    /// can open it.
    pub(super) fn external_url(&self) -> Option<String> {
        if !matches!(self.mode, Mode::Live) {
            return None;
        }
        if let Some(server) = &self.server {
            return server.external_url(self.host.url());
        }
        let candidate = self.host.url().or_else(|| {
            let page = self.page.as_deref()?;
            Some(match page.contains("://") {
                true => page.to_owned(),
                false => format!("http://{page}"),
            })
        })?;
        web_url(&candidate)
    }

    /// Opens the current page in the system's default browser.
    pub(super) fn open_external(&self, cx: &App) {
        if let Some(url) = self.external_url() {
            crate::dev_control::open_url(&url, cx);
        }
    }

    fn discard(&mut self, cx: &mut App) {
        self.host.hold_keys(false);
        if let Mode::Frozen { frame, crop, .. } = std::mem::replace(&mut self.mode, Mode::Live) {
            // A window being updated rejoins the app's window list after dispatch.
            cx.defer(move |cx| {
                cx.drop_image(frame.image, None);
                if let Some(crop) = crop {
                    cx.drop_image(crop.image, None);
                }
            });
        }
    }

    fn resume(&mut self, cx: &mut Context<Self>) {
        if self.delivery != Delivery::Idle {
            return;
        }
        self.epoch += 1;
        self.discard(cx);
        self.error = None;
        // Kept notes stay, folded to one row, for the live page.
        self.notes.open = false;
        self.notes.editing = None;
        self.notes.hovered = None;
        self.editor.update(cx, |e, cx| {
            e.set_read_only(false, cx);
            e.set_text("", cx)
        });
        cx.notify();
    }

    fn request(
        &mut self,
        url: Option<chasm_protocol::BrowserUrl>,
        split: Option<Direction>,
        cx: &mut Context<Self>,
    ) {
        self.collapsed = false;
        // The frozen image and the annotation use the original viewport.
        if let Some(split) = split
            && matches!(self.mode, Mode::Live | Mode::Address)
        {
            self.split = split;
        }
        // A request must never replace a note, a capture or an address
        // the user is editing. Repeating the current URL keeps page state.
        if let Some(url) = url
            && matches!(self.mode, Mode::Live | Mode::Address)
            && !self.address_edited(cx)
        {
            self.pending =
                (self.page.as_deref() != Some(&shown_address(url.as_str()))).then_some(url);
        }
        cx.notify();
    }

    /// Opens `url` and gives the page the keys, or leaves an address
    /// that can't open where it is, to be fixed.
    fn load(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigate(url, cx) {
            self.focus(window, cx);
        }
    }

    /// Closes the page, for [`Self::reopen_page`] to load its address,
    /// which this returns, in another. What is drawn over it stays.
    fn close_page(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let page = self.host.url().or_else(|| self.page.clone())?;
        self.drop_dialog(cx);
        self.host.close();
        (self.back, self.forward) = (false, false);
        Some(page)
    }

    fn reopen_page(&mut self, page: Option<String>, cx: &mut Context<Self>) {
        if let Some(address) = page.and_then(|page| host::address(&page)) {
            self.status = Some(LOADING.into());
            self.loaded = false;
            self.host.load(Some(&address));
            cx.notify();
        }
    }

    fn navigate(&mut self, url: &str, cx: &mut Context<Self>) -> bool {
        if self.server.is_some() {
            return self.open_there(url, cx);
        }
        if let Some(address) = host::address(url) {
            self.heading_to(url, cx);
            self.host.load(Some(&address));
            cx.notify();
            true
        } else {
            self.error = Some("Enter a localhost or loopback HTTP(S) URL.".into());
            cx.notify();
            false
        }
    }

    /// Shows `url` as the page's address, which is about to load.
    fn heading_to(&mut self, url: &str, cx: &mut Context<Self>) {
        self.drop_dialog(cx);
        self.on_page_loading();
        let shown = shown_address(url);
        self.address.update(cx, |e, cx| e.set_text(&shown, cx));
        self.page = Some(shown);
        self.mode = Mode::Live;
        self.status = Some(LOADING.into());
        self.loaded = false;
        self.error = None;
        self.notice = None;
        cx.notify();
    }

    /// The page went to `address` by itself. The field follows, unless
    /// something was typed there.
    fn now_at(&mut self, address: String, cx: &mut Context<Self>) {
        if self.page.as_ref() != Some(&address) && !self.address_edited(cx) {
            self.address.update(cx, |e, cx| {
                e.set_text(&address, cx);
                e.select_range(0..address.len(), cx)
            });
        }
        self.page = Some(address);
    }

    /// Puts the page's address back in the field, undoing what was typed.
    fn revert_address(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = self.page.clone() {
            self.address.update(cx, |e, cx| {
                e.set_text(&page, cx);
                e.select_range(0..0, cx)
            });
            self.error = None;
            cx.notify();
        }
    }

    /// Whether the field holds something other than the page's address.
    fn address_edited(&self, cx: &App) -> bool {
        self.address.read(cx).text() != self.page.as_deref().unwrap_or_default()
    }

    fn freeze(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_find();
        self.restore = match window.focused(cx) {
            _ if self.host.has_focus() => Some(Restore::Page),
            Some(handle) if !self.focus.contains_focused(window, cx) => {
                Some(Restore::Field(handle))
            }
            _ => None,
        };
        // Esc must reach GPUI to cancel, and a key typed while capturing
        // must not reach the page. A page that has the keys keeps its
        // focus until captured, with what shows only while it has it, as
        // an open list of suggestions.
        let script = match self.selected.take() {
            Some(_) => SELECTED,
            None => LAYOUT,
        };
        self.mode = Mode::Capturing;
        if self.restore == Some(Restore::Page) {
            // GPUI's keys are with the browser already, or the page's
            // handle inside it.
            self.host.hold_keys(true)
        } else {
            self.host.return_focus();
            self.focus(window, cx);
        }
        self.capture(script, CAPTURE_RETRIES, window, cx);
    }

    /// Takes the page's pixels and what `script` reads at the pane's size, to
    /// freeze it with once they come, or again if the pane changed size, the
    /// window's scale changed, the page turned light or dark, or the page
    /// changed mid-capture.
    fn capture(
        &mut self,
        script: &'static str,
        retries: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let epoch = self.epoch;
        let size = self.bounds.get().size;
        let scale = window.scale_factor();
        let dark = self.dark;
        let capture = self.host.freeze(window, script);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = capture.await;
            let retry = this
                .update_in(cx, |b, window, cx| {
                    if epoch != b.epoch || !matches!(b.mode, Mode::Capturing) {
                        return false;
                    }
                    let outdated = size != b.bounds.get().size
                        || scale != window.scale_factor()
                        || dark != b.dark;
                    if outdated && !b.hidden() {
                        b.capture(script, retries, window, cx);
                        return false;
                    }
                    match outcome {
                        capture::Freeze::Ready(frame) if !b.hidden() => {
                            b.host.hold_keys(false);
                            b.host.hide(cx);
                            b.error = None;
                            let quoted = frame.quote(size, b.page.as_deref()).unzip();
                            b.mode = Mode::Frozen {
                                frame,
                                size,
                                drag: quoted.0.map(|r: Rect| (r.origin, r.bottom_right())),
                                crop: quoted.1,
                            };
                            // From the page's own handle, if it had the keys.
                            if b.focus.contains_focused(window, cx) {
                                b.focus(window, cx)
                            }
                            cx.notify();
                            false
                        }
                        capture::Freeze::Changed if !b.hidden() && retries > 0 => true,
                        _ => {
                            b.host.hold_keys(false);
                            b.mode = Mode::Live;
                            b.error =
                                Some("Capture failed or page changed. Try Annotate again.".into());
                            // Unless the keyboard went elsewhere while it waited.
                            if b.focus.contains_focused(window, cx) {
                                b.refocus(window, cx)
                            } else {
                                b.restore = None
                            }
                            cx.notify();
                            false
                        }
                    }
                })
                .unwrap_or(false);
            if retry {
                cx.background_executor().timer(CAPTURE_RETRY_WAIT).await;
                let _ = this.update_in(cx, |b, window, cx| {
                    if epoch == b.epoch && matches!(b.mode, Mode::Capturing) && !b.hidden() {
                        b.capture(script, retries - 1, window, cx);
                    }
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn failed(&mut self, reason: String, cx: &mut Context<Self>) {
        self.error = Some(format!("Not sent. {reason}"));
        self.delivery = Delivery::Idle;
        self.editor.update(cx, |e, cx| e.set_read_only(false, cx));
        cx.notify();
    }

    /// Sends every kept note and the card's, if one is open, as one
    /// prompt to the chat: their text numbered, each crop with its
    /// layout. One note alone sends as its text. `mode` chooses steering
    /// or queuing while the agent works; when idle, every send goes as a
    /// normal prompt.
    fn send(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        if self.delivery != Delivery::Idle || self.editor.read(cx).is_composing() {
            return;
        }
        let card = match &self.mode {
            Mode::Frozen {
                crop: Some(crop), ..
            } => Some(crop),
            _ => None,
        };
        let comment = self.editor.read(cx).text_to_send().trim().to_owned();
        if card.is_some() && comment.is_empty() {
            self.error = Some("Write a comment first.".into());
            cx.notify();
            return;
        }
        let mut sent: Vec<(String, Option<String>, &Crop)> = (self.notes.notes.iter())
            .map(|n| (n.text.clone(), n.address.clone(), &n.crop))
            .collect();
        sent.extend(card.map(|crop| (comment, self.page.clone(), crop)));
        if sent.is_empty() {
            return;
        }
        if !self.owner_host.hub().read(cx).state().can_act() {
            return self.failed("Try again when connected.".into(), cx);
        }
        let Some(paths) = attachments::paths(cx) else {
            return self.failed("Image storage unavailable.".into(), cx);
        };
        let requested = if self.working { mode } else { SendMode::Queue };
        let count = sent.len();
        let texts: Vec<(&str, Option<&str>)> = (sent.iter())
            .map(|(text, page, _)| (text.as_str(), page.as_deref()))
            .collect();
        let prompt = notes::prompt(&texts);
        let crops: Vec<_> = (sent.iter())
            .map(|(_, _, crop)| (crop.image.clone(), crop.layout.clone()))
            .collect();
        self.error = None;
        self.delivery = Delivery::Encoding;
        self.editor.update(cx, |e, cx| e.set_read_only(true, cx));
        self.notes.editing = None;
        cx.notify();
        let server = self.takes_files(cx);
        let task = cx.background_spawn(async move {
            let mut attached = Vec::with_capacity(crops.len());
            for (image, layout) in crops {
                let bytes = capture::png(&image)?;
                let mut attachment = attachments::import(
                    &paths,
                    Pending::Image {
                        bytes,
                        name: Some("browser-note.png".into()),
                    },
                )?;
                // The layout goes with the crop, out of the text a
                // composer edits.
                if let chasm_model::Attachment::Image { layout: slot, .. } = &mut attachment {
                    *slot = Some(layout);
                }
                if let Some(server) = &server {
                    let upload = crate::remote_files::Upload::new(attachment.clone());
                    server
                        .put(&paths, &upload, "the note's picture")
                        .map_err(|e| crate::actions::capitalized(&e))?;
                }
                attached.push(attachment);
            }
            Ok::<_, String>(attached)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |b, cx| {
                let attachments = match result {
                    Ok(a) => a,
                    Err(error) => return b.failed(error, cx),
                };
                let mode = if b.working {
                    requested
                } else {
                    SendMode::Queue
                };
                let id = b.owner_host.actions().update(cx, |a, cx| {
                    a.send_prompt(Busy::Note(b.owner), prompt, attachments, mode, cx)
                });
                match id {
                    Some(id) => b.delivery = Delivery::Sending(id, count),
                    None => b.failed("Try again when connected.".into(), cx),
                }
            });
        })
        .detach();
    }

    /// Closes the pane, once asked whether to discard the notes kept.
    fn close(&mut self, cx: &mut Context<Self>) {
        if self.notes.notes.is_empty() || self.confirm_close {
            cx.emit(Close)
        } else {
            self.confirm_close = true;
            cx.notify()
        }
    }
}
