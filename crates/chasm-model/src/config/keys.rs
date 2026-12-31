//! `keys`: the window's key bindings. A key is bound to a built-in command,
//! to a popup of `popups`, or to `none`, which unbinds it.
//!
//! ```yaml
//! keys:
//!   prefix_key: ctrl-f # a key, or none: no prefix at all
//!   prefix:            # after the prefix, as tmux's `bind`
//!     f: popup files
//!     g d: popup dirs  # a sequence: g, then d
//!     x: none
//!   direct:            # without it, as `bind -n`
//!     cmd-shift-e: popup workmux
//!   composer:          # in the composer's text field
//!     enter: none      # ↩ types a newline
//!     cmd-enter: send
//! ```
//!
//! The built-in tables hold both the prefix keys and direct keys, which work
//! side by side; `prefix_key: none` leaves only the direct ones. Keys that
//! operate the focused text field, list or dialog are fixed: see
//! `chasm docs keys`.
//!
//! A key after the prefix may be a sequence of two, written with a space:
//! `a c` is `a`, then `c`. The first key then waits for the second, and a
//! first key whose sequences all repeat, as resizing does, stays on for
//! more until another key. Binding a key replaces the built-in sequences
//! it starts, and binding a sequence replaces a built-in key it starts
//! with, so `a: none` unbinds every `a …` and `c x: …` takes `c`.
//!
//! The built-in bindings ([`DEFAULT_PREFIX`], [`DEFAULT_DIRECT`],
//! [`DEFAULT_COMPOSER`], and the prefix key pressed again to send it on)
//! are the base the file's entries merge over.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a key does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyBinding {
    /// A built-in command, by its name in [`COMMAND_NAMES`].
    Command(String),
    /// A popup of `popups`, with `args` appended to its command.
    Popup {
        name: String,
        args: String,
    },
    Script(String),
    /// Nothing: the key is unbound.
    None,
}

/// `keys`, as the file sets it: only what it names, over the built-in
/// bindings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keys {
    /// The key that arms the prefix. Defaults to [`DEFAULT_PREFIX_KEY`].
    /// `None` when the file says `none`.
    pub prefix_key: Option<String>,
    /// `keys.prefix.<key>`: a key, or a sequence of two such as `a c`.
    pub prefix: BTreeMap<String, KeyBinding>,
    /// `keys.direct.<key>`.
    pub direct: BTreeMap<String, KeyBinding>,
    /// `keys.composer.<key>`: a command of [`COMPOSER_COMMAND_NAMES`], or
    /// `none`, which gives the key back to the text field.
    pub composer: BTreeMap<String, KeyBinding>,
    /// The line of each `prefix` entry in the file, by the key's, or the
    /// sequence's, [`canonical`] spelling.
    pub prefix_lines: BTreeMap<String, u32>,
    /// The line of each `direct` entry in the file, by canonical key.
    pub direct_lines: BTreeMap<String, u32>,
    /// The line of each `composer` entry in the file, by canonical key.
    pub composer_lines: BTreeMap<String, u32>,
}

pub const QUIT_KEY: &str = if cfg!(not(target_os = "macos")) {
    "ctrl-shift-q"
} else {
    "cmd-q"
};
pub const RESTART_KEY: &str = if cfg!(not(target_os = "macos")) {
    "ctrl-shift-f5"
} else {
    "cmd-r"
};

pub const DEFAULT_PREFIX_KEY: &str = "ctrl-f";

impl Default for Keys {
    fn default() -> Self {
        Self {
            prefix_key: Some(DEFAULT_PREFIX_KEY.to_owned()),
            prefix: BTreeMap::new(),
            direct: BTreeMap::new(),
            composer: BTreeMap::new(),
            prefix_lines: BTreeMap::new(),
            direct_lines: BTreeMap::new(),
            composer_lines: BTreeMap::new(),
        }
    }
}

impl Keys {
    /// The line of the file's entry for `key`, in the `direct` table or
    /// the `prefix` one, however the key is spelled.
    pub fn line_of(&self, direct: bool, key: &str) -> Option<u32> {
        let lines = if direct {
            &self.direct_lines
        } else {
            &self.prefix_lines
        };
        lines.get(&canonical(key)).copied()
    }

    /// The built-in keys after the prefix: [`DEFAULT_PREFIX`], then the
    /// prefix key itself, which sends it on. None while there is no prefix.
    pub fn default_prefix(&self) -> Vec<(String, &'static str)> {
        let Some(prefix_key) = &self.prefix_key else {
            return Vec::new();
        };
        let prefix = canonical(prefix_key);
        (DEFAULT_PREFIX.iter())
            .filter(|(key, _)| canonical(key) != prefix)
            .map(|(key, name)| ((*key).to_owned(), *name))
            .chain([(prefix_key.clone(), "send-prefix")])
            .collect()
    }

    /// The built-in keys of the composer's text field.
    pub fn default_composer(&self) -> Vec<(String, &'static str)> {
        (DEFAULT_COMPOSER.iter())
            .map(|(key, name)| ((*key).to_owned(), *name))
            .collect()
    }

    /// The built-in keys without the prefix.
    pub fn default_direct(&self) -> Vec<(String, &'static str)> {
        (DEFAULT_DIRECT.iter())
            .map(|(key, name)| ((*key).to_owned(), *name))
            .collect()
    }

