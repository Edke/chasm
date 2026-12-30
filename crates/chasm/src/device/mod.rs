//! `chasm device`: a worktree's iOS Simulator or Android Emulator.

mod build;
mod report;
mod verbs;

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chasm_core::channel::ChannelPaths;
use chasm_protocol::{
    ActResult, Action, Created, DeviceBaseState, DeviceCall, DeviceCommand, DeviceDone,
    DeviceInput, DeviceLink, DevicePhase, DevicePlatform, DevicePlatformStatus, DeviceProblem,
    DeviceRow, DeviceStep, DeviceWait, DevicesSnapshot, Topic, TopicSnapshot, WorktreeRef, ctl,
};

use crate::agent::address::{Agents, sessions_in};
use crate::chasmd::Chasmd;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Platform {
    Ios,
    Android,
}

impl From<Platform> for DevicePlatform {
    fn from(platform: Platform) -> Self {
        match platform {
            Platform::Ios => Self::Ios,
            Platform::Android => Self::Android,
        }
    }
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// List the devices of worktrees, what each is doing, and the queue
    #[command(visible_alias = "ls")]
    List {
        /// Print the whole state as JSON
        #[arg(long)]
        json: bool,
    },
    /// Give the worktree a device of its own and wait until it is ready.
    /// If no place is free it waits in a queue; `chasm device close`
    /// leaves it. The first one ever takes minutes, later ones seconds.
    Open {
        /// Platform to open (ios or android).
        #[arg(long)]
        platform: Option<Platform>,
        /// The base to make it from, by its ID from `chasm device bases`.
        /// Defaults to the one the worktree or else anyone used last.
        #[arg(long)]
        base: Option<String>,
        /// Return at once instead of waiting until it is ready
        #[arg(long)]
        no_wait: bool,
        #[command(flatten)]
        at: At,
    },
    /// Build the project here for the simulator or emulator, and print
    /// where the app is. With `devices.exact_lines` in `.chasm.yaml` each
    /// SwiftUI view then leads to its exact line
    Build(build::Args),
    /// Install an app built for the simulator or emulator, opening the device
    /// first if needed. `chasm device build` makes one.
    Install {
        /// The .app bundle or .apk file the build made
        app: PathBuf,
        #[command(flatten)]
        at: At,
    },
    /// Launch an installed app, ending the one that runs, and show its
    /// first screen. Opens the device first if needed.
    Launch {
        /// The app's bundle ID, such as com.example.App
        bundle: String,
        /// Set an environment variable for the app
        #[arg(long, value_name = "NAME=VALUE", value_parser = variable)]
        env: Vec<(String, String)>,
        /// Arguments for the app, after --
        #[arg(last = true)]
        args: Vec<String>,
        #[command(flatten)]
        until: verbs::Until,
        #[command(flatten)]
        at: At,
    },
    /// Clear an app's data and settings. On iOS what it put in the keychain
    /// stays; on Android `pm clear` also clears app Keystore entries.
    Reset {
        /// The app's bundle ID, such as com.example.App
        bundle: String,
        #[command(flatten)]
        at: At,
    },
    /// Shut the worktree's device down and give up its place, or leave the
    /// queue. What is installed stays for the next time.
    Close {
        /// Delete the device too, with everything on it. What was recorded of it
        /// stays
        #[arg(long)]
        delete: bool,
        #[command(flatten)]
        at: At,
    },
    #[command(flatten)]
    Use(verbs::Verb),
    /// List, add, refresh or delete the bases devices are made from.
    /// Agents may list and add; refresh and delete are for the user.
    Bases {
        #[command(subcommand)]
        command: Option<Bases>,
        /// Print the bases as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum Bases {
    /// Prepare a base: a simulator or emulator booted once and set up, which
    /// every device made from it starts as a copy of
    Add {
        /// Platform to prepare for (ios or android).
        #[arg(long)]
        platform: Option<Platform>,
        /// Such as "iPhone 18" or "Pixel 8". Defaults to the newest.
        #[arg(long = "device")]
        device_model: Option<String>,
        /// System version, such as "iOS 27.3" or "Android 15". Defaults to the newest installed.
        #[arg(long, conflicts_with_all = ["ios", "android"])]
        system: Option<String>,
        /// iOS version, such as 27.3 (alias for --platform ios --system).
        #[arg(long, conflicts_with_all = ["system", "android"])]
        ios: Option<String>,
        /// Android version or API level, such as 15 or 35 (alias for --platform android --system).
        #[arg(long, conflicts_with_all = ["system", "ios"])]
        android: Option<String>,
        /// An app (.app bundle or .apk file) every device made from it has. May be repeated.
        #[arg(long = "app", value_name = "APP")]
        app: Vec<PathBuf>,
    },
    /// Make a base anew, as after its apps changed (user only). Devices
    /// already made from it stay as they are.
    Refresh {
        /// Its ID from `chasm device bases`
        id: String,
    },
    /// Delete a base (user only). Devices already made from it stay.
    Delete {
        /// Its ID from `chasm device bases`
        id: String,
    },
}

#[derive(clap::Args)]
pub struct At {
    /// The worktree whose device to use. Defaults to the one here.
    #[arg(long, value_name = "PATH")]
    worktree: Option<PathBuf>,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
}

fn variable(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.to_owned(), value.to_owned())),
        _ => Err("expected NAME=VALUE".to_owned()),
    }
}

