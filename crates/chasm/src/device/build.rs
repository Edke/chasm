//! `chasm device build`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use chasm_core::channel::ChannelPaths;
use chasm_device_build::{Asked, Built, Container, Failed, gradle};
use chasm_protocol::DevicePlatform;

use super::Platform;

#[derive(clap::Args)]
pub struct Args {
    /// Build for this platform. Mixed projects default to the worktree's device, then iOS.
    #[arg(long, value_enum)]
    platform: Option<Platform>,
    /// Android Gradle module, such as :app
    #[arg(long)]
    module: Option<String>,
    /// Android build variant, such as FreeDebug (default Debug)
    #[arg(long)]
    variant: Option<String>,
    /// Defaults to the only one there is
    #[arg(long)]
    scheme: Option<String>,
    /// The .xcodeproj. Defaults to what is in the current directory: a
    /// workspace, a project or a Swift package. If there is none, to the
    /// only one a little below, as in ios/.
    #[arg(long, value_name = "PATH", conflicts_with = "workspace")]
    project: Option<PathBuf>,
    /// The .xcworkspace
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,
    /// The build configuration. One that optimises has no exact lines.
    #[arg(long, value_name = "NAME", default_value = "Debug")]
    configuration: String,
    /// Build without exact lines, whatever `.chasm.yaml` says
    #[arg(long)]
    plain: bool,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
    /// Further arguments for Gradle or xcodebuild, after --
    #[arg(last = true)]
    extra: Vec<String>,
}

fn existing(paths: &ChannelPaths, root: &Path) -> Option<DevicePlatform> {
    let snapshot = super::Cli::connect(paths).ok()?.snapshot().ok()?;
    snapshot
        .devices
        .into_iter()
        .find(|row| Path::new(&row.worktree.path) == root)
        .map(|row| row.platform)
}

fn choose_android(
    args: &Args,
    has_gradle: bool,
    has_xcode: impl FnOnce() -> bool,
    existing: impl FnOnce() -> Option<DevicePlatform>,
) -> bool {
    match args.platform {
        Some(platform) => platform == Platform::Android,
        None if args.module.is_some() || args.variant.is_some() => true,
        None if args.scheme.is_some()
            || args.project.is_some()
            || args.workspace.is_some()
            || args.plain =>
        {
            false
        }
        None => match existing() {
            Some(DevicePlatform::Android) => true,
            Some(DevicePlatform::Ios) => false,
            None => has_gradle && !has_xcode(),
        },
    }
}

pub fn run(paths: &ChannelPaths, args: Args) -> Result<ExitCode> {
    if !crate::config::devices_on() {
        bail!(super::turned_off());
    }
    let (root, devices) = crate::config::devices_here(paths)?;
    let here = std::env::current_dir()?;
    let gradle = gradle::root(&here);
    let android = choose_android(
        &args,
        gradle.is_some(),
        || Container::exists(&here),
        || existing(paths, &root),
    );
    let builds = builds(paths)?;
    let mut say = |text: &str| eprintln!("{text}");
    if android {
        let dir = gradle.context("No Gradle wrapper or settings found here or in android/")?;
        let built = gradle::build(
            &dir,
            args.module.as_deref(),
            args.variant.as_deref().unwrap_or("Debug"),
            &args.extra,
            &builds,
            &mut say,
        );
        return report(built, args.json);
    }
    if !cfg!(target_os = "macos") {
        bail!("building for the iOS Simulator needs a Mac with Xcode");
    }
    let named = match (args.workspace, args.project) {
        (Some(path), _) => Some(Container::Workspace(std::path::absolute(path)?)),
        (_, Some(path)) => Some(Container::Project(std::path::absolute(path)?)),
        _ => None,
    };
    let container = match named {
        Some(named) => named.there(&here).map_err(|e| anyhow!(e))?,
        None => {
            let found = Container::find(&here).map_err(|e| anyhow!(e))?;
            if found.dir() != here {
                let below = found.path().strip_prefix(&here);
                eprintln!("Building {}", below.unwrap_or(found.path()).display());
            }
            found
        }
    };
    let asked = Asked {
        root,
        container,
        scheme: args.scheme,
        configuration: args.configuration,
        extra: args.extra,
        lines: devices.exact_lines && !args.plain,
    };
    report(
        chasm_device_build::build(&asked, &builds, &mut say),
        args.json,
    )
}