    /// Every key bound after the prefix: the built-ins with the file's
    /// entries over them, unbound ones left out. None while there is no
    /// prefix, though the file's entries are kept for when there is one.
    pub fn prefix_bindings(&self) -> Vec<(String, KeyBinding)> {
        if self.prefix_key.is_none() {
            return Vec::new();
        }
        overlay(self.default_prefix(), &self.prefix)
    }

    /// Every key bound in the composer's text field.
    pub fn composer_bindings(&self) -> Vec<(String, KeyBinding)> {
        let taken: std::collections::BTreeSet<_> = self
            .direct_bindings()
            .into_iter()
            .filter(|(_, b)| !matches!(b, KeyBinding::Command(name) if terminal_only(name)))
            .map(|(key, _)| canonical(&key))
            .chain(self.prefix_key.as_deref().map(canonical))
            .collect();
        let mut keys = overlay(self.default_composer(), &self.composer);
        keys.retain(|(key, _)| !taken.contains(&canonical(key)));
        keys
    }

    /// Every key bound without the prefix.
    pub fn direct_bindings(&self) -> Vec<(String, KeyBinding)> {
        let prefix = self.prefix_key.as_deref().map(canonical);
        let mut keys = overlay(self.default_direct(), &self.direct);
        keys.retain(|(key, _)| prefix.as_ref().is_none_or(|p| *p != canonical(key)));
        keys
    }

    /// The file's entry that replaces the built-in `key`, if one does: the
    /// same key, a key that starts the sequence `key`, or a sequence that
    /// `key` starts, unless that sequence is unbound.
    pub fn replacing<'a>(
        set: &'a BTreeMap<String, KeyBinding>,
        key: &str,
    ) -> Option<(&'a String, &'a KeyBinding)> {
        let key = canonical(key);
        let starts = |seq: &str, first: &str| {
            seq.strip_prefix(first)
                .is_some_and(|rest| rest.starts_with(' '))
        };
        let replaces = |k: &String, b: &KeyBinding| {
            let k = canonical(k);
            k == key || starts(&key, &k) || (*b != KeyBinding::None && starts(&k, &key))
        };
        // The same key first: it says what became of this one.
        (set.iter().find(|(k, _)| canonical(k) == key))
            .or_else(|| set.iter().find(|(k, b)| replaces(k, b)))
    }
}

