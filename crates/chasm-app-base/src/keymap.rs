//! The effective key bindings: chasm-config's built-in tables with the
//! file's `keys` over them, as the window uses them.
//!
//! The prefix's next key, or the key after a sequence's first, is looked
//! up here ([`Keymap::step`]); the prefix key, the direct keys and the
//! composer's are bound in gpui by the app's `bindings`, which rebuilds all of
//! gpui's bindings, so a changed config leaves nothing of the old one.

pub use chasm_config::display_key;
use chasm_config::{KeyBinding, canonical, parse_key};
use chasm_protocol::layout::{Axis, Direction};
use chasm_protocol::{Interaction, SendMode};
use chasm_terminal_view::Scroll;
use gpui::{App, Global, KeybindingKeystroke, Keystroke, OperatingSystem, SharedString};

use crate::prefix::Cmd;

pub const KEY_OS: OperatingSystem =
    chasm_editor::by_platform!(OperatingSystem::Mac, OperatingSystem::Linux);

/// A popup a key runs: its name in `popups` and the arguments appended to
/// its command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub name: String,
    pub args: String,
}

/// A key that runs a command, and where the config file set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    /// The key as written, which is after the prefix unless `direct`.
    pub key: String,
    pub direct: bool,
    /// The config line that set it; `None` for a built-in key.
    pub line: Option<u32>,
}

/// A built-in key of a command that the config file took away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    pub key: String,
    pub direct: bool,
    /// The line that took it.
    pub line: u32,
    /// What the key runs now: a command's name or `popup <name>`; `None`
    /// if the file unbound it.
    pub now: Option<String>,
    /// The file's key that took it, when it is another key: a sequence the
    /// key starts, or the first key of the key's sequence.
    pub by: Option<String>,
}

/// A key after the prefix: one key, or a sequence of two.
#[derive(Clone, Debug)]
struct Entry {
    /// As written: `x`, or `a c`.
    key: String,
    strokes: Vec<KeybindingKeystroke>,
    cmd: Cmd,
    /// The config line that set it; `None` for a built-in key.
    line: Option<u32>,
}

/// The first key of a sequence, pressed: the prefix waits for the key
/// after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leader {
    /// As the first sequence that starts with it writes it.
    pub key: String,
    /// Every command after it repeats, as resizing does, so it stays on
    /// for more until another key.
    pub sticky: bool,
}

/// What a key pressed after the prefix, or after a sequence's first key,
/// does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Run(Cmd),
    /// Waits for the key after it.
    Leader(Leader),
    None,
}

