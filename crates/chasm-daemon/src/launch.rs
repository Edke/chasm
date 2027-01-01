//! Starting agent runs.
//!
//! A run starts in this order, so a crash at any step leaves something
//! recovery already handles:
//!
//! 1. the run directory and its `intent.json` are written (the intent),
//!    and the directories holding it are synced;
//! 2. the session's row, naming the run, is committed;
//! 3. `chasm-shim --agent <run dir>` is spawned detached. It takes the run's
//!    lock, records `child.json` for the agent it holds before exec, lets
//!    it exec, and then serves its socket. The run is attached, and so
//!    known to be running, once the shim answers chasmd's `Hello`.
//!
//! A chasmd that dies before the shim takes the lock leaves a run whose lock
//! is free and that has no child: the next chasmd abandons it as a failed
//! spawn, and a shim starting after that refuses the directory. A run whose
//! session row was never committed is such a run in a session no request
//! names.
//!
//! A session is a [`SessionId`] and its runs are numbered from 1
//! ([`RunSeq`]); `session new` starts run 1. While this
//! chasmd launches a shim it never takes the run's lock itself, which the
//! shim would take for another shim's: it waits for the shim to attach to,
//! or for the shim process to exit.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use chasm_core::channel::ChannelPaths;
use chasm_model::{Harness, RunSeq, SessionId};
use chasm_protocol::WorktreeRef;
use chasm_run::run_dir;
use chasm_run::session_dir::{self, INTENT, Intent, RUN_TOKEN_ENV, SHIM_LOG};
use chasm_shim_protocol::ShimKind;

use crate::ctl::RunState;
use crate::harness::HarnessDriver;
use crate::profile::Profile;
use crate::{Shared, now_ms};
use crate::{recovery, seal};

/// Overrides where chasmd finds `chasm-shim`; by default it is the `chasm-shim`
/// next to chasmd's executable.
pub const SHIM_BIN_ENV: &str = "CHASM_SHIM_BIN";
/// Overrides where chasmd finds the `chasm` it puts on its children's `PATH`;
/// by default it is the `chasm` next to chasmd's executable.
pub const CLI_BIN_ENV: &str = "CHASM_CLI_BIN";
pub use chasm_core::{SESSION_ENV, WORKTREE_ENV};
/// Variables every child takes from chasmd's environment, besides `LC_*`:
/// what a shell session, git, ssh, Linux display and desktop session tools
/// (excluding `WAYLAND_SOCKET`, a pre-opened fd that cannot survive the
/// daemon), and an agent's network settings need, plus the demo's clock,
/// which the shim stamps output with. A child also takes the variables its
/// `provider` filter of [`child_env`] admits. Anything else chasmd has,
/// such as the variables of the terminal or agent session it was started
/// from, stays out.
const INHERITED: &[&str] = &[
    #[cfg(target_os = "linux")]
    "XDG_DATA_HOME",
    #[cfg(target_os = "linux")]
    "XDG_RUNTIME_DIR",
    #[cfg(target_os = "linux")]
    "WAYLAND_DISPLAY",
    #[cfg(target_os = "linux")]
    "DISPLAY",
    #[cfg(target_os = "linux")]
    "XAUTHORITY",
    #[cfg(target_os = "linux")]
    "XDG_SESSION_TYPE",
    #[cfg(target_os = "linux")]
    "XDG_CURRENT_DESKTOP",
    #[cfg(target_os = "linux")]
    "DBUS_SESSION_BUS_ADDRESS",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "TMPDIR",
    "LANG",
    "SSH_AUTH_SOCK",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "TZ",
    chasm_core::clock::ENV,
    #[cfg(debug_assertions)]
    chasm_core::clock::TEST_SHIFT_ENV,
];

/// Whether a child chasmd starts takes `key` from chasmd's environment:
/// one of [`INHERITED`], a `LC_*` one, or one [`shell_inherits`] admits.
#[cfg(unix)]
pub(crate) fn inherits(key: &str) -> bool {
    INHERITED.contains(&key) || key.starts_with("LC_") || shell_inherits(key)
}

/// The agent a run runs: `driver`'s, continuing its session `resume` if
/// given, asking before it runs a tool if `ask_approvals`.
#[derive(Clone, Copy)]
pub(crate) struct Agent<'a> {
    pub driver: &'a dyn HarnessDriver,
    /// The profile whose accounts it runs with: its session's.
    pub profile: &'a Profile,
    pub resume: Option<&'a str>,
    /// Where in `resume` a forked session's first run continues from.
    pub fork_at: Option<crate::harness::ForkAt<'a>>,
    pub ask_approvals: bool,
}

/// Whether `session` asks the user before its agent runs a tool.
pub(crate) fn asks_approvals(db: &rusqlite::Connection, session: &str) -> Result<bool, String> {
    use rusqlite::OptionalExtension;
    db.query_row(
        "SELECT ask_approvals FROM sessions WHERE session_id = ?1",
        [session],
        |r| r.get(0),
    )
    .optional()
    .map(|ask| ask.unwrap_or(false))
    .map_err(|e| format!("cannot read the session: {e}"))
}

/// What one try to attach to a launched shim came to.
pub(crate) enum Launched {
    Attached,
    /// Not serving yet: try again.
    Starting,
    /// It can't be attached to; recovered once it exits.
    Blocked,
}

