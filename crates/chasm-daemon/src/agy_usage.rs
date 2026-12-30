//! Antigravity's plan usage, read from the Cloud Code endpoint agy's
//! `/usage` reads.
//!
//! Unlike Claude Code and Codex, `agy acp` does not report account quota over
//! its session stream, and every `agy` run that opens a session (`agy usage`
//! and `agy -p /usage` among them) starts each MCP server the user
//! configured. [`spawn`] asks Cloud Code for the active profile's quota
//! itself, on an interval and after an agy turn ends, with agy's stored
//! login:
//!
//! - The login is read non-interactively: a locked macOS keychain is skipped
//!   rather than read, so no unlock dialog opens, and a missing login reports
//!   the account signed out.
//! - The login is only read, never refreshed. An access token that has
//!   expired is skipped until agy renews it, and the last reading stands in
//!   meanwhile. chasmd keeps that reading across its restarts
//!   (`publish::usage`); [`run_loop`] shows it only once the login, whose
//!   account can be read after its token expired, names the same account.
//! - Cloud Code answers with every quota group only to a client naming a
//!   current agy version, so requests carry the installed agy's version from
//!   `agy --version`, which opens no session. It is read once per binary.
//! - Within the same limit period (same account, group, window and reset
//!   time, allowing small reset-time wobble), a reading 1 point below the
//!   figure shown keeps the shown figure, damping backend replica jitter
//!   while still showing rises, drops of 2 or more, new periods and slow
//!   real decreases.

use chasm_core::os::MetadataExt;
use std::collections::BTreeMap;
use std::io::Write;
#[cfg(any(target_os = "macos", all(test, unix)))]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use chasm_catalog::proc::Run;
use chasm_model::{Harness, PlanSpan, PlanUsage, PlanWindow};
use chasm_protocol::Account;
use serde_json::{Value, json};

use crate::publish::global::GlobalMsg;
use crate::{curl, now_ms};

/// How long usage is left unread when nothing asks for it sooner.
const INTERVAL: Duration = Duration::from_secs(60);
/// The shortest time between two reads.
const MIN_GAP: Duration = Duration::from_secs(10);
/// Bound on `agy --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on each Cloud Code request, in seconds.
const HTTP_TIMEOUT_SECS: u64 = 15;
/// Cap on captured `agy --version` output.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// An access token this close to its expiry is treated as expired.
const EXPIRY_MARGIN_MS: i64 = 60_000;
/// Largest drop in `used_pct` held within the same limit period: Cloud Code's
/// backend replicas can disagree by 1 point between reads.
const HOLD_DROP: u16 = 1;
/// Reset times within this distance are taken for the same limit period in
/// case backend replicas disagree by some seconds.
const RESET_TOLERANCE_MS: u64 = 60_000;

/// The Cloud Code API agy talks to.
const API: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";
/// Environment variable naming another base URL for [`API`], for tests.
pub const API_ENV: &str = "CHASM_AGY_API";

/// File name of agy's file-store OAuth token inside its config directory.
const TOKEN_FILE_NAME: &str = "antigravity-oauth-token";

/// Path to agy's file-store OAuth token under `home`.
///
/// Intentionally uses `Harness::Agy.default_config_dir(home)` and ignores
/// `CHASM_AGY_STORE` so a transcript-store override never redirects OAuth
/// credential lookup to an unrelated account.
fn oauth_token_path(home: &std::path::Path) -> PathBuf {
    chasm_model::Harness::Agy
        .default_config_dir(home)
        .join(TOKEN_FILE_NAME)
}

/// Environment keys under which agy uses its file credential store instead of
/// the OS keyring.
const FILE_STORE_ENV_KEYS: &[&str] = &[
    "SSH_TTY",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "WSL_DISTRO_NAME",
    "WSL_INTEROP",
];

/// The prefix agy's keyring writes before a base64-encoded secret.
const KEYRING_BASE64_PREFIX: &str = "go-keyring-base64:";

#[cfg(target_os = "macos")]
const CRED_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "gemini";
#[cfg(target_os = "macos")]
const KEYCHAIN_ACCOUNT: &str = "antigravity";
#[cfg(target_os = "macos")]
const KEYCHAIN_ITEM_NOT_FOUND: i32 = 44;
#[cfg(target_os = "macos")]
const KEYCHAIN_LOCK_CHECK_JXA: &str = r#"ObjC.import("Security");
function run(argv) {
  var status = Ref();
  var err;
  if (argv.length > 0 && argv[0]) {
    var ref = Ref();
    err = $.SecKeychainOpen(argv[0], ref);
    if (err !== 0) return "error";
    err = $.SecKeychainGetStatus(ref[0], status);
  } else {
    err = $.SecKeychainGetStatus(null, status);
  }
  if (err !== 0) return "error";
  return (status[0] & 1) ? "unlocked" : "locked";
}"#;

/// What the poller is told.
pub enum Poll {
    /// Read Antigravity's usage for `id`, using `env` as an agy run gets it,
    /// or stop polling when `env` is `None` (agy is off in this profile).
    /// `kept` is the profile's stored reading.
    Profile {
        id: String,
        env: Option<BTreeMap<String, String>>,
        kept: Option<Reading>,
    },
    /// An agy turn ended: read now.
    Now,
}

/// Usage as read for an account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub usage: PlanUsage,
    /// Who the login the usage was read with names as its account.
    pub account: Option<Account>,
}

