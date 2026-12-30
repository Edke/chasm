//! What to build: the workspace, project or package in a directory, and its
//! scheme.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::settings::NOT_OURS;

/// How far below a directory a project is looked for, as in `apps/ios`.
const DEPTH: usize = 2;

/// What `xcodebuild` is pointed at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Container {
    Workspace(PathBuf),
    Project(PathBuf),
    /// A Swift package's directory, which `xcodebuild` is run in.
    Package(PathBuf),
}

impl Container {
    pub fn path(&self) -> &Path {
        let (Self::Workspace(path) | Self::Project(path) | Self::Package(path)) = self;
        path
    }

    /// This one, if it is there, or an error that names what is there to
    /// build in `dir`.
    pub fn there(self, dir: &Path) -> Result<Self, String> {
        if self.path().is_dir() {
            return Ok(self);
        }
        let none = format!("{} doesn't exist", self.path().display());
        Err(match Self::find(dir) {
            Ok(other) => {
                let path = other.path().strip_prefix(dir).unwrap_or(other.path());
                match other {
                    Self::Workspace(_) => {
                        format!("{none}. There is --workspace {}", path.display())
                    }
                    Self::Project(_) => format!("{none}. There is --project {}", path.display()),
                    Self::Package(_) => format!(
                        "{none}. There is a Swift package in {}: go there and leave the option out",
                        other.path().display()
                    ),
                }
            }
            Err(why) => format!("{none}, and {why}"),
        })
    }

    /// Whether any Xcode project, workspace, or Swift package exists in `dir`
    /// or just below it, even if there are several.
    pub fn exists(dir: &Path) -> bool {
        !Self::all_in(dir).is_empty() || !Self::below(dir).is_empty()
    }

    /// The one in `dir`, else the only one a little below it.
    pub fn find(dir: &Path) -> Result<Self, String> {
        if let Some(here) = Self::directly_in(dir)? {
            return Ok(here);
        }
        let mut found = Self::below(dir);
        // Packages beside a project are mostly parts of it.
        if found.iter().any(|c| !matches!(c, Self::Package(_))) {
            found.retain(|c| !matches!(c, Self::Package(_)));
        }
        match &found[..] {
            [] => Err(format!(
                "no Xcode project, workspace or Swift package is in {} or just below it. Go to \
                 its directory, or name it with --project or --workspace",
                dir.display()
            )),
            [one] => Ok(one.clone()),
            several => {
                let names = several.iter().map(|c| {
                    let path = c.path().strip_prefix(dir).unwrap_or(c.path());
                    path.display().to_string()
                });
                Err(format!(
                    "there are several below {}: {}. Go to the directory of one, or name it with \
                     --project or --workspace",
                    dir.display(),
                    names.collect::<Vec<_>>().join(", ")
                ))
            }
        }
    }

    /// Those in the directories below `dir`. What is inside the directory of
    /// one belongs to it.
    fn below(dir: &Path) -> Vec<Self> {
        let mut found = Vec::new();
        let mut level = vec![dir.to_owned()];
        for _ in 0..DEPTH {
            let inside = level.iter().flat_map(|dir| directories(dir)).collect();
            level = without_ignored(dir, inside);
            level.retain(|dir| {
                let here = Self::all_in(dir);
                let none = here.is_empty();
                found.extend(here);
                none
            });
        }
        found
    }

    /// What [`Self::directly_in`] chooses from.
    fn all_in(dir: &Path) -> Vec<Self> {
        for (end, of) in [
            ("xcworkspace", Self::Workspace as fn(PathBuf) -> Self),
            ("xcodeproj", Self::Project),
        ] {
            let found = ending_in(dir, end);
            if !found.is_empty() {
                return found.into_iter().map(of).collect();
            }
        }
        match dir.join("Package.swift").is_file() {
            true => vec![Self::Package(dir.to_owned())],
            false => Vec::new(),
        }
    }

    /// The one in `dir`. A workspace comes before the projects it is made
    /// of, and a project before a package.
    fn directly_in(dir: &Path) -> Result<Option<Self>, String> {
        fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut found = Self::all_in(dir);
        let option = match &found[..] {
            [] | [_] => return Ok(found.pop()),
            [Self::Workspace(_), ..] => "--workspace",
            _ => "--project",
        };
        let names = found.iter().filter_map(|c| c.path().file_name());
        let names: Vec<_> = names.map(|n| n.to_string_lossy()).collect();
        Err(format!(
            "there are several here: {}. Name one with {option}",
            names.join(", ")
        ))
    }

