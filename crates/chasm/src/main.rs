use std::process::ExitCode;

use anyhow::Result;
use chasm_core::channel::ChannelPaths;
use clap::{Parser, Subcommand};

mod act;
mod add;
mod agent;
mod bridge;
mod browser;
mod chasmd;
mod closed_stdout;
mod complete;
mod config;
mod ctl;
mod daemon;
mod device;
mod doctor;
mod fmt;
mod fold;
mod history;
mod launch_agent;
mod layout;
mod open;
mod pane;
mod peek;
mod search;
mod secret;
mod statusbar;
mod terminal;
mod update;
mod usage;
mod watch;
mod worktree;

#[derive(Parser)]
#[command(name = "chasm", about = "Agent session manager")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Open a directory in the app as a project, starting the app if it
    /// isn't running and bringing it to the front if it is
    Open(open::Args),
    /// Create a worktree with an agent in it, on a new branch, an existing
    /// one or a remote's (`origin/<branch>`): short for `worktree add`
    Add(add::Args),
    /// Request a temporary credential file from the current chat
    #[command(subcommand)]
    Secret(secret::Command),
    /// Inspect and control chasm from scripts, agents and tests
    #[command(subcommand)]
    Ctl(ctl::Ctl),
    /// Bridge a framed SSH stream to this channel's daemon or a terminal shim
    Bridge(bridge::BridgeCmd),
    /// List, read, message, wait on, start and control agents
    Agent(agent::AgentCmd),
    /// Save prompts that chasm runs on a schedule, each time in a new chat
    Automation(agent::automation::AutomationCmd),
    /// Search and read past sessions of every harness
    History(history::HistoryCmd),
    /// Show how much of each plan's usage limits is used, and when they reset
    Usage,
    /// Run commands in terminal tabs or splits, and list, read or close terminals
    Terminal(terminal::Terminal),
    /// Inspect and arrange the panes of a worktree
    Pane(pane::Pane),
    /// Show a local web page in a chat split
    #[command(subcommand)]
    Browser(browser::Command),
    /// List, check and control your own status bar items, the programs in
    /// the `statusbar` folder
    Statusbar(statusbar::Statusbar),
    /// Use the worktree's iOS Simulator or Android Emulator on a Mac. Off unless
    /// `devices.enabled` is set in the config file
    #[command(subcommand)]
    Device(device::Command),
    /// Create, list, rebase, merge and remove worktrees, and restore removed
    /// ones
    #[command(subcommand)]
    Worktree(worktree::UserWorktree),
    /// Find, check and show the config file, `config.yaml`
    #[command(subcommand)]
    Config(config::ConfigCmd),
    /// Check this installation and channel and print a shareable report
    Doctor(doctor::Args),
    /// Print a guide for agents using chasm: by default the main one,
    /// on agents, history and the rest; `agent` for starting, messaging,
    /// approving, moving and removing agents and worktrees,
    /// `automation` for scheduled prompts that start a new agent each time,
    /// `ci` for watching CI checks in detail,
    /// `browser` for reading and using a page beside a chat,
    /// `terminal` for running commands in terminals,
    /// `device` for the worktree's iOS Simulator or Android Emulator, off unless
    /// `devices.enabled` is set,
    /// `coordinator` for running work across agents,
    /// `watch` for adding a background watch,
    /// `statusbar` for making a status bar item,
    /// `merge`, `rebase` or `pr` for working on the current branch,
    /// `worktree` for starting tasks in new worktrees
    Skill {
        #[arg(value_enum)]
        topic: Option<SkillTopic>,
    },
    /// Read chasm's docs: the index of pages, a page, or one section of a
    /// page as `<page>#<section>`
    Docs {
        /// The page, or the page and section as `<page>#<section>`
        page: Option<String>,
        /// Print the sections that contain every one of these words
        #[arg(long, value_name = "WORDS", conflicts_with = "page")]
        search: Option<String>,
    },
    /// Install the latest chasm release over this installation, after
    /// showing its release notes, and restart chasmd into it; agents and
    /// terminals keep running
    Update(update::UpdateCmd),
    /// Print the release notes of this chasm and the releases before it
    Changelog(update::ChangelogCmd),
    /// Print the script that turns on Tab completion in a shell. Add its line
    /// to the shell's startup file:
    ///
    /// zsh, in ~/.zshrc after compinit: source <(chasm completions zsh)
    ///
    /// bash, in ~/.bashrc: eval "$(chasm completions bash)"
    ///
    /// fish, in ~/.config/fish/config.fish: chasm completions fish | source
    Completions {
        #[arg(value_enum)]
        shell: complete::ShellName,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum Split {
    Right,
    Left,
    Up,
    Down,
}

impl From<Split> for chasm_protocol::layout::Direction {
    fn from(split: Split) -> Self {
        match split {
            Split::Right => Self::Right,
            Split::Left => Self::Left,
            Split::Up => Self::Up,
            Split::Down => Self::Down,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SkillTopic {
    Agent,
    Automation,
    Ci,
    Browser,
    Terminal,
    Device,
    Coordinator,
    Watch,
    Statusbar,
    Merge,
    Rebase,
    Pr,
    Worktree,
}

fn docs(page: Option<&str>, search: Option<&str>) -> ExitCode {
    let shown = match (page, search) {
        (_, Some(query)) => Ok(chasm_docs::search(query)),
        (Some(page), None) => chasm_docs::show(page),
        (None, None) => Ok(chasm_docs::index()),
    };
    match shown {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("chasm docs: {message}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> Result<ExitCode> {
    // What the shell asks on Tab; it exits then.
    complete::answer();
    // The crash reporter resolves channel paths outside the probe deadline
    // and prints private details even for panics caught by a probe.
    if std::env::args_os().nth(1).is_some_and(|s| s == "doctor") {
        std::panic::set_hook(Box::new(|_| {}));
        return Ok(match std::panic::catch_unwind(run) {
            Ok(Ok(code)) => code,
            Ok(Err(error)) => {
                closed_stdout::check(&error);
                doctor::internal_error()
            }
            Err(_) => doctor::internal_error(),
        });
    }
    chasm_core::startup("chasm", chasm_build::BUILD_ID);
    closed_stdout::install();
    run().inspect_err(closed_stdout::check)
}

fn run() -> Result<ExitCode> {
    let command = Cli::try_parse()
        .unwrap_or_else(|error| {
            if error.use_stderr() {
                match std::env::args_os()
                    .nth(1)
                    .as_deref()
                    .and_then(|s| s.to_str())
                {
                    Some("secret") => {
                        eprintln!("usage: chasm secret request NAME --purpose PURPOSE")
                    }
                    Some("doctor") => eprintln!("usage: chasm doctor [--plain | --json]"),
                    _ => error.exit(),
                }
                std::process::exit(2);
            }
            error.exit()
        })
        .command;
    if let Commands::Secret(cmd) = command {
        return Ok(secret::run(cmd));
    }
    if let Commands::Doctor(args) = command {
        return doctor::run(args);
    }
    if let Commands::Bridge(args) = command {
        return Ok(bridge::run(args));
    }
    if let Commands::Skill { topic } = command {
        if matches!(topic, Some(SkillTopic::Device)) && !config::devices_on() {
            println!("{}", device::no_guide());
            return Ok(ExitCode::SUCCESS);
        }
        print!(
            "{}",
            match topic {
                None => chasm_core::skill::BODY,
                Some(SkillTopic::Agent) => chasm_core::skill::AGENT,
                Some(SkillTopic::Automation) => chasm_core::skill::AUTOMATION,
                Some(SkillTopic::Ci) => chasm_core::skill::CI,
                Some(SkillTopic::Browser) => chasm_core::skill::BROWSER,
                Some(SkillTopic::Terminal) => chasm_core::skill::TERMINAL,
                Some(SkillTopic::Device) => chasm_core::skill::DEVICE,
                Some(SkillTopic::Coordinator) => chasm_core::skill::COORDINATOR,
                Some(SkillTopic::Watch) => chasm_core::skill::WATCH,
                Some(SkillTopic::Statusbar) => chasm_core::skill::STATUSBAR,
                Some(SkillTopic::Merge) => chasm_core::skill::MERGE,
                Some(SkillTopic::Rebase) => chasm_core::skill::REBASE,
                Some(SkillTopic::Pr) => chasm_core::skill::PR,
                Some(SkillTopic::Worktree) => chasm_core::skill::WORKTREE,
            }
        );
        if topic.is_none() && config::devices_on() {
            print!("{}", chasm_core::skill::DEVICE_GUIDE);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Commands::Docs { page, search } = command {
        return Ok(docs(page.as_deref(), search.as_deref()));
    }
    if let Commands::Completions { shell } = command {
        complete::print(shell)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Commands::Changelog(cmd) = &command {
        return Ok(update::changelog(cmd));
    }
    let paths = ChannelPaths::current()?;
    match command {
        Commands::Open(args) => {
            open::run(&paths, args)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Add(args) => {
            add::run(&paths, args)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Ctl(cmd) => ctl::run(&paths, cmd),
        Commands::Secret(_)
        | Commands::Doctor(_)
        | Commands::Bridge(_)
        | Commands::Skill { .. }
        | Commands::Docs { .. }
        | Commands::Completions { .. }
        | Commands::Changelog(_) => {
            unreachable!("handled above")
        }
        Commands::Update(cmd) => update::run(&paths, &cmd),
        Commands::Agent(cmd) => agent::run(&paths, cmd),
        Commands::Automation(cmd) => {
            agent::automation::run(&paths, cmd)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::History(cmd) => {
            history::run(&paths, cmd)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Usage => {
            usage::run(&paths)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Pane(p) => pane::run(&paths, p),
        Commands::Terminal(t) => terminal::run(&paths, t),
        Commands::Device(cmd) => device::run(&paths, cmd),
        Commands::Browser(cmd) => {
            browser::run(&paths, cmd)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Statusbar(args) => statusbar::run(&paths, args),
        Commands::Worktree(w) => Ok(exit_code(worktree::run_user(&paths, w)?)),
        Commands::Config(c) => Ok(exit_code(config::run(&paths, c)?)),
    }
}

pub(crate) use daemon::{config, connection_event, fetch_failed, request, respond, unexpected};

fn exit_code(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `chasm` command the guides show parses.
    #[test]
    fn the_skill_s_commands_parse() {
        use clap::Parser as _;
        let guides = [
            chasm_core::skill::BODY,
            chasm_core::skill::AGENT,
            chasm_core::skill::AUTOMATION,
            chasm_core::skill::CI,
            chasm_core::skill::BROWSER,
            chasm_core::skill::TERMINAL,
            chasm_core::skill::DEVICE,
            chasm_core::skill::COORDINATOR,
            chasm_core::skill::WATCH,
            chasm_core::skill::STATUSBAR,
            chasm_core::skill::MERGE,
            chasm_core::skill::REBASE,
            chasm_core::skill::PR,
            chasm_core::skill::WORKTREE,
        ];
        let mut seen = 0;
        for guide in guides {
            // Every inline `chasm skill <topic>` reference names a real guide.
            for rest in guide.split("`chasm skill ").skip(1) {
                let topic = rest.split('`').next().unwrap();
                let words = ["chasm", "skill", topic];
                if let Err(e) = Cli::try_parse_from(words) {
                    panic!("`chasm skill {topic}`: {e}");
                }
            }
            let mut in_block = false;
            let mut here = 0;
            for line in guide.lines() {
                let line = line.trim();
                if line.starts_with("```") {
                    in_block = !in_block;
                    continue;
                }
                if !in_block || !line.starts_with("chasm ") {
                    continue;
                }
                // Drops a trailing comment and fills in placeholders.
                let command = line
                    .split("  #")
                    .next()
                    .unwrap()
                    .replace("<terminal-id>", "01JEB6R2A1B2C3D4E5F6G7H8J0");
                let words = shlex::split(&command).unwrap_or_else(|| panic!("{line}"));
                if let Err(e) = Cli::try_parse_from(&words) {
                    panic!("{line}: {e}");
                }
                here += 1;
            }
            assert!(!in_block, "unclosed code fence");
            assert!(here > 0, "a guide shows no chasm command");
            seen += here;
        }
        assert!(seen > 20, "{seen} commands");
    }
}
