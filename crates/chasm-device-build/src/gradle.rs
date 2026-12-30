//! Build an Android application with the project's Gradle wrapper.
use std::fs;
use std::path::{Path, PathBuf};

use crate::build::{Built, Failed, State};
use crate::run::{self, Turn};

pub fn root(dir: &Path) -> Option<PathBuf> {
    let dirs = [dir.to_owned(), dir.join("android")];
    dirs.iter()
        .find(|p| p.join("gradlew").is_file())
        .cloned()
        .or_else(|| {
            dirs.into_iter().find(|p| {
                p.join("settings.gradle").is_file() || p.join("settings.gradle.kts").is_file()
            })
        })
}

fn application(dir: &Path) -> bool {
    ["build.gradle", "build.gradle.kts"].iter().any(|name| {
        fs::read_to_string(dir.join(name)).is_ok_and(|text| {
            text.lines().any(|line| {
                let code = line.split("//").next().unwrap_or_default();
                !code.contains("apply false")
                    && ["android.application", "androidApplication"]
                        .iter()
                        .any(|plugin| code.contains(plugin))
            })
        })
    })
}

fn module(root: &Path) -> Result<String, String> {
    let mut apps = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && application(&e.path()))
        .map(|e| e.file_name().to_string_lossy().into_owned());
    match (apps.next(), apps.next()) {
        (None, _) if application(root) => Ok(String::new()),
        (Some(name), None) => Ok(name),
        (Some(_), Some(_)) if !application(&root.join("app")) => {
            Err("Several Android apps found. Select one with --module.".into())
        }
        _ => Ok("app".into()),
    }
}

fn task(module: &str, variant: &str) -> String {
    let mut name = variant.to_owned();
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let module = module.trim_matches(':');
    if module.is_empty() {
        format!(":assemble{name}")
    } else {
        format!(":{module}:assemble{name}")
    }
}

pub fn build(
    root: &Path,
    module_name: Option<&str>,
    variant: &str,
    extra: &[String],
    builds: &Path,
    say: &mut dyn FnMut(&str),
) -> Result<Built, Failed> {
    let wrapper = root.join("gradlew");
    if !wrapper.is_file() {
        return Err(Failed {
            why: format!(
                "No Gradle wrapper (gradlew) found in {}. Generate one with `gradle wrapper`.",
                root.display()
            ),
            log: None,
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&wrapper)
            .map_err(|e| Failed {
                why: format!("{}: {e}", wrapper.display()),
                log: None,
            })?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(Failed {
                why: format!(
                    "{} isn't executable. Run `chmod +x {}`.",
                    wrapper.display(),
                    wrapper.display()
                ),
                log: None,
            });
        }
    }
    let module = match module_name {
        Some(name) => name.to_owned(),
        None => module(root)?,
    };
    let task = task(&module, variant);
    let home = State::home(builds, root);
    let turn = Turn::take(&home, say)?;
    let log = home.join("gradle.log");
    let mut args = vec![task.clone()];
    args.extend_from_slice(extra);
    say(&format!("Building {task}"));
    let ran = run::gradle(&turn, root, &args, &log)?;
    let failed = |why| Failed {
        why,
        log: Some(log.clone()),
    };
    if !ran.ok {
        return Err(failed(excerpt(&ran.log)));
    }
    let dir = module
        .split(':')
        .fold(root.to_owned(), |dir, part| dir.join(part));
    let outputs = dir.join("build/outputs/apk");
    let app = apk(&outputs, variant)
        .or_else(|| {
            // Flutter puts the module's build directory beside android/.
            let project = root.parent()?;
            project
                .join("pubspec.yaml")
                .is_file()
                .then(|| apk(&project.join("build/app/outputs/apk"), variant))?
        })
        .ok_or_else(|| {
            failed(format!(
                "{task} succeeded but no matching APK was found in {}",
                outputs.display()
            ))
        })?;
    Ok(Built {
        app,
        lines: false,
        without: Vec::new(),
        why_not: None,
    })
}