/// The keys of the window.
#[derive(Clone, Debug)]
pub struct Keymap {
    /// The key that arms the prefix, as written; `None` without a prefix.
    pub prefix_key: Option<String>,
    prefix: Vec<Entry>,
    /// The built-in keys after the prefix, with their commands' names.
    defaults: Vec<(String, &'static str)>,
    direct: Vec<(String, Cmd, Option<u32>)>,
    /// The built-in keys without the prefix, with their commands' names.
    default_direct: Vec<(String, &'static str)>,
    /// The keys the config's file binds without the prefix, canonical.
    file_direct: Vec<String>,
    /// What each key of the composer's text field does: a command of
    /// `keys.composer`, or `None` to give the key back to the editor.
    composer: Vec<(String, Option<&'static str>)>,
    /// The built-in keys the file took away, with the name of the
    /// command each was bound to.
    lost: Vec<(&'static str, Lost)>,
    /// What `Cmd::Popup(n)` runs, by `n`.
    pub calls: Vec<Call>,
    pub scripts: Vec<(String, chasm_config::Script)>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new(&Interaction::default())
    }
}

impl Keymap {
    /// Hints use the same direct-key rules as the installed bindings.
    pub fn for_hints(&self, terminal: bool) -> Self {
        let mut map = self.clone();
        if terminal {
            map.direct
                .retain(|(key, cmd, _)| cmd.terminal_only() || chasm_config::terminal_direct(key));
        }
        map
    }

    pub fn new(config: &Interaction) -> Self {
        let scripts: Vec<_> = config.scripts.clone().into_iter().collect();
        let mut calls = Vec::new();
        let mut cmd_of = |binding: &KeyBinding| match binding {
            KeyBinding::Command(name) => Cmd::from_name(name),
            KeyBinding::Script(name) => scripts
                .binary_search_by(|(n, _)| n.cmp(name))
                .ok()
                .map(Cmd::Script),
            KeyBinding::Popup { name, args } => {
                calls.push(Call {
                    name: name.clone(),
                    args: args.clone(),
                });
                u16::try_from(calls.len() - 1).ok().map(Cmd::Popup)
            }
            KeyBinding::None => None,
        };
        let strokes = |key: &str| -> Option<Vec<KeybindingKeystroke>> {
            (key.split(' '))
                .map(|k| Keystroke::parse_with_os(k, KEY_OS).ok())
                .map(|k| k.map(KeybindingKeystroke::from_keystroke))
                .collect()
        };
        let mut prefix = Vec::new();
        for (key, binding) in config.keys.prefix_bindings() {
            let (Some(cmd), Some(strokes)) = (cmd_of(&binding), strokes(&key)) else {
                continue;
            };
            let line = config.keys.line_of(false, &key);
            prefix.push(Entry {
                key,
                strokes,
                cmd,
                line,
            });
        }
        let direct = config
            .keys
            .direct_bindings()
            .into_iter()
            .filter_map(|(key, binding)| {
                let line = config.keys.line_of(true, &key);
                Some((key, cmd_of(&binding)?, line))
            })
            .collect();
        let mut composer: Vec<_> = (config.keys.composer_bindings().into_iter())
            .filter_map(|(key, binding)| match binding {
                KeyBinding::Command(name) => Some((key, Some(composer_command(&name)?))),
                _ => None,
            })
            .chain(
                (config.keys.composer.iter())
                    .filter(|(_, b)| **b == KeyBinding::None)
                    .map(|(key, _)| (key.clone(), None)),
            )
            .collect();
        // Show Enter first, then explicit prompt bindings ahead of any
        // remaining defaults (such as ⌘Enter when ⌥Enter is rebound).
        composer.sort_by_key(|(key, command)| match command {
            Some("send" | "steer") if key == "enter" => 0,
            Some("send" | "steer") if config.keys.composer.contains_key(key) => 1,
            _ => 2,
        });
        Self {
            prefix_key: config.keys.prefix_key.clone(),
            prefix,
            defaults: config.keys.default_prefix(),
            direct,
            default_direct: config.keys.default_direct(),
            file_direct: config.keys.direct.keys().map(|k| canonical(k)).collect(),
            composer,
            lost: lost_keys(&config.keys),
            calls,
            scripts,
        }
    }

    /// The command the armed prefix's next key runs alone, if any, matched
    /// as a binding is, so a shifted symbol matches by the character it
    /// types.
    #[cfg(test)]
    pub fn command(&self, keystroke: &Keystroke) -> Option<Cmd> {
        match self.step(None, keystroke) {
            Step::Run(cmd) => Some(cmd),
            _ => None,
        }
    }

    /// What `keystroke` does after the prefix, or after `leader` when a
    /// sequence's first key was pressed.
    ///
    /// A key that runs nothing as pressed, with every modifier of the
    /// prefix key still held, is tried again with only Control of them:
    /// Ctrl+Shift+Space then Ctrl+J, typed without letting go, arrives as
    /// Ctrl+Shift+J.
    pub fn step(&self, leader: Option<&Leader>, keystroke: &Keystroke) -> Step {
        match self.step_as_pressed(leader, keystroke) {
            Step::None => match self.without_held_prefix_modifiers(keystroke) {
                Some(released) => self.step_as_pressed(leader, &released),
                None => Step::None,
            },
            step => step,
        }
    }

    /// `keystroke` without the modifiers of the prefix key other than
    /// Control, if it holds all of the prefix key's and there are such.
    fn without_held_prefix_modifiers(&self, keystroke: &Keystroke) -> Option<Keystroke> {
        let prefix = Keystroke::parse_with_os(self.prefix_key.as_deref()?, KEY_OS).ok()?;
        let all = prefix.modifiers;
        let pressed = keystroke.modifiers;
        let holds = |prefix: bool, pressed: bool| !prefix || pressed;
        let all_held = holds(all.control, pressed.control)
            && holds(all.shift, pressed.shift)
            && holds(all.alt, pressed.alt)
            && holds(all.platform, pressed.platform)
            && holds(all.function, pressed.function);
        let held = gpui::Modifiers {
            control: false,
            ..all
        };
        if !held.modified() || !all_held {
            return None;
        }
        let mut released = keystroke.clone();
        released.modifiers.shift &= !held.shift;
        released.modifiers.alt &= !held.alt;
        released.modifiers.platform &= !held.platform;
        released.modifiers.function &= !held.function;
        Some(released)
    }

    fn step_as_pressed(&self, leader: Option<&Leader>, keystroke: &Keystroke) -> Step {
        let matches = |stroke: &KeybindingKeystroke| keystroke.should_match(stroke);
        if let Some(leader) = leader {
            return (self.after(leader))
                .find(|e| matches(&e.strokes[1]))
                .map_or(Step::None, |e| Step::Run(e.cmd));
        }
        if let Some(entry) =
            (self.prefix.iter()).find(|e| e.strokes.len() == 1 && matches(&e.strokes[0]))
        {
            return Step::Run(entry.cmd);
        }
        let Some(first) =
            (self.prefix.iter()).find(|e| e.strokes.len() == 2 && matches(&e.strokes[0]))
        else {
            return Step::None;
        };
        let key = first.key.split(' ').next().unwrap_or_default().to_owned();
        let sticky = self.after_key(&key).all(|e| e.cmd.repeats());
        Step::Leader(Leader { key, sticky })
    }

    /// The sequences that start with `leader`.
    fn after<'a>(&'a self, leader: &Leader) -> impl Iterator<Item = &'a Entry> {
        self.after_key(&leader.key)
    }

    fn after_key<'a>(&'a self, first: &str) -> impl Iterator<Item = &'a Entry> {
        let first = canonical(first);
        (self.prefix.iter()).filter(move |e| {
            e.strokes.len() == 2
                && e.key
                    .split(' ')
                    .next()
                    .is_some_and(|k| canonical(k) == first)
        })
    }

    /// The keys after `leader`, as written, with what each runs.
    pub fn keys_after(&self, leader: &Leader) -> impl Iterator<Item = (&str, Cmd)> {
        (self.after(leader)).map(|e| (e.key.split(' ').nth(1).unwrap_or_default(), e.cmd))
    }

    /// The built-in keys after the prefix, with their commands' names.
    pub fn default_prefix(&self) -> &[(String, &'static str)] {
        &self.defaults
    }

    /// The built-in keys without the prefix, with their commands' names.
    pub fn default_direct(&self) -> &[(String, &'static str)] {
        &self.default_direct
    }

    /// Every key bound without the prefix, as written, with its command.
    pub fn direct_keys(&self) -> impl Iterator<Item = (&str, Cmd)> {
        self.direct.iter().map(|(k, c, _)| (k.as_str(), *c))
    }

    /// What each key of the composer's text field does, in the order they are
    /// bound: a command of `keys.composer`, or `None` for the editor's own.
    pub fn composer_bindings(&self) -> &[(String, Option<&'static str>)] {
        &self.composer
    }

    /// The command a direct key runs, if `keystroke` is one, matched as a
    /// binding is.
    /// Whether `key` is the prefix key or runs a direct command.
    pub fn takes(&self, key: &str) -> bool {
        let key = canonical(key);
        self.prefix_key
            .as_deref()
            .is_some_and(|k| canonical(k) == key)
            || Keystroke::parse_with_os(&key, KEY_OS)
                .is_ok_and(|stroke| self.direct_command(&stroke).is_some())
    }

    /// Whether the config's file itself binds `key` without the prefix,
    /// to a command or to `none`, or makes it the prefix key.
    pub fn file_binds(&self, key: &str) -> bool {
        let key = canonical(key);
        self.prefix_key
            .as_deref()
            .is_some_and(|k| canonical(k) == key)
            || self.file_direct.contains(&key)
    }

    pub fn direct_command(&self, keystroke: &Keystroke) -> Option<Cmd> {
        self.direct.iter().find_map(|(key, cmd, _)| {
            let stroke = Keystroke::parse_with_os(key, KEY_OS).ok()?;
            keystroke
                .should_match(&KeybindingKeystroke::from_keystroke(stroke))
                .then_some(*cmd)
        })
    }

    /// How a key that runs `cmd` is shown in a hint: the first direct
    /// chord, a ⌘ one before the rest, else the prefix and the first key
    /// after it, if there is a prefix. `None` when no key runs it.
    pub fn shortcut(&self, cmd: Cmd) -> Option<String> {
        self.direct_shortcut(cmd).or_else(|| self.prefixed(cmd))
    }

    /// How the first direct chord that runs `cmd` is shown, a ⌘ one
    /// before the rest; `None` when only the prefix or no key runs it.
    pub fn direct_shortcut(&self, cmd: Cmd) -> Option<String> {
        self.menu_key(cmd).map(display_key)
    }

    /// The first direct chord that runs `cmd`, a ⌘ one before the rest,
    /// as written: the key its menu item shows.
    pub fn menu_key(&self, cmd: Cmd) -> Option<&str> {
        let direct = || self.direct.iter().filter(|(_, c, _)| *c == cmd);
        let (key, _, _) = (direct().find(|(k, _, _)| parse_key(k).is_ok_and(|k| k.cmd)))
            .or_else(|| direct().next())?;
        Some(key)
    }

    fn prefixed(&self, cmd: Cmd) -> Option<String> {
        let prefix = self.prefix_key.as_deref()?;
        let key = self.keys_of(cmd).next()?;
        Some(format!("{} {}", display_key(prefix), display_key(key)))
    }

    fn composer_key(&self, name: &str) -> Option<&str> {
        let (key, _) = self.composer.iter().find(|(_, c)| *c == Some(name))?;
        Some(key)
    }

    /// How the composer shows the key of its command `name` (one of
    /// `keys.composer`'s): the first key bound to it, Return as `↵` and
    /// Escape as `esc` as the composer's keycaps spell them. `None` when no
    /// key runs it.
    pub fn composer_shortcut(&self, name: &str) -> Option<String> {
        self.composer_key(name).map(composer_cap)
    }

    fn prompt_keys(&self) -> PromptKeys {
        let send = self.composer_key("send");
        let steer = self.composer_key("steer");
        // The button follows Enter. If Enter does something else, prefer
        // a normal send unless only steer has a key.
        let (mode, primary, alternate) = match (steer, send) {
            (Some("enter"), _) | (Some(_), None) => (SendMode::Steer, steer, send),
            _ => (SendMode::Queue, send, steer),
        };
        PromptKeys {
            mode,
            primary: primary.map(composer_cap),
            alternate: alternate.map(composer_cap),
        }
    }

    /// The built-in keys after `leader`, with their commands' names.
    pub fn defaults_after<'a>(
        &'a self,
        leader: &Leader,
    ) -> impl Iterator<Item = (&'a str, &'static str)> {
        let first = canonical(&leader.key);
        (self.defaults.iter()).filter_map(move |(key, name)| {
            let (k, after) = key.split_once(' ')?;
            (canonical(k) == first).then_some((after, *name))
        })
    }

    /// The keys that run `cmd` after the prefix, as written.
    pub fn keys_of(&self, cmd: Cmd) -> impl Iterator<Item = &str> {
        self.prefix
            .iter()
            .filter(move |e| e.cmd == cmd)
            .map(|e| e.key.as_str())
    }

    /// Every key that runs `cmd`, the direct keys first.
    pub fn bound_to(&self, cmd: Cmd) -> Vec<Bound> {
        self.bound(|c| c == cmd)
    }

    /// Every key that runs the popup named `name`, the direct keys first.
    pub fn bound_to_popup(&self, name: &str) -> Vec<Bound> {
        self.bound(|c| self.call(c).is_some_and(|call| call.name == name))
    }

    fn bound(&self, is: impl Fn(Cmd) -> bool) -> Vec<Bound> {
        let direct = self
            .direct
            .iter()
            .filter(|(_, c, _)| is(*c))
            .map(|(key, _, line)| Bound {
                key: key.clone(),
                direct: true,
                line: *line,
            });
        let prefix = self.prefix.iter().filter(|e| is(e.cmd)).map(|e| Bound {
            key: e.key.clone(),
            direct: false,
            line: e.line,
        });
        direct.chain(prefix).collect()
    }

    /// The built-in keys of the command named `name` that the config file
    /// took away or gave to another command.
    pub fn lost_of(&self, name: &str) -> Vec<Lost> {
        (self.lost.iter())
            .filter(|(was, _)| *was == name)
            .map(|(_, lost)| lost.clone())
            .collect()
    }

    /// Every key bound after the prefix, with its command.
    pub fn prefix_keys(&self) -> impl Iterator<Item = (&str, Cmd)> {
        self.prefix.iter().map(|e| (e.key.as_str(), e.cmd))
    }

    /// What the config file calls `cmd`: its command's name, or `popup`
    /// and the popup's.
    pub fn name_of(&self, cmd: Cmd) -> String {
        if let Cmd::Script(i) = cmd
            && let Some((name, _)) = self.scripts.get(i)
        {
            return format!("script {name}");
        }
        if let Some(call) = self.call(cmd) {
            return format!("popup {}", call.name);
        }
        (chasm_config::COMMAND_NAMES.iter())
            .find(|name| Cmd::from_name(name) == Some(cmd))
            .map_or_else(|| format!("{cmd:?}"), |name| (*name).to_owned())
    }

    /// The popup `cmd` runs, if it is one.
    pub fn call(&self, cmd: Cmd) -> Option<&Call> {
        match cmd {
            Cmd::Popup(n) => self.calls.get(usize::from(n)),
            _ => None,
        }
    }
}

/// The built-in keys `keys` overrides, with what the file made of each.
fn lost_keys(keys: &chasm_config::Keys) -> Vec<(&'static str, Lost)> {
    let mut out = Vec::new();
    for (direct, defaults, set) in [
        (false, keys.default_prefix(), &keys.prefix),
        (true, keys.default_direct(), &keys.direct),
    ] {
        for (key, name) in defaults {
            // The file's same key, or a key that starts it or that it
            // starts.
            let Some((by, binding)) = chasm_config::Keys::replacing(set, &key) else {
                continue;
            };
            let now = match binding {
                KeyBinding::Command(now) if *now == name && canonical(by) == canonical(&key) => {
                    continue;
                }
                KeyBinding::Command(now) => Some(now.clone()),
                KeyBinding::Script(name) => Some(format!("script {name}")),
                KeyBinding::Popup { name, .. } => Some(format!("popup {name}")),
                KeyBinding::None => None,
            };
            let Some(line) = keys.line_of(direct, by) else {
                continue;
            };
            let by = (canonical(by) != canonical(&key)).then(|| by.clone());
            out.push((
                name,
                Lost {
                    key,
                    direct,
                    line,
                    now,
                    by,
                },
            ));
        }
    }
    out
}

impl Cmd {
    /// Whether its direct keys work in a focused terminal alone, as
    /// [`chasm_config::keys::terminal_only`] says of its name.
    pub fn terminal_only(self) -> bool {
        matches!(self, Cmd::TerminalScroll(_) | Cmd::TerminalSendToChat)
    }

    /// Whether it is pressed again and again in a row, as resizing is, so
    /// a sequence's first key leading only to such commands stays on. Each
    /// keeps the selected pane selected, so the next key acts on it too.
    pub fn repeats(self) -> bool {
        matches!(
            self,
            Cmd::Resize(_) | Cmd::Swap(_) | Cmd::SwapCycle { .. } | Cmd::StepProject { .. }
        )
    }

    /// The command a config file names, if it is one.
    pub fn from_name(name: &str) -> Option<Cmd> {
        use Cmd::*;
        use Direction::*;
        let number = |prefix: &str| {
            name.strip_prefix(prefix)
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|n| (1..=9).contains(n))
        };
        if let Some(n) = number("tab-") {
            return Some(Tab(n));
        }
        if let Some(n) = number("line-") {
            return Some(Line(n));
        }
        let split = |agent, axis| Split { agent, axis };
        Some(match name {
            "new-shell-tab" => NewShellTab,
            "new-shell-in" => NewShellIn,
            "open-project" => OpenProject,
            "new-agent-tab" => NewAgentTab,
            "new-agent-in" => NewAgentIn,
            "split-right" => split(false, Axis::LeftRight),
            "split-down" => split(false, Axis::TopBottom),
            "split-agent-right" => split(true, Axis::LeftRight),
            "split-agent-down" => split(true, Axis::TopBottom),
            "next-tab" => StepTab { forward: true },
            "prev-tab" => StepTab { forward: false },
            "last-tab" => LastTab,
            "choose-window" => ChooseWindow,
            "rename-tab" => RenameTab,
            "close-tab" => CloseTab,
            "close-pane" => ClosePane,
            "close-terminal" => CloseTerminal,
            "next-line" => StepLine { forward: true },
            "prev-line" => StepLine { forward: false },
            "focus-left" => Focus(Left),
            "focus-down" => Focus(Down),
            "focus-up" => Focus(Up),
            "focus-right" => Focus(Right),
            "navigate-back" => Navigate { forward: false },
            "navigate-forward" => Navigate { forward: true },
            "next-pane" => Cycle { forward: true },
            "prev-pane" => Cycle { forward: false },
            "toggle-zoom" => ToggleZoom,
            "swap-prev" => SwapCycle { forward: false },
            "swap-next" => SwapCycle { forward: true },
            "swap-left" => Swap(Left),
            "swap-down" => Swap(Down),
            "swap-up" => Swap(Up),
            "swap-right" => Swap(Right),
            "rotate-panes" => RotatePanes,
            "next-layout" => NextLayout,
            "resize-left" => Resize(Left),
            "resize-down" => Resize(Down),
            "resize-up" => Resize(Up),
            "resize-right" => Resize(Right),
            "toggle-popup" => TogglePopup,
            "send-prefix" => SendPrefix,
            "next-attention" => NextAttention,
            "search" => Search,
            "open-file" => OpenFile,
            "search-files" => SearchFiles,
            "open-in-editor" => OpenInEditor,
            "remove-worktree" => RemoveWorktree,
            "clean-up-worktrees" => CleanUpWorktrees,
            "set-up-git" => SetUpGit,
            "rebase-worktree" => RebaseWorktree,
            "merge-worktree" => MergeWorktree,
            "update-main" => UpdateMain,
            "merge-and-remove-worktree" => MergeAndRemoveWorktree,
            "copy-branch-name" => CopyBranchName,
            "rename-session" => RenameSession,
            "copy-session-link" => CopySessionLink,
            "rename-project" => RenameProject,
            "set-up-worktrees" => SetUpWorktrees,
            "mute-project" => MuteProject,
            "copy-debug-info" => CopyDebugInfo,
            "copy-last-command" => CopyLastCommand,
            "previous-message" => StepMessage { forward: false },
            "next-message" => StepMessage { forward: true },
            "toggle-steps" => ToggleSteps,
            "reopen-side-chat" => ReopenSideChat,
            "toggle-focus" => ToggleFocus,
            "toggle-changes" => ToggleChanges,
            "toggle-sidebar" => ToggleSidebar,
            "show-processes" => ShowProcesses,
            "open-port" => OpenPort,
            "stop-process" => StopProcess,
            "select-theme" => SelectTheme,
            "next-theme" => StepTheme { forward: true },
            "previous-theme" => StepTheme { forward: false },
            "maximise-changes" => MaximiseChanges,
            "next-comment" => StepComment { forward: true },
            "previous-comment" => StepComment { forward: false },
            "open-comment" => OpenComment,
            "leave-out-comment" => ChooseComment,
            "choose-comment-chat" => ChooseRecipient,
            "send-comments" => SendComments,
            "new-worktree" => NewWorktree,
            "open-branch" => OpenBranch,
            "open-config" => OpenConfig,
            "check-for-updates" => CheckForUpdates,
            "whats-new" => WhatsNew,
            "show-settings" => ShowSettings,
            "show-diagnostics" => ShowDiagnostics,
            "show-usage" => ShowUsage,
            "open-docs" => OpenDocs,
            "open-tutorial" => OpenTutorial,
            "reveal-logs" => RevealLogs,
            "open-daemon-log" => OpenDaemonLog,
            "reveal-data-folder" => RevealDataFolder,
            "reveal-crash-reports" => RevealCrashReports,
            "copy-support-info" => CopySupportInfo,
            "add-project-root" => AddProjectRoot,
            "add-server" => AddServer,
            "command-palette" => CommandPalette,
            "switch-profile" => SwitchProfile,
            "last-profile" => LastProfile,
            "switch-project" => SwitchProject,
            "last-project" => LastProject,
            "move-project-up" => StepProject { down: false },
            "move-project-down" => StepProject { down: true },
            "find" => Find,
            "find-next" => FindNext,
            "find-prev" => FindPrev,
            "terminal-select-all" => TerminalSelectAll,
            "terminal-clear" => TerminalClear,
            "terminal-page-up" => TerminalScroll(Scroll::PageUp),
            "terminal-page-down" => TerminalScroll(Scroll::PageDown),
            "terminal-top" => TerminalScroll(Scroll::Top),
            "terminal-bottom" => TerminalScroll(Scroll::Bottom),
            "terminal-add-to-chat" => TerminalAddToChat,
            "terminal-send-to-chat" => TerminalSendToChat,
            "text-larger" => TextLarger,
            "text-smaller" => TextSmaller,
            "text-reset" => TextReset,
            "show-keys" => ShowKeys,
            "archive-session" => ArchiveSession,
            "restore-session" => RestoreSession,
            "snooze-session" => SnoozeSession,
            "wake-session" => WakeSession,
            "toggle-read" => ToggleRead,
            "stop-agent" => StopAgent,
            "stop-turn" => StopTurn,
            "approve-request" => ApproveRequest,
            "deny-request" => DenyRequest,
            "fork-session" => ForkSession,
            "edit-last-prompt" => EditLastPrompt,
            "edit-queued-prompt" => EditQueuedPrompt,
            "hand-over" => HandOver,
            "move-to-worktree" => MoveToWorktree,
            "choose-model" => ChooseModel,
            "choose-mode" => ChooseMode,
            "choose-agent" => ChooseAgent,
            "choose-effort" => ChooseEffort,
            "focus-composer" => FocusComposer,
            "attach-files" => AttachFiles,
            "show-history" => ShowHistory,
            "reveal-in-finder" => RevealInFileManager,
            "recently-removed" => RecentlyRemoved,
            "close-project" => CloseProject,
            "annotate-page" => AnnotatePage,
            "toggle-browser-notes" => ToggleBrowserNotes,
            "toggle-browser" => ToggleBrowser,
            "toggle-device" => ToggleDevice,
            "close-device" => CloseDevice,
            "look-back-device" => LookBackDevice,
            "inspect-device" => InspectDevice,
            "fold-device" => FoldDevice,
            "choose-device" => ChooseDevice,
            "maximise-browser" => MaximiseBrowser,
            "clear-browser-data" => ClearBrowserData,
            _ => return None,
        })
    }
}

