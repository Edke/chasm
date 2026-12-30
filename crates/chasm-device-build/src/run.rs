//! Running `xcodebuild` so that it never outlives who asked for it, and so
//! that it leaves the project as it was.

use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::project::Container;

/// How long it may write nothing to its log. A large module can take many
/// minutes without a word.
const QUIET: Duration = Duration::from_secs(30 * 60);

/// How one run of `xcodebuild` went.
pub(crate) struct Ran {
    pub ok: bool,
    pub log: String,
}

/// The directory of a project's builds, for one build at a time.
pub(crate) struct Turn(File);

impl Turn {
    /// Waits until no other build uses `home`.
    pub fn take(home: &Path, say: &mut dyn FnMut(&str)) -> Result<Self, String> {
        let error = |e: std::io::Error| format!("{}: {e}", home.display());
        fs::create_dir_all(home).map_err(error)?;
        let mut open = File::options();
        let open = open.create(true).truncate(false).write(true);
        let file = open.open(home.join("lock")).map_err(error)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                say("Another build of this project is going on. Waiting for it.");
                file.lock().map_err(error)?;
            }
            Err(TryLockError::Error(e)) => return Err(error(e)),
        }
        Ok(Self(file))
    }
}

pub(crate) fn xcodebuild(
    turn: &Turn,
    dir: &Path,
    args: &[String],
    log: &Path,
) -> Result<Ran, String> {
    command(turn, "xcodebuild", dir, args, log, QUIET)
}

pub(crate) fn gradle(turn: &Turn, dir: &Path, args: &[String], log: &Path) -> Result<Ran, String> {
    command(turn, "./gradlew", dir, args, log, QUIET)
}

/// Runs its arguments from the third on in the background, and ends their
/// process group once its own input ends, which it does however the parent
/// comes to its end. `$1` is the lock's descriptor: this script holds it
/// until the command is gone, and nothing the command starts can keep it.
/// Bash would tell of the watcher's death in the log if it weren't disowned.
#[cfg(unix)]
const SCRIPT: &str = r#"
lock=$1; shift
exec 3<&0
trap : TERM INT HUP
eval "\"\$@\" </dev/null 3<&- $lock>&- &"
work=$!
(
  eval "exec $lock>&-"
  trap : TERM
  while read -r _ <&3; do :; done
  kill -TERM 0
  sleep 5
  kill -KILL 0
) >/dev/null 2>&1 &
watch=$!
disown $watch
while :; do
  wait $work; code=$?
  kill -0 $work 2>/dev/null || break
done
kill -KILL $watch 2>/dev/null
exit $code
"#;