fn overlay(
    defaults: Vec<(String, &'static str)>,
    user: &BTreeMap<String, KeyBinding>,
) -> Vec<(String, KeyBinding)> {
    let mut out: Vec<(String, KeyBinding)> = defaults
        .into_iter()
        .filter(|(key, _)| Keys::replacing(user, key).is_none())
        .map(|(key, name)| (key, KeyBinding::Command(name.to_owned())))
        .collect();
    out.extend(
        user.iter()
            .filter(|(_, b)| **b != KeyBinding::None)
            .map(|(k, b)| (k.clone(), b.clone())),
    );
    out
}

/// The commands a key can name, a contract of the config file.
pub const COMMAND_NAMES: &[&str] = &[
    "new-shell-tab",
    "new-shell-in",
    "open-project",
    "new-agent-tab",
    "new-agent-in",
    "split-right",
    "split-down",
    "split-agent-right",
    "split-agent-down",
    "next-tab",
    "prev-tab",
    "tab-1",
    "tab-2",
    "tab-3",
    "tab-4",
    "tab-5",
    "tab-6",
    "tab-7",
    "tab-8",
    "tab-9",
    "last-tab",
    "choose-window",
    "rename-tab",
    "close-tab",
    "close-pane",
    "close-terminal",
    "next-line",
    "prev-line",
    "line-1",
    "line-2",
    "line-3",
    "line-4",
    "line-5",
    "line-6",
    "line-7",
    "line-8",
    "line-9",
    "focus-left",
    "focus-down",
    "focus-up",
    "focus-right",
    "navigate-back",
    "navigate-forward",
    "next-pane",
    "prev-pane",
    "toggle-zoom",
    "swap-prev",
    "swap-next",
    "swap-left",
    "swap-down",
    "swap-up",
    "swap-right",
    "rotate-panes",
    "next-layout",
    "resize-left",
    "resize-down",
    "resize-up",
    "resize-right",
    "toggle-popup",
    "send-prefix",
    "next-attention",
    "search",
    "open-file",
    "search-files",
    "open-in-editor",
    "remove-worktree",
    "clean-up-worktrees",
    "set-up-git",
    "rebase-worktree",
    "merge-worktree",
    "update-main",
    "merge-and-remove-worktree",
    "copy-branch-name",
    "rename-session",
    "copy-session-link",
    "rename-project",
    "set-up-worktrees",
    "mute-project",
    "copy-debug-info",
    "copy-last-command",
    "previous-message",
    "next-message",
    "toggle-steps",
    "reopen-side-chat",
    "toggle-focus",
    "toggle-changes",
    "toggle-sidebar",
    "show-processes",
    "open-port",
    "stop-process",
    "select-theme",
    "next-theme",
    "previous-theme",
    "maximise-changes",
    "next-comment",
    "previous-comment",
    "open-comment",
    "leave-out-comment",
    "choose-comment-chat",
    "send-comments",
    "new-worktree",
    "open-branch",
    "open-config",
    "check-for-updates",
    "whats-new",
    "show-settings",
    "show-diagnostics",
    "show-usage",
    "open-docs",
    "open-tutorial",
    "reveal-logs",
    "open-daemon-log",
    "reveal-data-folder",
    "reveal-crash-reports",
    "copy-support-info",
    "add-project-root",
    "add-server",
    "command-palette",
    "switch-profile",
    "last-profile",
    "switch-project",
    "last-project",
    "move-project-up",
    "move-project-down",
    "find",
    "find-next",
    "find-prev",
    "terminal-select-all",
    "terminal-clear",
    "terminal-page-up",
    "terminal-page-down",
    "terminal-top",
    "terminal-bottom",
    "terminal-add-to-chat",
    "terminal-send-to-chat",
    "text-larger",
    "text-smaller",
    "text-reset",
    "show-keys",
    "archive-session",
    "restore-session",
    "snooze-session",
    "wake-session",
    "toggle-read",
    "stop-agent",
    "stop-turn",
    "approve-request",
    "deny-request",
    "fork-session",
    "edit-last-prompt",
    "edit-queued-prompt",
    "hand-over",
    "move-to-worktree",
    "choose-model",
    "choose-mode",
    "choose-agent",
    "choose-effort",
    "focus-composer",
    "attach-files",
    "show-history",
    "reveal-in-finder",
    "recently-removed",
    "close-project",
    "annotate-page",
    "toggle-browser-notes",
    "toggle-browser",
    "maximise-browser",
    "clear-browser-data",
    "toggle-device",
    "close-device",
    "look-back-device",
    "inspect-device",
    "fold-device",
    "choose-device",
];

/// Whether the command `name` is one of the terminal that has the keys:
/// scrolling it, or sending what is selected in it. Its direct keys work
/// there, whatever their modifiers, and nowhere else, so elsewhere they keep
/// what they do, as Shift+Home selects in a text field and ⌘↩ sends.
pub fn terminal_only(name: &str) -> bool {
    matches!(
        name,
        "terminal-page-up"
            | "terminal-page-down"
            | "terminal-top"
            | "terminal-bottom"
            | "terminal-send-to-chat"
    )
}

/// The commands a key of `keys.composer` can name.
pub const COMPOSER_COMMAND_NAMES: &[&str] = &[
    "send",
    "steer",
    "stash-draft",
    "edit-queued",
    "stop",
    "cycle-agent",
    "cycle-mode",
    "increase-effort",
    "decrease-effort",
    "choose-location",
    "choose-base",
];

/// The composer's keys: what each does in its text field.
pub const DEFAULT_COMPOSER: &[(&str, &str)] = &[
    ("enter", "steer"),
    ("alt-enter", "send"),
    ("alt-shift-enter", "edit-queued"),
    (
        if cfg!(not(target_os = "macos")) {
            "ctrl-enter"
        } else {
            "cmd-enter"
        },
        "steer",
    ),
    (
        if cfg!(not(target_os = "macos")) {
            "ctrl-s"
        } else {
            "cmd-s"
        },
        "stash-draft",
    ),
    ("escape", "stop"),
    ("shift-tab", "cycle-agent"),
    ("alt-up", "increase-effort"),
    ("alt-down", "decrease-effort"),
    (
        if cfg!(target_os = "macos") {
            "alt-cmd-l"
        } else {
            "alt-l"
        },
        "choose-location",
    ),
    (
        if cfg!(target_os = "macos") {
            "alt-cmd-b"
        } else {
            "alt-b"
        },
        "choose-base",
    ),
];

/// The keys the armed prefix takes by default, and what each runs. A
/// shifted symbol is written as the symbol, so it matches whatever keys
/// type it. No key needs Shift: a bare key acts on a shell and `a` first
/// makes it an agent's; `r` and `m` lead sequences that stay on for
/// repeated keys. The prefix key itself, pressed again, runs
/// `send-prefix` (see [`Keys::default_prefix`]).
pub const DEFAULT_PREFIX: &[(&str, &str)] = &[
    ("c", "new-shell-tab"),
    ("ctrl-i", "new-shell-in"),
    ("a c", "new-agent-tab"),
    ("a a", "new-agent-tab"),
    ("a i", "new-agent-in"),
    ("a v", "split-agent-right"),
    ("a s", "split-agent-down"),
    ("a n", "new-worktree"),
    ("g", "open-branch"),
    ("v", "split-right"),
    ("%", "split-right"),
    ("s", "split-down"),
    ("\"", "split-down"),
    ("n", "next-tab"),
    ("b", "prev-tab"),
    ("1", "tab-1"),
    ("2", "tab-2"),
    ("3", "tab-3"),
    ("4", "tab-4"),
    ("5", "tab-5"),
    ("6", "tab-6"),
    ("7", "tab-7"),
    ("8", "tab-8"),
    ("9", "tab-9"),
    ("tab", "last-tab"),
    ("w", "choose-window"),
    (",", "rename-tab"),
    ("q", "close-tab"),
    ("&", "close-tab"),
    ("x", "close-pane"),
    ("(", "prev-line"),
    (")", "next-line"),
    ("h", "focus-left"),
    ("j", "focus-down"),
    ("k", "focus-up"),
    ("l", "focus-right"),
    ("left", "focus-left"),
    ("down", "focus-down"),
    ("up", "focus-up"),
    ("right", "focus-right"),
    ("o", "next-pane"),
    ("z", "toggle-zoom"),
    ("r h", "resize-left"),
    ("r j", "resize-down"),
    ("r k", "resize-up"),
    ("r l", "resize-right"),
    ("r left", "resize-left"),
    ("r down", "resize-down"),
    ("r up", "resize-up"),
    ("r right", "resize-right"),
    ("m h", "swap-left"),
    ("m j", "swap-down"),
    ("m k", "swap-up"),
    ("m l", "swap-right"),
    ("m left", "swap-left"),
    ("m down", "swap-down"),
    ("m up", "swap-up"),
    ("m right", "swap-right"),
    ("m b", "swap-prev"),
    ("m n", "swap-next"),
    ("m u", "move-project-up"),
    ("m d", "move-project-down"),
    (".", "next-layout"),
    ("{", "swap-prev"),
    ("}", "swap-next"),
    ("p", "toggle-popup"),
    ("ctrl-p", "switch-profile"),
    ("ctrl-j", "switch-project"),
    ("ctrl-l", "last-project"),
    ("ctrl-o", "toggle-focus"),
    ("space", "next-attention"),
    ("y", "approve-request"),
    ("u", "deny-request"),
    ("ctrl-y", "copy-last-command"),
    ("$", "rename-session"),
    ("ctrl-a", "archive-session"),
    ("f", "open-file"),
    ("/", "search-files"),
    ("e", "open-in-editor"),
    ("d", "toggle-changes"),
    ("ctrl-e", "maximise-changes"),
    ("ctrl-s", "toggle-sidebar"),
    ("ctrl-x", "remove-worktree"),
    ("ctrl-w", "clean-up-worktrees"),
    ("ctrl-m", "merge-and-remove-worktree"),
    (":", "command-palette"),
    ("t", "select-theme"),
];

/// Linux and Windows reserve these chords even in a terminal, but for the
/// Alt ones and [`TOGGLE_STEPS`]. Plain Ctrl letters, Alt chords and function keys belong to the
/// running program.
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_DIRECT: &[(&str, &str)] = &[
    ("ctrl-shift-d", "split-right"),
    ("ctrl-shift-e", "split-down"),
    ("ctrl-shift-h", "focus-left"),
    ("ctrl-shift-j", "focus-down"),
    ("ctrl-shift-k", "focus-up"),
    ("ctrl-shift-l", "focus-right"),
    ("ctrl-pageup", "navigate-back"),
    ("ctrl-pagedown", "navigate-forward"),
    ("ctrl-shift-pagedown", "next-pane"),
    ("ctrl-shift-pageup", "prev-pane"),
    ("ctrl-shift-enter", "toggle-zoom"),
    ("ctrl-tab", "next-tab"),
    ("ctrl-shift-tab", "prev-tab"),
    ("ctrl-shift-space", "choose-window"),
    ("ctrl-shift-o", "open-project"),
    ("ctrl-shift-t", "new-agent-tab"),
    ("ctrl-shift-n", "new-shell-tab"),
    // On Linux every Ctrl+Shift letter is taken or reserved (IBus has
    // Ctrl+Shift+U), so the Ctrl+Alt defaults live here. Windows reads
    // Ctrl+Alt as AltGr, which types letters on many layouts, so it has
    // none.
    #[cfg(not(windows))]
    ("ctrl-alt-n", "new-worktree"),
    #[cfg(not(windows))]
    ("ctrl-alt-e", "open-file"),
    #[cfg(not(windows))]
    ("ctrl-alt-f", "search-files"),
    #[cfg(windows)]
    ("ctrl-shift-u", "open-file"),
    // The letters are used up there too.
    #[cfg(windows)]
    ("ctrl-shift-f3", "search-files"),
    ("ctrl-shift-w", "close-pane"),
    ("ctrl-shift-b", "toggle-changes"),
    ("ctrl-shift-x", "toggle-sidebar"),
    (ANNOTATE_PAGE, "annotate-page"),
    ("ctrl-shift-a", "next-attention"),
    ("alt-pageup", "previous-message"),
    ("alt-pagedown", "next-message"),
    (TOGGLE_STEPS, "toggle-steps"),
    ("ctrl-shift-p", "command-palette"),
    ("ctrl-shift-s", "search"),
    ("ctrl-shift-y", "show-history"),
    ("ctrl-shift-f", "find"),
    ("ctrl-shift-g", "find-next"),
    ("ctrl-shift-r", "find-prev"),
    ("shift-pageup", "terminal-page-up"),
    ("shift-pagedown", "terminal-page-down"),
    ("shift-home", "terminal-top"),
    ("shift-end", "terminal-bottom"),
    // Ctrl+Enter is the program's and Ctrl+Shift+Enter zooms. AltGr types
    // nothing with Enter, so Windows can have it too.
    ("ctrl-alt-enter", "terminal-send-to-chat"),
    ("ctrl-=", "text-larger"),
    ("ctrl-+", "text-larger"),
    ("ctrl--", "text-smaller"),
    ("ctrl-0", "text-reset"),
    ("ctrl-,", "show-settings"),
    ("ctrl-shift-i", "show-keys"),
];

/// A replacement for a built-in shortcut keeps its reach. Other Ctrl
/// bindings, and every Alt one without Ctrl or ⌘, leave the terminal's
/// input alone.
pub fn terminal_direct(key: &str) -> bool {
    let key = canonical(key);
    let Ok(parsed) = parse_key(&key) else {
        return false;
    };
    parsed.cmd
        || !(parsed.ctrl || parsed.alt)
        || (cfg!(not(target_os = "macos"))
            && parsed.ctrl
            && key != TOGGLE_STEPS
            && (key == RESTART_KEY || DEFAULT_DIRECT.iter().any(|(k, _)| *k == key)))
}

/// The keys that run a command without the prefix. Every key has ⌘, which a
/// terminal never takes, but the ones between messages and
/// [`TOGGLE_STEPS`], which a focused terminal keeps. They avoid the combinations
/// macOS takes (⌘Space, ⌘⇥, ⌘`, ⌘H, ⌘M, ⌘Q, ⌥⌘D, ⌃⌘D, ⇧⌘/ and the
/// screenshot keys) and the ⌃⌥ ones window managers take. Commands left out are bound by the user or run from the
/// palette.
#[cfg(target_os = "macos")]
pub const DEFAULT_DIRECT: &[(&str, &str)] = &[
    ("cmd-d", "split-right"),
    ("shift-cmd-d", "split-down"),
    ("cmd-\\", "split-agent-right"),
    ("shift-cmd-\\", "split-agent-down"),
    ("ctrl-cmd-h", "focus-left"),
    ("ctrl-cmd-j", "focus-down"),
    ("ctrl-cmd-k", "focus-up"),
    ("ctrl-cmd-l", "focus-right"),
    ("ctrl-cmd-left", "focus-left"),
    ("ctrl-cmd-down", "focus-down"),
    ("ctrl-cmd-up", "focus-up"),
    ("ctrl-cmd-right", "focus-right"),
    ("alt-cmd-left", "focus-left"),
    ("alt-cmd-down", "focus-down"),
    ("alt-cmd-up", "focus-up"),
    ("alt-cmd-right", "focus-right"),
    ("alt-shift-cmd-left", "swap-left"),
    ("alt-shift-cmd-down", "swap-down"),
    ("alt-shift-cmd-up", "swap-up"),
    ("alt-shift-cmd-right", "swap-right"),
    ("ctrl-shift-cmd-left", "resize-left"),
    ("ctrl-shift-cmd-down", "resize-down"),
    ("ctrl-shift-cmd-up", "resize-up"),
    ("ctrl-shift-cmd-right", "resize-right"),
    ("cmd-[", "navigate-back"),
    ("cmd-]", "navigate-forward"),
    ("alt-cmd-]", "next-pane"),
    ("alt-cmd-[", "prev-pane"),
    ("ctrl-cmd-z", "toggle-zoom"),
    ("shift-cmd-enter", "toggle-zoom"),
    ("ctrl-cmd-n", "next-tab"),
    ("ctrl-cmd-p", "prev-tab"),
    ("shift-cmd-]", "next-tab"),
    ("shift-cmd-[", "prev-tab"),
    ("cmd-t", "new-agent-tab"),
    ("alt-cmd-t", "new-shell-tab"),
    ("shift-cmd-t", "reopen-side-chat"),
    ("cmd-i", "new-agent-in"),
    ("shift-cmd-i", "new-shell-in"),
    ("cmd-w", "close-pane"),
    ("shift-cmd-w", "close-tab"),
    ("shift-cmd-r", "rename-tab"),
    ("cmd-p", "choose-window"),
    ("cmd-b", "toggle-changes"),
    ("shift-cmd-b", "maximise-changes"),
    ("shift-cmd-l", "toggle-browser"),
    ("ctrl-cmd-s", "toggle-sidebar"),
    (ANNOTATE_PAGE, "annotate-page"),
    ("shift-cmd-a", "next-attention"),
    ("alt-pageup", "previous-message"),
    ("alt-pagedown", "next-message"),
    (TOGGLE_STEPS, "toggle-steps"),
    ("ctrl-cmd-r", "rename-session"),
    ("ctrl-cmd-a", "archive-session"),
    ("shift-cmd-u", "switch-profile"),
    ("cmd-j", "switch-project"),
    ("shift-cmd-j", "last-profile"),
    ("alt-cmd-f", "toggle-focus"),
    ("alt-cmd-a", "choose-agent"),
    ("alt-cmd-o", "choose-model"),
    ("alt-cmd-u", "choose-mode"),
    ("alt-cmd-e", "choose-effort"),
    ("cmd-,", "show-settings"),
    ("cmd-/", "show-keys"),
    ("cmd-k", "search"),
    ("cmd-y", "show-history"),
    ("cmd-o", "open-project"),
    ("cmd-e", "open-file"),
    ("shift-cmd-f", "search-files"),
    ("shift-cmd-o", "open-in-editor"),
    ("cmd-n", "new-worktree"),
    ("shift-cmd-n", "open-branch"),
    ("shift-cmd-p", "command-palette"),
    ("alt-cmd-j", "next-line"),
    ("alt-cmd-k", "prev-line"),
    ("alt-shift-cmd-k", "move-project-up"),
    ("alt-shift-cmd-j", "move-project-down"),
    ("cmd-f", "find"),
    ("cmd-g", "find-next"),
    ("shift-cmd-g", "find-prev"),
    ("cmd-pageup", "terminal-page-up"),
    ("cmd-pagedown", "terminal-page-down"),
    ("cmd-home", "terminal-top"),
    ("cmd-end", "terminal-bottom"),
    ("cmd-enter", "terminal-send-to-chat"),
    ("cmd-=", "text-larger"),
    ("cmd-+", "text-larger"),
    ("cmd--", "text-smaller"),
    ("cmd-0", "text-reset"),
    ("cmd-1", "tab-1"),
    ("cmd-2", "tab-2"),
    ("cmd-3", "tab-3"),
    ("cmd-4", "tab-4"),
    ("cmd-5", "tab-5"),
    ("cmd-6", "tab-6"),
    ("cmd-7", "tab-7"),
    ("cmd-8", "tab-8"),
    ("cmd-9", "tab-9"),
    ("alt-cmd-1", "line-1"),
    ("alt-cmd-2", "line-2"),
    ("alt-cmd-3", "line-3"),
    ("alt-cmd-4", "line-4"),
    ("alt-cmd-5", "line-5"),
    ("alt-cmd-6", "line-6"),
    ("alt-cmd-7", "line-7"),
    ("alt-cmd-8", "line-8"),
    ("alt-cmd-9", "line-9"),
];

/// `toggle-steps`' key, as in Claude Code's own terminal app: a plain Ctrl
/// letter, so a focused terminal's program keeps it on every platform.
pub const TOGGLE_STEPS: &str = "ctrl-o";

/// `annotate-page`'s key. Linux desktops keep Super for themselves, and
/// Super+M quits, maximizes or opens notifications on some, so there it
/// follows the Linux convention for an app's own keys.
pub const ANNOTATE_PAGE: &str = if cfg!(target_os = "macos") {
    "shift-cmd-m"
} else {
    "ctrl-shift-m"
};

/// Keys a terminal or the composer takes for itself; a direct binding
/// of one hides it.
#[cfg(not(target_os = "macos"))]
pub const PANE_KEYS: &[&str] = &[
    "ctrl-v",
    "ctrl-shift-v",
    "ctrl-c",
    "ctrl-shift-c",
    "ctrl-x",
    "ctrl-a",
    "ctrl-z",
    "ctrl-shift-z",
    "ctrl-y",
];

#[cfg(target_os = "macos")]
pub const PANE_KEYS: &[&str] = &[
    "cmd-v",
    "shift-cmd-v",
    "cmd-c",
    "cmd-x",
    "cmd-a",
    "cmd-z",
    "shift-cmd-z",
];

/// Keys that can't be the prefix: it would break copy, paste, quit and the
/// like.
const UNUSABLE_PREFIX: &[&str] = &[
    "cmd-v", "cmd-c", "cmd-x", "cmd-a", "cmd-z", "cmd-q", "cmd-w", "cmd-h", "cmd-m",
];

/// `key` in one spelling: modifiers in a fixed order, lower case. `None`
/// if it isn't a key as `Keystroke::parse` reads it.
pub fn parse_key(key: &str) -> Result<Canonical, String> {
    let bad = || format!("expected a key like ctrl-f or cmd-shift-e, not {key:?}");
    if key.is_empty() || key.trim() != key {
        return Err(bad());
    }
    // The key itself is the last part, or `-` when it ends in a dash.
    let (mods, last) = match key.strip_suffix('-') {
        Some("") => ("", "-"),
        Some(rest) if rest.ends_with('-') => (rest.trim_end_matches('-'), "-"),
        Some(rest) => (rest, "-"),
        None => match key.rsplit_once('-') {
            Some((mods, last)) => (mods, last),
            None => ("", key),
        },
    };
    let mut out = Canonical {
        ctrl: false,
        alt: false,
        shift: false,
        cmd: false,
        fn_: false,
        key: last.to_owned(),
    };
    if !mods.is_empty() {
        for m in mods.split('-') {
            match m {
                "ctrl" | "control" => out.ctrl = true,
                "alt" | "option" => out.alt = true,
                "shift" => out.shift = true,
                "cmd" | "super" | "win" => out.cmd = true,
                "fn" => out.fn_ = true,
                _ => return Err(bad()),
            }
        }
    }
    if last.is_empty()
        || (last.chars().count() > 1 && !last.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return Err(bad());
    }
    // XKB delivers the typed symbol without Shift, even on a Ctrl chord.
    if cfg!(target_os = "linux")
        && out.shift
        && last.chars().count() == 1
        && last.to_lowercase() == last.to_uppercase()
    {
        return Err(format!(
            "{key:?} cannot match on Linux; write the typed symbol without shift"
        ));
    }
    // GPUI reads a single uppercase ASCII letter as Shift plus the letter.
    if last.len() == 1 && last.as_bytes()[0].is_ascii_uppercase() {
        out.shift = true;
    }
    out.key.make_ascii_lowercase();
    Ok(out)
}

/// A key with its modifiers separated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canonical {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub cmd: bool,
    pub fn_: bool,
    pub key: String,
}

