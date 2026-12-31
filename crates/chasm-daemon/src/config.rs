//! chasm's config file (`chasm_config`) as chasmd holds it: read at startup,
//! read again whenever it changes, and published on the `Workspace` topic
//! for the app.
//!
//! A change applies to what starts afterwards: terminals and hooks already
//! running keep what they started with, and pruning takes a new interval
//! after its current wait. A file that can't be read as a whole leaves the
//! last config read in force (the defaults, if it never could be), and its
//! problems are published either way.
//!
//! chasmd writes one setting into the file when the app asks ([`set`]),
//! keeping the rest of the file as it is, and reads it again at once.
//!
//! The watcher looks at the file's metadata every [`POLL`], so a save by
//! rename, a symlink pointed elsewhere and a file created later are all
//! seen, and reads it once it has stopped changing for [`SETTLE`]. It
//! looks the same way at the other files the last reading named
//! (`Parsed::watch`): Ghostty's config and theme with
//! `terminal.theme: ghostty`, and the user's theme files.

use chasm_core::os::MetadataExt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, SystemTime};

use chasm_config::{Config, Diagnostic, Parsed, Setting};
use chasm_model::ActionId;
use chasm_model::config::{BarEntry, BarMove};
use chasm_protocol::{Action, AppConfig, Rejection};

use crate::Shared;
use crate::publish::global::GlobalMsg;

/// How often the file's metadata is looked at.
pub(crate) const POLL: Duration = Duration::from_millis(250);
/// How long the metadata must stay the same before the file is read, so a
/// save in several writes is read once.
pub(crate) const SETTLE: Duration = Duration::from_millis(50);
/// How many times in a row the config is read again because the reading
/// before it named other files. More changes wait for the next look.
const REREADS: usize = 3;

/// The config in force and the file's problems as last read.
pub struct Settings {
    /// `None` without a home directory: there is no file, only defaults.
    path: Option<PathBuf>,
    home: PathBuf,
    channel: String,
    current: Mutex<Current>,
    /// The GitHub Enterprise hosts the profiles' `gh` configurations and
    /// the agents' pull requests name.
    hosts: chasm_catalog::github::Hosts,
    /// Held while the file is read into `current` or written, so a read
    /// begun before a write can't replace what the write read back.
    io: Mutex<()>,
    /// The file as chasmd last wrote and read it, which the watcher has
    /// no need to read again.
    written: Mutex<Option<Stamp>>,
    /// The other files the last reading depends on.
    watch: Mutex<Vec<PathBuf>>,
}

/// What a reading of the file changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    Nothing,
    /// Only where the file says what it said, as when a comment added
    /// above moves a setting's line.
    Places,
    /// The config in force or the file's problems.
    Config,
}

#[derive(Clone, PartialEq)]
struct Current {
    config: Arc<Config>,
    diagnostics: Vec<Diagnostic>,
    /// The settings of `config` and where its reading found each.
    settings: Vec<Setting>,
    read_only: bool,
}

impl Current {
    fn defaults() -> Self {
        let parsed = Parsed::defaults();
        let config = parsed.config.clone().unwrap_or_default();
        Self {
            settings: chasm_config::settings(&config, &parsed),
            config: Arc::new(config),
            diagnostics: Vec::new(),
            read_only: false,
        }
    }
}

/// No file: the defaults.
impl Default for Settings {
    fn default() -> Self {
        Self {
            path: None,
            home: PathBuf::new(),
            channel: String::new(),
            current: Mutex::new(Current::defaults()),
            hosts: Default::default(),
            io: Mutex::new(()),
            written: Mutex::new(None),
            watch: Mutex::new(Vec::new()),
        }
    }
}

impl Settings {
    /// Reads the file `chasm_config::path_from_process` names, for
    /// `channel`.
    pub fn load(channel: &str) -> Self {
        let home = chasm_core::os::home_dir();
        let settings = Self {
            path: chasm_config::path_from_process(),
            home: home.unwrap_or_default(),
            channel: channel.to_owned(),
            current: Mutex::new(Current::defaults()),
            hosts: Default::default(),
            io: Mutex::new(()),
            written: Mutex::new(None),
            watch: Mutex::new(Vec::new()),
        };
        settings.reload();
        settings
    }

    /// Reads the file at `path`.
    #[cfg(all(test, unix))]
    pub(crate) fn at(path: PathBuf, channel: &str) -> Self {
        let settings = Self {
            path: Some(path),
            channel: channel.to_owned(),
            ..Self::default()
        };
        settings.reload();
        settings
    }

