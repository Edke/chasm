//! The application's menu bar, built from one table, [`MENUS`].
//!
//! A command item runs a [`Cmd`] of the keymap and shows the key the keymap
//! in force gives it: the first direct chord that runs it, a ⌘ one before
//! the rest. A prefix key can't be a menu's key equivalent, so a command
//! the prefix alone runs shows none. The other items are the app's own and
//! the system's: About, Hide, the Edit menu's text actions, Minimize and
//! the rest, each with the key macOS gives it unless the keymap takes that
//! key for a command.
//!
//! On macOS, GPUI resolves a menu item's key equivalent from bindings active
//! in the focused context, so Chasm sets each item's key equivalent from the
//! active keymap on AppKit's menu bar directly and restores it after GPUI's
//! `validateMenuItem:` runs. A key pressed runs the window's own binding
//! first; the menu's key equivalent fires only when no binding took the key,
//! so nothing runs twice.
//!
//! macOS asks GPUI whether an item can run, which is whether something on
//! the focused element's path handles its action. The shell handles
//! [`Command`] while nothing over the panes holds the keys, and
//! [`SessionCommand`] while a session is shown as well, so those items dim
//! with them. Neither is rebuilt per selection: GPUI keeps every action of
//! every menu bar it was given.
//!
//! On Linux GPUI keeps the menus without showing them.

use gpui::{Action, App, Menu, MenuItem, OsAction, SystemMenuType, actions};

use crate::keymap::Keymap;
use crate::prefix::Cmd;

#[cfg(any(target_os = "macos", test))]
#[path = "menu_bar/macos.rs"]
mod macos;

#[cfg(any(target_os = "macos", test))]
use macos::{Entry, Shortcut};

/// Where "Report an Issue" goes.
const ISSUES_URL: &str = "https://github.com/raine/chasm/issues";

/// The docs site.
const DOCS_URL: &str = "https://chasm.build";

/// The URL of `path`, such as `/worktrees/`, on the docs site.
pub fn docs_url(path: &str) -> String {
    format!("{DOCS_URL}{path}")
}

/// Runs a [`Cmd`] from the menu bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = menu_bar, no_json)]
pub struct Command(pub Cmd);

/// Runs a [`Cmd`] that acts on the shown session from the menu bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = menu_bar, no_json)]
pub struct SessionCommand(pub Cmd);

actions!(
    menu_bar,
    [
        About,
        Hide,
        HideOthers,
        ShowAll,
        Undo,
        Redo,
        Cut,
        Copy,
        Paste,
        PasteAndMatchStyle,
        Delete,
        SelectAll,
        Minimize,
        Zoom,
        BringAllToFront,
        ReportIssue,
    ]
);

/// An item that isn't a command of the keymap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fixed {
    About,
    CheckForUpdates,
    WhatsNew,
    Hide,
    HideOthers,
    ShowAll,
    Quit,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    PasteAndMatchStyle,
    Delete,
    SelectAll,
    Minimize,
    Zoom,
    BringAllToFront,
    ReportIssue,
}

impl Fixed {
    fn action(self) -> Box<dyn Action> {
        match self {
            Fixed::About => Box::new(About),
            Fixed::CheckForUpdates => Box::new(crate::updates::CheckForUpdates),
            Fixed::WhatsNew => Box::new(crate::updates::WhatsNew),
            Fixed::Hide => Box::new(Hide),
            Fixed::HideOthers => Box::new(HideOthers),
            Fixed::ShowAll => Box::new(ShowAll),
            Fixed::Quit => Box::new(crate::shell::Quit),
            Fixed::Undo => Box::new(Undo),
            Fixed::Redo => Box::new(Redo),
            Fixed::Cut => Box::new(Cut),
            Fixed::Copy => Box::new(Copy),
            Fixed::Paste => Box::new(Paste),
            Fixed::PasteAndMatchStyle => Box::new(PasteAndMatchStyle),
            Fixed::Delete => Box::new(Delete),
            Fixed::SelectAll => Box::new(SelectAll),
            Fixed::Minimize => Box::new(Minimize),
            Fixed::Zoom => Box::new(Zoom),
            Fixed::BringAllToFront => Box::new(BringAllToFront),
            Fixed::ReportIssue => Box::new(ReportIssue),
        }
    }