/// The keys of `key`, a key after the prefix: one key, or two written
/// with a space between them.
pub fn parse_sequence(key: &str) -> Result<Vec<Canonical>, String> {
    let parts: Vec<&str> = key.split(' ').collect();
    if parts.len() == 1 {
        return parse_key(key).map(|k| vec![k]);
    }
    if parts.len() > 2 {
        return Err(format!("expected one key or two, like a c, not {key:?}"));
    }
    parts
        .iter()
        .map(|part| {
            parse_key(part)
                .map_err(|_| format!("expected a key like ctrl-f, or two like a c, not {key:?}"))
        })
        .collect()
}

/// The one spelling of `key`, or of each key of a sequence, that equal
/// keys share; `key` itself if it isn't valid.
pub fn canonical(key: &str) -> String {
    if key.contains(' ') && parse_sequence(key).is_ok() {
        return key.split(' ').map(canonical).collect::<Vec<_>>().join(" ");
    }
    match parse_key(key) {
        Ok(c) => {
            let mut s = String::new();
            for (on, name) in [
                (c.ctrl, "ctrl-"),
                (c.alt, "alt-"),
                (c.shift, "shift-"),
                (c.cmd, "cmd-"),
                (c.fn_, "fn-"),
            ] {
                if on {
                    s.push_str(name);
                }
            }
            s.push_str(&c.key);
            s
        }
        Err(_) => key.to_owned(),
    }
}