    /// The GitHub hosts this daemon has learned.
    pub fn hosts(&self) -> &chasm_catalog::github::Hosts {
        &self.hosts
    }

    /// The folder of the user's status bar items ([`crate::status_bar`]),
    /// beside the config file.
    pub(crate) fn status_bar_dir(&self) -> Option<PathBuf> {
        let dir = self.path.as_deref()?.parent()?.join("statusbar");
        std::path::absolute(dir).ok()
    }

    /// The config file's path, once there is a file to edit: a missing one
    /// is made empty.
    pub(crate) fn ensure_file(&self) -> Result<String, String> {
        let path = self
            .path
            .as_deref()
            .ok_or("there is no config file without a HOME")?;
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        if fs::metadata(&path).is_ok() {
            return Ok(path.display().to_string());
        }
        let made = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| {
                let mut file = chasm_core::os::private_file();
                file.append(true).create(true).open(&path)
            });
        made.map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        Ok(path.display().to_string())
    }

    /// The channel the config is read for.
    pub(crate) fn channel(&self) -> &str {
        &self.channel
    }

    /// The config in force.
    pub fn config(&self) -> Arc<Config> {
        self.current.lock().unwrap().config.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_config(&self, config: Config) {
        self.current.lock().unwrap().config = Arc::new(config);
    }

    /// What the app is published.
    pub fn app(&self) -> AppConfig {
        let current = self.current.lock().unwrap();
        AppConfig {
            path: self
                .path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            editor: current.config.editor.clone(),
            custom_themes: current.config.ui.custom_themes.clone(),
            theme: current.config.ui.theme,
            light_theme: current.config.ui.light_theme,
            dark_theme: current.config.ui.dark_theme,
            text_size: current.config.ui.text_size,
            cursor_blink: current.config.terminal.cursor_blink,
            option_as_meta: current.config.terminal.option_as_meta,
            copy_on_select: current.config.terminal.copy_on_select,
            padding_color: current.config.terminal.padding_color,
            status_bar: current.config.status_bar.layout(),
            usage_meters: current.config.status_bar.usage_style,
            project_icons: current.config.ui.project_icons,
            project_icon_size: current.config.ui.project_icon_size,
            spinner: current.config.ui.spinner,
            spinner_color: current.config.ui.spinner_color,
            inactive_pane_opacity: current.config.ui.inactive_pane_opacity,
            ghostty: current.config.terminal.ghostty.clone(),
            terminal_font: current.config.terminal.font.clone(),
            interaction: Box::new(chasm_protocol::Interaction {
                keys: current.config.keys.clone(),
                scripts: current.config.scripts.clone(),
                popups: current.config.popups.clone(),
                popup_sizes: current.config.popup_sizes.clone(),
                popup_shell_size: current.config.terminal.popup_size.clone(),
                popup_shell_scope: current.config.terminal.popup_scope,
            }),
            idle_stop_secs: current.config.agents.idle_stop.map(|d| d.as_secs()),
            outside_processes: current.config.sidebar.outside_processes,
            sidebar_sort: current.config.sidebar.sort,
            hide_project_chevrons: current.config.sidebar.hide_project_chevrons,
            compact_worktrees: current.config.sidebar.compact_worktrees,
            keep_running: current.config.ui.keep_running,
            detailed_steps: current.config.ui.detailed_steps,
            github_issue_actions: current.config.github.issue_actions.clone(),
            github_pr_actions: current.config.github.pr_actions.clone(),
            commit_prompt: current.config.changes.commit_prompt.clone(),
            review_prompt: current.config.changes.review_prompt.clone(),
            banners: current.config.banners,
            notification_sounds: current.config.notification_sounds.clone(),
            default_modes: current.config.agents.default_mode.clone(),
            hide_older_codex_models: current.config.agents.hide_older_codex_models,
            hide_older_claude_models: current.config.agents.hide_older_claude_models,
            agent_order: current.config.agents.order.clone(),
            diagnostics: current.diagnostics.clone(),
            settings: current.settings.clone(),
            read_only: current.read_only,
        }
    }

    /// Writes `value` into the file as the setting `key`, or takes the
    /// key out of it with `None`, and reads the file again.
    fn set(&self, key: &str, value: Option<&str>) -> Result<Change, String> {
        let themes = self.config().ui.custom_themes.clone();
        self.edit(|text, channel, home| {
            chasm_config::with_setting(text, channel, home, &themes, key, value)
        })
    }

    /// Adds `root` to `project_roots` in the file, or with `add` false
    /// takes it out, and reads the file again.
    fn project_root(&self, root: &Path, add: bool) -> Result<Change, String> {
        self.edit(|text, channel, home| {
            chasm_config::with_project_root(text, channel, home, root, add)
        })
    }

    /// Moves `entry` in the file's status bar, and reads the file again.
    fn status_bar(&self, entry: &BarEntry, to: &BarMove) -> Result<Change, String> {
        self.edit(|text, channel, home| {
            chasm_config::with_status_bar(text, channel, home, entry, to)
        })
    }

    /// Writes the file as `edit` makes its text, and reads it again.
    fn edit(
        &self,
        edit: impl Fn(&str, &str, &Path) -> Result<String, String>,
    ) -> Result<Change, String> {
        let _io = self.io.lock().unwrap_or_else(|e| e.into_inner());
        self.write(&edit)?;
        Ok(self.read())
    }

    /// Writes the edited file where a symlink at the path points, replacing
    /// it whole so a reader never sees half of it. A save by hand made
    /// while it works is edited in turn rather than replaced.
    fn write(
        &self,
        edit: &dyn Fn(&str, &str, &Path) -> Result<String, String>,
    ) -> Result<(), String> {
        for _ in 0..3 {
            if self.write_once(edit)? {
                return Ok(());
            }
        }
        Err("the config file keeps changing".to_owned())
    }

    /// [`Self::write`], false if the file changed after it was read.
    fn write_once(
        &self,
        edit: &dyn Fn(&str, &str, &Path) -> Result<String, String>,
    ) -> Result<bool, String> {
        use std::io::Write;
        #[cfg(unix)]
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let path = self
            .path
            .as_deref()
            .ok_or("there is no config file without a HOME")?;
        let target = resolve_links(path)?;
        if is_read_only(&target) {
            return Err(format!("{} is read-only", target.display()));
        }
        let read = Stamp::of(&target);
        let text = match fs::read_to_string(&target) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", target.display())),
        };
        let edited = edit(&text, &self.channel, &self.home)?;
        if edited == text {
            return Ok(true);
        }
        let cannot = |e: std::io::Error| format!("cannot write {}: {e}", target.display());
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir).map_err(cannot)?;
        }
        let perms = fs::metadata(&target).ok().map(|m| m.permissions());
        let temp = target.with_file_name(format!(
            ".{}.chasmd-{}",
            file_name(&target),
            std::process::id()
        ));
        // A new file is its owner's alone: profiles' `env` can hold
        // credentials.
        let create = || {
            let mut options = chasm_core::os::private_file();
            #[cfg(unix)]
            if let Some(p) = &perms {
                options.mode(p.mode() & 0o7777);
            }
            options.write(true).create_new(true).open(&temp)
        };
        // One left by a chasmd that had this pid and stopped mid-write.
        let file = create().or_else(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => fs::remove_file(&temp).and_then(|()| create()),
            _ => Err(e),
        });
        let mut file = file.map_err(cannot)?;
        let ready = perms
            .map_or(Ok(()), |perms| file.set_permissions(perms))
            .and_then(|()| file.write_all(edited.as_bytes()))
            .and_then(|()| file.sync_all());
        if ready.is_ok() && Stamp::of(&target) != read {
            let _ = fs::remove_file(&temp);
            return Ok(false);
        }
        let written = ready.and_then(|()| fs::rename(&temp, &target));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written.map_err(cannot)?;
        *self.written.lock().unwrap() = Some(Stamp::of(&target));
        Ok(true)
    }

    /// Reads the file again.
    pub fn reload(&self) -> Change {
        let _io = self.io.lock().unwrap_or_else(|e| e.into_inner());
        self.read()
    }

    /// [`Self::reload`], `io` held.
    fn read(&self) -> Change {
        let parsed = match &self.path {
            Some(path) => {
                let themes = self.config().ui.custom_themes.clone();
                chasm_config::reload(path, &self.channel, &self.home, &themes)
            }
            None => Parsed::defaults(),
        };
        let file = self.path.as_deref().map_or("config", file_name);
        for diagnostic in &parsed.diagnostics {
            eprintln!("chasmd: {}", diagnostic.render(file));
        }
        *self.watch.lock().unwrap() = parsed.watch.clone();
        let mut current = self.current.lock().unwrap();
        // A file that doesn't read keeps the settings of the last that did.
        let settings = match &parsed.config {
            Some(config) => chasm_config::settings(config, &parsed),
            None => current.settings.clone(),
        };
        let read_only = self.path.as_deref().is_some_and(is_read_only);
        let next = Current {
            config: parsed
                .config
                .map_or_else(|| current.config.clone(), Arc::new),
            diagnostics: parsed.diagnostics,
            settings,
            read_only,
        };
        let config = next.config.clone();
        let changed = match () {
            () if next == *current => Change::Nothing,
            () if next.config == current.config && next.diagnostics == current.diagnostics => {
                Change::Places
            }
            () => Change::Config,
        };
        if changed != Change::Nothing {
            *current = next;
        }
        drop(current);
        // Reads each profile's gh files: not under the lock readers take.
        crate::profile::learn_hosts(&self.hosts, &config);
        changed
    }
}