/// Starts the poller, whose results go to `global`.
pub fn spawn(global: Sender<GlobalMsg>) -> Sender<Poll> {
    let (tx, rx) = channel();
    let _ = thread::Builder::new()
        .name("chasmd-agy-usage".into())
        .spawn(move || run(&global, &rx));
    tx
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BinaryFingerprint {
    program: String,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl BinaryFingerprint {
    fn of(program: &str) -> Option<Self> {
        let meta = std::fs::metadata(program).ok()?;
        meta.is_file().then(|| Self {
            program: program.to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        })
    }
}

#[derive(Default)]
struct State {
    /// The version `agy --version` printed for a binary.
    version: Option<(BinaryFingerprint, String)>,
    /// The Cloud Code project `loadCodeAssist` named for an access token.
    project: Option<(String, String)>,
}

struct Target {
    profile: String,
    env: BTreeMap<String, String>,
}

/// agy's stored login, as read without prompting.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stored {
    /// The stored login's JSON.
    Login(String),
    Absent,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Locked,
}

/// The parts of agy's stored login a quota read needs.
#[derive(Debug, PartialEq, Eq)]
struct Login {
    access_token: String,
    /// How the account signed in, such as `consumer`; agy names it to Cloud
    /// Code.
    auth_method: String,
}

/// One Cloud Code call: `POST {API}:{method}` with `body`.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    api: String,
    method: &'static str,
    access_token: String,
    user_agent: String,
    body: String,
}

fn run(global: &Sender<GlobalMsg>, rx: &Receiver<Poll>) {
    run_loop(global, rx, INTERVAL, MIN_GAP, stored_login, fetch);
}

/// Polls as told on `rx`: looks at the login with `read_login`, drops a
/// reading of any other account, then reads the quota with `do_fetch`.
fn run_loop(
    global: &Sender<GlobalMsg>,
    rx: &Receiver<Poll>,
    interval: Duration,
    min_gap: Duration,
    mut read_login: impl FnMut(&BTreeMap<String, String>) -> Stored,
    mut do_fetch: impl FnMut(&BTreeMap<String, String>, &mut State, &Value) -> Option<Vec<PlanWindow>>,
) {
    let mut target: Option<Target> = None;
    let mut state = State::default();
    let mut last: Option<Instant> = None;
    // The newest reading for an environment.
    let mut reading: Option<(BTreeMap<String, String>, Reading)> = None;
    // Whether `global` has been told what `reading` is for the target.
    let mut told = false;
    let mut due = Instant::now();
    // Sends `profile`'s usage and account; false once chasmd is gone.
    let send = |profile: &str, usage: Option<PlanUsage>, account| {
        let cleared = usage.is_none();
        let account = GlobalMsg::Account {
            profile: profile.to_owned(),
            harness: Harness::Agy,
            account,
        };
        let usage = GlobalMsg::PlanUsage {
            profile: profile.to_owned(),
            harness: Harness::Agy,
            usage,
        };
        // Usage never shows beside an account it isn't of.
        let msgs = if cleared {
            [usage, account]
        } else {
            [account, usage]
        };
        msgs.into_iter().all(|msg| global.send(msg).is_ok())
    };
    loop {
        let msg = if target.is_none() {
            match rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => return,
            }
        } else {
            match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };
        match msg {
            Some(Poll::Profile { id, env, kept }) => {
                target = env.map(|env| Target { profile: id, env });
                told = false;
                if let Some(t) = &target {
                    let known = reading.as_ref().is_some_and(|(env, _)| *env == t.env);
                    if !known {
                        reading = kept.map(|kept| (t.env.clone(), kept));
                    }
                    // A reading just made with the same environment serves
                    // this profile too.
                    if !(known && last.is_some_and(|at| at.elapsed() < min_gap)) {
                        due = Instant::now();
                    }
                }
            }
            Some(Poll::Now) => due = due.min(Instant::now()),
            None => {}
        }
        let Some(t) = &target else {
            continue;
        };
        let now = Instant::now();
        let mut fetch_now = now >= due;
        if fetch_now
            && let Some(at) = last
            && now.duration_since(at) < min_gap
        {
            due = at + min_gap;
            fetch_now = false;
        }
        if !fetch_now && told {
            continue;
        }
        if fetch_now {
            last = Some(now);
            due = now + interval;
        }
        let login = match read_login(&t.env) {
            Stored::Login(stored) => match decode_login(&stored) {
                Some(login) => Some(login),
                // Perhaps half written.
                None => continue,
            },
            Stored::Absent => None,
            Stored::Locked => continue,
        };
        let account = login.as_ref().and_then(crate::account::agy_of);
        if (reading.as_ref()).is_some_and(|(_, r)| login.is_none() || r.account != account) {
            reading = None;
            told = false;
        }
        if !told {
            let usage = reading.as_ref().map(|(_, r)| r.usage.clone());
            if !send(&t.profile, usage, account.clone()) {
                return;
            }
            told = true;
        }
        if fetch_now
            && let Some(login) = &login
            && let Some(mut windows) = do_fetch(&t.env, &mut state, login)
        {
            hold_drops(reading.as_ref().map(|(_, r)| r), &account, &mut windows);
            let usage = PlanUsage {
                at_ms: now_ms(),
                windows,
            };
            if !send(&t.profile, Some(usage.clone()), account.clone()) {
                return;
            }
            reading = Some((t.env.clone(), Reading { usage, account }));
        }
    }
}

