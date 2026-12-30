//! Devices: devices that chasmd owns and leases to worktrees.
//!
//! A worktree's device is a *clone* of a *base*: a simulator booted once,
//! set up and shut down, which nothing uses. Clones take seconds to make
//! and to boot, and share the base's disk blocks until they write. All are
//! in a device set of Chasm's own, away from the user's simulators.
//!
//! - [`sim`] is what is needed of simulators, [`simctl`] the real ones and
//!   [`fake`] pretended ones.
//! - [`store`] records what chasmd made. It deletes nothing else.
//! - [`core`] decides who has which device and what runs.
//! - [`builds`] finds the projects that are for devices.
//! - [`copies`] keeps simulators that are being copied as they are.
//! - [`runs`] keeps a device's shim running and follows it.
//! - [`hold`] says who may change a device that somebody has control of.
//!
//! `simctl clone` makes simulators that use files of the one they were
//! cloned from; [`detach`] ends that. A device that still does is refused
//! after every boot.
//!
//! Devices run without the system services few apps need ([`slim`]), and
//! as many run as the machine has memory for ([`memory`]).
//!
//! With `devices.enabled` off, nothing here looks at a simulator,
//! except to shut down those chasmd booted before it was turned off, and to
//! delete those the user has it delete or whose worktree is removed.

#[cfg(any(target_os = "macos", all(test, unix)))]
mod android;
mod asks;
mod builds;
mod cleanup;
mod copies;
mod core;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod detach;
mod drive;
#[cfg(any(test, debug_assertions))]
mod fake;
mod hold;
mod lifecycle;
mod memory;
mod probe;
mod reset;
mod runs;
mod screen;
mod scrub;
mod sim;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod simctl;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod slim;
mod snapshot;
mod store;
#[cfg(all(test, unix))]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use chasm_core::channel::ChannelPaths;
use chasm_device_protocol::Actor;
use chasm_model::{ActionId, SessionId};
use chasm_protocol::{
    Action, Created, DeviceCall, DeviceCommand, DeviceDone, DevicePlatform, DeviceProblem,
    DeviceReport, DeviceUse, Rejection, SubId, WorktreeRef,
};
use rusqlite::{Connection, OptionalExtension};

use self::core::{Core, Timings, internal, problem};
use self::sim::{DriverRegistry, Kind, Runtime};
use self::slim::Profile;
use self::store::Base;
pub(crate) use self::store::{awaits_control, with_side_chats};
use crate::publish::out::Conn;
use crate::{Shared, now_ms};

/// Names the script of a pretended device (`chasm_device_shim::fake`), for
/// tests and demos: devices are then made up, and every one follows it.
/// Debug builds only.
pub const SCRIPT_ENV: &str = "CHASM_DEVICE_SCRIPT";

/// How many milliseconds the user keeps control of a device nobody shows,
/// for tests and demos. Debug builds only.
pub const AWAY_ENV: &str = "CHASM_DEVICE_AWAY_MS";

/// How long devices get to shut down with a channel that goes away.
const END: Duration = Duration::from_secs(60);

/// The devices of a channel.
pub(crate) struct Devices {
    core: Arc<Core>,
}

impl Devices {
    pub fn new(paths: &ChannelPaths, epoch: u64) -> Result<Self, String> {
        let script = (cfg!(debug_assertions))
            .then(|| std::env::var_os(SCRIPT_ENV))
            .flatten()
            .map(PathBuf::from);
        let db = Connection::open(paths.data_dir.join(crate::db::DB_FILE))
            .and_then(|db| {
                db.busy_timeout(Duration::from_secs(5))?;
                crate::db::tune(&db, 256, Some(crate::db::JOURNAL_SIZE_LIMIT))?;
                Ok(db)
            })
            .map_err(|e| format!("cannot open the database for devices: {e}"))?;
        // Without it, what was booted before counts as stopped by a restart
        // of the machine, which is no reason for chasmd not to start.
        let boot = chasm_run::procs::boot_session_uuid().unwrap_or_else(|e| {
            eprintln!("chasmd: cannot read the boot's ID: {e}");
            ulid::Ulid::generate().to_string()
        });
        let drivers = drivers(paths, script.is_some());
        let shims = runs::Shims::new(paths.clone(), epoch, script);
        Ok(Self {
            core: Core::new(drivers, shims, boot, db, Timings::default()),
        })
    }

