//! Opens a worktree, or a file, in the user's editor, or reveals a worktree
//! in the file manager.
//!
//! The editor is, in order:
//!
//! 1. `editor` in Chasm's config file, a command taken as given, the
//!    directory appended;
//! 2. the first of `VISUAL` and `EDITOR` that names an editor Chasm knows,
//!    a GUI or a terminal one; flags that make a GUI editor wait for the
//!    file to close are dropped;
//! 3. on Linux and Windows, the first installed editor command in `DEFAULTS`.
//!    On macOS, the first of Zed, Cursor, VS Code and Sublime Text whose app
//!    bundle is installed: its command (`zed`, `cursor`, `code`, `subl`) found
//!    on `PATH` or in the usual install directories, which an app opened from
//!    Finder doesn't have on its `PATH`, else the bundle, opened with
//!    `open -a`. A command without its app may be a stub that only says
//!    the app is missing.
//!
//! A file opens with the config's `editor.file`, a command whose
//! placeholders are filled in ([`chasm_config::Template`]), when it has one,
//! else with the editor, at the line in the form the editor takes
//! ([`plan`]).
//!
//! `editor.in` says where it runs: in a terminal split, tab or popup, or
//! as a process of its own. By default a terminal editor
//! ([`TERMINAL_EDITORS`]) opens in a new terminal tab of the worktree; any
//! other runs as a process of its own.
//!
//! Commands are split into words as a shell would, without running one, so
//! the path is always a single argument. A terminal gets the words in its
//! environment, never in the text its shell parses ([`terminal_command`]).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::paths::{expand_tilde, home_dir};

pub const REVEAL: &str = chasm_editor::by_platform!("Reveal in Finder", "Reveal in File Manager");

#[cfg(target_os = "linux")]
const DEFAULTS: &[&str] = &[
    "zed",
    "zeditor",
    "cursor",
    "code",
    "codium",
    "subl",
    "kate",
    "kwrite",
    "gedit",
    "gnome-text-editor",
];

/// Editors Chasm opens when nothing names one, with their app bundles.
#[cfg(target_os = "macos")]
const DEFAULTS: &[(&str, &str)] = &[
    ("zed", "Zed"),
    ("cursor", "Cursor"),
    ("code", "Visual Studio Code"),
    ("subl", "Sublime Text"),
];

#[cfg(windows)]
const DEFAULTS: &[&str] = &["zed", "cursor", "code", "code-insiders", "codium", "subl"];

/// Commands that open a window of their own, by file name.
const GUI_EDITORS: &[&str] = &[
    "zed",
    "zed-preview",
    "zeditor",
    "code",
    "code-insiders",
    "codium",
    "cursor",
    "windsurf",
    "subl",
    "sublime_text",
    "mate",
    "bbedit",
    "nova",
    "fleet",
    "idea",
    "goland",
    "pycharm",
    "rustrover",
    "webstorm",
    "clion",
    "rubymine",
    "phpstorm",
    "rider",
    "gvim",
    "mvim",
    "neovide",
    "lapce",
];

/// Commands that edit in the terminal they run in, by file name.
const TERMINAL_EDITORS: &[&str] = &[
    "vi",
    "vim",
    "nvim",
    "lvim",
    "hx",
    "helix",
    "kak",
    "nano",
    "pico",
    "micro",
    "emacs",
    "emacsclient",
    "mg",
    "ne",
    "joe",
    "jed",
    "amp",
];

/// Directories searched for an editor's command besides `PATH`.
#[cfg(target_os = "linux")]
const EXTRA_DIRS: &[&str] = &["~/.local/bin", "/usr/local/bin", "/usr/bin", "/snap/bin"];
#[cfg(target_os = "macos")]
const EXTRA_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "~/.local/bin"];

#[cfg(windows)]
const EXTRA_DIRS: &[&str] = &[];

/// Where app bundles are installed.
#[cfg(target_os = "macos")]
const APP_DIRS: &[&str] = &["/Applications", "~/Applications"];

/// The environment the editor is picked from.
#[derive(Clone, Debug, Default)]
pub struct EditorEnv {
    /// The config file's `editor`.
    pub configured: Option<String>,
    pub visual: Option<String>,
    pub editor: Option<String>,
}

impl EditorEnv {
    /// `configured` and this process's `VISUAL` and `EDITOR`.
    fn from_process(configured: Option<String>) -> Self {
        let var = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self {
            configured,
            visual: var("VISUAL"),
            editor: var("EDITOR"),
        }
    }
}

/// Finds commands and app bundles.
pub trait Probe {
    /// The executable `name` names: itself if it has a slash, else the
    /// first on the search path.
    fn executable(&self, name: &str) -> Option<PathBuf>;
    /// The installed app bundle named `name` (without `.app`).
    #[cfg(target_os = "macos")]
    fn app(&self, name: &str) -> Option<PathBuf>;
}

/// A command to run, before the directory it opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// How the editor opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opener {
    /// A process of its own, with a window of its own.
    App(Launch),
    /// In a terminal tab.
    Terminal(Launch),
}

/// Editors that open `+line path` at a line, and those that open
/// `path:line`.
const PLUS_LINE_EDITORS: &[&str] = &[
    #[cfg(target_os = "linux")]
    "gedit",
    "vi",
    "vim",
    "nvim",
    "lvim",
    "kak",
    "nano",
    "pico",
    "micro",
    "emacs",
    "emacsclient",
    "mg",
    "ne",
    "joe",
    "jed",
];
const COLON_LINE_TERMINAL_EDITORS: &[&str] = &["hx", "helix"];