/// Keeps a window's previously shown `used_pct` when a fresh reading of the
/// same limit period is only 1 point lower, so replica jitter doesn't flicker
/// the meter. A rise, a drop of 2 or more, a new reset time or another
/// account shows at once.
fn hold_drops(shown: Option<&Reading>, account: &Option<Account>, windows: &mut [PlanWindow]) {
    let Some(shown) = shown else {
        return;
    };
    if account.is_none() || shown.account != *account {
        return;
    }
    for window in windows {
        let prev = shown.usage.windows.iter().find(|prev| {
            prev.group == window.group
                && prev.span == window.span
                && same_period(prev.resets_at_ms, window.resets_at_ms)
        });
        if let Some(prev) = prev
            && prev.used_pct.checked_sub(window.used_pct) == Some(HOLD_DROP)
        {
            window.used_pct = prev.used_pct;
        }
    }
}

fn same_period(a: Option<i64>, b: Option<i64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.abs_diff(b) <= RESET_TOLERANCE_MS)
}

/// Reads Antigravity's plan usage windows for `env` with agy's `login`.
fn fetch(
    env: &BTreeMap<String, String>,
    state: &mut State,
    login: &Value,
) -> Option<Vec<PlanWindow>> {
    let program = crate::harness::agy::bin(env).ok()?;
    let api = std::env::var(API_ENV).unwrap_or_else(|_| API.to_owned());
    fetch_with(&program, &api, env, state, login, now_ms(), post)
}

/// Reads the quota of agy's `login` from Cloud Code at `api` with `post`,
/// as the agy at `program` would at `now_ms`; `None` when its access token
/// has expired or the read fails.
fn fetch_with(
    program: &str,
    api: &str,
    env: &BTreeMap<String, String>,
    state: &mut State,
    login: &Value,
    now_ms: i64,
    mut post: impl FnMut(&Request) -> Option<String>,
) -> Option<Vec<PlanWindow>> {
    let login = login_of(login, now_ms)?;
    let version = cli_version(program, env, state)?;
    let user_agent = user_agent(&version, &login.auth_method);
    let request = |method, body: Value| Request {
        api: api.to_owned(),
        method,
        access_token: login.access_token.clone(),
        user_agent: user_agent.clone(),
        body: body.to_string(),
    };
    let project = match &state.project {
        Some((token, project)) if *token == login.access_token => project.clone(),
        _ => {
            let load = request(
                "loadCodeAssist",
                json!({"metadata": {"ideType": "ANTIGRAVITY"}}),
            );
            let project = post(&load).as_deref().and_then(project_of)?;
            state.project = Some((login.access_token.clone(), project.clone()));
            project
        }
    };
    let quota = request("retrieveUserQuotaSummary", json!({"project": project}));
    let windows = post(&quota).as_deref().and_then(parse);
    if windows.is_none() {
        // The project may have changed; ask again next time.
        state.project = None;
    }
    windows
}

/// The installed agy's version, run once per binary.
fn cli_version(program: &str, env: &BTreeMap<String, String>, state: &mut State) -> Option<String> {
    let fp = BinaryFingerprint::of(program);
    if let (Some(fp), Some((known, version))) = (&fp, &state.version)
        && fp == known
    {
        return Some(version.clone());
    }
    let mut cmd = Command::new(program);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .env_clear()
        .envs(env)
        .envs(chasm_agy::launch::ENV.iter().copied());
    let mut run = Run::spawn(&mut cmd, MAX_OUTPUT_BYTES).ok()?;
    let status = run.wait(VERSION_TIMEOUT).ok()??;
    if !status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let text = if stdout.trim().is_empty() {
        run.log().text
    } else {
        stdout
    };
    let (major, minor, patch) = parse_cli_version(&text)?;
    let version = format!("{major}.{minor}.{patch}");
    if let Some(fp) = fp {
        state.version = Some((fp, version.clone()));
    }
    Some(version)
}

/// The User-Agent agy `version` sends for a login of `auth_method`.
fn user_agent(version: &str, auth_method: &str) -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        arch => arch,
    };
    format!(
        "antigravity/cli/{version} (aidev_client; os_type={os}; arch={arch}; auth_method={auth_method})"
    )
}

/// The curl configuration that sends `request`, read from curl's stdin so
/// the access token stays out of `ps`; `None` when a value can't be sent.
fn curl_config(request: &Request) -> Option<String> {
    Some(format!(
        "silent\nfail\nmax-time = {HTTP_TIMEOUT_SECS}\nurl = {}\nuser-agent = {}\n\
         header = {}\nheader = \"Content-Type: application/json\"\ndata-raw = {}\n",
        curl::quoted(&format!("{}:{}", request.api, request.method))?,
        curl::quoted(&request.user_agent)?,
        curl::quoted(&format!("Authorization: Bearer {}", request.access_token))?,
        curl::quoted(&request.body)?,
    ))
}