    /// The key macOS gives it. Quit's is bound to it already.
    #[cfg(any(target_os = "macos", test))]
    fn key(self) -> Option<&'static str> {
        use chasm_editor::secondary;
        Some(match self {
            Fixed::Hide => secondary!("h"),
            Fixed::HideOthers => secondary!("alt-h"),
            Fixed::Undo => secondary!("z"),
            Fixed::Redo => secondary!("shift-z"),
            Fixed::Cut => secondary!("x"),
            Fixed::Copy => secondary!("c"),
            Fixed::Paste => secondary!("v"),
            // The editor's key for pasting as plain text.
            Fixed::PasteAndMatchStyle => secondary!("shift-v"),
            Fixed::SelectAll => secondary!("a"),
            Fixed::Minimize => secondary!("m"),
            _ => return None,
        })
    }

    /// What macOS knows the item as, which gives text fields in its own
    /// panels the item's key.
    fn os_action(self) -> Option<OsAction> {
        match self {
            Fixed::Undo => Some(OsAction::Undo),
            Fixed::Redo => Some(OsAction::Redo),
            Fixed::Cut => Some(OsAction::Cut),
            Fixed::Copy => Some(OsAction::Copy),
            Fixed::Paste => Some(OsAction::Paste),
            Fixed::SelectAll => Some(OsAction::SelectAll),
            _ => None,
        }
    }
}