    /// Takes up what an earlier chasmd left and begins to serve requests.
    pub fn start(&self, config: &chasm_config::Devices, shared: Weak<Shared>) {
        let _ = self.core.teller.set(asks::teller(shared.clone()));
        let _ = self.core.who.set(hold::who(shared));
        self.configure(config);
        let core = self.core.clone();
        thread::spawn(move || core.manage());
    }

    pub fn configure(&self, config: &chasm_config::Devices) {
        self.core
            .configure(turned_on(config), config.max.map(Into::into));
    }

    pub fn changed(&self) {
        self.core.changed();
    }

    /// Leaves the devices running for the next chasmd.
    pub fn leave(&self) {
        self.core.leave();
    }

    /// Shuts every device down.
    pub fn end(&self) {
        self.core.end(END);
    }

    pub fn subscribe(&self, conn: Arc<Conn>, sub: SubId) {
        self.core.subscribe(conn, sub);
    }

    pub fn unsubscribe(&self, conn: u64, sub: SubId) {
        self.core.unsubscribe(conn, sub);
    }

    pub fn closed(&self, conn: u64) {
        self.core.closed(conn);
    }

    /// `session` moved away from the worktree at `path`.
    pub fn session_left(&self, path: &Path, session: SessionId) {
        self.core
            .session_left(&path.to_string_lossy(), &session.to_string());
    }

    /// The worktree at `path` is gone, and its device goes with it. One
    /// restored there gets a new device.
    pub fn worktree_gone(&self, path: &Path) {
        self.core.forget_worktree(&path.to_string_lossy());
        self.core.wind_down();
    }
}

/// Whether there are devices here. A server has none, whatever its config
/// says: only the app on the same machine can show one.
pub(crate) fn turned_on(config: &chasm_config::Devices) -> bool {
    config.enabled && !crate::remote::on_server()
}

fn drivers(paths: &ChannelPaths, _pretend: bool) -> DriverRegistry {
    #[cfg(debug_assertions)]
    if _pretend {
        return DriverRegistry::new(Arc::new(fake::Fake::kept_in(&paths.data_dir)));
    }
    let drivers = DriverRegistry::new(Arc::new(simctl::Simctl::new(simctl::device_set(
        &paths.data_dir,
    ))));
    #[cfg(target_os = "macos")]
    let drivers = {
        let mut drivers = drivers;
        drivers.register(Arc::new(android::AndroidDriver::new(&paths.data_dir)));
        drivers
    };
    drivers
}

/// Carries out [`Action::Device`].
pub(crate) fn act(
    shared: &Arc<Shared>,
    _: ActionId,
    action: &Action,
) -> Result<Option<Created>, Rejection> {
    let Action::Device(call) = action else {
        unreachable!("routed here")
    };
    if call.from.is_some() {
        agent_may(&call.command).map_err(Rejection::Device)?;
    }
    let worktree = whose(shared, call.worktree.as_ref(), call.from).map_err(Rejection::Device)?;
    let profile = match (&call.command, &worktree) {
        (DeviceCommand::Open { .. }, Some(worktree)) => {
            profile_for(shared, worktree).map_err(Rejection::Device)?
        }
        _ => Profile::Stock,
    };
    carry_out(&shared.devices.core, call, worktree, &profile)
        .map(|done| Some(Created::Device(done)))
        .map_err(Rejection::Device)
}