/// Writes the setting `SetConfig` or `SetDefaultMode` names into the
/// file, and publishes the file as read again, as a save by hand does.
pub(crate) fn set(shared: &Arc<Shared>, _: ActionId, action: &Action) -> Result<(), Rejection> {
    let (key, value) = match action {
        Action::SetDefaultMode { harness, mode } => {
            if !harness.modes().contains(mode) {
                return Err(Rejection::Unsupported {});
            }
            let key = format!("agents.default_mode.{}", harness.as_str());
            (key, Some(mode.as_str().to_owned()))
        }
        Action::SetConfig { key, value } => (key.clone(), value.clone()),
        _ => unreachable!("only SetConfig and SetDefaultMode come here"),
    };
    let changed = (shared.settings.set(&key, value.as_deref()))
        .map_err(|reason| Rejection::CannotWriteConfig { reason })?;
    applied(shared, changed);
    Ok(())
}

/// Adds or removes the project root `AddProjectRoot` or
/// `RemoveProjectRoot` names, and publishes the file as read again. A
/// root is added only where [`crate::repos::preview`] finds a folder that
/// can be one.
pub(crate) fn project_root(
    shared: &Arc<Shared>,
    _: ActionId,
    action: &Action,
) -> Result<(), Rejection> {
    let (path, add) = match action {
        Action::AddProjectRoot { path } => (path, true),
        Action::RemoveProjectRoot { path } => (path, false),
        _ => unreachable!("only AddProjectRoot and RemoveProjectRoot come here"),
    };
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(Rejection::BadProjectRoot {
            reason: format!("{} isn't an absolute path", path.display()),
        });
    }
    if add {
        let config = shared.settings.config();
        let shown = chasm_core::new_project::tilde(path, crate::folder::home().as_deref());
        let reason = match crate::repos::preview(&config, path) {
            chasm_protocol::RootPreview::Found { .. } => None,
            chasm_protocol::RootPreview::Already {} => {
                Some(format!("{shown} is already a project root"))
            }
            chasm_protocol::RootPreview::Missing {} => {
                Some(format!("there's no folder at {shown}"))
            }
            chasm_protocol::RootPreview::Unreadable { message } => {
                Some(format!("can't read {shown}: {message}"))
            }
            chasm_protocol::RootPreview::Home {} => {
                Some("your home folder is too broad to be a project root".to_owned())
            }
        };
        if let Some(reason) = reason {
            return Err(Rejection::BadProjectRoot { reason });
        }
    }
    let changed = (shared.settings.project_root(path, add))
        .map_err(|reason| Rejection::CannotWriteConfig { reason })?;
    applied(shared, changed);
    Ok(())
}