/// Editors that open `path:line` at a line, and those that need `-g`
/// before it, by command name.
const LINE_EDITORS: &[&str] = &["zed", "zed-preview", "zeditor", "subl", "sublime_text"];
const LINE_EDITORS_GOTO: &[&str] = &["code", "code-insiders", "codium", "cursor", "windsurf"];

impl Launch {
    /// The command opening `path`, at `line` if the editor is one that
    /// takes a line.
    pub fn command(&self, path: &Path, line: Option<u32>) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        let name = command_name(&self.program);
        match (line, name.as_deref()) {
            #[cfg(target_os = "linux")]
            (Some(line), Some("kate" | "kwrite")) => {
                command.arg("--line").arg(line.to_string()).arg(path);
            }
            #[cfg(target_os = "linux")]
            (Some(line), Some("gnome-text-editor")) => {
                command.arg(path).arg(format!("+{line}"));
            }
            (Some(line), Some(name))
                if LINE_EDITORS.contains(&name)
                    || COLON_LINE_TERMINAL_EDITORS.contains(&name)
                    || LINE_EDITORS_GOTO.contains(&name) =>
            {
                if LINE_EDITORS_GOTO.contains(&name) {
                    command.arg("-g");
                }
                let mut target = path.as_os_str().to_owned();
                target.push(format!(":{line}"));
                command.arg(target);
            }
            (Some(line), Some(name)) if PLUS_LINE_EDITORS.contains(&name) => {
                command.arg(format!("+{line}")).arg(path);
            }
            _ => {
                command.arg(path);
            }
        }
        command
    }
}

/// A command opening a file or directory, as its words, the program
/// first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub argv: Vec<OsString>,
    /// It runs in a terminal, where the config's `editor.in` says.
    pub terminal: bool,
}

/// What [`plan`] opens.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub path: &'a Path,
    /// Counted from 1.
    pub line: Option<u32>,
    pub column: Option<u32>,
    /// The worktree's root, or the file's directory outside any.
    pub root: &'a Path,
    /// It is a directory, which `editor.file` doesn't open.
    pub dir: bool,
}

/// The command opening `target` with `config`'s editor, the error saying
/// why there is none.
pub fn plan(
    config: &chasm_config::Editor,
    env: &EditorEnv,
    probe: &impl Probe,
    target: Target,
) -> Result<Planned, String> {
    use chasm_config::Place;
    let terminal = |known: bool| match config.place {
        Place::Auto => known,
        Place::App => false,
        Place::SplitRight | Place::SplitDown | Place::Tab | Place::Popup => true,
    };
    if let Some(file) = config.file.as_ref().filter(|_| !target.dir) {
        let mut argv = file.expand(chasm_config::Fill {
            path: target.path.as_os_str(),
            line: target.line.unwrap_or(1),
            column: target.column.unwrap_or(1),
            root: target.root.as_os_str(),
        });
        let program = argv[0].to_string_lossy().into_owned();
        let found = probe
            .executable(&program)
            .ok_or_else(|| format!("The config's editor.file {program} wasn't found"))?;
        // A terminal runs it from the worktree's root, not Chasm's directory.
        argv[0] = std::path::absolute(&found)
            .unwrap_or(found)
            .into_os_string();
        return Ok(Planned {
            argv,
            terminal: terminal(in_terminal(&program, &file.words[1..])),
        });
    }
    // With a `file` command, `in` is where files open: a worktree opens
    // as its editor's kind takes.
    let terminal = |known: bool| match config.file {
        Some(_) => known,
        None => terminal(known),
    };
    let env = EditorEnv {
        configured: config.command.clone(),
        ..env.clone()
    };
    let (launch, known) = match resolve(&env, probe)? {
        Opener::Terminal(launch) => (launch, true),
        Opener::App(launch) => (launch, false),
    };
    let command = launch.command(target.path, target.line);
    let argv = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(OsStr::to_owned)
        .collect();
    Ok(Planned {
        argv,
        terminal: terminal(known),
    })
}

/// The user's `editor` in this machine's config, which also opens what is on
/// a server.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EditorConfig(pub chasm_config::Editor);

impl gpui::Global for EditorConfig {}

/// Why an editor doesn't open what is on a server.
pub const SERVER_EDITORS: &str = "Needs VS Code, Cursor or Zed";

/// A file or directory on a server.
#[derive(Clone, Copy, Debug)]
pub struct ServerTarget<'a> {
    /// The server as `ssh` is given it: an alias, `user@host` or
    /// `ssh://user@host:port`.
    pub destination: &'a str,
    /// Absolute.
    pub path: &'a str,
    /// Counted from 1.
    pub line: Option<u32>,
    pub dir: bool,
}