/// An item of [`MENUS`].
#[derive(Debug)]
pub enum Item {
    /// Runs the command the config file calls `name`.
    Command {
        title: &'static str,
        name: &'static str,
        /// It acts on the shown session, and dims without one.
        session: bool,
    },
    Fixed(&'static str, Fixed),
    Submenu(&'static str, &'static [Item]),
    /// Turns notification banners on, or off.
    Banners,
    Services,
    Separator,
}

const fn cmd(title: &'static str, name: &'static str) -> Item {
    Item::Command {
        title,
        name,
        session: false,
    }
}

const fn session(title: &'static str, name: &'static str) -> Item {
    Item::Command {
        title,
        name,
        session: true,
    }
}

const fn fixed(title: &'static str, fixed: Fixed) -> Item {
    Item::Fixed(title, fixed)
}

use Item::Separator as SEP;

/// The menu bar, in Apple's order. macOS adds the rest itself, by the
/// menus' names: the Edit menu's AutoFill, dictation and Emoji & Symbols,
/// the View menu's Enter Full Screen, the Window menu's tiling and window
/// list, and the Help menu's search.
pub const MENUS: &[(&str, &[Item])] = &[
    (
        "Chasm",
        &[
            fixed("About Chasm", Fixed::About),
            fixed("Check for Updates…", Fixed::CheckForUpdates),
            fixed("What's New", Fixed::WhatsNew),
            SEP,
            cmd("Settings…", "show-settings"),
            cmd("Open Config File", "open-config"),
            SEP,
            Item::Banners,
            SEP,
            Item::Services,
            SEP,
            fixed("Hide Chasm", Fixed::Hide),
            fixed("Hide Others", Fixed::HideOthers),
            fixed("Show All", Fixed::ShowAll),
            SEP,
            fixed("Quit Chasm", Fixed::Quit),
        ],
    ),
    (
        "File",
        &[
            cmd("New Agent Tab", "new-agent-tab"),
            cmd("New Shell Tab", "new-shell-tab"),
            cmd("New Agent In…", "new-agent-in"),
            cmd("New Shell In…", "new-shell-in"),
            cmd("New Worktree…", "new-worktree"),
            cmd("Open Branch or PR…", "open-branch"),
            SEP,
            cmd("Open Project…", "open-project"),
            cmd("Switch Project…", "switch-project"),
            cmd("Add Project Root…", "add-project-root"),
            cmd("Open File…", "open-file"),
            cmd("Search Files…", "search-files"),
            cmd("Open in Editor", "open-in-editor"),
            cmd(crate::open_in::REVEAL, "reveal-in-finder"),
            SEP,
            cmd("Close Pane", "close-pane"),
            cmd("Close Tab", "close-tab"),
            cmd("Close Project", "close-project"),
        ],
    ),
    (
        "Edit",
        &[
            fixed("Undo", Fixed::Undo),
            fixed("Redo", Fixed::Redo),
            SEP,
            fixed("Cut", Fixed::Cut),
            fixed("Copy", Fixed::Copy),
            fixed("Paste", Fixed::Paste),
            fixed("Paste and Match Style", Fixed::PasteAndMatchStyle),
            fixed("Delete", Fixed::Delete),
            fixed("Select All", Fixed::SelectAll),
            SEP,
            Item::Submenu(
                "Find",
                &[
                    cmd("Find…", "find"),
                    cmd("Find Next", "find-next"),
                    cmd("Find Previous", "find-prev"),
                ],
            ),
        ],
    ),
    (
        "View",
        &[
            cmd("Toggle Sidebar", "toggle-sidebar"),
            cmd("Toggle Changes", "toggle-changes"),
            cmd("Maximize Changes", "maximise-changes"),
            cmd("Toggle Local Page", "toggle-browser"),
            cmd("Maximize Local Page", "maximise-browser"),
            cmd("Zoom Pane", "toggle-zoom"),
            SEP,
            cmd("Command Palette…", "command-palette"),
            cmd("History", "show-history"),
            cmd("Usage", "show-usage"),
            cmd("Search Past Sessions…", "search"),
            SEP,
            cmd("Make Text Bigger", "text-larger"),
            cmd("Make Text Smaller", "text-smaller"),
            cmd("Actual Size", "text-reset"),
        ],
    ),
    (
        "Session",
        &[
            session("Rename…", "rename-session"),
            session("Copy Session Link", "copy-session-link"),
            session("Mark as Read or Unread", "toggle-read"),
            SEP,
            session("Snooze…", "snooze-session"),
            session("Wake", "wake-session"),
            session("Archive", "archive-session"),
            cmd("Restore Archived…", "restore-session"),
            SEP,
            session("Stop Turn", "stop-turn"),
            session("Stop Agent", "stop-agent"),
            SEP,
            session("Fork", "fork-session"),
            session("Rewind…", "edit-last-prompt"),
            session("Edit Queued Prompt", "edit-queued-prompt"),
            session("Hand Over…", "hand-over"),
            session("Move to Worktree…", "move-to-worktree"),
            SEP,
            session("Choose Model…", "choose-model"),
            session("Choose Mode…", "choose-mode"),
            session("Choose Reasoning Effort…", "choose-effort"),
            session("Attach Files…", "attach-files"),
            SEP,
            cmd("Next Agent Needing You", "next-attention"),
        ],
    ),
    (
        "Window",
        &[
            fixed("Minimize", Fixed::Minimize),
            fixed("Zoom", Fixed::Zoom),
            SEP,
            cmd("Show Next Tab", "next-tab"),
            cmd("Show Previous Tab", "prev-tab"),
            cmd("Choose Tab…", "choose-window"),
            cmd("Rename Tab…", "rename-tab"),
            SEP,
            fixed("Bring All to Front", Fixed::BringAllToFront),
        ],
    ),
    (
        "Help",
        &[
            cmd("Documentation", "open-docs"),
            cmd("Tutorial", "open-tutorial"),
            cmd("Keyboard Shortcuts", "show-keys"),
            cmd("Diagnostics", "show-diagnostics"),
            cmd("Copy Support Info", "copy-support-info"),
            SEP,
            cmd("Reveal Logs", "reveal-logs"),
            cmd("Open Daemon Log", "open-daemon-log"),
            cmd("Reveal Crash Reports", "reveal-crash-reports"),
            cmd("Reveal Data Folder", "reveal-data-folder"),
            SEP,
            fixed("Report an Issue", Fixed::ReportIssue),
        ],
    ),
];

impl Item {
    /// What the item runs.
    fn action(&self) -> Option<Box<dyn Action>> {
        match self {
            Item::Command { name, session, .. } => {
                let cmd = Cmd::from_name(name)?;
                Some(if *session {
                    Box::new(SessionCommand(cmd))
                } else {
                    Box::new(Command(cmd))
                })
            }
            Item::Fixed(_, fixed) => Some(fixed.action()),
            _ => None,
        }
    }

    /// The key the item shows, as `keymap` has it.
    #[cfg(any(target_os = "macos", test))]
    fn key<'a>(&self, keymap: &'a Keymap) -> Option<&'a str> {
        match self {
            Item::Command { name, .. } => keymap.menu_key(Cmd::from_name(name)?),
            Item::Fixed(_, Fixed::Quit) => Some(chasm_config::QUIT_KEY),
            Item::Fixed(_, fixed) => fixed.key().filter(|key| !keymap.takes(key)),
            _ => None,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn build_entries(items: &[Item], banners: Option<bool>, keymap: &Keymap) -> Vec<Entry> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Separator | Item::Services => None,
            Item::Submenu(_title, items) => Some(Entry::Submenu {
                #[cfg(target_os = "macos")]
                title: _title,
                items: build_entries(items, banners, keymap),
            }),
            Item::Banners => banners.map(|on| Entry::Action {
                title: if on {
                    "Turn Off Notification Banners"
                } else {
                    "Turn On Notification Banners…"
                },
                shortcut: Shortcut::default(),
            }),
            Item::Command { title, .. } | Item::Fixed(title, _) => {
                item.action()?;
                let shortcut = item
                    .key(keymap)
                    .and_then(|key| Shortcut::parse(key, crate::keymap::KEY_OS))
                    .unwrap_or_default();
                Some(Entry::Action { title, shortcut })
            }
        })
        .collect()
}