/// The keymap in force, for the hints that name a key.
struct Current(Keymap);

impl Global for Current {}

/// Has hints name the keys of `keymap`.
pub fn set_current(keymap: &Keymap, cx: &mut App) {
    cx.set_global(Current(keymap.clone()));
}

/// How `cmd`'s key is shown in a hint, as the keymap in force has it; `None`
/// if no key runs it.
pub fn shortcut(cmd: Cmd, cx: &App) -> Option<String> {
    cx.try_global::<Current>()?.0.shortcut(cmd)
}

/// How `cmd`'s direct chord is shown in a hint, as the keymap in force has
/// it; `None` if no chord runs it.
pub fn direct_shortcut(cmd: Cmd, cx: &App) -> Option<String> {
    with_current(cx, |map| map.direct_shortcut(cmd))
}

fn composer_cap(key: &str) -> String {
    display_key(key).replace('↩', "↵").replace("Esc", "esc")
}

/// Use the built-in keys until the window has installed its keymap.
fn with_current<T>(cx: &App, f: impl FnOnce(&Keymap) -> T) -> T {
    match cx.try_global::<Current>() {
        Some(current) => f(&current.0),
        None => f(&Keymap::default()),
    }
}

pub fn composer_shortcut(name: &str, cx: &App) -> Option<String> {
    with_current(cx, |map| map.composer_shortcut(name))
}