/// The command opening `target` in the editor that opens such things here,
/// which connects to the server itself, or why it can't.
pub fn plan_on_server(
    config: &chasm_config::Editor,
    env: &EditorEnv,
    probe: &impl Probe,
    target: ServerTarget,
) -> Result<Vec<OsString>, String> {
    let env = EditorEnv {
        configured: match config.file.as_ref().filter(|_| !target.dir) {
            // Its words name the file as this machine's.
            Some(file) => shlex::try_quote(&file.words[0]).ok().map(Into::into),
            None => config.command.clone(),
        },
        ..env.clone()
    };
    let Opener::App(launch) = resolve(&env, probe)? else {
        return Err(SERVER_EDITORS.to_owned());
    };
    let (user, host, port) = ssh_address(target.destination);
    let path = percent_encoded(target.path, "/");
    let line = target.line.filter(|_| !target.dir);
    let at_line = line.map(|l| format!(":{l}")).unwrap_or_default();
    let mut args = Vec::new();
    match command_name(&launch.program).as_deref() {
        Some("code" | "code-insiders" | "cursor") => {
            if line.is_some() {
                args.push("-g".to_owned());
            }
            args.push(match target.dir {
                true => "--folder-uri".to_owned(),
                false => "--file-uri".to_owned(),
            });
            let authority = remote_ssh_authority(user, host, port);
            args.push(format!(
                "vscode-remote://ssh-remote+{authority}{path}{at_line}"
            ));
        }
        Some("zed" | "zed-preview" | "zeditor") => {
            let user = user.map(|u| format!("{}@", percent_encoded(u, "")));
            let host = match host.contains(':') {
                true => format!("[{host}]"),
                false => host.to_owned(),
            };
            let port = port.map(|p| format!(":{p}")).unwrap_or_default();
            args.push(format!(
                "ssh://{}{host}{port}{path}{at_line}",
                user.unwrap_or_default()
            ));
        }
        #[cfg(target_os = "macos")]
        Some("open") if env.configured.is_none() => {
            return Err("Needs the editor's command-line tool".to_owned());
        }
        _ => return Err(SERVER_EDITORS.to_owned()),
    }
    Ok(std::iter::once(launch.program.into_os_string())
        .chain(launch.args.into_iter().chain(args).map(OsString::from))
        .collect())
}

/// The user, host and port of `destination`, as `ssh` reads it. Only the
/// `ssh://` form has a port, and brackets round an IPv6 address.
fn ssh_address(destination: &str) -> (Option<&str>, &str, Option<u16>) {
    let url = destination.strip_prefix("ssh://");
    let address = url.map_or(destination, |u| u.trim_end_matches('/'));
    let (user, host) = match address.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, address),
    };
    if url.is_none() {
        return (user, host, None);
    }
    let (host, port) = match host.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()),
        _ => (host, None),
    };
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    (user, bare.unwrap_or(host), port)
}