/// Moves `entry` in the file's status bar, and publishes the file as read
/// again.
pub(crate) fn arrange_status_bar(
    shared: &Arc<Shared>,
    entry: &BarEntry,
    to: &BarMove,
) -> Result<(), Rejection> {
    let changed = (shared.settings.status_bar(entry, to))
        .map_err(|reason| Rejection::CannotWriteConfig { reason })?;
    publish(shared, changed);
    Ok(())
}

/// Tells what follows the config what a reading changed.
fn applied(shared: &Arc<Shared>, changed: Change) {
    if publish(shared, changed) {
        shared.status_bar().look();
    }
}

/// [`applied`] but for the status bar's programs; whether a setting changed.
fn publish(shared: &Arc<Shared>, changed: Change) -> bool {
    if changed == Change::Nothing {
        return false;
    }
    // The settings rows carry their lines.
    shared.publish(GlobalMsg::Workspace);
    if changed == Change::Places {
        return false;
    }
    // A project worktree.remove_on_merge newly names arms.
    shared.publish(GlobalMsg::Rearm);
    let devices = &shared.settings.config().devices;
    shared
        .engine()
        .plugins()
        .set_devices(crate::devices::turned_on(devices));
    shared.devices.configure(devices);
    // A profile or root added may own what had none.
    shared.profiles_changed();
    // `agents.idle_compact` may have turned on.
    shared.wake_schedule();
    true
}