/// How long `session new` waits for its run to leave `Starting`.
const START_WAIT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(20);
/// How often a started shim is looked for during its first
/// [`ATTACH_EAGER`]: a shim is ready within tens of milliseconds, and a
/// terminal shows nothing until chasmd has attached.
const ATTACH_RETRY: Duration = Duration::from_millis(4);
const ATTACH_EAGER: Duration = Duration::from_secs(1);
/// Where the wait between looks, doubled from [`RETRY`] after
/// [`ATTACH_EAGER`], stops growing.
const MAX_RETRY: Duration = Duration::from_millis(500);

/// Whether a shell or a hook chasmd runs takes `key` from chasmd's
/// environment besides [`INHERITED`]: an agent's login settings, so one
/// started by hand in it signs in as chasmd's own do.
pub(crate) fn shell_inherits(key: &str) -> bool {
    crate::harness::claude::inherits(key)
        || crate::harness::agy::inherits(key)
        || crate::harness::opencode::inherits(key)
        || crate::harness::pi::inherits(key)
        || crate::harness::codex::inherits(key)
}

/// The environment of a child of `profile`, built from `parent`, chasmd's
/// own: the [`INHERITED`] variables, then, for the implicit profile, those
/// `provider` admits (an agent's login and API settings), and for a
/// configured one its [`overlay`](Profile::overlay) instead, so none of
/// chasmd's own credentials reach it. Then a run's token, if it is for one,
/// as [`RUN_TOKEN_ENV`], and `WORKMUX_DISABLE_SET_WINDOW_STATUS=1`, since
/// the agent runs in no terminal multiplexer pane whose status workmux
/// hooks could set.
/// Variables chasmd doesn't take are skipped whatever their encoding; one
/// it takes that isn't UTF-8 is an error, except optional Linux XDG and
/// display/session variables.
pub(crate) fn child_env(
    profile: &Profile,
    run_token: Option<&str>,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    provider: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, String>, String> {
    let configured = profile.is_configured();
    let mut env = BTreeMap::new();
    for (key, value) in parent {
        let Some(key) = key.to_str() else { continue };
        #[cfg(windows)]
        let upper = key.to_ascii_uppercase();
        #[cfg(windows)]
        let key = upper.as_str();
        #[cfg(windows)]
        let platform = matches!(
            key,
            "USERPROFILE"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "SYSTEMROOT"
                | "SYSTEMDRIVE"
                | "OS"
                | "PUBLIC"
                | "ALLUSERSPROFILE"
                | "PROGRAMFILES(X86)"
                | "PROGRAMW6432"
                | "COMMONPROGRAMFILES"
                | "COMMONPROGRAMFILES(X86)"
                | "COMMONPROGRAMW6432"
                | "PSMODULEPATH"
                | "PROCESSOR_ARCHITECTURE"
                | "PROCESSOR_ARCHITEW6432"
                | "PROCESSOR_IDENTIFIER"
                | "PROCESSOR_LEVEL"
                | "PROCESSOR_REVISION"
                | "NUMBER_OF_PROCESSORS"
                | "USERDOMAIN"
                | "COMPUTERNAME"
                | "COMSPEC"
                | "PATHEXT"
                | "TEMP"
                | "TMP"
                | "USERNAME"
                | "PROGRAMDATA"
                | "PROGRAMFILES"
                | "HOMEDRIVE"
                | "HOMEPATH"
                | "WINDIR"
        );
        #[cfg(unix)]
        let platform = false;
        let admitted = platform
            || INHERITED.contains(&key)
            || key.starts_with("LC_")
            || (!configured && provider(key));
        if !admitted {
            continue;
        }
        if cfg!(target_os = "linux")
            && matches!(
                key,
                "XDG_DATA_HOME"
                    | "XDG_RUNTIME_DIR"
                    | "WAYLAND_DISPLAY"
                    | "DISPLAY"
                    | "XAUTHORITY"
                    | "XDG_SESSION_TYPE"
                    | "XDG_CURRENT_DESKTOP"
                    | "DBUS_SESSION_BUS_ADDRESS"
            )
            && value.to_str().is_none()
        {
            continue;
        }
        let value = value
            .into_string()
            .map_err(|_| format!("${key} is not UTF-8"))?;
        env.insert(key.to_owned(), value);
    }
    env.extend(profile.overlay());
    if let Some(token) = run_token {
        env.insert(RUN_TOKEN_ENV.to_owned(), token.to_owned());
    }
    env.insert(
        "WORKMUX_DISABLE_SET_WINDOW_STATUS".to_owned(),
        "1".to_owned(),
    );
    Ok(env)
}

/// The environment `driver`'s agent starts with in `profile`, before
/// [`managed_env`]: its [`child_env`] with the run's token, if it is for
/// a run, and the variables the harness sets ([`HarnessDriver::env`]).
pub(crate) fn agent_env(
    profile: &Profile,
    driver: &dyn HarnessDriver,
    run_token: Option<&str>,
) -> Result<BTreeMap<String, String>, String> {
    let mut env = child_env(profile, run_token, std::env::vars_os(), |key| {
        driver.inherits(key)
    })?;
    env.extend(
        driver
            .env()
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    Ok(env)
}

/// Merges the environment direnv gives `cwd` into `env`, a child's, when
/// `agents.direnv` is on, as a shell started there would have it. Returns
/// the names of the variables it set or unset, for the run's record.
///
/// Precedence, lowest first: chasmd's allowlist and the harness's login
/// settings, then direnv's, then what chasm sets: the profile's overlay,
/// the harness's own variables, a configured profile's agent login and API
/// settings (what its children never take from chasmd), anything `fixed`
/// names, `CHASM_*` and the
/// variables `managed_env` and the run's own setup add afterwards. direnv
/// can't change those keys, so one `.envrc` can't send a profile's agent
/// to another account or make `chasm` reach another daemon.
///
/// A direnv that is missing, blocked, failing or slow is skipped, and
/// logged unless it is missing; the launch goes on.
pub(crate) fn direnv_env(
    shared: &Shared,
    profile: &Profile,
    env: &mut BTreeMap<String, String>,
    cwd: &Path,
    what: &str,
    fixed: impl Fn(&str) -> bool,
) -> Vec<String> {
    if !shared.settings.config().agents.direnv {
        return Vec::new();
    }
    // What `.envrc` runs with: chasmd's allowlist alone, no credentials.
    let Ok(base) = child_env(&Profile::implicit(), None, std::env::vars_os(), |_| false) else {
        return Vec::new();
    };
    // Not `vars()`, which panics on a variable that isn't UTF-8.
    let parent: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let exports = match crate::direnv::export(&base, &parent, cwd) {
        Ok(exports) => exports,
        Err(skipped) => {
            crate::direnv::log_skipped(what, cwd, &skipped);
            return Vec::new();
        }
    };
    let overlay = profile.overlay();
    let controlled = |key: &str| {
        overlay.contains_key(key)
            || key.starts_with("CHASM_")
            || key == "WORKMUX_DISABLE_SET_WINDOW_STATUS"
            // A configured profile takes none of chasmd's own credentials,
            // so an `.envrc` can't hand it one either.
            || (profile.is_configured() && shell_inherits(key))
            || fixed(key)
    };
    crate::direnv::apply(env, exports, crate::direnv::Controlled(&controlled))
}

/// Adds to `env`, a [`child_env`] of a run chasmd starts, what lets a `chasm`
/// run inside it reach this chasmd: its channel as
/// [`CHANNEL_ENV`](chasm_core::channel::CHANNEL_ENV), the directory of the
/// matching `chasm` first on `PATH`, and `worktree`, the owner of an agent
/// session's directory, as [`WORKTREE_ENV`]. Without a matching `chasm`,
/// `PATH` stays as it is.
pub(crate) fn managed_env(
    paths: &ChannelPaths,
    env: &mut BTreeMap<String, String>,
    worktree: Option<&str>,
) {
    env.insert(
        chasm_core::channel::CHANNEL_ENV.to_owned(),
        paths.channel.to_string(),
    );
    // The shim and nested CLI calls must use chasmd's roots even when
    // a profile or direnv supplies a different environment.
    #[cfg(windows)]
    if let Some(base) = paths
        .data_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::to_str)
    {
        env.insert(chasm_core::channel::LOCAL_APP_DATA_ENV.into(), base.into());
    }
    #[cfg(target_os = "linux")]
    for (key, root) in paths.channel_env() {
        env.insert(key.to_owned(), root.to_owned());
    }
    if let Some(worktree) = worktree {
        env.insert(WORKTREE_ENV.to_owned(), worktree.to_owned());
    }
    if let Some(path) = with_cli_dir(env.get("PATH").map(String::as_str)) {
        env.insert("PATH".to_owned(), path);
    }
}

/// `path` with the directory of the `chasm` matching this chasmd
/// ([`cli_dir`]) first, or `None` without a matching `chasm`.
pub(crate) fn with_cli_dir(path: Option<&str>) -> Option<String> {
    let dir = cli_dir()?;
    // No empty entry, which would search the current directory.
    let rest = path.filter(|p| !p.is_empty());
    let dirs = std::iter::once(dir).chain(rest.into_iter().flat_map(std::env::split_paths));
    std::env::join_paths(dirs)
        .ok()
        .and_then(|p| p.into_string().ok())
}

/// The directory of the `chasm` matching this chasmd: [`CLI_BIN_ENV`], or the
/// `chasm` next to chasmd's executable, if it is an executable named `chasm`.
pub(crate) fn cli_dir() -> Option<PathBuf> {
    let name = chasm_core::os::binary("chasm");
    let bin = match std::env::var_os(CLI_BIN_ENV).filter(|b| !b.is_empty()) {
        Some(bin) => std::path::absolute(bin).ok()?,
        None => chasm_core::executable().ok()?.with_file_name(&name),
    };
    if bin.file_name() != Some(OsStr::new(&name)) || !is_executable(&bin) {
        return None;
    }
    bin.parent().map(Path::to_owned)
}

#[cfg(windows)]
pub(crate) fn executable_extensions(value: Option<&str>) -> impl Iterator<Item = &str> {
    value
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
}

#[cfg(windows)]
pub(crate) fn executable_on(path: &Path, extensions: Option<&str>) -> bool {
    path.is_file()
        && path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
            executable_extensions(extensions).any(|e| e[1..].eq_ignore_ascii_case(ext))
        })
}