/// Looks at or acts on a worktree's device. `gone` is set once nobody waits
/// for the answer.
pub(crate) fn drive(shared: &Arc<Shared>, used: &DeviceUse, gone: &AtomicBool) -> DeviceReport {
    let worktree = match worktree_of(shared, used.worktree.as_ref(), used.from) {
        Ok(worktree) => worktree,
        Err(p) => return drive::unusable(p),
    };
    let actor = match used.from {
        None => Actor::User,
        Some(session) => Actor::Agent {
            session: session.to_string(),
            turn: crate::report::turn(shared, session).map(|t| format!("{}.{}", t.run.0, t.n)),
        },
    };
    let wants_probe = used.verb.launches()
        || matches!(
            used.verb,
            chasm_protocol::DeviceVerb::Inspect {}
                | chasm_protocol::DeviceVerb::Source { .. }
                | chasm_protocol::DeviceVerb::Look { source: true, .. }
        );
    let probe = wants_probe && probes(shared, &worktree);
    drive::run(
        &shared.devices.core,
        &drive::Asked {
            worktree: &worktree,
            actor,
            verb: &used.verb,
            probe,
            gone,
        },
    )
}

/// The services the worktree's project has its devices run with.
fn profile_for(shared: &Shared, worktree: &WorktreeRef) -> Result<Profile, DeviceProblem> {
    settings(shared, worktree).map(|devices| Profile::of(&devices))
}

/// Whether the worktree's project has its apps launched so that they tell
/// where their views come from. Not if its settings can't be read: they may
/// say so.
fn probes(shared: &Shared, worktree: &WorktreeRef) -> bool {
    settings(shared, worktree).is_ok_and(|devices| devices.probe)
}

/// How the worktree's project has its devices set up.
fn settings(
    shared: &Shared,
    worktree: &WorktreeRef,
) -> Result<chasm_config::worktree::Devices, DeviceProblem> {
    let root: Option<String> = (shared.db())
        .query_row(
            "SELECT root FROM projects WHERE project_id = ?1",
            [&worktree.project.0],
            |r| r.get(0),
        )
        .optional()
        .map_err(internal)?;
    let path = Path::new(&worktree.path);
    let main = root.as_deref().map_or(path, Path::new);
    let defaults = &shared.settings.config().worktree.defaults;
    let selected = chasm_worktree::config::current(path, path, main, defaults).map_err(|e| {
        problem(
            format!("the project's settings can't be read: {e}"),
            "Fix them and open the device again",
        )
    })?;
    Ok(selected.project.devices)
}

fn no_worktree() -> DeviceProblem {
    problem("no worktree was named", "Run the command in one")
}

/// The worktree a request is about, which has to be about one.
fn worktree_of(
    shared: &Shared,
    asked: Option<&WorktreeRef>,
    from: Option<SessionId>,
) -> Result<WorktreeRef, DeviceProblem> {
    whose(shared, asked, from)?.ok_or_else(no_worktree)
}

/// The worktree a request is about: any for the user, its own for an agent.
fn whose(
    shared: &Shared,
    asked: Option<&WorktreeRef>,
    from: Option<SessionId>,
) -> Result<Option<WorktreeRef>, DeviceProblem> {
    let Some(session) = from else {
        return Ok(asked.cloned());
    };
    let own = crate::layout::owner_of(shared, session).map_err(internal)?;
    reached(asked, own).map(Some)
}

/// The worktree an agent whose own is `own` reaches when it asks for
/// `asked`.
fn reached(
    asked: Option<&WorktreeRef>,
    own: Option<WorktreeRef>,
) -> Result<WorktreeRef, DeviceProblem> {
    let Some(own) = own else {
        return Err(problem("this agent works in no worktree Chasm knows", ""));
    };
    match asked {
        Some(asked) if asked.path != own.path => Err(problem(
            "an agent can use only its own worktree's device",
            "Leave the worktree out",
        )),
        _ => Ok(own),
    }
}