/// What the menu bar shows that changes.
#[derive(Default)]
struct State {
    /// Whether banners are on, where they can be.
    banners: Option<bool>,
    /// The keymap whose shortcuts are on the menu bar.
    #[cfg(target_os = "macos")]
    keymap: Keymap,
    /// Holds AppKit menu bar rebuilds during startup until [`flush`].
    deferred: bool,
    /// Whether a deferred update is waiting for [`flush`].
    dirty: bool,
}

impl gpui::Global for State {}

fn build(items: &[Item], banners: Option<bool>) -> Vec<MenuItem> {
    let mut out: Vec<MenuItem> = Vec::new();
    let built = items.iter().filter_map(|item| match item {
        Item::Separator => Some(MenuItem::separator()),
        Item::Services => Some(MenuItem::os_submenu("Services", SystemMenuType::Services)),
        Item::Submenu(title, items) => Some(MenuItem::submenu(
            Menu::new(*title).items(build(items, banners)),
        )),
        Item::Banners => banners.map(|on| {
            use crate::notifications::{DisableBanners, EnableBanners};
            if on {
                MenuItem::action("Turn Off Notification Banners", DisableBanners)
            } else {
                MenuItem::action("Turn On Notification Banners…", EnableBanners)
            }
        }),
        Item::Command { title, .. } | Item::Fixed(title, _) => {
            let action = item.action()?;
            let os_action = match item {
                Item::Fixed(_, fixed) => fixed.os_action(),
                _ => None,
            };
            Some(MenuItem::Action {
                name: (*title).into(),
                action,
                os_action,
                checked: false,
                disabled: false,
            })
        }
    });
    // A separator only between items: the banner toggle may be away.
    for item in built {
        let separator = matches!(item, MenuItem::Separator);
        if !(separator && out.last().is_none_or(|l| matches!(l, MenuItem::Separator))) {
            out.push(item);
        }
    }
    if matches!(out.last(), Some(MenuItem::Separator)) {
        out.pop();
    }
    out
}

/// The menus to set, with banners on or off where they can be.
fn menus(banners: Option<bool>) -> Vec<Menu> {
    MENUS
        .iter()
        .map(|(name, items)| Menu::new(*name).items(build(items, banners)))
        .collect()
}

/// Holds menu bar rebuilds until [`flush`], so startup builds the native
/// menu bar once after the window opens instead of repeatedly before it.
pub fn defer_sync(cx: &mut App) {
    let mut state = cx
        .try_global::<State>()
        .map(|s| State {
            banners: s.banners,
            #[cfg(target_os = "macos")]
            keymap: s.keymap.clone(),
            deferred: true,
            dirty: s.dirty,
        })
        .unwrap_or_else(|| State {
            deferred: true,
            ..Default::default()
        });
    state.deferred = true;
    cx.set_global(state);
}

/// Releases [`defer_sync`] and applies any pending menu bar update.
pub fn flush(cx: &mut App) {
    if !cx.has_global::<State>() {
        return;
    }
    let state = cx.global_mut::<State>();
    state.deferred = false;
    if !std::mem::take(&mut state.dirty) {
        return;
    }
    let banners = state.banners;
    #[cfg(target_os = "macos")]
    let keymap = state.keymap.clone();
    #[cfg(not(target_os = "macos"))]
    let keymap = Keymap::default();
    apply_menus(banners, &keymap, cx);
}

/// Sets the menu bar again, for keys bound anew.
pub fn refresh(keymap: &Keymap, cx: &mut App) {
    let (banners, deferred) = cx
        .try_global::<State>()
        .map_or((None, false), |s| (s.banners, s.deferred));
    cx.set_global(State {
        banners,
        #[cfg(target_os = "macos")]
        keymap: keymap.clone(),
        deferred,
        dirty: deferred,
    });
    if !deferred {
        apply_menus(banners, keymap, cx);
    }
}