/// A server as Remote-SSH names it: plainly where that reads back the same,
/// else as JSON in hex, since URIs lose capitals and a plain name ends at a
/// `+` or `:`.
fn remote_ssh_authority(user: Option<&str>, host: &str, port: Option<u16>) -> String {
    let plain = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._".contains(&b))
    };
    if port.is_none() && plain(host) && user.is_none_or(plain) {
        return match user {
            Some(user) => format!("{user}%40{host}"),
            None => host.to_owned(),
        };
    }
    let mut named = serde_json::json!({ "hostName": host });
    if let Some(user) = user {
        named["user"] = user.into();
    }
    if let Some(port) = port {
        named["port"] = port.into();
    }
    (named.to_string().bytes())
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `text` for a URI, with the characters of `keep` as they are.
fn percent_encoded(text: &str, keep: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b.is_ascii_alphanumeric() || b"-._~".contains(&b) || keep.as_bytes().contains(&b) {
            true => out.push(b as char),
            false => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The command opening `path` on the server `host` in the user's editor, or
/// why there is none.
pub fn on_server(
    host: &crate::hosts::HostId,
    path: &str,
    line: Option<u32>,
    dir: bool,
    cx: &gpui::App,
) -> Result<Vec<OsString>, String> {
    let config = cx.try_global::<EditorConfig>();
    // Tests never look for the user's editor.
    if cx.is_test() && config.is_none() {
        return Err(SERVER_EDITORS.to_owned());
    }
    let destination = crate::hosts::HostRegistry::try_global(cx)
        .and_then(|r| Some(r.read(cx).entry(host)?.record()?.destination.clone()))
        .ok_or("The server isn't set up any more")?;
    let target = ServerTarget {
        destination: &destination,
        path,
        line,
        dir,
    };
    plan_on_server(
        &config.cloned().unwrap_or_default().0,
        &EditorEnv::from_process(None),
        &System::new(),
        target,
    )
}

/// Why files, or directories (`dir`), of `host` don't open in the editor,
/// where it is a server and they don't.
pub fn blocked_on(host: &crate::hosts::HostId, dir: bool, cx: &gpui::App) -> Option<String> {
    match host.is_local() {
        true => None,
        false => on_server(host, "/", None, dir, cx).err(),
    }
}

/// The prefix of the environment variables holding a terminal command's
/// words.
const WORD_VAR: &str = "CHASM_EDIT_";

/// A terminal running `argv`, as the line its shell runs and what that
/// line reads from the environment. The line names only the variables
/// holding the words, quoted for `/bin/sh`, so whatever the user's shell
/// is, no word is parsed as shell syntax. Words must be UTF-8.
pub fn terminal_command(argv: &[OsString]) -> Result<(String, Vec<(String, String)>), String> {
    let mut env = Vec::new();
    let mut words = Vec::new();
    for (i, word) in argv.iter().enumerate() {
        let Some(text) = word.to_str() else {
            return Err(format!(
                "{} isn't UTF-8 text, which a terminal can't be given",
                word.to_string_lossy()
            ));
        };
        env.push((format!("{WORD_VAR}{i}"), text.to_owned()));
        words.push(format!("\"${WORD_VAR}{i}\""));
    }
    if words.is_empty() {
        return Err("The editor's command is empty".to_owned());
    }
    // The editor doesn't inherit the variables.
    let names: Vec<_> = env.iter().map(|(name, _)| name.as_str()).collect();
    let line = format!(
        "/bin/sh -c 'set -- {}; unset {}; exec \"$@\"'",
        words.join(" "),
        names.join(" ")
    );
    Ok((line, env))
}

/// `argv` as one line for messages.
pub fn shown(argv: &[OsString]) -> String {
    let words: Vec<_> = argv.iter().map(|w| w.to_string_lossy()).collect();
    shlex::try_join(words.iter().map(|w| w.as_ref())).unwrap_or_else(|_| words.join(" "))
}

/// Picks the editor; the error says why none was.
pub fn resolve(env: &EditorEnv, probe: &impl Probe) -> Result<Opener, String> {
    if let Some(explicit) = &env.configured {
        let words = shlex::split(explicit)
            .ok_or_else(|| format!("The config's editor can't be read: {explicit}"))?;
        let (program, args) = words
            .split_first()
            .ok_or_else(|| "The config's editor is empty".to_owned())?;
        let found = probe
            .executable(program)
            .ok_or_else(|| format!("The config's editor {program} wasn't found"))?;
        let launch = Launch {
            program: found,
            args: args.to_vec(),
        };
        return Ok(match in_terminal(program, args) {
            true => Opener::Terminal(launch),
            false => Opener::App(launch),
        });
    }
    for var in [&env.visual, &env.editor].into_iter().flatten() {
        if let Some(opener) = known_editor(var, probe) {
            return Ok(opener);
        }
    }
    #[cfg(any(target_os = "linux", windows))]
    if let Some(program) = DEFAULTS
        .iter()
        .find_map(|command| probe.executable(command))
    {
        return Ok(Opener::App(Launch {
            program,
            args: Vec::new(),
        }));
    }
    #[cfg(target_os = "macos")]
    for (command, app) in DEFAULTS {
        let Some(bundle) = probe.app(app) else {
            continue;
        };
        return Ok(Opener::App(match probe.executable(command) {
            Some(program) => Launch {
                program,
                args: Vec::new(),
            },
            None => Launch {
                program: "/usr/bin/open".into(),
                args: vec!["-a".into(), bundle.to_string_lossy().into_owned()],
            },
        }));
    }
    Err("No editor found: set editor in Chasm's config.yaml, or install Zed or VS Code".to_owned())
}

/// The editor command's base name for matching against known editor lists.
/// On Windows, strips a runnable extension (`.exe`, `.cmd`, `.bat`, `.com`)
/// and lowercases so `code.cmd` and `Code.EXE` match `"code"`.
fn command_name(path: &Path) -> Option<std::borrow::Cow<'_, str>> {
    let name = path.file_name()?.to_str()?;
    #[cfg(windows)]
    {
        Some(std::borrow::Cow::Owned(strip_windows_exec_ext(name)))
    }
    #[cfg(not(windows))]
    {
        Some(std::borrow::Cow::Borrowed(name))
    }
}

#[cfg(any(windows, test))]
fn strip_windows_exec_ext(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = lower.strip_suffix(ext) {
            return stem.to_owned();
        }
    }
    lower
}

/// Whether `program` with `args` edits in its terminal: a terminal editor,
/// unless it is `emacsclient` asked for a frame of its own. Other editors'
/// `-c`, as Vim's startup command, keeps them in the terminal.
fn in_terminal(program: &str, args: &[String]) -> bool {
    let Some(name) = command_name(Path::new(program)) else {
        return false;
    };
    let name = name.as_ref();
    let new_frame = || (args.iter()).any(|a| matches!(a.as_str(), "-c" | "--create-frame"));
    TERMINAL_EDITORS.contains(&name) && !(name == "emacsclient" && new_frame())
}

/// `command` from `VISUAL` or `EDITOR`, if it is an editor Chasm knows that
/// is installed; a GUI one without the flags that make it wait.
fn known_editor(command: &str, probe: &impl Probe) -> Option<Opener> {
    let words = shlex::split(command)?;
    let (program, args) = words.split_first()?;
    let name = command_name(Path::new(program))?;
    let name = name.as_ref();
    if in_terminal(program, args) {
        return Some(Opener::Terminal(Launch {
            program: probe.executable(program)?,
            args: args.to_vec(),
        }));
    }
    #[cfg(target_os = "linux")]
    let known = GUI_EDITORS.contains(&name) || DEFAULTS.contains(&name) || name == "emacsclient";
    #[cfg(not(target_os = "linux"))]
    let known = GUI_EDITORS.contains(&name);
    if !known {
        return None;
    }
    let program = probe.executable(program)?;
    let args = args
        .iter()
        .filter(|a| {
            #[cfg(target_os = "linux")]
            match name {
                "kate" | "kwrite" => return !matches!(a.as_str(), "-b" | "--block"),
                // -f names the server file.
                "emacsclient" => return true,
                _ => {}
            }
            !matches!(a.as_str(), "-w" | "--wait" | "-f" | "--nofork")
        })
        .cloned()
        .collect();
    Some(Opener::App(Launch { program, args }))
}

/// The file system and the app's environment.
struct System {
    path: Vec<PathBuf>,
    home: Option<PathBuf>,
    #[cfg(windows)]
    pathext: Option<String>,
}