/// The composer's primary prompt action and the keys for it and its opposite.
#[derive(Debug, PartialEq, Eq)]
pub struct PromptKeys {
    pub mode: SendMode,
    pub primary: Option<String>,
    pub alternate: Option<String>,
}

pub fn prompt_keys(cx: &App) -> PromptKeys {
    with_current(cx, Keymap::prompt_keys)
}

pub use chasm_config::RESTART_KEY;

/// How [`RESTART_KEY`] is shown, unless the keymap in force gives it to a
/// command, whose binding then wins.
pub fn restart_shortcut(cx: &App) -> Option<String> {
    let taken = |keymap: &Keymap| {
        keymap.takes(RESTART_KEY)
            || (keymap.composer.iter())
                .any(|(key, cmd)| cmd.is_some() && canonical(key) == RESTART_KEY)
    };
    let free = match cx.try_global::<Current>() {
        Some(current) => !taken(&current.0),
        None => !taken(&Keymap::default()),
    };
    free.then(|| display_key(RESTART_KEY))
}

/// The composer command `name` of `keys.composer`, as its `'static` name.
fn composer_command(name: &str) -> Option<&'static str> {
    chasm_config::COMPOSER_COMMAND_NAMES
        .iter()
        .find(|n| **n == name)
        .copied()
}