/// Shows banners as on or off, or no toggle where they can't be.
pub fn set_banners(banners: Option<bool>, cx: &mut App) {
    let deferred = cx.try_global::<State>().is_some_and(|s| s.deferred);
    #[cfg(target_os = "macos")]
    let keymap = cx
        .try_global::<State>()
        .map(|s| s.keymap.clone())
        .unwrap_or_default();
    cx.set_global(State {
        banners,
        #[cfg(target_os = "macos")]
        keymap: keymap.clone(),
        deferred,
        dirty: deferred,
    });
    if deferred {
        return;
    }
    #[cfg(target_os = "macos")]
    apply_menus(banners, &keymap, cx);
    #[cfg(not(target_os = "macos"))]
    cx.set_menus(menus(banners));
}

fn apply_menus(banners: Option<bool>, _keymap: &Keymap, cx: &mut App) {
    cx.set_menus(menus(banners));
    #[cfg(target_os = "macos")]
    {
        let entries: Vec<_> = MENUS
            .iter()
            .map(|(name, items)| (*name, build_entries(items, banners, _keymap)))
            .collect();
        macos::sync(&entries);
    }
}

/// Handles the items that aren't the shell's commands.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &About, _| about());
    #[cfg(target_os = "macos")]
    {
        cx.on_action(|_: &Hide, cx| cx.hide());
        cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
        cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    }
    cx.on_action(|_: &BringAllToFront, _| bring_all_to_front());
    cx.on_action(|_: &ReportIssue, cx| crate::dev_control::open_url(ISSUES_URL, cx));
    cx.on_action(|_: &Minimize, cx| in_window(cx, |w| w.minimize_window()));
    cx.on_action(|_: &Zoom, cx| in_window(cx, |w| w.zoom_window()));
    use chasm_editor as editor;
    use chasm_terminal_view as terminal;
    use chasm_ui::selectable;
    cx.on_action(|_: &Undo, cx| forward(cx, vec![Box::new(editor::Undo)]));
    cx.on_action(|_: &Redo, cx| forward(cx, vec![Box::new(editor::Redo)]));
    cx.on_action(|_: &Cut, cx| forward(cx, vec![Box::new(editor::Cut)]));
    cx.on_action(|_: &Copy, cx| {
        forward(
            cx,
            vec![
                Box::new(editor::Copy),
                Box::new(terminal::Copy),
                Box::new(selectable::CopySelection),
            ],
        )
    });
    cx.on_action(|_: &Paste, cx| {
        forward(cx, vec![Box::new(editor::Paste), Box::new(terminal::Paste)])
    });
    cx.on_action(|_: &PasteAndMatchStyle, cx| {
        forward(
            cx,
            vec![Box::new(editor::PasteAsText), Box::new(terminal::Paste)],
        )
    });
    cx.on_action(|_: &Delete, cx| forward(cx, vec![Box::new(editor::Delete)]));
    cx.on_action(|_: &SelectAll, cx| {
        forward(
            cx,
            vec![
                Box::new(editor::SelectAll),
                Box::new(terminal::SelectAll),
                Box::new(selectable::SelectAllText),
            ],
        )
    });
}

fn in_window(cx: &mut App, f: impl FnOnce(&mut gpui::Window)) {
    if let Some(window) = cx.active_window() {
        window.update(cx, |_, window, _| f(window)).ok();
    }
}

/// Runs the first of `actions` the focused element handles, as its own key
/// would: an editor's, a terminal's or selectable text's.
fn forward(cx: &mut App, actions: Vec<Box<dyn Action>>) {
    let Some(window) = cx.active_window() else {
        return;
    };
    window
        .update(cx, |_, window, cx| {
            if let Some(action) =
                (actions.into_iter()).find(|a| window.is_action_available(&**a, cx))
            {
                window.dispatch_action(action, cx);
            }
        })
        .ok();
}

/// The standard About panel, with the bundle's name and version. A
/// controlled window's app shows nothing on the user's screen.
fn about() {
    #[cfg(target_os = "macos")]
    if !crate::dev_control::enabled() {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        // SAFETY: menu actions run on the main thread, where NSApp lives.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, orderFrontStandardAboutPanel: std::ptr::null::<AnyObject>()];
        }
    }
}