pub fn run(paths: &ChannelPaths, command: Command) -> Result<ExitCode> {
    if let Command::Build(args) = command {
        // Building needs no chasmd.
        return build::run(paths, args);
    }
    let mut cli = Cli::connect(paths)?;
    match command {
        Command::List { json } => {
            let snapshot = cli.snapshot()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
                return Ok(ExitCode::SUCCESS);
            }
            print!("{}", list(&snapshot));
        }
        Command::Open {
            platform,
            base,
            no_wait,
            at,
        } => {
            let worktree = cli.worktree(&at)?;
            let id = cli.open(&worktree, platform.map(Into::into), base)?;
            let row = if no_wait {
                cli.row(&id)?
            } else {
                cli.wait_ready(&id)?
            };
            if at.json {
                println!("{}", serde_json::to_string(&row)?);
            } else {
                let mark = match row.phase {
                    DevicePhase::Ready {} => report::mark(0),
                    _ => String::new(),
                };
                println!("{mark}{}", describe(&row));
                if let Some(off) = off(&row) {
                    println!("{off}");
                }
            }
        }
        Command::Install { app, at } => {
            let app = std::path::absolute(&app)?;
            let platform = validate_app(&app)?;
            let app = utf8(&app)?;
            let worktree = cli.worktree(&at)?;
            let done = cli.on_device(&worktree, Some(platform), DeviceCommand::Install { app })?;
            say(&at, &done, "Installed")?;
        }
        Command::Launch {
            bundle,
            env,
            args,
            until,
            at,
        } => {
            let worktree = cli.worktree(&at)?;
            cli.ready(&worktree)?;
            let input = DeviceInput::Launch {
                bundle,
                args,
                env: env.into_iter().collect::<BTreeMap<_, _>>(),
            };
            return cli.drive(&worktree, until.act(input), at.json, None);
        }
        Command::Build(_) => unreachable!("done above"),
        Command::Use(verb) => return verbs::run(&mut cli, verb),
        Command::Reset { bundle, at } => {
            let worktree = cli.worktree(&at)?;
            let done = cli.on_device(&worktree, None, DeviceCommand::ResetApp { bundle })?;
            say(&at, &done, "Reset")?;
        }
        Command::Close { delete, at } => {
            let worktree = cli.worktree(&at)?;
            let done = cli.call(Some(worktree), DeviceCommand::Close { delete })?;
            if at.json {
                println!("{}", serde_json::to_string(&done)?);
            } else {
                println!("{}", if delete { "Deleted" } else { "Closed" });
            }
        }
        Command::Bases { command, json } => bases(&mut cli, command, json)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn bases(cli: &mut Cli<'_>, command: Option<Bases>, json: bool) -> Result<()> {
    let command = match command {
        None => {
            let snapshot = cli.snapshot()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot.bases)?);
                return Ok(());
            }
            if snapshot.bases.is_empty() {
                check_on(&snapshot)?;
                println!("No bases. The first `chasm device open` makes one.");
            }
            for b in &snapshot.bases {
                let state = match &b.state {
                    DeviceBaseState::Unprepared {} => "not prepared".to_owned(),
                    DeviceBaseState::Queued { position, wait } => queued(*position, wait),
                    DeviceBaseState::Preparing { .. } => "being prepared".to_owned(),
                    DeviceBaseState::Ready { .. } => "ready".to_owned(),
                };
                let devices = match b.clones {
                    1 => "1 device".to_owned(),
                    n => format!("{n} devices"),
                };
                println!("{}  {}, {}  {state}  {devices}", b.id, b.model, b.system);
                for app in &b.apps {
                    println!("    {app}");
                }
                if let Some(p) = &b.problem {
                    println!("    {}", problem(p));
                }
            }
            return Ok(());
        }
        Some(Bases::Add {
            platform,
            device_model,
            system,
            ios,
            android,
            app,
        }) => {
            let (platform, system) = resolve_base_target(platform, system, ios, android)?;
            DeviceCommand::AddBase {
                platform,
                model: device_model,
                system,
                apps: (app.iter())
                    .map(|a| utf8(&std::path::absolute(a)?))
                    .collect::<Result<_>>()?,
            }
        }
        Some(Bases::Refresh { id }) => DeviceCommand::RefreshBase { base: id },
        Some(Bases::Delete { id }) => DeviceCommand::DeleteBase { base: id },
    };
    let done = cli.call(None, command)?;
    if json {
        println!("{}", serde_json::to_string(&done)?);
    } else {
        println!("{}", done.id);
    }
    Ok(())
}