/// Sends `request` with curl: the response body, if it succeeded.
fn post(request: &Request) -> Option<String> {
    let config = curl_config(request)?;
    let mut curl = Command::new("curl");
    curl.args(["-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = chasm_core::spawn::spawn(&mut curl).ok()?;
    child.stdin.take()?.write_all(config.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The login in agy's stored credentials `v`, unless its access token
/// expires by `now_ms`.
fn login_of(v: &Value, now_ms: i64) -> Option<Login> {
    let token = &v["token"];
    let expiry = token["expiry"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())?;
    if expiry.timestamp_millis() <= now_ms + EXPIRY_MARGIN_MS {
        return None;
    }
    let access_token = token["access_token"].as_str().filter(|t| !t.is_empty())?;
    Some(Login {
        access_token: access_token.to_owned(),
        auth_method: v["auth_method"]
            .as_str()
            .filter(|m| !m.is_empty())
            .unwrap_or("consumer")
            .to_owned(),
    })
}

/// agy's stored credentials JSON `stored`, which the keyring may hold
/// base64-encoded.
fn decode_login(stored: &str) -> Option<Value> {
    let stored = stored.trim();
    match stored.strip_prefix(KEYRING_BASE64_PREFIX) {
        Some(encoded) => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()?;
            serde_json::from_slice(&decoded).ok()
        }
        None => serde_json::from_str(stored).ok(),
    }
}

/// The Cloud Code project a `loadCodeAssist` response names.
fn project_of(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let project = &v["cloudaicompanionProject"];
    project
        .as_str()
        .or_else(|| project["id"].as_str())
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
}

/// agy's stored login for `env`, read without prompting.
fn stored_login(env: &BTreeMap<String, String>) -> Stored {
    let Some(home) = env.get("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else {
        return Stored::Absent;
    };
    let token_file = || match std::fs::read_to_string(oauth_token_path(&home)) {
        Ok(stored) => Stored::Login(stored),
        Err(_) => Stored::Absent,
    };
    if forces_file_store(env) {
        return token_file();
    }
    #[cfg(target_os = "macos")]
    {
        // Only consult the host macOS login keychain when `HOME` matches the
        // OS user's own home directory; isolated homes (tests, demos) use
        // only their own file store.
        if chasm_core::os::account_home().is_some_and(|real| norm_path(&home) == norm_path(&real)) {
            return match macos_keychain_presence() {
                KeychainPresence::Present => match macos_keychain_read() {
                    Some(stored) => Stored::Login(stored),
                    None => Stored::Locked,
                },
                // agy checks the keychain before the file store, and reading
                // an item in a locked keychain would pop an unlock dialog.
                KeychainPresence::Locked => Stored::Locked,
                KeychainPresence::Absent => token_file(),
            };
        }
    }
    token_file()
}

fn forces_file_store(env: &BTreeMap<String, String>) -> bool {
    FILE_STORE_ENV_KEYS
        .iter()
        .any(|key| env.get(*key).is_some_and(|v| !v.is_empty()))
}

#[cfg(target_os = "macos")]
fn norm_path(p: &Path) -> PathBuf {
    chasm_core::os::canonicalize(p).unwrap_or_else(|_| p.components().collect())
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeychainPresence {
    Present,
    Absent,
    Locked,
}

#[cfg(target_os = "macos")]
fn keychain_command(read: bool) -> Command {
    let mut cmd = Command::new("/usr/bin/security");
    cmd.args([
        "find-generic-password",
        "-s",
        KEYCHAIN_SERVICE,
        "-a",
        KEYCHAIN_ACCOUNT,
    ]);
    if read {
        cmd.arg("-w");
    }
    cmd.stdin(Stdio::null());
    cmd
}

#[cfg(target_os = "macos")]
fn macos_keychain_presence() -> KeychainPresence {
    let Ok(mut run) = Run::spawn(&mut keychain_command(false), 64 * 1024) else {
        return KeychainPresence::Locked;
    };
    let Ok(Some(status)) = run.wait(CRED_TIMEOUT) else {
        return KeychainPresence::Locked;
    };
    if status.code() == Some(KEYCHAIN_ITEM_NOT_FOUND) {
        return KeychainPresence::Absent;
    }
    if !status.success() || run.stdout.is_empty() {
        return KeychainPresence::Locked;
    }
    let stdout = String::from_utf8_lossy(&run.stdout);
    let keychain_path = parse_keychain_path(&stdout);
    if macos_keychain_unlocked(keychain_path.as_deref()) {
        KeychainPresence::Present
    } else {
        KeychainPresence::Locked
    }
}

/// The secret of agy's keychain item. agy writes it with
/// `/usr/bin/security`, which its access list therefore lets read it
/// without asking.
#[cfg(target_os = "macos")]
fn macos_keychain_read() -> Option<String> {
    let mut run = Run::spawn(&mut keychain_command(true), 64 * 1024).ok()?;
    let status = run.wait(CRED_TIMEOUT).ok()??;
    status
        .success()
        .then(|| String::from_utf8_lossy(&run.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn parse_keychain_path(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        let rest = line.strip_prefix("keychain:")?.trim();
        let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
        (!inner.is_empty()).then(|| inner.to_owned())
    })
}

#[cfg(target_os = "macos")]
fn macos_keychain_unlocked(keychain_path: Option<&str>) -> bool {
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.args(["-l", "JavaScript", "-e", KEYCHAIN_LOCK_CHECK_JXA]);
    if let Some(path) = keychain_path {
        cmd.args(["--", path]);
    }
    cmd.stdin(Stdio::null());
    let Ok(mut run) = Run::spawn(&mut cmd, 4 * 1024) else {
        return false;
    };
    let Ok(Some(status)) = run.wait(CRED_TIMEOUT) else {
        return false;
    };
    status.success() && String::from_utf8_lossy(&run.stdout).trim() == "unlocked"
}

/// Parses a `retrieveUserQuotaSummary` response into plan windows.
///
/// Skips disabled buckets, buckets without a remaining fraction and
/// unrecognized window lengths, maps zero-value timestamps to `None`, and
/// orders each group's windows shortest span first.
pub fn parse(body: &str) -> Option<Vec<PlanWindow>> {
    let v: Value = serde_json::from_str(body).ok()?;
    let groups = v["groups"].as_array()?;
    let mut windows = Vec::new();
    for group in groups {
        let group_name = group["displayName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        let mut group_windows: Vec<PlanWindow> = buckets
            .iter()
            .filter_map(|b| parse_bucket(b, group_name.as_deref()))
            .collect();
        group_windows.sort_by_key(|w| w.span);
        windows.extend(group_windows);
    }
    (!windows.is_empty()).then_some(windows)
}

fn parse_bucket(bucket: &Value, group: Option<&str>) -> Option<PlanWindow> {
    if bucket["disabled"].as_bool() == Some(true) {
        return None;
    }
    let span = match bucket["window"].as_str()? {
        "5h" => PlanSpan::FiveHours,
        "weekly" => PlanSpan::SevenDays,
        _ => return None,
    };
    let remaining = bucket["remainingFraction"]
        .as_f64()
        .filter(|f| f.is_finite())?;
    let used_pct = ((1.0 - remaining) * 100.0).round().clamp(0.0, 100.0) as u16;
    // Zero-value timestamps (1970-01-01 or 0001-01-01) mean no reset is
    // scheduled.
    let resets_at_ms = bucket["resetTime"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.timestamp_millis())
        .filter(|&ms| ms > 0);
    Some(PlanWindow {
        span,
        used_pct,
        resets_at_ms,
        group: group.map(str::to_owned),
    })
}

/// Parses the first `major.minor.patch` version found in `agy --version`.
pub fn parse_cli_version(text: &str) -> Option<(u64, u64, u64)> {
    for token in text.split_whitespace() {
        let trimmed = token.trim_start_matches('v');
        let core = trimmed.split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(major), Ok(minor), Ok(patch)) = (a.parse(), b.parse(), c.parse()) {
            return Some((major, minor, patch));
        }
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn win(span: PlanSpan, used_pct: u16, resets_at_ms: Option<i64>, group: &str) -> PlanWindow {
        PlanWindow {
            span,
            used_pct,
            resets_at_ms,
            group: Some(group.to_owned()),
        }
    }

    #[test]
    fn parses_grouped_quota_summary_and_orders_spans_shortest_first() {
        let body = r#"{"groups":[{"displayName":"Gemini Models","description":"…","buckets":[{"bucketId":"gemini-weekly","displayName":"Weekly Limit Remaining","window":"weekly","remainingFraction":0.287038654088974,"resetTime":"2026-12-12T22:28:34Z"},{"bucketId":"gemini-5h","displayName":"Five Hour Limit Remaining","window":"5h","remainingFraction":0.9661855101585388,"resetTime":"2026-12-11T17:18:29Z"}]},{"displayName":"Claude and GPT models","buckets":[{"bucketId":"3p-weekly","window":"weekly","remainingFraction":1},{"bucketId":"3p-5h","window":"5h","remainingFraction":1}]}],"modelAvailabilities":{}}"#;
        let windows = parse(body).unwrap();
        assert_eq!(
            windows,
            vec![
                win(
                    PlanSpan::FiveHours,
                    3,
                    Some(1_797_009_509_000),
                    "Gemini Models"
                ),
                win(
                    PlanSpan::SevenDays,
                    71,
                    Some(1_797_114_514_000),
                    "Gemini Models"
                ),
                win(PlanSpan::FiveHours, 0, None, "Claude and GPT models"),
                win(PlanSpan::SevenDays, 0, None, "Claude and GPT models"),
            ]
        );
    }

    const NOW: i64 = 1_796_908_800_000; // 2026-12-10T13:20:00Z

    fn stored(token: &str, expiry: &str) -> String {
        json!({
            "token": {"access_token": token, "token_type": "Bearer", "refresh_token": "r", "expiry": expiry},
            "auth_method": "consumer",
            "id_token_email": "sam@example.com",
        })
        .to_string()
    }

    fn login(expiry: &str) -> Value {
        decode_login(&stored("tok", expiry)).unwrap()
    }

    #[test]
    fn a_login_is_read_from_plain_or_keyring_encoded_json_until_it_expires() {
        let login_of = |stored: &str, now| super::login_of(&decode_login(stored)?, now);
        let plain = stored("tok", "2026-12-10T15:20:00.5+02:00");
        let login = Login {
            access_token: "tok".into(),
            auth_method: "consumer".into(),
        };
        assert_eq!(login_of(&plain, NOW), None, "expires within the margin");
        assert_eq!(login_of(&plain, NOW - 120_000), Some(login));
        let encoded = format!(
            "{KEYRING_BASE64_PREFIX}{}\n",
            base64::engine::general_purpose::STANDARD.encode(stored("k", "2026-12-11T00:00:00Z"))
        );
        assert_eq!(login_of(&encoded, NOW).unwrap().access_token, "k");
        assert_eq!(login_of(&stored("", "2026-12-11T00:00:00Z"), NOW), None);
        assert_eq!(login_of(r#"{"token":{"access_token":"t"}}"#, NOW), None);
        assert_eq!(login_of("not json", NOW), None);
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn test_env(home: &Path) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("HOME".to_owned(), home.to_string_lossy().into_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ])
    }

    const QUOTA: &str = r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"window":"5h","remainingFraction":0.9}]}]}"#;

    #[test]
    fn fetch_asks_cloud_code_and_runs_agy_only_for_its_version() {
        let tmp = tempfile::tempdir().unwrap();
        let calls = tmp.path().join("calls.log");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\necho 1.6.0\n",
            calls.display()
        );
        let bin = write_script(tmp.path(), "agy", &script);
        let env = test_env(tmp.path());
        let mut state = State::default();
        let mut sent = Vec::new();
        let mut post = |r: &Request| {
            sent.push((r.method, r.body.clone(), r.access_token.clone()));
            assert!(r.user_agent.starts_with("antigravity/cli/1.6.0 ("));
            Some(match r.method {
                "loadCodeAssist" => r#"{"cloudaicompanionProject":"aicode-consumers"}"#.to_owned(),
                _ => QUOTA.to_owned(),
            })
        };
        let login = login("2026-12-11T00:00:00Z");
        let expected = Some(vec![win(PlanSpan::FiveHours, 10, None, "Gemini Models")]);

        assert_eq!(
            fetch_with(&bin, API, &env, &mut state, &login, NOW, &mut post),
            expected
        );
        // The version and the project are remembered.
        assert_eq!(
            fetch_with(&bin, API, &env, &mut state, &login, NOW, &mut post),
            expected
        );
        assert_eq!(
            sent,
            vec![
                (
                    "loadCodeAssist",
                    r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#.to_owned(),
                    "tok".to_owned()
                ),
                (
                    "retrieveUserQuotaSummary",
                    r#"{"project":"aicode-consumers"}"#.to_owned(),
                    "tok".to_owned()
                ),
                (
                    "retrieveUserQuotaSummary",
                    r#"{"project":"aicode-consumers"}"#.to_owned(),
                    "tok".to_owned()
                ),
            ]
        );
        // agy itself only ever printed its version: no session, so none of
        // its MCP servers started.
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "--version\n");
    }

    #[test]
    fn the_file_store_is_read_from_the_profiles_home() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(tmp.path());
        // Forces the file store, as over SSH, so the host keychain is not
        // consulted.
        env.insert("SSH_TTY".into(), "/dev/ttys001".into());
        // A transcript store elsewhere moves neither the credentials nor the
        // config.
        env.insert(
            chasm_history::agy::STORE_ENV.to_owned(),
            "/tmp/demo-agy-store".to_owned(),
        );
        assert_eq!(stored_login(&env), Stored::Absent);
        let token = tmp
            .path()
            .join(".gemini/antigravity-cli/antigravity-oauth-token");
        assert_eq!(oauth_token_path(tmp.path()), token);
        assert_eq!(
            chasm_model::Harness::Agy
                .config_dir_from_env(&env, tmp.path())
                .join(TOKEN_FILE_NAME),
            token
        );
        std::fs::create_dir_all(token.parent().unwrap()).unwrap();
        std::fs::write(&token, "{\"token\":{}}").unwrap();
        assert_eq!(stored_login(&env), Stored::Login("{\"token\":{}}".into()));
    }

    /// A poller whose login and quota the test sets.
    struct Poller {
        poll: Sender<Poll>,
        global: Receiver<GlobalMsg>,
        login: std::sync::Arc<std::sync::Mutex<Stored>>,
        /// The windows a quota read finds, if it succeeds.
        windows: std::sync::Arc<std::sync::Mutex<Option<Vec<PlanWindow>>>>,
        fetches: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        gap: Duration,
    }

    const GAP: Duration = Duration::from_millis(200);

    fn signed_in(email: &str) -> Stored {
        Stored::Login(json!({"id_token_email": email}).to_string())
    }

    fn reading(email: &str, used_pct: u16) -> Reading {
        reading_windows(
            email,
            vec![win(PlanSpan::FiveHours, used_pct, None, "Gemini Models")],
        )
    }

    fn reading_windows(email: &str, windows: Vec<PlanWindow>) -> Reading {
        Reading {
            usage: PlanUsage { at_ms: 1, windows },
            account: Some(Account {
                email: email.into(),
                plan: None,
            }),
        }
    }

    impl Poller {
        fn new(login: Stored, quota: Option<u16>, gap: Duration) -> Self {
            Self::with_windows(
                login,
                quota.map(|used| vec![win(PlanSpan::FiveHours, used, None, "Gemini Models")]),
                gap,
            )
        }

        fn with_windows(login: Stored, windows: Option<Vec<PlanWindow>>, gap: Duration) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::{Arc, Mutex};
            let (global_tx, global) = channel();
            let (poll, poll_rx) = channel();
            let login = Arc::new(Mutex::new(login));
            let windows = Arc::new(Mutex::new(windows));
            let fetches = Arc::new(AtomicUsize::new(0));
            let (logins, quotas, fetched) = (login.clone(), windows.clone(), fetches.clone());
            thread::spawn(move || {
                run_loop(
                    &global_tx,
                    &poll_rx,
                    Duration::from_secs(60),
                    gap,
                    |_| logins.lock().unwrap().clone(),
                    |_, _, _| {
                        fetched.fetch_add(1, Ordering::SeqCst);
                        quotas.lock().unwrap().clone()
                    },
                );
            });
            Self {
                poll,
                global,
                login,
                windows,
                fetches,
                gap,
            }
        }

        fn set_quota(&self, used: Option<u16>) {
            *self.windows.lock().unwrap() =
                used.map(|u| vec![win(PlanSpan::FiveHours, u, None, "Gemini Models")]);
        }

        fn set_windows(&self, windows: Option<Vec<PlanWindow>>) {
            *self.windows.lock().unwrap() = windows;
        }

        fn profile(&self, id: &str, kept: Option<Reading>) {
            let env = BTreeMap::from([("HOME".to_owned(), "/tmp/fake".to_owned())]);
            let msg = Poll::Profile {
                id: id.into(),
                env: Some(env),
                kept,
            };
            self.poll.send(msg).unwrap();
        }

        /// Asks for a read once the shortest gap has passed.
        fn now(&self) {
            if !self.gap.is_zero() {
                thread::sleep(self.gap + Duration::from_millis(20));
            }
            self.poll.send(Poll::Now).unwrap();
        }

        /// The next usage sent: its profile, windows and account, as they
        /// stand once both messages are in.
        fn next_windows(&self) -> (String, Option<Vec<PlanWindow>>, Option<String>) {
            let recv = || self.global.recv_timeout(Duration::from_secs(5)).unwrap();
            let (mut windows, mut email) = (None, None);
            let mut of = String::new();
            for (ix, msg) in [recv(), recv()].into_iter().enumerate() {
                match msg {
                    GlobalMsg::PlanUsage { profile, usage, .. } => {
                        // Cleared before the account changes, set after.
                        assert_eq!(ix == 0, usage.is_none());
                        windows = usage.map(|u| u.windows);
                        of = profile;
                    }
                    GlobalMsg::Account { account, .. } => email = account.map(|a| a.email),
                    _ => panic!("unexpected GlobalMsg"),
                }
            }
            (of, windows, email)
        }

        /// The next usage sent: its profile, percentage and account, as
        /// they stand once both messages are in.
        fn next(&self) -> (String, Option<u16>, Option<String>) {
            let (of, windows, email) = self.next_windows();
            (of, windows.map(|w| w[0].used_pct), email)
        }

        fn is_quiet(&self) -> bool {
            self.global
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        }

        fn fetches(&self) -> usize {
            self.fetches.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn sent(
        profile: &str,
        used: Option<u16>,
        email: Option<&str>,
    ) -> (String, Option<u16>, Option<String>) {
        (profile.into(), used, email.map(Into::into))
    }

    #[test]
    fn poller_republishes_on_profile_switch_and_clears_on_sign_out() {
        let sam = Some("sam@example.com");
        let p = Poller::new(signed_in("sam@example.com"), Some(42), GAP);
        p.profile("a", None);
        assert_eq!(p.next(), sent("a", None, sam));
        assert_eq!(p.next(), sent("a", Some(42), sam));

        // Switching to another profile with the same environment within the
        // gap publishes the reading again without another fetch.
        p.profile("b", None);
        assert_eq!(p.next(), sent("b", Some(42), sam));
        assert_eq!(p.fetches(), 1);

        *p.login.lock().unwrap() = Stored::Absent;
        p.now();
        assert_eq!(p.next(), sent("b", None, None));
        assert_eq!(p.fetches(), 1);

        *p.login.lock().unwrap() = signed_in("sam@example.com");
        p.set_quota(Some(55));
        p.now();
        assert_eq!(p.next(), sent("b", Some(55), sam));
    }

    #[test]
    fn a_kept_reading_stands_in_until_a_fresh_one_or_another_account() {
        let sam = Some("sam@example.com");
        // The quota can't be read, as with an expired access token.
        let p = Poller::new(signed_in("sam@example.com"), None, Duration::ZERO);
        p.profile("a", Some(reading("sam@example.com", 30)));
        assert_eq!(p.next(), sent("a", Some(30), sam));
        assert!(p.is_quiet());

        p.set_quota(Some(42));
        p.now();
        assert_eq!(p.next(), sent("a", Some(42), sam));

        // Another account signed in, whose quota can't be read yet.
        *p.login.lock().unwrap() = signed_in("kim@example.com");
        p.set_quota(None);
        p.now();
        assert_eq!(p.next(), sent("a", None, Some("kim@example.com")));
    }

    #[test]
    fn a_kept_reading_of_another_account_or_no_login_is_cleared() {
        let kept = || Some(reading("sam@example.com", 30));
        let p = Poller::new(signed_in("kim@example.com"), None, GAP);
        p.profile("a", kept());
        assert_eq!(p.next(), sent("a", None, Some("kim@example.com")));

        let p = Poller::new(Stored::Absent, None, GAP);
        p.profile("a", kept());
        assert_eq!(p.next(), sent("a", None, None));

        // A login that names no account may be anyone's.
        let p = Poller::new(Stored::Login("{}".into()), None, GAP);
        p.profile("a", kept());
        assert_eq!(p.next(), sent("a", None, None));
    }

    #[test]
    fn a_kept_reading_waits_for_a_login_that_cannot_be_read() {
        let p = Poller::new(Stored::Locked, None, Duration::ZERO);
        p.profile("a", Some(reading("sam@example.com", 30)));
        assert!(p.is_quiet());
        *p.login.lock().unwrap() = Stored::Login("{\"id_tok".into());
        p.now();
        assert!(p.is_quiet());
        *p.login.lock().unwrap() = signed_in("sam@example.com");
        p.now();
        assert_eq!(p.next(), sent("a", Some(30), Some("sam@example.com")));
    }

    #[test]
    fn one_point_drop_in_the_same_period_holds_the_shown_figure_including_across_restarts() {
        let reset_5h = 1_798_665_078_000;
        let reset_7d = 1_798_928_914_000;
        let windows =
            |five: (u16, Option<i64>), week: (u16, Option<i64>), third: (u16, Option<i64>)| {
                vec![
                    win(PlanSpan::FiveHours, five.0, five.1, "Gemini Models"),
                    win(PlanSpan::SevenDays, week.0, week.1, "Gemini Models"),
                    win(
                        PlanSpan::SevenDays,
                        third.0,
                        third.1,
                        "Claude and GPT models",
                    ),
                ]
            };
        let pcts = |p: &Poller| -> Vec<u16> {
            p.next_windows()
                .1
                .unwrap()
                .into_iter()
                .map(|w| w.used_pct)
                .collect()
        };

        let p = Poller::with_windows(
            signed_in("sam@example.com"),
            Some(windows(
                (16, Some(reset_5h)),
                (63, Some(reset_7d)),
                (20, Some(reset_7d)),
            )),
            Duration::ZERO,
        );
        p.profile("a", None);
        assert_eq!(p.next_windows().1, None);
        assert_eq!(pcts(&p), vec![16, 63, 20]);

        // 1-point drop with exact reset time and with a few seconds of wobble
        // holds the shown figure; a rise and a 2-point drop show at once.
        p.set_windows(Some(windows(
            (15, Some(reset_5h + 5_000)),
            (62, Some(reset_7d - 5_000)),
            (18, Some(reset_7d)),
        )));
        p.now();
        assert_eq!(pcts(&p), vec![16, 63, 18]);

        // Slow real decrease: comparing against the shown 63 (not the raw 62)
        // lets 61 through once it is 2 points below 63; a rise shows at once.
        p.set_windows(Some(windows(
            (17, Some(reset_5h)),
            (61, Some(reset_7d)),
            (17, Some(reset_7d)),
        )));
        p.now();
        assert_eq!(pcts(&p), vec![17, 61, 18]);

        // A new reset period shows even a 1-point drop at once, and a cleared
        // reset time (None) is also a new period.
        p.set_windows(Some(windows(
            (16, Some(reset_5h + PlanSpan::FiveHours.duration_ms())),
            (60, Some(reset_7d + PlanSpan::SevenDays.duration_ms())),
            (17, None),
        )));
        p.now();
        assert_eq!(pcts(&p), vec![16, 60, 17]);

        // Another group's higher value doesn't hold a different group's drop.
        p.set_windows(Some(vec![win(
            PlanSpan::SevenDays,
            59,
            Some(reset_7d + PlanSpan::SevenDays.duration_ms()),
            "Claude and GPT models",
        )]));
        p.now();
        assert_eq!(pcts(&p), vec![59]);

        // Across a restart, the kept reading still holds a 1-point drop.
        let kept = reading_windows(
            "sam@example.com",
            vec![win(
                PlanSpan::SevenDays,
                63,
                Some(reset_7d),
                "Gemini Models",
            )],
        );
        let restarted = Poller::with_windows(
            signed_in("sam@example.com"),
            Some(vec![win(
                PlanSpan::SevenDays,
                62,
                Some(reset_7d),
                "Gemini Models",
            )]),
            Duration::ZERO,
        );
        restarted.profile("a", Some(kept));
        assert_eq!(pcts(&restarted), vec![63]);
        assert_eq!(pcts(&restarted), vec![63]);
    }

    #[test]
    fn holding_does_not_cross_accounts_or_unnamed_logins() {
        let reset = 1_798_928_914_000;
        let weekly = |used| vec![win(PlanSpan::SevenDays, used, Some(reset), "Gemini Models")];

        // Switching accounts shows the new account's figure at once, even 1
        // point lower with the same reset time.
        let p = Poller::with_windows(
            signed_in("sam@example.com"),
            Some(weekly(63)),
            Duration::ZERO,
        );
        p.profile("a", None);
        assert_eq!(p.next(), sent("a", None, Some("sam@example.com")));
        assert_eq!(p.next(), sent("a", Some(63), Some("sam@example.com")));

        *p.login.lock().unwrap() = signed_in("kim@example.com");
        p.set_windows(Some(weekly(62)));
        p.now();
        assert_eq!(p.next(), sent("a", None, Some("kim@example.com")));
        assert_eq!(p.next(), sent("a", Some(62), Some("kim@example.com")));

        // Across a restart with another account signed in, the kept reading
        // does not hold the new account's figure.
        let kept = reading_windows("sam@example.com", weekly(63));
        let restarted = Poller::with_windows(
            signed_in("kim@example.com"),
            Some(weekly(62)),
            Duration::ZERO,
        );
        restarted.profile("a", Some(kept));
        assert_eq!(restarted.next(), sent("a", None, Some("kim@example.com")));
        assert_eq!(
            restarted.next(),
            sent("a", Some(62), Some("kim@example.com"))
        );

        // A login naming no account never holds a drop against an earlier read.
        let anon =
            Poller::with_windows(Stored::Login("{}".into()), Some(weekly(63)), Duration::ZERO);
        anon.profile("a", None);
        assert_eq!(anon.next(), sent("a", None, None));
        assert_eq!(anon.next(), sent("a", Some(63), None));
        anon.set_windows(Some(weekly(62)));
        anon.now();
        assert_eq!(anon.next(), sent("a", Some(62), None));
    }
}