fn excerpt(log: &str) -> String {
    let errors = log
        .lines()
        .filter(|l| l.starts_with("e: ") || l.contains("error:"))
        .take(10);
    let summary = log
        .split_once("FAILURE:")
        .map(|(_, tail)| tail.split("* Try:").next().unwrap_or_default().trim());
    let lines = errors
        .chain(summary.into_iter().flat_map(str::lines).take(16))
        .collect::<Vec<_>>();
    if !lines.is_empty() {
        return lines.join("\n");
    }
    let mut tail: Vec<_> = log.lines().rev().take(16).collect();
    tail.reverse();
    tail.join("\n")
}

fn host_abi() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "aarch64" => Some("arm64-v8a"),
        "x86_64" => Some("x86_64"),
        _ => None,
    }
}

/// AGP may split a variant across flavor and build-type directories.
fn apk(dir: &Path, variant: &str) -> Option<PathBuf> {
    apk_for_abi(dir, variant, host_abi())
}

fn apk_for_abi(dir: &Path, variant: &str, host_abi: Option<&str>) -> Option<PathBuf> {
    let mut dirs = vec![dir.to_owned()];
    let mut candidates = Vec::new();
    let suffix = format!("-{}.apk", variant.to_ascii_lowercase());
    while let Some(path) = dirs.pop() {
        let metadata = fs::read(path.join("output-metadata.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let relative = path.strip_prefix(dir).ok()?;
        let name: String = relative.iter().map(|s| s.to_string_lossy()).collect();
        let matches = metadata
            .as_ref()
            .and_then(|m| m["variantName"].as_str())
            .unwrap_or(&name)
            .eq_ignore_ascii_case(variant);
        for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let file = entry.file_name();
            let file = file.to_string_lossy();
            if file.to_ascii_lowercase().contains("androidtest") {
                continue;
            }
            if kind.is_dir() {
                dirs.push(entry.path());
                continue;
            }
            if !kind.is_file() || !file.ends_with(".apk") {
                continue;
            }
            let flat =
                relative.as_os_str().is_empty() && file.to_ascii_lowercase().ends_with(&suffix);
            if !matches && !flat {
                continue;
            }
            let element = metadata
                .as_ref()
                .and_then(|m| m["elements"].as_array())
                .and_then(|elements| {
                    elements
                        .iter()
                        .find(|e| e["outputFile"].as_str() == Some(file.as_ref()))
                });
            let universal =
                element.is_some_and(|e| e["filters"].as_array().is_none_or(Vec::is_empty));
            let matches_abi = host_abi.is_some_and(|abi| {
                let in_filter =
                    element
                        .and_then(|e| e["filters"].as_array())
                        .is_some_and(|filters| {
                            filters.iter().any(|f| {
                                f["filterType"]
                                    .as_str()
                                    .is_some_and(|t| t.eq_ignore_ascii_case("ABI"))
                                    && f["value"]
                                        .as_str()
                                        .is_some_and(|v| v.eq_ignore_ascii_case(abi))
                            })
                        });
                in_filter || file.to_ascii_lowercase().contains(abi)
            });
            candidates.push((
                (universal, matches_abi, element.is_some()),
                entry.metadata().and_then(|m| m.modified()).ok(),
                entry.path(),
            ));
        }
    }
    candidates.into_iter().max().map(|(_, _, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn build_runs_the_wrapper_in_android_and_keeps_output_in_the_log() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let wrapper = dir.join("gradlew");
        fs::write(
            &wrapper,
            r#"#!/bin/sh
echo "$@"
mkdir -p app/build/outputs/apk/debug
touch app/build/outputs/apk/debug/demo.apk
"#,
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let builds = dir.join("cache");
        let built = build(
            dir,
            None,
            "Debug",
            &["--offline".into()],
            &builds,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(built.app, dir.join("app/build/outputs/apk/debug/demo.apk"));
        assert_eq!(
            fs::read_to_string(State::home(&builds, dir).join("gradle.log")).unwrap(),
            ":app:assembleDebug --offline\n"
        );
    }

    #[test]
    fn build_uses_the_app_module_and_variant() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let android = dir.join("android");
        fs::create_dir_all(android.join("phone")).unwrap();
        fs::write(android.join("gradlew"), "").unwrap();
        assert_eq!(root(dir).unwrap(), android);
        assert_eq!(root(&android).unwrap(), android);
        fs::write(
            android.join("phone/build.gradle.kts"),
            "id(\"com.android.application\")",
        )
        .unwrap();
        assert_eq!(
            task(&module(&android).unwrap(), "Debug"),
            ":phone:assembleDebug"
        );
        assert_eq!(
            task(":apps:phone", "freeDebug"),
            ":apps:phone:assembleFreeDebug"
        );
        fs::remove_file(android.join("gradlew")).unwrap();
        fs::write(dir.join("settings.gradle"), "").unwrap();
        assert_eq!(root(dir).unwrap(), dir);
        assert_eq!(task(&module(dir).unwrap(), "Debug"), ":app:assembleDebug");
    }

    #[test]
    fn build_prefers_metadata_and_never_uses_test_or_other_variant_apks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for path in ["androidTest/free/debug", "free/release", "free/debug"] {
            fs::create_dir_all(dir.join(path)).unwrap();
            fs::write(dir.join(path).join("other.apk"), "").unwrap();
        }
        let debug = dir.join("free/debug");
        assert_eq!(apk(dir, "FreeDebug").unwrap(), debug.join("other.apk"));
        fs::write(debug.join("chosen.apk"), "").unwrap();
        fs::write(
            debug.join("output-metadata.json"),
            r#"{"variantName":"freeDebug","elements":[{"filters":[],"outputFile":"chosen.apk"}]}"#,
        )
        .unwrap();
        assert_eq!(apk(dir, "FreeDebug").unwrap(), debug.join("chosen.apk"));
        assert!(apk(dir, "Debug").is_none());
    }

    #[test]
    fn build_errors_when_gradlew_is_missing_and_prefers_host_abi_apk() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("settings.gradle"), "").unwrap();
        let err = build(dir, None, "Debug", &[], &dir.join("cache"), &mut |_| {}).unwrap_err();
        assert!(err.log.is_none());
        assert!(err.why.contains("gradlew"), "{}", err.why);

        let debug = dir.join("outputs/debug");
        fs::create_dir_all(&debug).unwrap();
        fs::write(debug.join("app-arm64-v8a-debug.apk"), "").unwrap();
        fs::write(debug.join("app-x86_64-debug.apk"), "").unwrap();
        fs::write(
            debug.join("output-metadata.json"),
            r#"{"variantName":"debug","elements":[
                {"filters":[{"filterType":"ABI","value":"arm64-v8a"}],"outputFile":"app-arm64-v8a-debug.apk"},
                {"filters":[{"filterType":"ABI","value":"x86_64"}],"outputFile":"app-x86_64-debug.apk"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            apk_for_abi(&dir.join("outputs"), "Debug", Some("arm64-v8a")).unwrap(),
            debug.join("app-arm64-v8a-debug.apk")
        );
        assert_eq!(
            apk_for_abi(&dir.join("outputs"), "Debug", Some("x86_64")).unwrap(),
            debug.join("app-x86_64-debug.apk")
        );
    }

    #[test]
    fn build_errors_survive_a_long_gradle_footer() {
        let log = format!(
            "e: Foo.kt: unresolved reference\nFAILURE: Build failed\n* What went wrong:\n> missing SDK\n* Try:\n{}",
            "help\n".repeat(50)
        );
        let why = excerpt(&log);
        assert!(why.contains("Foo.kt") && why.contains("missing SDK"));
    }
}