/// How a prefix key is named in the bar: `⌃F`.
pub fn prefix_label(keymap: &Keymap) -> SharedString {
    keymap
        .prefix_key
        .as_deref()
        .map_or_else(SharedString::default, |key| display_key(key).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chasm_editor::by_platform;

    fn ks(s: &'static str) -> Keystroke {
        Keystroke::parse(s).unwrap()
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_bindings_respect_shell_and_editor_keys() {
        let map = Keymap::default();
        for (key, cmd) in map.direct_keys() {
            // Bound in a terminal alone, so an editor keeps them.
            if cmd.terminal_only() {
                continue;
            }
            // Alt chords are the running program's.
            let alt = parse_key(key).is_ok_and(|k| k.alt && !k.ctrl);
            let programs = alt || key == chasm_config::TOGGLE_STEPS;
            assert_eq!(chasm_config::terminal_direct(key), !programs, "{key}");
            assert!(
                chasm_editor::action_for(&Keystroke::parse_with_os(key, KEY_OS).unwrap()).is_none(),
                "{key}"
            );
            assert!(!parse_key(key).unwrap().cmd);
            assert!(!chasm_config::PANE_KEYS.contains(&key));
        }
        let map = configured(
            "keys:\n  prefix_key: shift-ctrl-f\n  direct:\n    shift-ctrl-d: search\n  composer:\n    ctrl-shift-d: send\n",
        );
        assert_eq!(map.shortcut(Cmd::Find), None);
        assert_eq!(map.direct_command(&ks("ctrl-shift-d")), Some(Cmd::Search));
        assert_eq!(map.composer_shortcut("send").as_deref(), Some("Alt+↵"));
        assert_eq!(map.command(&ks("ctrl-shift-f")), Some(Cmd::SendPrefix));
        for key in [
            "ctrl-c",
            "ctrl-v",
            "ctrl-z",
            "ctrl-y",
            "ctrl-f",
            "alt-left",
            "alt-b",
            "ctrl-shift-c",
            "ctrl-shift-v",
        ] {
            assert!(!chasm_config::terminal_direct(key), "{key}");
        }
    }

    #[test]
    fn every_config_command_name_is_a_command() {
        for name in chasm_config::COMMAND_NAMES {
            assert!(Cmd::from_name(name).is_some(), "{name}");
        }
        assert_eq!(Cmd::from_name("tab-0"), None);
        assert_eq!(Cmd::from_name("line-10"), None);
    }

    #[test]
    fn double_prefix_wins_over_builtin_commands() {
        for key in ["ctrl-m", "ctrl-p"] {
            let map = configured(&format!("keys: {{ prefix_key: {key} }}"));
            assert_eq!(map.command(&ks(key)), Some(Cmd::SendPrefix));
        }
    }

    #[test]
    fn modifiers_held_over_from_the_prefix_are_dropped_but_control() {
        let keymap = configured(
            "keys:\n  prefix_key: ctrl-shift-space\n  prefix:\n    shift-j: last-profile\n",
        );
        assert_eq!(
            keymap.command(&ks("ctrl-shift-j")),
            Some(Cmd::SwitchProject)
        );
        assert_eq!(
            keymap.command(&ks("ctrl-shift-x")),
            Some(Cmd::RemoveWorktree)
        );
        let Step::Leader(m) = keymap.step(None, &ks("m")) else {
            panic!("m leads")
        };
        assert_eq!(
            keymap.step(Some(&m), &ks("ctrl-shift-u")),
            Step::None,
            "only ctrl-u, which nothing binds after m"
        );
        // Only with the whole prefix chord still down.
        assert_eq!(keymap.command(&ks("shift-c")), None);
        // A key bound as pressed keeps its binding.
        assert_eq!(keymap.command(&ks("shift-j")), Some(Cmd::LastProfile));
        // Without the prefix's modifiers nothing is dropped.
        assert_eq!(keymap.command(&ks("alt-j")), None);
        let plain = configured("keys:\n  prefix_key: ctrl-g\n");
        assert_eq!(plain.command(&ks("ctrl-shift-j")), None);
    }

    /// The keymap of a config file.
    /// The keymap `yaml` makes, which must parse without a diagnostic.
    fn configured(yaml: &str) -> Keymap {
        let parsed = chasm_config::parse(yaml, "", std::path::Path::new("/"));
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let config = parsed.config.unwrap();
        Keymap::new(&Interaction {
            keys: config.keys,
            scripts: config.scripts,
            popups: config.popups,
            popup_sizes: config.popup_sizes,
            ..Default::default()
        })
    }

    #[test]
    fn popups_bound_after_the_prefix_keep_working_and_ctrl_f_wins_over_sending_it() {
        let keymap = configured(
            "popups:\n  files: { command: f }\n  files-git-root: { command: g }\n  dirs-zoxide: { command: d }\n  files-zoxide: { command: z }\n  notes: { command: n }\n\
             keys:\n  prefix_key: ctrl-f\n  prefix:\n    f: popup files\n    ctrl-f: popup files\n    ctrl-y: popup files --include-ignored\n    ctrl-r: popup files -d\n    ctrl-g: popup files-git-root\n    ctrl-d: popup dirs-zoxide\n    ctrl-z: popup files-zoxide\n    ctrl-n: popup notes\n",
        );
        let popup = |key| {
            keymap
                .call(keymap.command(&ks(key)).unwrap())
                .cloned()
                .unwrap()
        };
        for (key, name, args) in [
            ("f", "files", ""),
            ("ctrl-f", "files", ""),
            ("ctrl-y", "files", "--include-ignored"),
            ("ctrl-r", "files", "-d"),
            ("ctrl-g", "files-git-root", ""),
            ("ctrl-d", "dirs-zoxide", ""),
            ("ctrl-z", "files-zoxide", ""),
            ("ctrl-n", "notes", ""),
        ] {
            assert_eq!(
                popup(key),
                Call {
                    name: name.into(),
                    args: args.into()
                },
                "{key}"
            );
        }
        // ⌃F ⌃F opens the popup, so nothing sends ⌃F on.
        assert!(keymap.bound_to(Cmd::SendPrefix).is_empty());
        let lost = keymap.lost_of("send-prefix");
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].key, "ctrl-f");
        assert_eq!(lost[0].now.as_deref(), Some("popup files"));
        // The rest is as built in.
        assert!(matches!(keymap.step(None, &ks("a")), Step::Leader(_)));
        assert_eq!(keymap.command(&ks("c")), Some(Cmd::NewShellTab));
    }

    #[test]
    fn a_key_over_a_built_in_sequence_takes_it() {
        let keymap = configured("keys:\n  prefix:\n    r: toggle-zoom\n    m n: none\n");
        assert_eq!(keymap.command(&ks("r")), Some(Cmd::ToggleZoom));
        let lost = keymap.lost_of("resize-left");
        assert_eq!(
            (
                lost.len(),
                lost[0].line,
                lost[0].now.as_deref(),
                lost[0].by.as_deref()
            ),
            (2, 3, Some("toggle-zoom"), Some("r")),
            "r h and r left"
        );
        let Step::Leader(m) = keymap.step(None, &ks("m")) else {
            panic!("m leads")
        };
        assert_eq!(keymap.step(Some(&m), &ks("n")), Step::None);
        assert_eq!(keymap.lost_of("swap-next")[0].key, "m n");
    }

    #[test]
    fn prompt_keys_follow_enter_and_omit_unbound_alternatives() {
        let keys = |mode, primary: &str, alternate: Option<&str>| PromptKeys {
            mode,
            primary: Some(primary.into()),
            alternate: alternate.map(String::from),
        };
        assert_eq!(
            Keymap::default().prompt_keys(),
            keys(SendMode::Steer, "↵", Some(by_platform!("⌥↵", "Alt+↵")))
        );
        assert_eq!(
            configured(SWAPPED).prompt_keys(),
            keys(SendMode::Queue, "↵", Some(by_platform!("⌥↵", "Alt+↵")))
        );
        assert_eq!(
            configured("keys:\n  composer:\n    alt-enter: none\n").prompt_keys(),
            keys(SendMode::Steer, "↵", None)
        );
        assert_eq!(
            configured(by_platform!(
                "keys:\n  composer:\n    enter: none\n    cmd-enter: send\n",
                "keys:\n  composer:\n    enter: none\n    ctrl-enter: send\n"
            ))
            .prompt_keys(),
            keys(SendMode::Queue, by_platform!("⌘↵", "Ctrl+↵"), None)
        );
        assert_eq!(
            configured("keys:\n  composer:\n    enter: none\n    alt-enter: none\n").prompt_keys(),
            keys(SendMode::Steer, by_platform!("⌘↵", "Ctrl+↵"), None)
        );
    }

    const SWAPPED: &str = "keys:\n  composer:\n    enter: send\n    alt-enter: steer\n";

    #[test]
    fn every_built_in_key_is_one_gpui_reads() {
        for (key, _) in chasm_config::DEFAULT_DIRECT {
            assert!(Keystroke::parse_with_os(key, KEY_OS).is_ok(), "{key}");
        }
        let keymap = Keymap::default();
        assert_eq!(
            keymap.direct.len(),
            chasm_config::DEFAULT_DIRECT.len(),
            "every direct key names a command the app has"
        );
    }

    #[test]
    fn shortcut_names_a_direct_key_before_the_prefix_chord() {
        let keymap = Keymap::default();
        // macOS binds ⇧⌘I directly; Linux has only the prefix chord.
        assert_eq!(
            keymap.shortcut(Cmd::NewShellIn).as_deref(),
            Some(by_platform!("⇧⌘I", "Ctrl+F Ctrl+I"))
        );
        // A command with only a prefix key shows the chord everywhere.
        assert_eq!(
            keymap.shortcut(Cmd::LastProject).as_deref(),
            Some(by_platform!("⌃F ⌃L", "Ctrl+F Ctrl+L"))
        );
        // A direct key bound in the config wins over the chord.
        let keymap = configured(by_platform!(
            "keys:\n  direct:\n    alt-cmd-l: last-project\n",
            "keys:\n  direct:\n    ctrl-shift-y: last-project\n"
        ));
        assert_eq!(
            keymap.shortcut(Cmd::LastProject).as_deref(),
            Some(by_platform!("⌥⌘L", "Ctrl+Shift+Y"))
        );
        let keymap = configured("keys:\n  prefix_key: none\n");
        assert_eq!(
            keymap.shortcut(Cmd::NewShellIn).as_deref(),
            by_platform!(Some("⇧⌘I"), None)
        );
    }
}