#[cfg(windows)]
pub(crate) fn is_executable(path: &Path) -> bool {
    executable_on(path, std::env::var("PATHEXT").ok().as_deref())
}
#[cfg(unix)]
pub(crate) fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub(crate) fn shim_bin() -> Result<PathBuf, String> {
    let bin = match std::env::var_os(SHIM_BIN_ENV) {
        Some(bin) => PathBuf::from(bin),
        None => chasm_core::executable()
            .map_err(|e| format!("cannot find chasmd's executable: {e}"))?
            .with_file_name(chasm_core::os::binary("chasm-shim")),
    };
    if !is_executable(&bin) {
        return Err(format!("{} is not an executable", bin.display()));
    }
    Ok(bin)
}

/// Whether a child variable may hold a credential, kept out of
/// `intent.json`: it reaches the agent through the shim's own environment,
/// which the agent inherits, and isn't written to the run's durable
/// history. Proxy URLs may carry a user and password, and extra headers an
/// authorization.
pub(crate) fn is_secret(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    if matches!(
        key.as_str(),
        "OPENCODE_CONFIG_CONTENT" | "OPENCODE_AUTH_CONTENT"
    ) {
        return true;
    }
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "CREDENTIAL",
        "PROXY",
        "HEADER",
    ]
    .iter()
    .any(|word| key.contains(word))
}