/// Where `path` leads through symlinks, the last one's target even if it
/// doesn't exist yet, so writing there keeps the links.
fn resolve_links(path: &Path) -> Result<PathBuf, String> {
    let mut path = path.to_owned();
    for _ in 0..40 {
        match fs::read_link(&path) {
            Ok(to) => {
                path = path
                    .parent()
                    .map_or_else(|| to.clone(), |dir| dir.join(&to))
            }
            // Windows read_link returns ERROR_NOT_A_REPARSE_POINT for a regular file.
            #[cfg(windows)]
            Err(e) if e.raw_os_error() == Some(4390) => return Ok(path),
            // Not a symlink, or nothing there.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotFound
                ) =>
            {
                return Ok(path);
            }
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
    }
    Err(format!("{} is a loop of symlinks", path.display()))
}

#[test]
fn resolve_links_accepts_an_existing_regular_file() {
    let file = tempfile::NamedTempFile::new().unwrap();
    assert_eq!(resolve_links(file.path()).unwrap(), file.path());
}

/// Whether the real file at `path` (following symlinks) exists and has no
/// write permission bit.
fn is_read_only(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.permissions().readonly())
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.yaml")
}

/// What tells one state of the file from another without reading it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stamp(Option<(u64, u64, u64, Option<SystemTime>, bool)>);

impl Stamp {
    pub(crate) fn of(path: &Path) -> Self {
        Self(fs::metadata(path).ok().as_ref().map(Self::fields))
    }

    pub(crate) fn from(meta: &fs::Metadata) -> Self {
        Self(Some(Self::fields(meta)))
    }

    fn fields(m: &fs::Metadata) -> (u64, u64, u64, Option<SystemTime>, bool) {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.modified().ok(),
            m.permissions().readonly(),
        )
    }
}

/// Watches the file, and the others its last reading depends on, while
/// chasmd runs, publishing the `Workspace` topic again when what it holds
/// changes.
pub(crate) fn watch(shared: Weak<Shared>) {
    let Some(path) = shared.upgrade().and_then(|s| s.settings.path.clone()) else {
        return;
    };
    // The file first, then the others.
    let watched = move |settings: &Settings| {
        let mut paths = vec![path.clone()];
        paths.extend(settings.watch.lock().unwrap().iter().cloned());
        paths
    };
    let stamps = |paths: &[PathBuf]| paths.iter().map(|p| Stamp::of(p)).collect::<Vec<_>>();
    let _ = thread::Builder::new()
        .name("chasmd-config".into())
        .spawn(move || {
            let Some(first) = shared.upgrade() else {
                return;
            };
            let mut paths = watched(&first.settings);
            drop(first);
            let mut seen = stamps(&paths);
            loop {
                thread::sleep(POLL);
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                shared.status_bar().look_for_folder(&shared.settings);
                let now_paths = watched(&shared.settings);
                let mut now = stamps(&now_paths);
                if now_paths == paths && now == seen {
                    continue;
                }
                loop {
                    thread::sleep(SETTLE);
                    let settled = stamps(&now_paths);
                    if settled == now {
                        break;
                    }
                    now = settled;
                }
                // Only chasmd's own write, which it has read.
                let written = now_paths == paths
                    && now[1..] == seen[1..]
                    && shared.settings.written.lock().unwrap().as_ref() == Some(&now[0]);
                paths = now_paths;
                seen = now;
                if written {
                    continue;
                }
                applied(&shared, shared.settings.reload());
                // The reading may depend on other files now. Those may have
                // changed since it read them, so it is read again with their
                // stamps taken first.
                for _ in 0..REREADS {
                    let next = watched(&shared.settings);
                    if next == paths {
                        break;
                    }
                    seen = stamps(&next);
                    paths = next;
                    applied(&shared, shared.settings.reload());
                }
            }
        });
}