impl System {
    fn new() -> Self {
        let home = home_dir();
        let mut path: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        path.extend(
            EXTRA_DIRS
                .iter()
                .filter_map(|d| expand_tilde(d, home.as_deref())),
        );
        // A relative entry would depend on the app's working directory.
        path.retain(|d| d.is_absolute());
        Self {
            path,
            home,
            #[cfg(windows)]
            pathext: std::env::var("PATHEXT").ok(),
        }
    }

    #[cfg(windows)]
    fn find_candidate(&self, path: PathBuf) -> Option<PathBuf> {
        windows_executable_candidates(path, self.pathext.as_deref())
            .into_iter()
            .find(|p| is_executable(p))
    }

    #[cfg(not(windows))]
    fn find_candidate(&self, path: PathBuf) -> Option<PathBuf> {
        is_executable(&path).then_some(path)
    }
}

/// Candidate paths for an executable lookup on Windows: `path` itself, then
/// `path` with each runnable `PATHEXT` extension appended when `path` does not
/// already carry one.
#[cfg(any(windows, test))]
fn windows_executable_candidates(path: PathBuf, pathext: Option<&str>) -> Vec<PathBuf> {
    let has_exec_ext = path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
        ["com", "exe", "bat", "cmd"]
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    });
    if has_exec_ext {
        return vec![path];
    }
    let parsed: Vec<&str> = pathext
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(str::trim)
        .filter(|ext| {
            matches!(
                ext.to_ascii_uppercase().as_str(),
                ".COM" | ".EXE" | ".BAT" | ".CMD"
            )
        })
        .collect();
    let exts = match parsed.is_empty() {
        true => &[".COM", ".EXE", ".BAT", ".CMD"][..],
        false => &parsed[..],
    };
    let mut out = Vec::with_capacity(1 + exts.len());
    out.push(path);
    let base = out[0].as_os_str().to_owned();
    for ext in exts {
        let mut candidate = base.clone();
        candidate.push(ext);
        out.push(PathBuf::from(candidate));
    }
    out
}

/// Whether the file at `path` may be handed to the system's default app: a
/// regular file that isn't executable, which the system could run.
pub fn plain_file(path: &Path, meta: &std::fs::Metadata) -> bool {
    meta.is_file() && !executable(path, meta)
}

/// Whether the file at `path` may be read in the viewer or edited, neither
/// of which runs it: any regular file, a script included. On Windows,
/// programs and shortcuts, never text, are left out.
pub fn viewable_file(path: &Path, meta: &std::fs::Metadata) -> bool {
    let program = cfg!(windows)
        && path.extension().is_some_and(|ext| {
            ["exe", "com", "lnk"]
                .iter()
                .any(|e| ext.eq_ignore_ascii_case(e))
        });
    meta.is_file() && !program
}

/// Whether `argv`, opening the file at `path`, could run it: its program
/// picks an app by the file's type, as `xdg-open` does and `open` without
/// an app named, and the file is an executable or a desktop entry.
pub fn may_run(argv: &[OsString], path: &Path) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let by_type = match Path::new(program).file_stem().and_then(OsStr::to_str) {
        Some("open") => {
            !(args.iter()).any(|a| ["-t", "-e", "-a", "-b"].iter().any(|flag| a == flag))
        }
        Some(name) => [
            "xdg-open",
            "gio",
            "kde-open",
            "kde-open5",
            "exo-open",
            "explorer",
            "cmd",
        ]
        .iter()
        .any(|opener| name.eq_ignore_ascii_case(opener)),
        None => false,
    };
    let desktop_entry =
        || (path.extension()).is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"));
    by_type && (desktop_entry() || path.metadata().is_ok_and(|meta| !plain_file(path, &meta)))
}

#[cfg(windows)]
fn executable(path: &Path, _: &std::fs::Metadata) -> bool {
    path.extension().is_some_and(|ext| {
        ["exe", "com", "bat", "cmd", "ps1", "lnk"]
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    })
}
#[cfg(unix)]
fn executable(_: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}
fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && executable(path, &m))
}

impl Probe for System {
    fn executable(&self, name: &str) -> Option<PathBuf> {
        if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
            let path = expand_tilde(name, self.home.as_deref())?;
            return self.find_candidate(path);
        }
        self.path
            .iter()
            .find_map(|dir| self.find_candidate(dir.join(name)))
    }

    #[cfg(target_os = "macos")]
    fn app(&self, name: &str) -> Option<PathBuf> {
        APP_DIRS
            .iter()
            .filter_map(|dir| expand_tilde(dir, self.home.as_deref()))
            .map(|dir| dir.join(format!("{name}.app")))
            .find(|p| p.is_dir())
    }
}

/// How long a launch has to fail; an editor still running by then has
/// opened, and keeps running while its window is open.
const LAUNCH_WAIT: Duration = Duration::from_secs(5);

/// The command [`plan`] opens `target` with, from the config's `editor`
/// and the app's environment.
pub fn choose(config: &chasm_config::Editor, target: Target) -> Result<Planned, String> {
    plan(
        config,
        &EditorEnv::from_process(None),
        &System::new(),
        target,
    )
}