/// Whether `key` is fit to be the prefix: it has ⌃, ⌥ or ⌘ and isn't one
/// the app needs.
pub fn check_prefix_key(key: &str) -> Result<(), String> {
    let c = parse_key(key)?;
    if !(c.ctrl || c.alt || c.cmd) {
        return Err(format!(
            "{key:?} would take a plain key as the prefix; use one with ctrl, alt or cmd"
        ));
    }
    let reserved = if cfg!(not(target_os = "macos")) {
        PANE_KEYS
    } else {
        UNUSABLE_PREFIX
    };
    let key_id = canonical(key);
    if key_id == QUIT_KEY || reserved.contains(&key_id.as_str()) {
        return Err(format!("{key:?} can't be the prefix: the app needs it"));
    }
    Ok(())
}

/// Whether `key` is fit to be a key of `keys.composer`: not one the
/// terminal and the composer share, and not a key that types, which could
/// never be typed again.
pub fn check_composer_key(key: &str) -> Result<(), String> {
    let c = parse_key(key)?;
    if PANE_KEYS.contains(&canonical(key).as_str()) {
        return Err(format!("{key:?} can't be rebound: the text field needs it"));
    }
    let types = !(c.ctrl || c.alt || c.cmd || c.fn_)
        && (c.key.chars().count() == 1 || c.key == "space" || c.key == "backspace");
    if types {
        return Err(format!(
            "{key:?} types in the text field; use one with ctrl, alt or cmd"
        ));
    }
    Ok(())
}