    pub(crate) fn args(&self) -> Vec<String> {
        match self {
            Self::Workspace(path) => vec!["-workspace".into(), path.display().to_string()],
            Self::Project(path) => vec!["-project".into(), path.display().to_string()],
            Self::Package(_) => Vec::new(),
        }
    }

    /// The directory that `xcodebuild` is run in.
    pub fn dir(&self) -> &Path {
        match self {
            Self::Workspace(path) | Self::Project(path) => path.parent().unwrap_or(path),
            Self::Package(dir) => dir,
        }
    }
}

/// What is in `dir` and has the extension `end`, by name.
fn ending_in(dir: &Path, end: &str) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut paths: Vec<PathBuf> = (entries.map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == end))
        .collect();
    paths.sort();
    paths
}

/// The directories in `dir` where a project of the user's may be, by name.
fn directories(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut found: Vec<PathBuf> = entries
        // Not what a link leads to.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && !NOT_OURS.contains(&&*name)
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// `paths` without those that git ignores, where `dir` is in a repository.
fn without_ignored(dir: &Path, mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let ignored = || {
        let mut git = Command::new("git")
            .args(["check-ignore", "-z", "--stdin"])
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut asked = Vec::new();
        for path in &paths {
            asked.extend_from_slice(path.to_str()?.as_bytes());
            asked.push(0);
        }
        let mut stdin = git.stdin.take()?;
        // It answers as it reads, so one side has to be a thread's.
        let writes = std::thread::spawn(move || stdin.write_all(&asked));
        let told = git.wait_with_output().ok()?;
        let _ = writes.join();
        String::from_utf8(told.stdout).ok()
    };
    if let Some(ignored) = ignored() {
        let ignored: Vec<&Path> = ignored.split('\0').map(Path::new).collect();
        paths.retain(|p| !ignored.contains(&p.as_path()));
    }
    paths
}

#[derive(Deserialize)]
struct Listed {
    #[serde(alias = "project")]
    workspace: Schemes,
}

#[derive(Deserialize)]
struct Schemes {
    #[serde(default)]
    schemes: Vec<String>,
}

/// The scheme to build, of what `xcodebuild -list -json` told.
pub(crate) fn scheme(told: &str) -> Result<String, String> {
    // Notes of its own can come first.
    let json = told.find('{').map_or("", |at| &told[at..]);
    let listed: Listed =
        serde_json::from_str(json).map_err(|_| "xcodebuild lists no schemes".to_owned())?;
    match &listed.workspace.schemes[..] {
        [] => Err("it has no scheme".into()),
        [one] => Ok(one.clone()),
        several => Err(format!(
            "it has several schemes. Name one with --scheme: {}",
            several.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_only_one_below_is_taken_and_several_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let make = |path: &str| fs::create_dir_all(root.join(path)).unwrap();
        let find = || Container::find(root);
        for passed_over in [
            "ios/Pods/Pods.xcodeproj",
            "node_modules/lib/ios/Lib.xcodeproj",
            ".cache/x/X.xcodeproj",
            "a/b/c/TooDeep.xcodeproj",
        ] {
            make(passed_over);
        }
        assert!(find().unwrap_err().contains("or just below it"));
        make("ios/ChecklistApp.xcodeproj/project.xcworkspace");
        make("packages/Core");
        fs::write(root.join("packages/Core/Package.swift"), "").unwrap();
        let app = Container::Project(root.join("ios/ChecklistApp.xcodeproj"));
        assert_eq!(find(), Ok(app.clone()));
        make("apps/mac/Mac.xcworkspace");
        make("apps/mac/Mac.xcodeproj");
        let several = find().unwrap_err();
        let mac = Path::new("apps").join("mac").join("Mac.xcworkspace");
        assert!(several.contains(mac.to_str().unwrap()), "{several}");
        assert!(several.contains("ChecklistApp.xcodeproj"), "{several}");
        assert!(!several.contains("Mac.xcodeproj"), "{several}");
        // Git ignores the other.
        let git = Command::new("git").args(["init", "-q"]).arg(root).status();
        assert!(git.unwrap().success());
        fs::write(root.join(".gitignore"), "/apps/mac/\n").unwrap();
        assert_eq!(find(), Ok(app));
    }
}