/// Runs `argv` as a process of its own. Blocks for up to [`LAUNCH_WAIT`],
/// so run it off the main thread; the error names the command that
/// failed.
pub fn launch(argv: &[OsString]) -> Result<(), String> {
    let name = shown(argv);
    let (program, args) = argv.split_first().ok_or("The editor's command is empty")?;
    // Its output has no reader: an editor's window can outlive the app.
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child =
        chasm_core::spawn::spawn(&mut command).map_err(|e| format!("{name} didn't start: {e}"))?;
    let deadline = Instant::now() + LAUNCH_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{name} failed ({status})")),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                // Reaped when it exits.
                std::thread::spawn(move || child.wait());
                return Ok(());
            }
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Commands by name and installed apps.
    #[derive(Default)]
    struct Fake {
        commands: HashMap<&'static str, &'static str>,
        #[cfg(target_os = "macos")]
        apps: Vec<&'static str>,
    }

    impl Probe for Fake {
        fn executable(&self, name: &str) -> Option<PathBuf> {
            if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
                return self
                    .commands
                    .values()
                    .any(|p| *p == name)
                    .then(|| name.into());
            }
            self.commands.get(name).map(PathBuf::from)
        }

        #[cfg(target_os = "macos")]
        fn app(&self, name: &str) -> Option<PathBuf> {
            self.apps
                .contains(&name)
                .then(|| format!("/Applications/{name}.app").into())
        }
    }

    fn fake(commands: &[(&'static str, &'static str)]) -> Fake {
        Fake {
            commands: commands.iter().copied().collect(),
            #[cfg(target_os = "macos")]
            apps: Vec::new(),
        }
    }

    fn env(configured: Option<&str>, visual: Option<&str>, editor: Option<&str>) -> EditorEnv {
        EditorEnv {
            configured: configured.map(Into::into),
            visual: visual.map(Into::into),
            editor: editor.map(Into::into),
        }
    }

    fn launch(program: &str, args: &[&str]) -> Launch {
        Launch {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    fn app(program: &str, args: &[&str]) -> Result<Opener, String> {
        Ok(Opener::App(launch(program, args)))
    }

    fn terminal(program: &str, args: &[&str]) -> Result<Opener, String> {
        Ok(Opener::Terminal(launch(program, args)))
    }

    #[test]
    fn a_servers_path_opens_in_the_editors_that_connect_over_ssh() {
        let probe = fake(&[
            ("code", "/bin/code"),
            ("cursor", "/bin/cursor"),
            ("zed", "/bin/zed"),
            ("subl", "/bin/subl"),
            ("vim", "/bin/vim"),
        ]);
        let planned = |editor: &str, destination, path, line, dir| {
            let config = chasm_config::Editor {
                command: Some(editor.to_owned()),
                ..Default::default()
            };
            let target = ServerTarget {
                destination,
                path,
                line,
                dir,
            };
            plan_on_server(&config, &EditorEnv::default(), &probe, target).map(|a| shown(&a))
        };
        let ok = |s: &str| Ok(s.to_owned());
        assert_eq!(
            planned("code -n", "dev@build", "/w/my app", None, true),
            ok("/bin/code -n --folder-uri 'vscode-remote://ssh-remote+dev%40build/w/my%20app'")
        );
        assert_eq!(
            planned("cursor", "build-box", "/w/a#b.rs", Some(7), false),
            ok("/bin/cursor -g --file-uri 'vscode-remote://ssh-remote+build-box/w/a%23b.rs:7'")
        );
        // A port or a capital goes as JSON in hex.
        for destination in ["ssh://dev@build:2222", "Build"] {
            let line = planned("code", destination, "/w", None, true).unwrap();
            let hex = (line.split_once("ssh-remote+").unwrap().1)
                .strip_suffix("/w")
                .unwrap();
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            let named: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                named,
                match destination {
                    "Build" => serde_json::json!({ "hostName": "Build" }),
                    _ => serde_json::json!({ "hostName": "build", "user": "dev", "port": 2222 }),
                }
            );
        }
        assert_eq!(
            planned("zed", "ssh://dev@build:2222", "/w/a b.rs", Some(7), false),
            ok("/bin/zed 'ssh://dev@build:2222/w/a%20b.rs:7'")
        );
        assert_eq!(
            planned("zed", "dev@::1", "/w", None, true),
            ok("/bin/zed 'ssh://dev@[::1]/w'")
        );
        // Another editor isn't replaced by one of them.
        for editor in ["subl", "vim"] {
            assert_eq!(
                planned(editor, "build", "/w", None, true),
                Err(SERVER_EDITORS.to_owned())
            );
        }
    }

    #[test]
    fn visual_then_editor_names_the_editor_gui_or_terminal() {
        let probe = Fake {
            #[cfg(target_os = "macos")]
            apps: vec!["Zed"],
            ..fake(&[
                ("nvim", "/opt/homebrew/bin/nvim"),
                ("code", "/opt/bin/code"),
                ("zed", "/bin/zed"),
            ])
        };
        // A terminal editor opens in a terminal.
        let e = env(None, Some("nvim"), Some("code"));
        assert_eq!(resolve(&e, &probe), terminal("/opt/homebrew/bin/nvim", &[]));
        let e = env(None, None, Some("nvim"));
        assert_eq!(resolve(&e, &probe), terminal("/opt/homebrew/bin/nvim", &[]));
        // A command Chasm doesn't know gives way to the next, and a GUI
        // editor loses its wait flag.
        let e = env(None, Some("my-wrapper"), Some("code --wait -n"));
        assert_eq!(resolve(&e, &probe), app("/opt/bin/code", &["-n"]));
        // An editor that isn't installed is passed over, for the defaults.
        let e = env(None, Some("subl -w"), Some("hx"));
        assert_eq!(resolve(&e, &probe), app("/bin/zed", &[]));
    }

    fn editor(yaml_free: &[(&str, &str)]) -> chasm_config::Editor {
        let mut editor = chasm_config::Editor::default();
        for (key, value) in yaml_free {
            match *key {
                "command" => editor.command = Some(value.to_string()),
                "file" => editor.file = Some(chasm_config::Template::parse(value).unwrap()),
                "in" => {
                    editor.place = chasm_config::Place::NAMES
                        .iter()
                        .find(|(n, _)| n == value)
                        .unwrap()
                        .1
                }
                _ => unreachable!(),
            }
        }
        editor
    }

    fn file(path: &str, line: Option<u32>) -> Target<'_> {
        Target {
            path: Path::new(path),
            line,
            column: None,
            root: Path::new("/w"),
            dir: false,
        }
    }

    fn words(planned: &Planned) -> Vec<&str> {
        planned.argv.iter().map(|w| w.to_str().unwrap()).collect()
    }

    #[test]
    fn a_file_template_opens_the_file_at_its_line_where_in_says() {
        let nvim = if cfg!(windows) {
            r"C:\opt\bin\nvim"
        } else {
            "/opt/bin/nvim"
        };
        let code = if cfg!(windows) {
            r"C:\bin\code"
        } else {
            "/bin/code"
        };
        let probe = fake(&[("nvim", nvim), ("code", code)]);
        let e = EditorEnv::default();
        let config = editor(&[("file", "nvim +{line} {path}"), ("in", "split-right")]);
        let planned = plan(&config, &e, &probe, file("/w/a b.rs", Some(11))).unwrap();
        assert_eq!(words(&planned), [nvim, "+11", "/w/a b.rs"]);
        assert!(planned.terminal);
        // Without a line, the first.
        let planned = plan(&config, &e, &probe, file("/w/a.rs", None)).unwrap();
        assert_eq!(words(&planned), [nvim, "+1", "/w/a.rs"]);
        // A GUI editor runs as an app by default, a terminal one in a tab.
        let config = editor(&[("file", "code -g {path}:{line}:{column}")]);
        let planned = plan(&config, &e, &probe, file("/w/a.rs", Some(2))).unwrap();
        assert_eq!(words(&planned), [code, "-g", "/w/a.rs:2:1"]);
        assert!(!planned.terminal);
        let config = editor(&[("file", "nvim {path}")]);
        assert!(
            plan(&config, &e, &probe, file("/w/a", None))
                .unwrap()
                .terminal
        );
        // A missing program says so.
        let config = editor(&[("file", "hx {path}")]);
        let error = plan(&config, &e, &probe, file("/w/a", None)).unwrap_err();
        assert!(error.contains("hx wasn't found"), "{error}");
    }

    /// An opener that goes by a file's type could run a script or a
    /// desktop entry; an editor only edits them.
    #[cfg(unix)]
    #[test]
    fn only_openers_by_type_may_run_a_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let made = |name: &str, mode| {
            let path = dir.path().join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let script = made("run.sh", 0o755);
        let entry = made("tool.desktop", 0o644);
        let notes = made("notes.txt", 0o644);
        let argv = |line: &str, path: &Path| -> Vec<OsString> {
            (line.split(' ').map(OsString::from))
                .chain([path.as_os_str().to_owned()])
                .collect()
        };
        for opener in [
            "xdg-open",
            "/usr/bin/xdg-open",
            "gio open",
            "open",
            "open -n",
        ] {
            assert!(may_run(&argv(opener, &script), &script), "{opener}");
            assert!(may_run(&argv(opener, &entry), &entry), "{opener}");
            assert!(!may_run(&argv(opener, &notes), &notes), "{opener}");
        }
        for editor in [
            "open -t",
            "/usr/bin/open -a Zed.app",
            "zed",
            "/bin/vim",
            "code -g",
        ] {
            assert!(!may_run(&argv(editor, &script), &script), "{editor}");
            assert!(!may_run(&argv(editor, &entry), &entry), "{editor}");
        }
    }

    /// Hostile file names, as a terminal's shell runs them: each reaches
    /// the program as one argument, unchanged, and nothing else runs.
    #[cfg(unix)]
    #[test]
    fn a_terminal_gets_hostile_names_as_single_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        std::fs::write(
            &record,
            "#!/bin/sh\n{ for a in \"$@\"; do printf '%s\\0' \"$a\"; done; printf 'env=%s' \"$CHASM_EDIT_0\"; } > \"$OUT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pwned = dir.path().join("pwned");
        let names = [
            "a b.txt".to_owned(),
            "it's \"quoted\".txt".to_owned(),
            "x; touch PWNED".replace("PWNED", pwned.to_str().unwrap()),
            "$(touch PWNED)`touch PWNED`".replace("PWNED", pwned.to_str().unwrap()),
            "-rf".to_owned(),
            "back\\slash\\'".to_owned(),
            "new\nline $HOME".to_owned(),
        ];
        let shells: Vec<_> = ["/bin/sh", "/bin/zsh", "/bin/bash", "/opt/homebrew/bin/fish"]
            .into_iter()
            .filter(|s| Path::new(s).exists())
            .collect();
        let config = editor(&[("file", "record +{line} -- {path}")]);
        let recorder: &'static str = record.to_str().unwrap().to_owned().leak();
        let probe = fake(&[("record", recorder)]);
        for name in &names {
            let path = dir.path().join(name);
            let planned = plan(
                &config,
                &EditorEnv::default(),
                &probe,
                file(path.to_str().unwrap(), Some(11)),
            )
            .unwrap();
            let (line, env) = terminal_command(&planned.argv).unwrap();
            assert!(!line.contains(name.as_str()), "{line}");
            for shell in &shells {
                let out = dir.path().join("out");
                let status = Command::new(shell)
                    .arg("-c")
                    .arg(&line)
                    .envs(env.iter().cloned())
                    .env("OUT", &out)
                    .status()
                    .unwrap();
                assert!(status.success(), "{shell}: {name}");
                let got = std::fs::read(&out).unwrap();
                let got: Vec<_> = got
                    .split(|b| *b == 0)
                    .filter(|w| !w.is_empty())
                    .map(|w| String::from_utf8(w.to_vec()).unwrap())
                    .collect();
                // The editor doesn't see the words' variables.
                let words = ["+11", "--", path.to_str().unwrap(), "env="];
                assert_eq!(got, words, "{shell}: {name}");
                assert!(!pwned.exists(), "{shell} ran {name}");
            }
        }
        // A name a terminal can't be given isn't.
        use std::os::unix::ffi::OsStrExt;
        let bad = [OsString::from("e"), OsStr::from_bytes(b"/t/\xff").into()];
        assert!(terminal_command(&bad).is_err());
    }

    #[test]
    fn a_line_goes_to_the_editors_that_take_one() {
        let args = |program: &str, line| {
            let command = Launch {
                program: program.into(),
                args: Vec::new(),
            }
            .command(Path::new("/c/config.yaml"), line);
            command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(args("/bin/zed", Some(7)), ["/c/config.yaml:7"]);
        assert_eq!(args("/bin/code", Some(7)), ["-g", "/c/config.yaml:7"]);
        // An editor that takes no line gets the file alone.
        assert_eq!(args("/bin/mate", Some(7)), ["/c/config.yaml"]);
        assert_eq!(args("/bin/zed", None), ["/c/config.yaml"]);
    }

    #[test]
    fn windows_executable_candidates_follow_pathext_and_preserve_extensions() {
        let candidates = |path: &str, pathext| {
            windows_executable_candidates(PathBuf::from(path), pathext)
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            candidates("/bin/code", Some(".COM;.EXE;.BAT;.CMD;.VBS;.JS")),
            [
                "/bin/code",
                "/bin/code.COM",
                "/bin/code.EXE",
                "/bin/code.BAT",
                "/bin/code.CMD",
            ]
        );
        // An explicit runnable extension isn't doubled.
        assert_eq!(
            candidates("/bin/code.cmd", Some(".COM;.EXE;.BAT;.CMD")),
            ["/bin/code.cmd"]
        );
        // A non-executable dot in the name is preserved when appending extensions.
        assert_eq!(
            candidates("/bin/my.editor", Some(".EXE;.CMD")),
            ["/bin/my.editor", "/bin/my.editor.EXE", "/bin/my.editor.CMD"]
        );
        // Empty or non-runnable PATHEXT falls back to the standard runnable extensions.
        assert_eq!(
            candidates("/bin/code", Some(".PY;.VBS")),
            [
                "/bin/code",
                "/bin/code.COM",
                "/bin/code.EXE",
                "/bin/code.BAT",
                "/bin/code.CMD",
            ]
        );
    }

    #[test]
    fn windows_command_names_strip_runnable_extensions() {
        assert_eq!(strip_windows_exec_ext("code.cmd"), "code");
        assert_eq!(strip_windows_exec_ext("CODE.CMD"), "code");
        assert_eq!(strip_windows_exec_ext("Zed.exe"), "zed");
        assert_eq!(strip_windows_exec_ext("nvim.bat"), "nvim");
        assert_eq!(strip_windows_exec_ext("code"), "code");
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_probe_detects_code_cmd_by_default() {
        let dir = tempfile::tempdir().unwrap();
        // VS Code's bin directory ships an extensionless POSIX script beside code.cmd.
        std::fs::write(dir.path().join("code"), "#!/bin/sh\n").unwrap();
        let code_cmd = dir.path().join("code.cmd");
        std::fs::write(&code_cmd, "@echo off\r\n").unwrap();
        let probe = System {
            path: vec![dir.path().to_path_buf()],
            home: None,
            pathext: Some(".COM;.EXE;.BAT;.CMD;.VBS".to_owned()),
        };
        let Opener::App(resolved) = resolve(&EditorEnv::default(), &probe).unwrap() else {
            panic!("expected GUI opener");
        };
        assert!(
            resolved
                .program
                .to_string_lossy()
                .eq_ignore_ascii_case(&code_cmd.to_string_lossy()),
            "unexpected program: {:?}",
            resolved.program
        );
        let line_args: Vec<_> = resolved
            .command(Path::new(r"C:\w\file.rs"), Some(7))
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(line_args, ["-g", r"C:\w\file.rs:7"]);
        let remote = plan_on_server(
            &chasm_config::Editor::default(),
            &EditorEnv::default(),
            &probe,
            ServerTarget {
                destination: "dev@build",
                path: "/w/app",
                line: None,
                dir: true,
            },
        )
        .unwrap();
        assert_eq!(
            remote[1..],
            [
                OsString::from("--folder-uri"),
                OsString::from("vscode-remote://ssh-remote+dev%40build/w/app"),
            ]
        );
    }
}