/// Brings every window of the app forward, as macOS's Window menu does.
fn bring_all_to_front() {
    #[cfg(target_os = "macos")]
    if !crate::dev_control::enabled() {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        // SAFETY: menu actions run on the main thread, where NSApp lives.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, arrangeInFront: std::ptr::null::<AnyObject>()];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<&'static Item> {
        fn walk(items: &'static [Item], out: &mut Vec<&'static Item>) {
            for item in items {
                match item {
                    Item::Submenu(_, items) => walk(items, out),
                    item => out.push(item),
                }
            }
        }
        let mut out = Vec::new();
        for (_, items) in MENUS {
            walk(items, &mut out);
        }
        out
    }

    #[test]
    fn every_command_item_names_a_command_once() {
        let mut seen = std::collections::HashSet::new();
        for item in items() {
            if let Item::Command { name, .. } = item {
                assert!(Cmd::from_name(name).is_some(), "{name} is no command");
                assert!(chasm_config::COMMAND_NAMES.contains(name), "{name}");
                assert!(seen.insert(*name), "{name} is in the menus twice");
            }
        }
    }

    #[test]
    fn shortcuts_follow_keymap_and_yield_fixed_keys_when_taken() {
        fn entry_shortcuts(keymap: &Keymap) -> std::collections::HashMap<&'static str, Shortcut> {
            fn walk(
                entries: &[Entry],
                out: &mut std::collections::HashMap<&'static str, Shortcut>,
            ) {
                for entry in entries {
                    match entry {
                        Entry::Action { title, shortcut } => {
                            out.insert(*title, shortcut.clone());
                        }
                        Entry::Submenu { items, .. } => walk(items, out),
                    }
                }
            }
            let mut out = std::collections::HashMap::new();
            for (_, items) in MENUS {
                walk(&build_entries(items, None, keymap), &mut out);
            }
            out
        }

        let default_map = Keymap::default();
        let default_keys = entry_shortcuts(&default_map);

        for (title, key) in [
            ("Quit Chasm", chasm_config::QUIT_KEY),
            ("Hide Chasm", chasm_editor::secondary!("h")),
            ("Hide Others", chasm_editor::secondary!("alt-h")),
            ("Minimize", chasm_editor::secondary!("m")),
            ("Undo", chasm_editor::secondary!("z")),
            ("Redo", chasm_editor::secondary!("shift-z")),
            ("Cut", chasm_editor::secondary!("x")),
            ("Copy", chasm_editor::secondary!("c")),
            ("Paste", chasm_editor::secondary!("v")),
            ("Paste and Match Style", chasm_editor::secondary!("shift-v")),
            ("Select All", chasm_editor::secondary!("a")),
        ] {
            assert_eq!(
                default_keys.get(title),
                Shortcut::parse(key, crate::keymap::KEY_OS).as_ref(),
                "{title} should carry {key}"
            );
        }

        // Rebinding a command onto Hide's key moves the shortcut to the command
        // and clears Hide's.
        let hide_key = chasm_editor::secondary!("h");
        let parsed = chasm_config::parse(
            &format!("keys:\n  direct:\n    {hide_key}: close-project\n"),
            "",
            std::path::Path::new("/"),
        );
        assert!(
            !parsed
                .diagnostics
                .iter()
                .any(|d| d.severity == chasm_config::Severity::Error),
            "{:?}",
            parsed.diagnostics
        );
        let custom = Keymap::new(&chasm_protocol::Interaction {
            keys: parsed.config.unwrap().keys,
            ..Default::default()
        });
        let custom_keys = entry_shortcuts(&custom);
        assert_eq!(custom_keys.get("Hide Chasm"), Some(&Shortcut::default()));
        assert_eq!(
            custom_keys.get("Close Project"),
            Shortcut::parse(hide_key, crate::keymap::KEY_OS).as_ref()
        );
    }

    #[gpui::test]
    fn deferred_menu_sync_coalesces_until_flush(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            defer_sync(cx);
            refresh(&Keymap::default(), cx);
            set_banners(Some(true), cx);
            assert!(cx.get_menus().is_none(), "menus wait for flush");

            flush(cx);
            let menus = cx.get_menus().expect("flush installs menus");
            assert!(!menus.is_empty());

            // Subsequent updates apply immediately once flush cleared deferral.
            set_banners(Some(false), cx);
            let after = cx.get_menus().expect("immediate update");
            let has_turn_on = after.iter().any(|m| {
                m.items.iter().any(|item| match item {
                    MenuItem::Action { name, .. } => name.contains("Turn On Notification Banners"),
                    _ => false,
                })
            });
            assert!(has_turn_on);
        });
    }
}
