//! `chasm device`: a worktree's iOS Simulator.

mod build;
mod report;
mod verbs;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chasm_core::channel::ChannelPaths;
use chasm_protocol::{
    ActResult, Action, Created, DeviceBaseState, DeviceCall, DeviceCommand, DeviceDone,
    DeviceInput, DeviceLink, DevicePhase, DeviceProblem, DeviceRow, DeviceStep, DeviceWait,
    DevicesSnapshot, Topic, TopicSnapshot, WorktreeRef, ctl,
};

use crate::agent::address::{Agents, sessions_in};
use crate::chasmd::Chasmd;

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
    /// Build the project here for the simulator with xcodebuild, and print
    /// where the app is. With `devices.exact_lines` in `.chasm.yaml` each
    /// SwiftUI view then leads to its exact line
    Build(build::Args),
    /// Install an app built for the simulator, opening the device first if
    /// needed. `chasm device build` makes one.
    Install {
        /// The .app directory the build made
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
    /// Install an app anew without its data and settings. What it put in
    /// the keychain stays.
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
    /// List, add, refresh or delete the bases devices are made from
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
    /// Prepare a base: a simulator booted once and set up, which every
    /// device made from it starts as a copy of
    Add {
        /// Such as "iPhone 18". Defaults to the newest.
        #[arg(long = "device")]
        device_model: Option<String>,
        /// Such as 27.3. Defaults to the newest installed.
        #[arg(long)]
        ios: Option<String>,
        /// An app bundle every device made from it has. May be repeated.
        #[arg(long = "app", value_name = "APP")]
        app: Vec<PathBuf>,
    },
    /// Make a base anew, as after its apps changed. Devices already made
    /// from it stay as they are.
    Refresh {
        /// Its ID from `chasm device bases`
        id: String,
    },
    /// Delete a base. Devices already made from it stay.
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
        Command::Open { base, no_wait, at } => {
            let worktree = cli.worktree(&at)?;
            let id = cli.open(&worktree, base)?;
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
            if !app.join("Info.plist").is_file() {
                bail!("{} isn't an app bundle", app.display());
            }
            let app = utf8(&app)?;
            let worktree = cli.worktree(&at)?;
            let done = cli.on_device(&worktree, DeviceCommand::Install { app })?;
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
            let done = cli.on_device(&worktree, DeviceCommand::ResetApp { bundle })?;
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
            device_model,
            ios,
            app,
        }) => DeviceCommand::AddBase {
            platform: None,
            model: device_model,
            system: ios,
            apps: (app.iter())
                .map(|a| utf8(&std::path::absolute(a)?))
                .collect::<Result<_>>()?,
        },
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

    fn open(&mut self, worktree: &WorktreeRef, base: Option<String>) -> Result<String> {
        let done = self.call(
            Some(worktree.clone()),
            DeviceCommand::Open {
                base,
                platform: None,
            },
        )?;
        Ok(done.id)
    }

    fn row(&mut self, id: &str) -> Result<DeviceRow> {
        let row = self.snapshot()?.devices.into_iter().find(|d| d.id == id);
        row.context("the device was deleted")
    }

    /// Runs `command` on the worktree's device, opened if it isn't.
    fn on_device(&mut self, worktree: &WorktreeRef, command: DeviceCommand) -> Result<DeviceDone> {
        self.ready(worktree)?;
        self.call(Some(worktree.clone()), command)
    }

    /// Opens the worktree's device if it isn't.
    fn ready(&mut self, worktree: &WorktreeRef) -> Result<()> {
        let snapshot = self.snapshot()?;
        let row = snapshot.devices.iter().find(|d| d.worktree == *worktree);
        if !row.is_some_and(|r| r.phase == DevicePhase::Ready {}) {
            let id = self.open(worktree, None)?;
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
        DeviceWait::Elsewhere {} => "until a simulator that isn't Chasm's is shut down",
        DeviceWait::Memory {} => "until the Mac has more memory free",
        DeviceWait::Outage { .. } => "because the simulator service failed; it is tried again soon",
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
    "Worktrees have no iOS Simulators of their own here: devices are turned off. `chasm device` \
     is refused. Only the user turns them on, in Chasm's Settings under Devices or with \
     `devices.enabled: true` in its config.yaml."
        .to_owned()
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
    if let Some(p) = &snapshot.problem {
        lines.push(problem(p));
    }
    if let Some(o) = &snapshot.outage {
        lines.push(problem(&o.problem));
    }
    let pool = &snapshot.pool;
    let why = if pool.fixed {
        ", as set by `devices.max`"
    } else {
        ", by the memory that is free"
    };
    let others = match pool.elsewhere {
        1 => "1 other simulator".to_owned(),
        n => format!("{n} other simulators"),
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
    if let (Some(set), false) = (&snapshot.device_set, snapshot.unrecorded.is_empty()) {
        lines.push(format!(
            "Not made by Chasm, or no longer known to it; delete with \
             `xcrun simctl --set '{set}' delete <ID>`:"
        ));
        for u in &snapshot.unrecorded {
            lines.push(format!("    {}  {}", u.udid, u.name));
        }
    }
    lines.join("\n") + "\n"
}