fn report(result: Result<Built, Failed>, as_json: bool) -> Result<ExitCode> {
    // The path alone goes to stdout, for `chasm device install "$(…)"`.
    match result {
        Ok(built) if as_json => println!("{}", json(&built)),
        Ok(built) => {
            println!("{}", built.app.display());
            if let Some(note) = note(&built) {
                eprintln!("{note}");
            }
        }
        Err(Failed { why, log }) => {
            eprintln!(
                "{}\n{why}",
                if log.is_some() {
                    "The build failed."
                } else {
                    "That didn't work."
                }
            );
            if let Some(log) = log {
                eprintln!("All of it is in {}", log.display());
            }
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Where Chasm's builds of projects are.
fn builds(paths: &ChannelPaths) -> Result<PathBuf> {
    let home = chasm_core::os::home_dir().context("there is no home directory")?;
    let channel = paths.channel.as_str();
    Ok(home
        .join("Library/Caches/chasm")
        .join(channel)
        .join("device-builds"))
}

fn json(built: &Built) -> serde_json::Value {
    serde_json::json!({
        "app": built.app,
        "exact_lines": built.lines,
        "without": built.without,
        "why_not": built.why_not,
    })
}

/// What to say of exact lines: nothing if they weren't asked for.
fn note(built: &Built) -> Option<String> {
    if let Some(why) = &built.why_not {
        return Some(format!("Built without exact lines for SwiftUI: {why}"));
    }
    if !built.lines {
        return None;
    }
    let mut note = "Built with exact lines for SwiftUI.".to_owned();
    for w in &built.without {
        note.push_str(&format!(
            "\n{} is without them, since it doesn't compile with them: {}",
            w.target, w.why
        ));
    }
    Some(note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Build {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn build_parses_gradle_and_xcode_options_and_keeps_extra_arguments() {
        let args = Build::try_parse_from([
            "build",
            "--platform",
            "android",
            "--module",
            ":phone",
            "--variant",
            "FreeDebug",
            "--",
            "--offline",
        ])
        .unwrap()
        .args;
        assert_eq!(args.platform, Some(Platform::Android));
        assert_eq!(args.module.as_deref(), Some(":phone"));
        assert_eq!(args.variant.as_deref(), Some("FreeDebug"));
        assert_eq!(args.extra, ["--offline"]);
        let args = Build::try_parse_from([
            "build",
            "--platform",
            "ios",
            "--scheme",
            "Demo",
            "--project",
            "Demo.xcodeproj",
            "--configuration",
            "Release",
            "--plain",
        ])
        .unwrap()
        .args;
        assert_eq!(args.platform, Some(Platform::Ios));
        assert_eq!(args.scheme.as_deref(), Some("Demo"));
        assert_eq!(args.configuration, "Release");
        assert!(args.plain);
        assert!(Build::try_parse_from(["build", "--workspace", "Demo.xcworkspace"]).is_ok());
    }

    #[test]
    fn mixed_repo_respects_existing_device_and_ambiguous_xcode_containers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("A.xcodeproj")).unwrap();
        std::fs::create_dir_all(root.join("B.xcodeproj")).unwrap();
        std::fs::create_dir_all(root.join("android")).unwrap();
        std::fs::write(root.join("android/gradlew"), "").unwrap();

        // Multiple Xcode projects fail Container::find(), but Container::exists() still sees them.
        assert!(Container::find(root).is_err());
        assert!(Container::exists(root));

        let args = Build::try_parse_from(["build"]).unwrap().args;
        let has_gradle = gradle::root(root).is_some();
        assert!(has_gradle);

        // No existing device in a mixed repo with ambiguous Xcode projects stays on iOS.
        assert!(!choose_android(
            &args,
            has_gradle,
            || Container::exists(root),
            || None,
        ));
        // Existing iOS device never switches to Android.
        assert!(!choose_android(
            &args,
            has_gradle,
            || false,
            || Some(DevicePlatform::Ios),
        ));
        // Existing Android device picks Android even when Xcode containers exist.
        assert!(choose_android(
            &args,
            has_gradle,
            || Container::exists(root),
            || Some(DevicePlatform::Android),
        ));
        // Android-only repo picks Android when no device exists yet.
        assert!(choose_android(&args, has_gradle, || false, || None));
    }
}