#[cfg(unix)]
fn command(
    turn: &Turn,
    program: &str,
    dir: &Path,
    args: &[String],
    log: &Path,
    quiet: Duration,
) -> Result<Ran, String> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let error = |e: std::io::Error| format!("cannot run {program}: {e}");
    let to = File::create(log).map_err(|e| format!("{}: {e}", log.display()))?;
    // SAFETY: the lock's descriptor is open, and the new one is nobody
    // else's. It is above those the script names itself.
    let lock = unsafe {
        let fd = libc::fcntl(turn.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 20);
        if fd < 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        OwnedFd::from_raw_fd(fd)
    };
    let fd = lock.as_raw_fd();
    let mut command = Command::new("/bin/bash");
    if program == "./gradlew"
        && let Some(sdk) = chasm_device_android::host::Sdk::discover(None)
    {
        command
            .env("ANDROID_HOME", &sdk.root)
            .env("ANDROID_SDK_ROOT", &sdk.root);
    }
    command
        .args(["-c", SCRIPT, "chasm-build", &fd.to_string(), program])
        .args(args)
        .current_dir(dir)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(to.try_clone().map_err(error)?)
        .stderr(to);
    // SAFETY: `fcntl` may be called between fork and exec. Only the child
    // gets the descriptor.
    unsafe {
        command.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut child = command.spawn().map_err(error)?;
    let mut input = child.stdin.take();
    let written = || fs::metadata(log).map_or(0, |m| m.len());
    let (mut len, mut since) = (0, Instant::now());
    let status = loop {
        if let Some(status) = child.try_wait().map_err(error)? {
            break status;
        }
        let now = written();
        if now != len {
            (len, since) = (now, Instant::now());
        }
        if since.elapsed() >= quiet {
            input = None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if input.is_none() {
        return Err(format!(
            "{program} said nothing for {} minutes and was ended. What it said before is in {}",
            quiet.as_secs() / 60,
            log.display()
        ));
    }
    let said = fs::read(log).map_err(error)?;
    Ok(Ran {
        ok: status.success(),
        log: String::from_utf8_lossy(&said).into_owned(),
    })
}

#[cfg(not(unix))]
fn command(
    turn: &Turn,
    program: &str,
    _: &Path,
    _: &[String],
    _: &Path,
    _: Duration,
) -> Result<Ran, String> {
    let _ = &turn.0;
    Err(format!("{program} needs a Mac"))
}

/// What `xcodebuild` writes into a project when it looks up the versions of
/// packages, as it was before. It is put back when this is dropped.
pub(crate) struct AsItWas {
    /// The file with the versions, and what it said.
    resolved: PathBuf,
    said: Option<Vec<u8>>,
    /// Directories that weren't there, the outermost first.
    new: Vec<PathBuf>,
}

impl AsItWas {
    pub fn note(container: &Container) -> Self {
        let shared = "xcshareddata/swiftpm/Package.resolved";
        let (resolved, more) = match container {
            Container::Workspace(path) => (path.join(shared), None),
            Container::Project(path) => (path.join("project.xcworkspace").join(shared), None),
            Container::Package(dir) => (dir.join("Package.resolved"), Some(dir.join(".swiftpm"))),
        };
        let within = |dir: &&Path| dir.starts_with(container.path()) && !dir.exists();
        let mut new: Vec<PathBuf> = (resolved.ancestors().skip(1))
            .take_while(within)
            .map(Path::to_owned)
            .collect();
        new.reverse();
        new.extend(more.filter(|dir| !dir.exists()));
        Self {
            said: fs::read(&resolved).ok(),
            resolved,
            new,
        }
    }
}

impl Drop for AsItWas {
    fn drop(&mut self) {
        let now = fs::read(&self.resolved).ok();
        match &self.said {
            _ if now == self.said => {}
            Some(said) => drop(fs::write(&self.resolved, said)),
            None => drop(fs::remove_file(&self.resolved)),
        }
        // Only what is empty goes: the rest is somebody else's.
        for dir in self.new.iter().rev() {
            remove_empty(dir);
        }
    }
}

/// Deletes a directory if there is no file anywhere in it.
fn remove_empty(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty(&entry.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use super::*;

    fn script(home: &Path, text: &str, quiet: Duration) -> Result<Ran, String> {
        let turn = Turn::take(home, &mut |_| {}).unwrap();
        let args = ["-c".to_owned(), text.to_owned()];
        command(&turn, "sh", home, &args, &home.join("log"), quiet)
    }

    fn runs(pid: &str) -> bool {
        let mut ps = Command::new("ps");
        let out = ps.args(["-o", "stat=", "-p", pid]).output().unwrap();
        let stat = String::from_utf8(out.stdout).unwrap();
        !stat.trim().is_empty() && !stat.contains('Z')
    }

    fn wait(what: &str, done: impl Fn() -> bool) {
        let begun = Instant::now();
        while !done() {
            assert!(begun.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn it_tells_how_the_command_ended_and_what_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let ran = script(dir.path(), "echo out; echo err >&2", QUIET).unwrap();
        assert!(ran.ok);
        assert_eq!(ran.log, "out\nerr\n");
        assert!(!script(dir.path(), "exit 65", QUIET).unwrap().ok);
    }

    #[test]
    fn one_that_hangs_is_ended_with_all_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let text = "sleep 100 & echo $!; wait";
        let quiet = Duration::from_millis(500);
        let why = script(dir.path(), text, quiet).err().unwrap();
        assert!(why.contains("said nothing"), "{why}");
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        let pid = log.lines().next().unwrap().to_owned();
        wait("the command's own to end", || !runs(&pid));
    }

    /// Run by the test below as a process of its own.
    #[test]
    fn builds_until_killed() {
        let Some(home) = std::env::var_os("CHASM_TEST_BUILD") else {
            return;
        };
        let _ = script(Path::new(&home), "echo $$; sleep 100", QUIET);
    }

    #[test]
    fn it_ends_with_who_asked_and_the_next_build_waits_for_that() {
        let dir = tempfile::tempdir().unwrap();
        let mut asker = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "run::tests::builds_until_killed"])
            .env("CHASM_TEST_BUILD", dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let log = dir.path().join("log");
        let said = || fs::read_to_string(&log).unwrap_or_default();
        wait("the build", || said().ends_with('\n'));
        let pid = said().trim().to_owned();
        assert!(runs(&pid));
        let lock = File::open(dir.path().join("lock")).unwrap();
        assert!(lock.try_lock().is_err());
        // Nothing of its own can run then.
        asker.kill().unwrap();
        asker.wait().unwrap();
        lock.lock().unwrap();
        assert!(!runs(&pid));
    }

    #[test]
    fn what_a_build_adds_to_a_project_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let container = Container::Project(dir.path().join("App.xcodeproj"));
        let shared = container.path().join("project.xcworkspace/xcshareddata");
        let resolved = shared.join("swiftpm/Package.resolved");
        fs::create_dir(container.path()).unwrap();
        let resolves = |said: &str| {
            fs::create_dir_all(resolved.parent().unwrap()).unwrap();
            fs::write(&resolved, said).unwrap();
        };
        let was = AsItWas::note(&container);
        resolves("new");
        drop(was);
        assert_eq!(fs::read_dir(container.path()).unwrap().count(), 0);
        // What somebody else put there stays.
        let was = AsItWas::note(&container);
        resolves("new");
        fs::write(shared.join("mine"), "").unwrap();
        drop(was);
        assert!(shared.join("mine").exists() && !resolved.exists());
        // One that was there is as it was.
        resolves("old");
        let was = AsItWas::note(&container);
        resolves("new");
        drop(was);
        assert_eq!(fs::read(&resolved).unwrap(), b"old");
    }
}