/// Whether an agent may ask for `command` at all.
fn agent_may(command: &DeviceCommand) -> Result<(), DeviceProblem> {
    match command {
        DeviceCommand::RefreshBase { .. } | DeviceCommand::DeleteBase { .. } => Err(problem(
            "an agent can't refresh or delete a base, since other worktrees' devices are made from them",
            "Ask the user to do it",
        )),
        DeviceCommand::DeclineAsk {} => Err(problem("the user answers what an agent asks", "")),
        DeviceCommand::Open { .. }
        | DeviceCommand::Close { .. }
        | DeviceCommand::Install { .. }
        | DeviceCommand::ResetApp { .. }
        | DeviceCommand::AddBase { .. } => Ok(()),
    }
}

/// Whether `command` only deletes what Chasm made. That is possible while
/// devices are off, or whoever turned them off couldn't free the disk.
fn only_deletes(command: &DeviceCommand) -> bool {
    matches!(
        command,
        DeviceCommand::Close { delete: true } | DeviceCommand::DeleteBase { .. }
    )
}

fn carry_out(
    core: &Arc<Core>,
    call: &DeviceCall,
    worktree: Option<WorktreeRef>,
    profile: &Profile,
) -> Result<DeviceDone, DeviceProblem> {
    if !core.enabled() && !only_deletes(&call.command) {
        return Err(core::turned_off());
    }
    let done = perform(core, call, worktree, profile)?;
    core.wind_down();
    Ok(done)
}

fn perform(
    core: &Arc<Core>,
    call: &DeviceCall,
    worktree: Option<WorktreeRef>,
    profile: &Profile,
) -> Result<DeviceDone, DeviceProblem> {
    let worktree = || worktree.clone().ok_or_else(no_worktree);
    let session = call.from.map(|s| s.to_string());
    let session = session.as_deref();
    let permit = || {
        let worktree = worktree()?;
        Ok::<_, DeviceProblem>(core.permit(&worktree.path, session)?)
    };
    let done = |id: String| DeviceDone {
        id,
        ..DeviceDone::default()
    };
    match &call.command {
        DeviceCommand::Open { base, platform } => {
            let worktree = worktree()?;
            let base = base_for(core, &worktree, base.as_deref(), *platform)?;
            core.open(&worktree, base.as_ref(), session, profile)
                .map(done)
        }
        DeviceCommand::Close { delete } => {
            let _permit = permit()?;
            core.close(&worktree()?.path, *delete).map(done)
        }
        DeviceCommand::Install { app } => {
            let app = Path::new(app);
            let _permit = permit()?;
            let (id, bundle) = core.using(&worktree()?.path, session, |driver, udid, _| {
                driver.validate_app(app)?;
                driver.install(udid, app).map_err(|e| e.problem())
            })?;
            Ok(DeviceDone {
                bundle: Some(bundle),
                ..done(id)
            })
        }
        DeviceCommand::ResetApp { bundle } => {
            check_bundle(bundle)?;
            let _permit = permit()?;
            let (id, ()) = core.using(&worktree()?.path, session, |driver, udid, _| {
                driver.reset_app(udid, bundle).map_err(|e| e.problem())
            })?;
            Ok(DeviceDone {
                bundle: Some(bundle.clone()),
                ..done(id)
            })
        }
        DeviceCommand::AddBase {
            platform,
            model,
            system,
            apps,
        } => {
            let base = add_base(
                core,
                platform.unwrap_or_default(),
                model.as_deref(),
                system.as_deref(),
                apps,
            )?;
            core.ask_base(&base.id, false)?;
            Ok(done(base.id))
        }
        DeviceCommand::RefreshBase { base } => {
            core.ask_base(base, true).map(|()| done(base.clone()))
        }
        DeviceCommand::DeleteBase { base } => core.delete_base(base).map(|()| done(base.clone())),
        DeviceCommand::DeclineAsk {} => core.decline_ask(&worktree()?.path).map(done),
    }
}

/// A bundle ID is given to simctl among its options.
fn check_bundle(bundle: &str) -> Result<(), DeviceProblem> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
    if !bundle.is_empty() && !bundle.starts_with('-') && bundle.bytes().all(plain) {
        Ok(())
    } else {
        Err(problem(
            format!("{bundle:?} isn't a bundle ID"),
            "Give one such as com.example.App",
        ))
    }
}