/// What a composer binding's text says: `none`, or a command of
/// [`COMPOSER_COMMAND_NAMES`].
pub fn parse_composer_binding(text: &str) -> Result<KeyBinding, String> {
    let text = text.trim();
    if text == "none" {
        return Ok(KeyBinding::None);
    }
    if COMPOSER_COMMAND_NAMES.contains(&text) {
        return Ok(KeyBinding::Command(text.to_owned()));
    }
    Err(format!(
        "expected {} or `none`, not {text:?}",
        COMPOSER_COMMAND_NAMES.join(", ")
    ))
}

/// What a binding's text says: `none`, `popup <name> [args…]`, or a
/// command's name.
pub fn parse_binding(text: &str) -> Result<KeyBinding, String> {
    let text = text.trim();
    if text == "none" {
        return Ok(KeyBinding::None);
    }
    let (word, rest) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(w, r)| (w, r.trim()));
    if word == "script" {
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return Err("expected `script <name>`".into());
        }
        return Ok(KeyBinding::Script(rest.into()));
    }
    if word == "popup" {
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(n, a)| (n, a.trim()));
        if name.is_empty() {
            return Err("expected `popup <name>`".to_owned());
        }
        return Ok(KeyBinding::Popup {
            name: name.to_owned(),
            args: args.to_owned(),
        });
    }
    if COMMAND_NAMES.contains(&text) {
        return Ok(KeyBinding::Command(text.to_owned()));
    }
    let mut message = format!("expected a command, `popup <name>` or `none`, not {text:?}");
    if let Some(near) = nearest(text, COMMAND_NAMES.iter().copied()) {
        message.push_str(&format!("; did you mean {near}?"));
    }
    Err(message)
}