/// Creates `dir` and its missing parents, syncing each parent whose entry
/// changed, so a committed row never names a directory a power loss undid.
pub(crate) fn create_dir_synced(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let parent = dir.parent().ok_or_else(|| io::Error::other("no parent"))?;
    create_dir_synced(parent)?;
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    chasm_core::os::sync_dir(parent)
}

/// `chasm ctl session new`: starts a session with one agent run in `cwd`.
/// Returns the session and run IDs and the run's state once it has left
/// `Starting`, or after [`START_WAIT`].
pub(crate) fn new_session(
    shared: &Arc<Shared>,
    cwd: &Path,
    harness: Harness,
    ask_approvals: bool,
) -> Result<(String, String, RunState), String> {
    if harness == Harness::OpenCode && ask_approvals {
        return Err("Use OpenCode’s own permission rules instead of --ask-approvals".into());
    }
    if !cwd.is_absolute() {
        return Err(format!("{} is not an absolute path", cwd.display()));
    }
    shared.listing.dir(cwd)?;
    let profile = crate::profile::for_new(shared, cwd)?;
    let driver = crate::harness::startable(harness, &profile).map_err(|e| e.to_string())?;
    let cwd = chasm_core::os::canonicalize(cwd).map_err(|e| format!("{}: {e}", cwd.display()))?;
    if !cwd.is_dir() {
        return Err(format!("{} is not a directory", cwd.display()));
    }
    let cwd_str = cwd
        .to_str()
        .ok_or_else(|| format!("{} is not UTF-8", cwd.display()))?
        .to_owned();
    let owner = crate::layout::owner_of_new(shared, &cwd)?;
    let id = SessionId(ulid::Ulid::generate());
    let session = id.to_string();
    let run = RunSeq(1);
    // Launched at once, it asks as its starting mode has it.
    let mode = crate::command::default_mode(shared, harness);
    let ask_approvals = crate::command::starts_asking(harness, ask_approvals, mode);
    let agent = Agent {
        driver,
        profile: &profile,
        resume: None,
        fork_at: None,
        ask_approvals,
    };
    let state = start_run(shared, &session, run, cwd, owner.as_ref(), agent, |db| {
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at, harness, \
             ask_approvals) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                session,
                profile.id,
                cwd_str,
                run.to_string(),
                now_ms(),
                harness.as_str(),
                ask_approvals
            ],
        )
        .map_err(|e| format!("cannot record the session: {e}"))?;
        crate::command::start_mode(db, id, harness, ask_approvals, mode)
            .map_err(|e| format!("cannot record the session's mode: {e}"))?;
        match &owner {
            Some(owner) => {
                crate::command::remember_harness(db, &owner.project, harness)
                    .map_err(|e| format!("cannot record the project's harness: {e}"))?;
                crate::layout::place_new_session(db, owner, id)
                    .map_err(|e| format!("cannot give the session a tab: {e}"))
            }
            None => Ok(()),
        }
    })?;
    Ok((session, run.to_string(), state))
}

/// The worktree a run of `profile` in `cwd` runs in: the deepest
/// registered one that holds it, or the profile's Home; or none. Asks git.
/// Of a project that doesn't answer, the one that last did.
pub(crate) fn worktree_of(shared: &Shared, cwd: &Path, profile: &str) -> Option<WorktreeRef> {
    crate::layout::last_owner_of_dir(shared, cwd, profile).unwrap_or_else(|e| {
        eprintln!("chasmd: cannot find the worktree of {}: {e}", cwd.display());
        None
    })
}

/// Starts agent run `run` of `session` in `cwd`, in worktree `owner` (see
/// [`worktree_of`]), running `agent`. `record` makes it the
/// session's current run, in the transaction that commits it; failing, it
/// leaves the run unstarted, for the next chasmd to abandon. Returns where
/// the run got to in [`START_WAIT`].
pub(crate) fn start_run(
    shared: &Arc<Shared>,
    session: &str,
    run: RunSeq,
    cwd: PathBuf,
    owner: Option<&WorktreeRef>,
    agent: Agent<'_>,
    record: impl FnOnce(&rusqlite::Transaction) -> Result<(), String>,
) -> Result<RunState, String> {
    let run = launch_run(shared, session, run, cwd, owner, agent, record).map_err(String::from)?;
    let deadline = Instant::now() + START_WAIT;
    let key = (session.to_owned(), run);
    loop {
        let state = shared.state().runs.get(&key).map(|r| r.state.clone());
        match state {
            Some(RunState::Starting) | None if Instant::now() < deadline => thread::sleep(RETRY),
            state => return Ok(state.unwrap_or(RunState::Starting)),
        }
    }
}

/// Why a run wasn't started.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotStarted {
    /// A removal holds its directory; it may start once the removal ends.
    Fenced(String),
    /// The agent couldn't be launched: its run can't be prepared. The
    /// caller may record that as a failed run ([`fail_run`]).
    Unlaunchable(String),
    Failed(String),
}