fn utf8(path: &Path) -> Result<String> {
    let text = path.to_str().context("the path isn't UTF-8")?;
    Ok(text.to_owned())
}

fn say(at: &At, done: &DeviceDone, what: &str) -> Result<()> {
    if at.json {
        println!("{}", serde_json::to_string(done)?);
        return Ok(());
    }
    let bundle = done.bundle.as_deref().unwrap_or_default();
    println!("{}{what} {bundle}", report::mark(0));
    Ok(())
}

struct Cli<'a> {
    paths: &'a ChannelPaths,
    chasmd: Chasmd<'a>,
}

impl<'a> Cli<'a> {
    fn connect(paths: &'a ChannelPaths) -> Result<Self> {
        Ok(Cli {
            paths,
            chasmd: Chasmd::connect(paths)?,
        })
    }
}

impl Cli<'_> {
    fn snapshot(&mut self) -> Result<DevicesSnapshot> {
        match self.chasmd.snapshot(Topic::Devices {})? {
            TopicSnapshot::Devices { snapshot } => Ok(*snapshot),
            other => bail!(crate::unexpected("devices", other)),
        }
    }

    fn worktree(&self, at: &At) -> Result<WorktreeRef> {
        let named = at.worktree.clone();
        let named = named.or_else(|| {
            let here = std::env::var_os(chasm_core::WORKTREE_ENV)?;
            (!here.is_empty()).then(|| here.into())
        });
        let request = ctl::Request::ResolveTarget {
            worktree: named,
            caller: std::env::current_dir()?,
            launch: None,
        };
        match crate::request(self.paths, request)? {
            ctl::Response::TargetResolved { worktree, .. } => Ok(worktree),
            other => bail!(crate::unexpected("worktree", other)),
        }
    }

    fn call(
        &mut self,
        worktree: Option<WorktreeRef>,
        command: DeviceCommand,
    ) -> Result<DeviceDone> {
        let call = DeviceCall {
            worktree,
            from: crate::agent::me(),
            command,
        };
        match self.chasmd.act(Action::Device(call))? {
            ActResult::Done {
                created: Some(Created::Device(done)),
                ..
            } => Ok(done),
            ActResult::Rejected { reason } => {
                let why = crate::fmt::rejection(&reason);
                bail!("{}", self.named(why))
            }
            other => bail!(crate::unexpected("result", other)),
        }
    }

    /// `text` with the agents in it as other commands take them.
    fn named(&mut self, text: String) -> String {
        if sessions_in(&text).next().is_none() {
            return text;
        }
        match self.chasmd.index() {
            Ok(rows) => Agents::of(&rows).named(&text),
            Err(_) => text,
        }
    }

    fn open(
        &mut self,
        worktree: &WorktreeRef,
        platform: Option<DevicePlatform>,
        base: Option<String>,
    ) -> Result<String> {
        let done = self.call(
            Some(worktree.clone()),
            DeviceCommand::Open { base, platform },
        )?;
        Ok(done.id)
    }

    fn row(&mut self, id: &str) -> Result<DeviceRow> {
        let row = self.snapshot()?.devices.into_iter().find(|d| d.id == id);
        row.context("the device was deleted")
    }

    /// Runs `command` on the worktree's device, opened if it isn't.
    fn on_device(
        &mut self,
        worktree: &WorktreeRef,
        platform: Option<DevicePlatform>,
        command: DeviceCommand,
    ) -> Result<DeviceDone> {
        self.ready_for(worktree, platform)?;
        self.call(Some(worktree.clone()), command)
    }

    /// Opens the worktree's device if it isn't.
    fn ready(&mut self, worktree: &WorktreeRef) -> Result<()> {
        self.ready_for(worktree, None)
    }

    /// Opens the worktree's device if it isn't, requesting `platform` when
    /// opening on demand.
    fn ready_for(
        &mut self,
        worktree: &WorktreeRef,
        platform: Option<DevicePlatform>,
    ) -> Result<()> {
        let snapshot = self.snapshot()?;
        let row = snapshot.devices.iter().find(|d| d.worktree == *worktree);
        if !row.is_some_and(|r| r.phase == DevicePhase::Ready {}) {
            let id = self.open(worktree, platform, None)?;
            let row = self.wait_ready(&id)?;
            if let Some(off) = off(&row) {
                eprintln!("chasm: {off}");
            }
        }
        Ok(())
    }

    /// Waits until device `id`, which was opened, is ready, telling on
    /// stderr what it waits for.
    fn wait_ready(&mut self, id: &str) -> Result<DeviceRow> {
        let mut told = String::new();
        let (mut seen, mut since) = (String::new(), Instant::now());
        loop {
            let snapshot = self.snapshot()?;
            let row = snapshot.devices.iter().find(|d| d.id == id);
            let row = row.context("the device was deleted")?.clone();
            match &row.phase {
                DevicePhase::Ready {} => {
                    if let Some(p) = &row.problem {
                        eprintln!("chasm: {}", problem(p));
                    }
                    return Ok(row);
                }
                DevicePhase::Off {} if row.lease.is_none() => match &row.problem {
                    Some(p) => bail!("{}", problem(p)),
                    None => bail!("the device was closed"),
                },
                phase => {
                    let now = waits_for(&snapshot, &row);
                    if now != seen {
                        seen = now.clone();
                        since = Instant::now();
                    }
                    // Every start is in the queue for a moment.
                    let passing = matches!(phase, DevicePhase::Queued { .. })
                        && since.elapsed() < Duration::from_secs(1);
                    if now != told && !passing {
                        eprintln!("chasm: {now}");
                        told = now;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

fn check_on(snapshot: &DevicesSnapshot) -> Result<()> {
    if !snapshot.enabled {
        bail!(turned_off());
    }
    Ok(())
}

/// Why there are no devices here.
pub fn turned_off() -> &'static str {
    match chasm_core::remote::headless() {
        Some(true) => ON_SERVER,
        _ => TURNED_OFF,
    }
}

const ON_SERVER: &str = "a server has no devices; they are of the machine Chasm runs on, \
     for the worktrees there";
const TURNED_OFF: &str = "devices are turned off; the user can turn them on in \
     Chasm's Settings under Devices, or with `devices.enabled: true` in its config.yaml (`chasm config path` shows where it is)";

fn problem(p: &DeviceProblem) -> String {
    let start_over = "If opening it again doesn't help, `chasm device close --delete` deletes the \
                      device with its apps and data, and the next open makes a new one";
    let parts = [
        p.message.as_str(),
        p.detail.trim_end_matches('.'),
        &p.hint,
        if p.start_over { start_over } else { "" },
    ];
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(". ")
}

fn queued(position: u32, wait: &DeviceWait) -> String {
    let why = match wait {
        DeviceWait::Slot {} => "until another device closes",
        DeviceWait::Elsewhere {} => "until a simulator or emulator that isn't Chasm's is shut down",
        DeviceWait::Memory {} => "until the Mac has more memory free",
        DeviceWait::Outage { .. } => "because the device service failed; it is tried again soon",
    };
    format!("waiting at place {position} {why}")
}

/// What a device that isn't ready waits for or does.
fn waits_for(all: &DevicesSnapshot, row: &DeviceRow) -> String {
    let first = |model: &str, system: &str| {
        format!("preparing the first {model} with {system}, which takes minutes and is done once")
    };
    match &row.phase {
        DevicePhase::Starting {
            step: DeviceStep::Base {},
            ..
        } => first(&row.model, &row.system),
        // What is prepared takes the place of a device.
        DevicePhase::Queued {
            wait: DeviceWait::Slot {},
            ..
        } => {
            let preparing: Vec<_> = (all.bases.iter())
                .filter(|b| matches!(b.state, DeviceBaseState::Preparing { .. }))
                .collect();
            let own = preparing.iter().find(|b| Some(&b.id) == row.base.as_ref());
            match own.or(preparing.first()) {
                Some(base) => first(&base.model, &base.system),
                None => phase_text(&row.phase),
            }
        }
        phase => phase_text(phase),
    }
}

fn phase_text(phase: &DevicePhase) -> String {
    match phase {
        DevicePhase::Off {} => "off".to_owned(),
        DevicePhase::Queued { position, wait } => queued(*position, wait),
        DevicePhase::Starting { step, .. } => match step {
            DeviceStep::Base {} => "preparing the base, which takes minutes the first time",
            DeviceStep::Clone {} => "making the device",
            DeviceStep::Boot {} => "booting",
            DeviceStep::Check {} => "checking that its data is its own",
            DeviceStep::Connect {} => "starting its viewer",
        }
        .to_owned(),
        DevicePhase::Ready {} => "ready".to_owned(),
        DevicePhase::Stopping {} => "shutting down".to_owned(),
    }
}

fn describe(row: &DeviceRow) -> String {
    let mut text = format!("{}, {}: {}", row.model, row.system, phase_text(&row.phase));
    if let Some(udid) = &row.udid {
        text += &format!("  {udid}");
    }
    if let Some(bytes) = row.memory_bytes {
        text += &format!("  {}", gigabytes(bytes));
    }
    text
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / f64::from(1 << 30))
}

/// What doesn't work on the device and how to have it work, and whether
/// the project's settings ask for something else by now.
fn off(row: &DeviceRow) -> Option<String> {
    let mut lines = Vec::new();
    if !row.off.is_empty() {
        let names: Vec<_> = row.off.iter().map(|f| f.name.as_str()).collect();
        lines.push(format!(
            "Off on this device, so not the app's fault if it fails: {}. To turn some on, \
             list them under `devices.keep` in .chasm.yaml, then close and open the device",
            names.join(", ")
        ));
    }
    let asked = row.lease.as_ref().and_then(|l| l.profile.as_ref());
    let runs = row.run.as_ref().and_then(|r| r.profile.as_ref());
    if let (Some(asked), Some(runs)) = (asked, runs)
        && asked != runs
    {
        lines.push(format!(
            "It runs as `{runs}`, and the project now asks for `{asked}`: close and open it"
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// What an agent is told in place of the guide where there are no devices.
pub fn no_guide() -> String {
    if turned_off() == ON_SERVER {
        return format!("`chasm device` is refused here: {ON_SERVER}.");
    }
    "Worktrees have no devices of their own here: devices are turned off. `chasm device` \
     is refused. Only the user turns them on, in Chasm's Settings under Devices or with \
     `devices.enabled: true` in its config.yaml."
        .to_owned()
}

fn validate_app(path: &Path) -> Result<DevicePlatform> {
    if path.join("Info.plist").is_file() {
        return Ok(DevicePlatform::Ios);
    }
    let is_apk = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("apk"));
    if is_apk {
        if !path.is_file() {
            bail!("{} isn't an APK file", path.display());
        }
        let mut magic = [0u8; 4];
        let mut file =
            std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
        if file.read_exact(&mut magic).is_err() || magic != *b"PK\x03\x04" {
            bail!("{} isn't a valid APK file", path.display());
        }
        return Ok(DevicePlatform::Android);
    }
    bail!(
        "{} isn't an iOS .app bundle or Android .apk file",
        path.display()
    );
}

fn resolve_base_target(
    platform: Option<Platform>,
    system: Option<String>,
    ios: Option<String>,
    android: Option<String>,
) -> Result<(Option<DevicePlatform>, Option<String>)> {
    if ios.is_some() && platform == Some(Platform::Android) {
        bail!("--ios can't be used with --platform android");
    }
    if android.is_some() && platform == Some(Platform::Ios) {
        bail!("--android can't be used with --platform ios");
    }
    let platform = platform
        .map(DevicePlatform::from)
        .or_else(|| ios.as_ref().map(|_| DevicePlatform::Ios))
        .or_else(|| android.as_ref().map(|_| DevicePlatform::Android));
    Ok((platform, system.or(ios).or(android)))
}

fn platform_name(platform: DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "iOS",
        DevicePlatform::Android => "Android",
    }
}

fn platform_statuses(snapshot: &DevicesSnapshot) -> Vec<DevicePlatformStatus> {
    if !snapshot.platforms.is_empty() {
        return snapshot.platforms.clone();
    }
    vec![DevicePlatformStatus {
        platform: DevicePlatform::Ios,
        root: snapshot.device_set.clone(),
        looked: snapshot.looked,
        problem: snapshot.problem.clone(),
        outage: snapshot.outage.clone(),
    }]
}

fn list(snapshot: &DevicesSnapshot) -> String {
    if !snapshot.enabled && turned_off() == ON_SERVER {
        return "A server has no devices. They are of the machine Chasm runs on.".to_owned();
    }
    if !snapshot.enabled {
        let mut lines = vec![
            "Devices are turned off. Turn them on in Chasm's Settings under Devices, or with \
             `devices.enabled: true` in its config.yaml."
                .to_owned(),
        ];
        if !snapshot.devices.is_empty() || !snapshot.bases.is_empty() {
            lines.push(
                "These are still on the disk. `chasm device close --delete --worktree <PATH>` \
                 deletes a device, and `chasm device bases delete <ID>` a base:"
                    .to_owned(),
            );
        }
        for row in &snapshot.devices {
            lines.push(format!("{}\n    {}", row.worktree.path, describe(row)));
        }
        for base in &snapshot.bases {
            lines.push(format!("Base {}  {}, {}", base.id, base.model, base.system));
        }
        return lines.join("\n") + "\n";
    }
    let mut lines = Vec::new();
    let statuses = platform_statuses(snapshot);
    let multi = statuses.len() > 1;
    for status in &statuses {
        let prefix = |text: String| match multi {
            true => format!("{}: {text}", platform_name(status.platform)),
            false => text,
        };
        if let Some(p) = &status.problem {
            lines.push(prefix(problem(p)));
        }
        if let Some(o) = &status.outage {
            lines.push(prefix(problem(&o.problem)));
        }
    }
    let pool = &snapshot.pool;
    let why = if pool.fixed {
        ", as set by `devices.max`"
    } else {
        ", by the memory that is free"
    };
    let others = match pool.elsewhere {
        1 => "1 other device".to_owned(),
        n => format!("{n} other devices"),
    };
    lines.push(format!(
        "{} of {} devices running{why}, {others} booted",
        pool.booted, pool.limit
    ));
    for row in &snapshot.devices {
        lines.push(format!("{}\n    {}", row.worktree.path, describe(row)));
        if let Some(run) = &row.run
            && let DeviceLink::Unavailable { why } = &run.link
        {
            lines.push(format!("    can't be shown: {why}"));
        }
        if let Some(off) = off(row) {
            lines.push(format!("    {}", off.replace('\n', "\n    ")));
        }
        if let Some(p) = &row.problem {
            lines.push(format!("    {}", problem(p)));
        }
    }
    for platform in [DevicePlatform::Ios, DevicePlatform::Android] {
        let unrecorded: Vec<_> = (snapshot.unrecorded.iter())
            .filter(|u| u.platform == platform)
            .collect();
        if unrecorded.is_empty() {
            continue;
        }
        let root = statuses
            .iter()
            .find(|s| s.platform == platform)
            .and_then(|s| s.root.as_deref())
            .or_else(|| {
                (platform == DevicePlatform::Ios)
                    .then_some(snapshot.device_set.as_deref())
                    .flatten()
            });
        match (platform, root) {
            (DevicePlatform::Ios, Some(set)) => {
                lines.push(format!(
                    "Not made by Chasm, or no longer known to it; delete with \
                     `xcrun simctl --set '{set}' delete <ID>`:"
                ));
            }
            (DevicePlatform::Ios, None) => continue,
            (DevicePlatform::Android, Some(root)) => {
                let quoted = root.replace('\'', "'\\''");
                lines.push(format!(
                    "Not made by Chasm, or no longer known to it; delete with \
                     `ANDROID_AVD_HOME='{quoted}' avdmanager delete avd -n <NAME>`:"
                ));
            }
            (DevicePlatform::Android, None) => continue,
        }
        for u in unrecorded {
            lines.push(format!("    {}  {}", u.udid, u.name));
        }
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use chasm_protocol::{DeviceOutage, DevicePool, ProjectId, UnrecordedDevice};
    use clap::Parser;

    use super::*;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn validate_app_accepts_app_bundles_and_valid_apks() {
        let dir = tempfile::tempdir().unwrap();

        let app = dir.path().join("Demo.app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("Info.plist"), b"<plist/>").unwrap();
        assert_eq!(validate_app(&app).unwrap(), DevicePlatform::Ios);

        let apk = dir.path().join("app-debug.apk");
        std::fs::write(&apk, b"PK\x03\x04rest-of-zip").unwrap();
        assert_eq!(validate_app(&apk).unwrap(), DevicePlatform::Android);

        let upper_apk = dir.path().join("APP-DEBUG.APK");
        std::fs::write(&upper_apk, b"PK\x03\x04rest-of-zip").unwrap();
        assert_eq!(validate_app(&upper_apk).unwrap(), DevicePlatform::Android);

        let bad_apk = dir.path().join("broken.apk");
        std::fs::write(&bad_apk, b"not a zip").unwrap();
        let err = validate_app(&bad_apk).unwrap_err().to_string();
        assert!(err.contains("valid APK"), "{err}");

        let missing_apk = dir.path().join("missing.apk");
        let err = validate_app(&missing_apk).unwrap_err().to_string();
        assert!(err.contains("APK"), "{err}");

        let other = dir.path().join("notes.txt");
        std::fs::write(&other, b"hello").unwrap();
        let err = validate_app(&other).unwrap_err().to_string();
        assert!(err.contains(".app") && err.contains(".apk"), "{err}");
    }

    #[test]
    fn cli_parses_platform_system_ios_and_android_flags() {
        let parsed = TestCli::try_parse_from(["device", "open", "--platform", "android"]).unwrap();
        let Command::Open { platform, .. } = parsed.command else {
            panic!("expected Open")
        };
        assert_eq!(platform, Some(Platform::Android));

        let parsed = TestCli::try_parse_from([
            "device",
            "bases",
            "add",
            "--platform",
            "android",
            "--device",
            "Pixel 8",
            "--system",
            "Android 15",
        ])
        .unwrap();
        let Command::Bases {
            command:
                Some(Bases::Add {
                    platform,
                    device_model,
                    system,
                    ios,
                    android,
                    ..
                }),
            ..
        } = parsed.command
        else {
            panic!("expected Bases::Add")
        };
        assert_eq!(device_model.as_deref(), Some("Pixel 8"));
        assert_eq!(
            resolve_base_target(platform, system, ios, android).unwrap(),
            (Some(DevicePlatform::Android), Some("Android 15".into()))
        );

        let parsed = TestCli::try_parse_from(["device", "bases", "add", "--ios", "27.3"]).unwrap();
        let Command::Bases {
            command:
                Some(Bases::Add {
                    platform,
                    system,
                    ios,
                    android,
                    ..
                }),
            ..
        } = parsed.command
        else {
            panic!("expected Bases::Add")
        };
        assert_eq!(
            resolve_base_target(platform, system, ios, android).unwrap(),
            (Some(DevicePlatform::Ios), Some("27.3".into()))
        );

        let parsed =
            TestCli::try_parse_from(["device", "bases", "add", "--android", "35"]).unwrap();
        let Command::Bases {
            command:
                Some(Bases::Add {
                    platform,
                    system,
                    ios,
                    android,
                    ..
                }),
            ..
        } = parsed.command
        else {
            panic!("expected Bases::Add")
        };
        assert_eq!(
            resolve_base_target(platform, system, ios, android).unwrap(),
            (Some(DevicePlatform::Android), Some("35".into()))
        );

        assert!(
            resolve_base_target(Some(Platform::Android), None, Some("27.3".into()), None).is_err()
        );
        assert!(resolve_base_target(Some(Platform::Ios), None, None, Some("35".into())).is_err());
    }

    #[test]
    fn list_formats_multi_platform_problems_devices_and_unrecorded() {
        let snapshot = DevicesSnapshot {
            enabled: true,
            platforms: vec![
                DevicePlatformStatus {
                    platform: DevicePlatform::Ios,
                    root: Some("/sim/set".into()),
                    looked: true,
                    problem: Some(DeviceProblem {
                        message: "Xcode isn't installed".into(),
                        hint: "Install Xcode".into(),
                        ..DeviceProblem::default()
                    }),
                    outage: None,
                },
                DevicePlatformStatus {
                    platform: DevicePlatform::Android,
                    root: Some("/avd/home".into()),
                    looked: true,
                    problem: None,
                    outage: Some(DeviceOutage {
                        over: false,
                        problem: DeviceProblem {
                            message: "ADB server restarted".into(),
                            ..DeviceProblem::default()
                        },
                    }),
                },
            ],
            pool: DevicePool {
                limit: 2,
                fixed: true,
                total: 4,
                booted: 1,
                elsewhere: 1,
                ..DevicePool::default()
            },
            devices: vec![DeviceRow {
                platform: DevicePlatform::Android,
                id: "d-android".into(),
                worktree: WorktreeRef {
                    project: ProjectId("p".into()),
                    path: "/repo".into(),
                },
                base: Some("b-android".into()),
                model: "Pixel 8".into(),
                system: "Android 15".into(),
                udid: Some("emulator-5554".into()),
                phase: DevicePhase::Ready {},
                lost: false,
                unused: false,
                off: Vec::new(),
                memory_bytes: None,
                lease: None,
                run: None,
                problem: None,
            }],
            unrecorded: vec![
                UnrecordedDevice {
                    platform: DevicePlatform::Ios,
                    udid: "IOS-1".into(),
                    name: "Stray iPhone".into(),
                },
                UnrecordedDevice {
                    platform: DevicePlatform::Android,
                    udid: "avd-stray".into(),
                    name: "Stray Pixel".into(),
                },
            ],
            ..DevicesSnapshot::default()
        };
        let out = list(&snapshot);
        assert!(out.contains("iOS: Xcode isn't installed"), "{out}");
        assert!(out.contains("Android: ADB server restarted"), "{out}");
        assert!(out.contains("1 other device booted"), "{out}");
        assert!(out.contains("Pixel 8, Android 15: ready"), "{out}");
        assert!(
            out.contains("xcrun simctl --set '/sim/set' delete <ID>"),
            "{out}"
        );
        assert!(out.contains("IOS-1  Stray iPhone"), "{out}");
        assert!(
            out.contains("ANDROID_AVD_HOME='/avd/home' avdmanager delete avd -n <NAME>"),
            "{out}"
        );
        assert!(out.contains("avd-stray  Stray Pixel"), "{out}");

        // Without an Android root, never print an unscoped `avdmanager delete` command.
        let mut no_root = snapshot.clone();
        no_root.platforms[1].root = None;
        let out = list(&no_root);
        assert!(!out.contains("avdmanager delete"), "{out}");

        // Single quotes in ANDROID_AVD_HOME are shell-escaped.
        let mut quoted_root = snapshot;
        quoted_root.platforms[1].root = Some("/tmp/user's avd".into());
        let out = list(&quoted_root);
        assert!(
            out.contains("ANDROID_AVD_HOME='/tmp/user'\\''s avd' avdmanager delete avd -n <NAME>"),
            "{out}"
        );
    }
}