/// The one of `names` closest to `text`, if within [`NEAR`] edits.
pub fn nearest<'a>(text: &str, names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    names
        .into_iter()
        .map(|name| (edit_distance(text, name), name))
        .filter(|(distance, _)| *distance <= NEAR)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, name)| name)
}

/// How many edits apart a misspelt name and the one meant may be.
const NEAR: usize = 3;

/// The Levenshtein distance between `a` and `b`.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb))
                .min(above + 1)
                .min(row[j] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// `key` as a keycap label: `ctrl-o` is `⌃O`, `shift-n` is `N`, `space`
/// is `Space`; a sequence's keys are spaced, so `a c` is `a c`.
pub fn display_key(key: &str) -> String {
    if key.contains(' ') && parse_sequence(key).is_ok() {
        return key
            .split(' ')
            .map(display_key)
            .collect::<Vec<_>>()
            .join(" ");
    }
    let Ok(parsed) = parse_key(key) else {
        return key.to_owned();
    };
    let mut out = String::new();
    let letter = parsed.key.chars().count() == 1;
    let bare_shift = parsed.shift && letter && !(parsed.ctrl || parsed.alt || parsed.cmd);
    let text_labels = cfg!(not(target_os = "macos"));
    for (on, symbol) in [
        (parsed.ctrl, if text_labels { "Ctrl+" } else { "⌃" }),
        (parsed.alt, if text_labels { "Alt+" } else { "⌥" }),
        (
            parsed.shift && !bare_shift,
            if text_labels { "Shift+" } else { "⇧" },
        ),
        (parsed.cmd, if text_labels { "Super+" } else { "⌘" }),
    ] {
        if on {
            out.push_str(symbol);
        }
    }
    out.push_str(&match parsed.key.as_str() {
        name if text_labels
            && name
                .strip_prefix('f')
                .is_some_and(|n| n.parse::<u8>().is_ok()) =>
        {
            name.to_ascii_uppercase()
        }
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "backspace" if text_labels => "Backspace".to_owned(),
        "tab" if text_labels => "Tab".to_owned(),
        "space" => "Space".to_owned(),
        "tab" => "⇥".to_owned(),
        "enter" => "↩".to_owned(),
        "escape" => "Esc".to_owned(),
        "left" => "←".to_owned(),
        "right" => "→".to_owned(),
        "up" => "↑".to_owned(),
        "down" => "↓".to_owned(),
        // A bare letter is shown as typed; with a modifier it's a capital.
        other
            if other.chars().count() == 1
                && (parsed.shift || parsed.ctrl || parsed.alt || parsed.cmd) =>
        {
            other.to_uppercase()
        }
        other => other.to_owned(),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_read_and_spelled_one_way() {
        assert_eq!(canonical("cmd-shift-e"), canonical("shift-cmd-e"));
        assert_eq!(canonical("ctrl-f"), "ctrl-f");
        assert_eq!(canonical("ctrl-C"), "ctrl-shift-c");
        assert_eq!(canonical("ctrl--"), "ctrl--");
        assert!(parse_key("ctrl-").is_ok());
        assert!(parse_key("hyper-f").is_err());
        assert!(parse_key("").is_err());
        assert!(parse_key("ctrl-f ").is_err());
    }

    #[test]
    fn defaults_name_commands_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for (key, name) in DEFAULT_PREFIX {
            assert!(COMMAND_NAMES.contains(name), "{name}");
            assert!(parse_sequence(key).is_ok(), "{key}");
            // No built-in key after the prefix needs Shift.
            assert!(
                parse_sequence(key).unwrap().iter().all(|k| !k.shift),
                "{key}"
            );
            assert!(seen.insert(canonical(key)), "{key} twice");
        }
        seen.clear();
        for (key, name) in DEFAULT_DIRECT {
            assert!(COMMAND_NAMES.contains(name), "{name}");
            assert!(seen.insert(canonical(key)), "{key} twice");
        }
    }

    #[test]
    fn a_misspelt_command_suggests_the_nearest() {
        assert_eq!(
            parse_binding("toggle-chnages"),
            Err(
                "expected a command, `popup <name>` or `none`, not \"toggle-chnages\"; \
                 did you mean toggle-changes?"
                    .to_owned()
            )
        );
        let command = |text| nearest(text, COMMAND_NAMES.iter().copied());
        assert_eq!(command("split-rite"), Some("split-right"));
        assert_eq!(command("bogus"), None);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn the_prefix_key_again_sends_it() {
        let send = KeyBinding::Command("send-prefix".into());
        let keys = Keys::default();
        assert!(
            keys.prefix_bindings()
                .contains(&(DEFAULT_PREFIX_KEY.into(), send.clone()))
        );
        let keys = Keys {
            prefix_key: Some("ctrl-space".into()),
            ..Keys::default()
        };
        let bound = keys.prefix_bindings();
        assert!(bound.contains(&("ctrl-space".into(), send)));
        assert!(!bound.iter().any(|(k, _)| k == "ctrl-f"));
    }

    #[test]
    fn a_key_replaces_the_sequences_it_starts_and_the_other_way_round() {
        let bound = |user: &[(&str, KeyBinding)]| {
            let mut keys = Keys::default();
            for (k, b) in user {
                keys.prefix.insert((*k).into(), b.clone());
            }
            keys.prefix_bindings()
        };
        let cmd = |name: &str| KeyBinding::Command(name.into());
        let has = |bound: &[(String, KeyBinding)], key: &str| bound.iter().any(|(k, _)| k == key);
        // `a` alone takes every `a …`.
        let b = bound(&[("a", cmd("toggle-zoom"))]);
        assert!(has(&b, "a") && !has(&b, "a c") && !has(&b, "a v"));
        // Unbinding `a` unbinds them.
        let b = bound(&[("a", KeyBinding::None)]);
        assert!(!has(&b, "a c") && !has(&b, "a"));
        // One sequence replaces only itself.
        let b = bound(&[("a n", KeyBinding::None)]);
        assert!(!has(&b, "a n") && has(&b, "a c"));
        // A sequence takes the key it starts with; an unbound one doesn't.
        let b = bound(&[("c x", cmd("close-pane"))]);
        assert!(has(&b, "c x") && !has(&b, "c"));
        let b = bound(&[("c x", KeyBinding::None)]);
        assert!(has(&b, "c"));
    }
}