impl From<String> for NotStarted {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl From<NotStarted> for String {
    fn from(e: NotStarted) -> Self {
        match e {
            NotStarted::Fenced(e) | NotStarted::Unlaunchable(e) | NotStarted::Failed(e) => e,
        }
    }
}

/// [`start_run`] without the wait: returns the run's ID once its shim is
/// spawned, leaving it to attach in the background.
pub(crate) fn launch_run(
    shared: &Arc<Shared>,
    session: &str,
    run: RunSeq,
    cwd: PathBuf,
    owner: Option<&WorktreeRef>,
    agent: Agent<'_>,
    record: impl FnOnce(&rusqlite::Transaction) -> Result<(), String>,
) -> Result<String, NotStarted> {
    let Agent {
        driver,
        profile,
        resume,
        fork_at,
        ask_approvals,
    } = agent;
    let _launching = Launching::begin(shared);
    let gate = || {
        let blockers = shared.state().global_blockers();
        match blockers.is_empty() {
            true => Ok(()),
            false => Err(format!("not taking work: {}", blockers.join("; "))),
        }
    };
    gate()?;
    let fence = cwd.clone();
    let run = run.to_string();
    // The rules the session's earlier runs were allowed; a new session,
    // not recorded yet, has none.
    let allow_rules = match shared.engine().live(session) {
        Ok(live) => live.allow_rules,
        Err(_) if resume.is_none() => Vec::new(),
        Err(e) => return Err(format!("cannot read its allowed rules: {e}").into()),
    };
    let prepared = (|| -> Result<_, String> {
        // A checkout removed since the session was made starts no agent:
        // its run fails at once, rather than after a shim starts in it.
        if !cwd.is_dir() {
            return Err(format!("{} is not a directory", cwd.display()));
        }
        let shim = shim_bin()?;
        let run_token = session_dir::new_run_token().map_err(|e| e.to_string())?;
        let mut env = agent_env(profile, driver, Some(&run_token))?;
        let driver_env = driver.env();
        let direnv_keys = direnv_env(shared, profile, &mut env, &cwd, "an agent", |key| {
            driver_env.iter().any(|(k, _)| *k == key)
        });
        let moved = resume.is_some()
            && crate::moves::any(&shared.db(), session)
                .map_err(|e| format!("cannot read the session's moves: {e}"))?;
        let launch = crate::harness::Launch {
            moved_to: moved.then_some(&cwd),
            resume,
            fork_at,
            ask_approvals,
            disable_idle_compact: shared.settings.config().agents.idle_compact,
            probe: false,
            allow_rules: &allow_rules,
        };
        driver.configure(&mut env, shared.engine().plugins())?;
        if let (Some(native), None) = (resume, fork_at)
            && moved
            && !crate::moves::last_ran_in(shared, session, &cwd)?
        {
            driver.relocate(&env, native, &cwd)?;
        }
        let argv = driver.argv(&env, shared.engine().plugins(), launch)?;
        // Building the arguments may have found chasm's plugin unwritable, or
        // writable again.
        shared.publish(crate::publish::global::GlobalMsg::Daemon);
        // A session in no registered worktree runs without one.
        managed_env(&shared.paths, &mut env, owner.map(|w| w.path.as_str()));
        env.insert(SESSION_ENV.to_owned(), session.to_owned());

        let dir = run_dir(&shared.paths, session, &run);
        let intent = Intent {
            session_id: session.to_owned(),
            run_id: run.clone(),
            kind: ShimKind::Agent,
            run_token,
            channel: shared.paths.channel.to_string(),
            argv,
            cwd: Some(cwd),
            env: env
                .iter()
                .filter(|(key, _)| {
                    !is_secret(key) && !profile.sets(key) && !direnv_keys.contains(key)
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            sync_markers: driver.sync_markers(),
            redact: driver.redactions(),
            size: None,
            scrollback: None,
            direnv_keys,
        };
        create_dir_synced(&dir)
            .and_then(|()| session_dir::write_json_atomic(&dir, INTENT, &intent))
            .map_err(|e| format!("cannot write {INTENT}: {e}"))?;
        Ok((shim, env, dir))
    })();
    let (shim, env, dir) = match prepared {
        Ok(prepared) => prepared,
        Err(detail) => return Err(NotStarted::Unlaunchable(detail)),
    };
    let recorded = (|| {
        let mut db = shared.db();
        // Under the write lock, which shutdown may take meanwhile.
        commit_run(&mut db, session, &run, &fence, |tx| {
            gate()?;
            record(tx)?;
            // The mode its argv has, whatever the session's is by now.
            tx.execute(
                "UPDATE sessions SET run_ask_approvals = ?1 WHERE session_id = ?2",
                rusqlite::params![ask_approvals, session],
            )
            .map(drop)
            .map_err(|e| format!("cannot record the run's approvals: {e}"))
        })?;
        shared.set_run(recovery::status(session, &run, RunState::Starting));
        Ok(())
    })();
    if let Err(e) = recorded {
        // Nothing started it, so it is no run. If removing it fails, the
        // next chasmd abandons it.
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    crate::kill_point("launch-recorded");
    if let Ok(id) = session.parse::<SessionId>() {
        shared.publish(crate::publish::global::GlobalMsg::Session(id));
    }
    spawn(shared, ShimKind::Agent, session, &run, &dir, &shim, &env);
    Ok(run)
}

/// Counts an agent launch in progress while it lives, so chasmd isn't taken
/// for idle meanwhile ([`crate::idle`]).
struct Launching<'a>(&'a Shared);

impl<'a> Launching<'a> {
    fn begin(shared: &'a Shared) -> Self {
        shared.state().launching += 1;
        Self(shared)
    }
}

impl Drop for Launching<'_> {
    fn drop(&mut self) {
        self.0.state().launching -= 1;
    }
}

/// Records run `run` of `session`, which starts in `cwd`, with `record` in
/// a transaction of its own, unless the session is archived or a removal
/// holds `cwd`.
fn commit_run(
    db: &mut rusqlite::Connection,
    session: &str,
    run: &str,
    cwd: &Path,
    record: impl FnOnce(&rusqlite::Transaction) -> Result<(), String>,
) -> Result<(), NotStarted> {
    // Immediate: a deferred transaction that reads before it writes fails
    // at once, without waiting, when another connection commits meanwhile.
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| NotStarted::Failed(e.to_string()))?;
    // Archiving it commits first, or sees the run starting and waits.
    if crate::disposition::is_archived(&tx, session).map_err(|e| e.to_string())? {
        return Err(format!("session {session} is archived").into());
    }
    // Nothing starts in a worktree being removed, whatever asked.
    if crate::removal::fenced(&tx, cwd).map_err(|e| NotStarted::Failed(e.to_string()))? {
        return Err(NotStarted::Fenced(format!(
            "{} is being removed",
            cwd.display()
        )));
    }
    record(&tx)?;
    tx.commit()
        .map_err(|e| NotStarted::Failed(format!("cannot record run {run}: {e}")))
}

/// Makes run `run` of `session` the one `record` commits to, as
/// [`launch_run`] does, and ends it at once as a failed start with
/// `detail`: an agent that can't be launched, such as one whose binary is
/// gone, shows as failed with that reason rather than as never started.
pub(crate) fn fail_run(
    shared: &Arc<Shared>,
    session: &str,
    run: &str,
    cwd: &Path,
    record: impl FnOnce(&rusqlite::Transaction) -> Result<(), String>,
    detail: &str,
) -> Result<(), NotStarted> {
    commit_run(&mut shared.db(), session, run, cwd, |tx| {
        record(tx)?;
        seal::record_failed(tx, session, run, detail, now_ms())
            .map_err(|e| format!("cannot record the failed start of {session}: {e}"))
    })?;
    eprintln!("chasmd: session {session}: {detail}");
    let dir = run_dir(&shared.paths, session, run);
    create_dir_synced(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    shared.set_run(recovery::status(session, run, RunState::Starting));
    if let Ok(id) = session.parse::<SessionId>() {
        shared.publish(crate::publish::global::GlobalMsg::Session(id));
    }
    let (shared, session, run) = (shared.clone(), session.to_owned(), run.to_owned());
    thread::spawn(move || recovery::recover_launched(&shared, &session, &run, &dir));
    Ok(())
}

/// Spawns the `kind` shim for the run in `dir` and follows it in the
/// background until chasmd attaches to it or it exits.
pub(crate) fn spawn(
    shared: &Arc<Shared>,
    kind: ShimKind,
    session: &str,
    run: &str,
    dir: &Path,
    shim: &Path,
    env: &BTreeMap<String, String>,
) {
    let mut command = Command::new(shim);
    command
        .arg(match kind {
            ShimKind::Agent => "--agent",
            ShimKind::Pty => "--pty",
        })
        .arg(dir)
        // The shim passes its own environment on to the child under the
        // intent's, so it gets the child's. Not the run's token: cleanup
        // ends the processes carrying it, and the shim isn't one of them.
        .env_clear()
        .envs(env.iter().filter(|(key, _)| *key != RUN_TOKEN_ENV))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    // What the shim says before it opens its log itself.
    if let Ok(log) = session_dir::open_append(&dir.join(SHIM_LOG)) {
        command.stderr(log);
    } else {
        command.stderr(Stdio::null());
    }
    chasm_core::spawn::reset_signal_mask(&mut command);
    let (session, run, dir) = (session.to_owned(), run.to_owned(), dir.to_owned());
    let shared = shared.clone();
    #[cfg(windows)]
    let started = chasm_core::spawn::detached(&mut command);
    #[cfg(unix)]
    let started = chasm_core::spawn::spawn(&mut command);
    let mut child = match started {
        Ok(child) => child,
        Err(e) => {
            let detail = format!("cannot start {}: {e}", shim.display());
            eprintln!("chasmd: {detail}");
            // No shim took the lock, so the run is a failed spawn; its
            // end is recorded with why before recovery settles it.
            thread::spawn(move || {
                let recorded =
                    shared.with_db(|db| seal::record_failed(db, &session, &run, &detail, now_ms()));
                if let Err(e) = recorded {
                    eprintln!("chasmd: cannot record the failed start of {session}: {e}");
                }
                recovery::recover_launched(&shared, &session, &run, &dir);
            });
            return;
        }
    };
    let (exited_tx, exited) = mpsc::channel();
    // chasmd is the shim's parent and reaps it, whenever it exits.
    thread::spawn(move || {
        let _ = child.wait();
        let _ = exited_tx.send(());
    });
    thread::spawn(move || {
        let started = Instant::now();
        let mut delay = ATTACH_RETRY;
        loop {
            if shared.state().closing {
                return;
            }
            if !matches!(exited.try_recv(), Err(TryRecvError::Empty)) {
                return recovery::recover_launched(&shared, &session, &run, &dir);
            }
            match recovery::attach_launched(&shared, &session, &run, &dir) {
                Launched::Attached => return,
                Launched::Starting => {}
                // Left blocked until the shim exits, then recovered as
                // ended.
                Launched::Blocked => {
                    let _ = exited.recv();
                    if !shared.state().closing {
                        recovery::recover_launched(&shared, &session, &run, &dir);
                    }
                    return;
                }
            }
            thread::sleep(delay);
            if started.elapsed() >= ATTACH_EAGER {
                delay = (delay.max(RETRY) * 2).min(MAX_RETRY);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_recorded_while_another_connection_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(crate::db::DB_FILE);
        let mut db = crate::db::open(&path).unwrap();
        // Committed after the archived check has read, a write from another
        // connection would leave the run a stale snapshot to write from.
        let writer = crate::db::commit_after(&path, Duration::from_millis(100));
        commit_run(&mut db, "s", "1", Path::new("/"), |tx| {
            tx.execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at) \
                 VALUES ('s', 'default', '/', '1', 0)",
                [],
            )
            .map(drop)
            .map_err(|e| e.to_string())
        })
        .unwrap();
        writer.join().unwrap();
        let run: String = db
            .query_row(
                "SELECT current_run FROM sessions WHERE session_id = 's'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(run, "1");
    }

    #[test]
    fn no_run_starts_under_a_worktree_being_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        db.execute(
            "INSERT INTO worktree_ops (op_id, kind, project_id, state, plan, request, step, \
             started_at, updated_at, path) \
             VALUES ('op', 'remove', 'p', 'running', '{}', '{}', 0, 0, 0, '/w/gone')",
            [],
        )
        .unwrap();
        let record = |tx: &rusqlite::Transaction| {
            tx.execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at) \
                 VALUES ('s', 'default', '/', '1', 0)",
                [],
            )
            .map(drop)
            .map_err(|e| e.to_string())
        };
        let refused = commit_run(&mut db, "s", "1", Path::new("/w/gone/src"), record);
        assert_eq!(
            refused,
            Err(NotStarted::Fenced("/w/gone/src is being removed".into()))
        );
        // Nor is a worktree whose path merely starts the same way fenced.
        commit_run(&mut db, "s", "1", Path::new("/w/gone-too"), record).unwrap();
        // Or a terminal's.
        let fenced = crate::terminal::create(&db, "p", "/w/gone", "shell", "/w/gone", None, 0);
        assert!(fenced.is_err());
    }

    #[test]
    fn a_configured_profile_sets_its_dirs_and_env_and_takes_no_credentials() {
        let home = tempfile::tempdir().unwrap();
        let mut work = crate::profile::tests::profile("work", home.path(), true);
        work.env
            .insert("ANTHROPIC_API_KEY".into(), "work-key".into());
        work.env.insert("SSH_AUTH_SOCK".into(), "/work.sock".into());
        work.gh_config_dir = Some(home.path().join("gh-work"));
        let personal = crate::profile::tests::profile("personal", home.path(), true);
        let parent = [
            ("HOME", "/h"),
            ("PATH", "/bin"),
            ("SSH_AUTH_SOCK", "/shared.sock"),
            ("ANTHROPIC_API_KEY", "ambient"),
            ("OPENAI_API_KEY", "ambient"),
            ("AWS_SECRET_ACCESS_KEY", "ambient"),
            ("GITHUB_TOKEN", "ambient"),
            ("CLAUDE_CONFIG_DIR", "/ambient/.claude"),
            ("CODEX_HOME", "/ambient/.codex"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let dir = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let env = |p: &chasm_config::Profile| {
            child_env(
                &Profile::configured(p.clone()),
                None,
                parent.clone(),
                shell_inherits,
            )
            .unwrap()
        };
        let e = env(&work);
        assert_eq!(e["CLAUDE_CONFIG_DIR"], dir(&work.claude_dir));
        assert_eq!(e["PI_CODING_AGENT_DIR"], dir(&work.pi_dir));
        assert_eq!(e["CODEX_HOME"], dir(&work.codex_dir));
        assert_eq!(e["GH_CONFIG_DIR"], dir(&home.path().join("gh-work")));
        assert_eq!(e["CHASM_PROFILE"], "work");
        // The profile's env wins over what every child shares.
        assert_eq!(e["ANTHROPIC_API_KEY"], "work-key");
        assert_eq!(e["SSH_AUTH_SOCK"], "/work.sock");
        for key in ["OPENAI_API_KEY", "AWS_SECRET_ACCESS_KEY", "GITHUB_TOKEN"] {
            assert!(!e.contains_key(key), "{key}");
        }
        let p = env(&personal);
        assert_eq!(p["CLAUDE_CONFIG_DIR"], dir(&personal.claude_dir));
        assert_eq!(p["CHASM_PROFILE"], "personal");
        assert_eq!(p["SSH_AUTH_SOCK"], "/shared.sock");
        assert!(!p.contains_key("GH_CONFIG_DIR"));
        for key in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GITHUB_TOKEN"] {
            assert!(!p.contains_key(key), "{key}");
        }
        // The implicit profile is chasmd's own environment, as ever.
        let implicit =
            child_env(&Profile::implicit(), None, parent.clone(), shell_inherits).unwrap();
        assert_eq!(implicit["ANTHROPIC_API_KEY"], "ambient");
        assert_eq!(implicit["CLAUDE_CONFIG_DIR"], "/ambient/.claude");
        assert!(!implicit.contains_key("CHASM_PROFILE"));
    }

    #[cfg(unix)]
    #[test]
    fn child_env_is_built_from_an_allowlist() {
        let parent = [
            ("HOME", "/h"),
            ("PATH", "/bin"),
            ("LC_ALL", "C"),
            ("ANTHROPIC_API_KEY", "k"),
            ("CLAUDECODE", "1"),
            ("TMUX", "/tmp/t"),
            ("CHASM_RUN_ID", "parent-token"),
            ("CHASM_CHANNEL", "x"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        use std::os::unix::ffi::OsStringExt;
        let latin1 = || OsString::from_vec(vec![0xe9]);
        let parent = parent.into_iter().chain([
            (OsString::from("OTHER"), latin1()),
            (latin1(), latin1()),
            (OsString::from("XDG_RUNTIME_DIR"), latin1()),
        ]);
        let parent: Vec<_> = parent.collect();
        let untokened =
            child_env(&Profile::implicit(), None, parent.clone(), shell_inherits).unwrap();
        assert!(!untokened.contains_key("CHASM_RUN_ID"), "{untokened:?}");
        let env = child_env(&Profile::implicit(), Some("tok"), parent, shell_inherits).unwrap();
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "ANTHROPIC_API_KEY",
                "CHASM_RUN_ID",
                "HOME",
                "LC_ALL",
                "PATH",
                "WORKMUX_DISABLE_SET_WINDOW_STATUS"
            ]
        );
        assert_eq!(env["CHASM_RUN_ID"], "tok");
        assert_eq!(env["WORKMUX_DISABLE_SET_WINDOW_STATUS"], "1");
        let path = [(OsString::from("PATH"), latin1())];
        assert!(child_env(&Profile::implicit(), Some("tok"), path, shell_inherits).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn linux_display_and_session_vars_are_inherited_only_on_linux() {
        use std::os::unix::ffi::OsStringExt;

        let display_vars = [
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
            ("XAUTHORITY", "/run/user/1000/xauth"),
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_CURRENT_DESKTOP", "Hyprland"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
        ];
        let parent: Vec<_> = display_vars
            .iter()
            .copied()
            .chain([("WAYLAND_SOCKET", "3")])
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();

        let env = child_env(&Profile::implicit(), None, parent.clone(), |_| false).unwrap();
        let home = tempfile::tempdir().unwrap();
        let configured =
            Profile::configured(crate::profile::tests::profile("work", home.path(), true));
        let configured_env = child_env(&configured, None, parent, shell_inherits).unwrap();
        for env in [&env, &configured_env] {
            assert!(!env.contains_key("WAYLAND_SOCKET"));
            for (key, value) in display_vars {
                if cfg!(target_os = "linux") {
                    assert_eq!(env.get(key).map(String::as_str), Some(value), "{key}");
                } else {
                    assert!(!env.contains_key(key), "{key}");
                }
            }
        }
        assert!(!inherits("WAYLAND_SOCKET"));
        for (key, _) in display_vars {
            assert_eq!(inherits(key), cfg!(target_os = "linux"), "{key}");
        }

        let latin1 = || OsString::from_vec(vec![0xe9]);
        let invalid: Vec<_> = display_vars
            .iter()
            .map(|(k, _)| (OsString::from(k), latin1()))
            .chain([
                (OsString::from("XDG_DATA_HOME"), latin1()),
                (OsString::from("XDG_RUNTIME_DIR"), latin1()),
            ])
            .collect();
        let skipped = child_env(&Profile::implicit(), None, invalid, |_| false).unwrap();
        for (key, _) in display_vars {
            assert!(!skipped.contains_key(key), "{key}");
        }
        assert!(!skipped.contains_key("XDG_DATA_HOME"));
        assert!(!skipped.contains_key("XDG_RUNTIME_DIR"));
    }

    #[test]
    fn credentials_stay_out_of_the_intent() {
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_CUSTOM_HEADERS",
            "HTTPS_PROXY",
            "https_proxy",
            "github_token",
        ] {
            assert!(is_secret(key), "{key}");
        }
        for key in ["ANTHROPIC_BASE_URL", "HOME", "PATH", "CHASM_RUN_ID"] {
            assert!(!is_secret(key), "{key}");
        }
    }
}

#[cfg(windows)]
#[test]
fn executable_extensions_ignore_case() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tool.ExE");
    std::fs::write(&file, b"").unwrap();
    assert_eq!(
        is_executable(&file),
        std::env::var("PATHEXT").map_or(true, |v| v
            .split(';')
            .any(|ext| ext.eq_ignore_ascii_case(".exe")))
    );
    assert!(!is_executable(dir.path()));
    let script = dir.path().join("unsupported.js");
    std::fs::write(&script, b"").unwrap();
    assert!(crate::harness::find_bin("codex", Some(script.as_os_str()), &BTreeMap::new()).is_err());
}

#[cfg(windows)]
#[test]
fn windows_profile_paths_and_environment_are_case_insensitive() {
    let dir = tempfile::tempdir().unwrap();
    let mut profile = crate::profile::tests::profile("work", dir.path(), true);
    profile
        .env
        .insert("Path".into(), dir.path().display().to_string());
    profile.env.insert("Pathext".into(), ".CMD;.EXE".into());
    profile
        .env
        .insert("claude_config_dir".into(), "wrong".into());
    let expected = profile.claude_dir.clone();
    let profile = Profile::configured(profile);
    let env = child_env(
        &profile,
        None,
        [("PATH".into(), "old".into())],
        shell_inherits,
    )
    .unwrap();
    assert_eq!(env["PATH"], dir.path().display().to_string());
    assert!(profile.sets("PATH"));
    assert_eq!(Path::new(&env["CLAUDE_CONFIG_DIR"]), expected);
    assert!(!env.contains_key("claude_config_dir"));
    for file in ["codex.exe", "codex.cmd"] {
        fs::write(dir.path().join(file), "").unwrap();
    }
    assert!(
        crate::harness::find_bin("codex", None, &env)
            .unwrap()
            .to_lowercase()
            .ends_with("codex.cmd")
    );
}