fn check_env(env: &BTreeMap<String, String>) -> Result<(), DeviceProblem> {
    let plain = |k: &str| !k.is_empty() && !k.contains(['=', '\0']);
    match (env.iter()).find(|(k, v)| !plain(k) || v.contains('\0')) {
        None => Ok(()),
        Some((k, _)) => Err(problem(
            format!("{k:?} can't be an environment variable"),
            "",
        )),
    }
}

/// The base to make the worktree's device from: the one asked for, the one
/// it has, the one used last, or a new one. `None` if its device has a
/// simulator, and the base that was made from is gone.
fn base_for(
    core: &Core,
    worktree: &WorktreeRef,
    asked: Option<&str>,
    platform: Option<DevicePlatform>,
) -> Result<Option<Base>, DeviceProblem> {
    let (device, bases) = {
        let db = core.db();
        (
            store::of_worktree(&db, &worktree.path).map_err(internal)?,
            store::bases(&db).map_err(internal)?,
        )
    };
    let target = platform
        .or_else(|| asked.and_then(|id| bases.iter().find(|b| b.id == id).map(|b| b.platform)))
        .or_else(|| device.as_ref().map(|d| d.platform))
        .unwrap_or_else(|| default_platform(core, worktree));
    if device
        .as_ref()
        .is_some_and(|d| d.platform != target && d.sim.name.is_some())
    {
        return Err(problem(
            "this worktree already has a device on another platform",
            "Delete it first with `chasm device close --delete`",
        ));
    }
    core.drivers.get(target).map_err(|e| e.problem())?;
    let bases: Vec<_> = bases.into_iter().filter(|b| b.platform == target).collect();
    let find = |id: &str| bases.iter().find(|b| b.id == id).cloned();
    if let Some(asked) = asked {
        let base = find(asked).ok_or_else(core::no_base)?;
        if let Some(device) = &device
            && device.base != base.id
            && device.sim.name.is_some()
        {
            return Err(problem(
                format!(
                    "the worktree's device is an {} with {}",
                    device.model, device.system
                ),
                "Delete it first with `chasm device close --delete`",
            ));
        }
        return Ok(Some(base));
    }
    if let Some(device) = &device {
        if let Some(base) = find(&device.base) {
            return Ok(Some(base));
        }
        // One that has its simulator needs no base.
        if device.sim.udid.is_some() {
            return Ok(None);
        }
    }
    match bases.iter().max_by_key(|b| b.used_ms) {
        Some(base) => Ok(Some(base.clone())),
        None => add_base(core, target, None, None, &[]).map(Some),
    }
}

fn default_platform(core: &Core, worktree: &WorktreeRef) -> DevicePlatform {
    use DevicePlatform::{Android, Ios};
    if core.drivers.get(Android).is_err() {
        return Ios;
    }
    let detected = core
        .project_platforms()
        .into_iter()
        .find(|p| p.project == worktree.project);
    let installed = |p| {
        let known = core
            .state()
            .platforms
            .get(&p)
            .and_then(|s| s.installed.as_ref().map(|v| !v.is_empty()));
        known.unwrap_or_else(|| {
            core.drivers
                .get(p)
                .and_then(|driver| driver.runtimes())
                .is_ok_and(|r| !r.is_empty())
        })
    };
    match (installed(Ios), installed(Android)) {
        (false, true) => Android,
        (true, false) => Ios,
        _ if detected.is_some_and(|project| project.platforms == [Android]) => Android,
        _ => Ios,
    }
}

/// The base of a model, a system and apps, recorded now if there is none.
fn add_base(
    core: &Core,
    platform: DevicePlatform,
    model: Option<&str>,
    system: Option<&str>,
    apps: &[String],
) -> Result<Base, DeviceProblem> {
    let driver = core.drivers.get(platform).map_err(|e| e.problem())?;
    for app in apps {
        driver.validate_app(Path::new(app))?;
    }
    let runtimes = driver.runtimes();
    core.note_installed(platform, &runtimes);
    let runtimes = runtimes.map_err(|e| e.problem())?;
    let (model, system) = pick(platform, &runtimes, model, system)?;
    let db = core.db();
    let same = |b: &Base| {
        b.platform == platform
            && b.apps == apps
            && b.model_id == model.id
            && b.system_id == system.id
    };
    if let Some(base) = store::bases(&db).map_err(internal)?.into_iter().find(same) {
        return Ok(base);
    }
    let base = Base {
        platform,
        id: ulid::Ulid::generate().to_string(),
        model: model.name.clone(),
        model_id: model.id.clone(),
        system: system.name.clone(),
        system_id: system.id.clone(),
        apps: apps.to_vec(),
        sim: Default::default(),
        prepared_ms: None,
        asked_ms: None,
        used_ms: now_ms(),
        problem: None,
    };
    store::add_base(&db, &base).map_err(internal)?;
    Ok(base)
}

/// The model and system named, by default the newest plain iPhone on the
/// newest system.
fn pick<'a>(
    platform: DevicePlatform,
    runtimes: &'a [Runtime],
    model: Option<&str>,
    system: Option<&str>,
) -> Result<(&'a Kind, &'a Kind), DeviceProblem> {
    let is = |kind: &Kind, asked: &str| kind.name.eq_ignore_ascii_case(asked) || kind.id == asked;
    let names = |kinds: &mut dyn Iterator<Item = &Kind>| {
        let names: Vec<_> = kinds.map(|k| k.name.as_str()).collect();
        names.join(", ")
    };
    let has = |r: &&Runtime| model.is_none_or(|m| r.models.iter().any(|k| is(k, m)));
    let runtime = match system {
        Some(asked) => {
            let number = match platform {
                DevicePlatform::Ios => format!("iOS {asked}"),
                DevicePlatform::Android => format!("Android {asked}"),
            };
            let found = runtimes
                .iter()
                .find(|r| is(&r.system, asked) || is(&r.system, &number))
                .or_else(|| {
                    if platform != DevicePlatform::Android {
                        return None;
                    }
                    // Images are ordered with the default tag last for each API.
                    runtimes.iter().rfind(|r| {
                        let name = r.system.name.split(" (").next().unwrap();
                        let api = r
                            .system
                            .id
                            .split(';')
                            .nth(1)
                            .and_then(|s| s.strip_prefix("android-"));
                        name.eq_ignore_ascii_case(asked)
                            || name.eq_ignore_ascii_case(&number)
                            || api.is_some_and(|n| {
                                n == asked || format!("API {n}").eq_ignore_ascii_case(asked)
                            })
                    })
                });
            found.ok_or_else(|| {
                problem(
                    format!("{asked} isn't installed"),
                    format!(
                        "Installed: {}",
                        names(&mut runtimes.iter().map(|r| &r.system))
                    ),
                )
            })?
        }
        None => match runtimes.iter().rfind(has).or(runtimes.last()) {
            Some(runtime) => runtime,
            None if platform == DevicePlatform::Android => {
                return Err(problem(
                    "no Android system image is installed",
                    "Install a system image with the Android SDK Manager",
                ));
            }
            None => {
                return Err(problem(
                    "no iOS Simulator is installed",
                    "Install one in Xcode's settings, under Components",
                ));
            }
        },
    };
    let model = match model {
        Some(asked) => runtime.models.iter().find(|k| is(k, asked)),
        None if platform == DevicePlatform::Android => runtime.models.first(),
        None => {
            let number = |k: &&Kind| k.name.strip_prefix("iPhone ")?.parse::<u32>().ok();
            let plain = runtime.models.iter().filter(|k| number(k).is_some());
            plain
                .max_by_key(number)
                .or_else(|| runtime.models.iter().find(|k| k.name.starts_with("iPhone")))
        }
    };
    let model = model.ok_or_else(|| {
        problem(
            format!("{} doesn't run on that model", runtime.system.name),
            format!("It runs on: {}", names(&mut runtime.models.iter())),
        )
    })?;
    Ok((model, &runtime.system))
}
