//! `chasm worktree` against a live chasmd and a real repository.

use crate::support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use support::chasm_bin;

/// A chasmd on a channel of its own with a registered repository, `proj`,
/// and an `xdg` config home to hold a global workmux config. Dropping it
/// ends chasmd.
struct Chasm {
    /// First, to drop before the home chasmd's files are in.
    _end: chasm_run::procs::ChannelGuard,
    channel: String,
    home: tempfile::TempDir,
    vars: Vec<(&'static str, OsString)>,
    repo: PathBuf,
}

impl Chasm {
    fn start(name: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(home.path()).unwrap().join("proj");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(home.path().join("xdg")).unwrap();
        // chasmd's git commits a rebase with the user's identity.
        std::fs::write(
            home.path().join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@t\n",
        )
        .unwrap();
        let channel = format!("test-worktree-{name}-{}", std::process::id());
        let uid = std::os::unix::fs::MetadataExt::uid(&home.path().metadata().unwrap());
        let paths = chasm_core::channel::ChannelPaths::new(
            chasm_core::channel::Channel::parse(&channel).unwrap(),
            home.path(),
            uid,
        );
        let chasm = Self {
            _end: chasm_run::procs::ChannelGuard::new(paths),
            channel,
            vars: vec![
                (
                    "CHASMD_BIN",
                    chasm_fake::locate::cargo_bin(
                        "chasm-daemon",
                        "chasmd",
                        "CHASM_TEST_CHASMD_BIN",
                    )
                    .into(),
                ),
                (
                    "CHASM_SHIM_BIN",
                    chasm_fake::locate::cargo_bin(
                        "chasm-shim",
                        "chasm-shim",
                        "CHASM_TEST_SHIM_BIN",
                    )
                    .into(),
                ),
            ],
            home,
            repo,
        };
        chasm.git(&chasm.repo, &["init", "-q", "-b", "main"]);
        chasm.commit(&chasm.repo, "README", "init\n");
        chasm.ok(&["ctl", "start"]);
        chasm.ok(&["ctl", "project", "add", chasm.repo.to_str().unwrap()]);
        chasm
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = chasm_fake::locate::channel_command(chasm_bin());
        cmd.args(args)
            .current_dir(dir)
            .env("CHASM_CHANNEL", &self.channel)
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("xdg"))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env_remove("CHASM_SESSION")
            .env_remove("CHASM_WORKTREE")
            .envs(self.vars.iter().map(|(k, v)| (k, v)));
        cmd
    }

    /// `chasm args` in the repository.
    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.repo, args)
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .env("HOME", self.home.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Commits `content` to `file` in `dir`.
    fn commit(&self, dir: &Path, file: &str, content: &str) {
        std::fs::write(dir.join(file), content).unwrap();
        self.git(dir, &["add", file]);
        self.git(dir, &["commit", "-q", "-m", file]);
    }

    /// A worktree of a new branch `name` off main, with one commit.
    fn worktree(&self, name: &str) -> PathBuf {
        let path = self.repo.parent().unwrap().join(name);
        self.git(
            &self.repo,
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
        let path = std::fs::canonicalize(path).unwrap();
        self.commit(&path, &format!("{name}.txt"), "x\n");
        path
    }

    fn branch_hooks(&self, yaml: &str) {
        let config = chasm_worktree::workmux::convert(yaml, None).unwrap();
        for entry in std::fs::read_dir(self.repo.parent().unwrap()).unwrap() {
            let dir = entry.unwrap().path();
            if dir.join(".git").is_file() {
                std::fs::write(dir.join(".chasm.yaml"), &config.project).unwrap();
            }
        }
    }

    fn rev(&self, rev: &str) -> String {
        self.git(&self.repo, &["rev-parse", rev])
    }

    fn branch_exists(&self, name: &str) -> bool {
        !self.git(&self.repo, &["branch", "--list", name]).is_empty()
    }

    /// A commit on main after the worktree branched, so the branch is
    /// diverged.
    fn advance_main(&self) {
        self.commit(&self.repo, "main.txt", "m\n");
    }
}

fn text(out: &Output) -> String {
    format!(
        "exit {:?}\n{}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn merge_fast_forwards_and_removes_the_worktree_and_its_branch_by_default() {
    let chasm = Chasm::start("merge");
    let path = chasm.worktree("feat");
    let tip = chasm.rev("feat");
    let out = chasm.run(&["worktree", "merge", "feat"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(chasm.rev("main"), tip);
    assert!(!path.exists());
    assert!(!chasm.branch_exists("feat"));
    let removed = chasm.ok(&["worktree", "removed"]);
    assert!(removed.contains("feat"), "{removed}");

    // `--keep-branch` removes only the worktree.
    let path = chasm.worktree("kept");
    let tip = chasm.rev("kept");
    // Forcing is for a worktree that stays: removing one takes its agents'
    // directory.
    let main = chasm.rev("main");
    let out = chasm.run(&["worktree", "merge", "kept", "-f"]);
    assert!(
        !out.status.success() && stderr(&out).contains("--keep"),
        "{}",
        text(&out)
    );
    assert_eq!(chasm.rev("main"), main);
    chasm.ok(&["worktree", "merge", "kept", "--keep-branch"]);
    assert_eq!(chasm.rev("main"), tip);
    assert!(!path.exists());
    assert!(chasm.branch_exists("kept"));

    // A base checked out nowhere moves too.
    let path = chasm.worktree("last");
    let tip = chasm.rev("last");
    chasm.git(&chasm.repo, &["switch", "-q", "-c", "elsewhere"]);
    chasm.ok(&["worktree", "merge", "last", "--keep", "-f"]);
    assert_eq!(chasm.rev("main"), tip);
    assert_ne!(chasm.rev("elsewhere"), tip);
    assert!(path.exists());
    assert!(chasm.branch_exists("last"));
}

/// Record each hook's branch and first parent outside the checkouts.
/// Only the first merge stops at the barrier.
const MERGE_BARRIER: &str = r#"pre_merge:
  - |
    dir="$CHASM_PROJECT_ROOT/.."
    branch=$(git branch --show-current)
    echo "$branch $(git rev-parse HEAD^)" >> "$dir/hooks"
    if [ "$branch" = first ]; then
      while [ -d "$dir" ] && [ ! -f "$dir/release" ]; do sleep 0.05; done
      if [ -f "$dir/fail" ]; then echo "gate failed"; exit 7; fi
    fi
"#;

fn start_merge(chasm: &Chasm, name: &str, ahead: usize) -> Child {
    let log = chasm.home.path().join(format!("{name}.stderr"));
    let mut child = chasm
        .command(&chasm.repo, &["worktree", "merge", name, "--keep"])
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let (path, expected) = if ahead == 0 {
        (chasm.home.path().join("hooks"), "first ".to_owned())
    } else {
        (
            log.clone(),
            format!("waiting to merge into main ({ahead} ahead)"),
        )
    };
    let end = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&path)
        .unwrap_or_default()
        .contains(&expected)
    {
        assert!(
            child.try_wait().unwrap().is_none() && Instant::now() < end,
            "waiting for {expected}: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

#[test]
fn merges_gate_in_order_on_the_previous_merges_tip() {
    let chasm = Chasm::start("queue");
    for name in ["first", "second", "third", "other"] {
        chasm.worktree(name);
    }
    chasm.git(&chasm.repo, &["branch", "release"]);
    chasm.branch_hooks(MERGE_BARRIER);
    let initial = chasm.rev("main");
    let hooks = || std::fs::read_to_string(chasm.home.path().join("hooks")).unwrap();
    let first = start_merge(&chasm, "first", 0);
    let second = start_merge(&chasm, "second", 1);
    let third = start_merge(&chasm, "third", 2);
    // A waiter leaves its checkout available until its turn.
    chasm.ok(&["worktree", "rebase", "second"]);
    let duplicate = chasm.run(&["worktree", "merge", "first", "--keep"]);
    assert!(
        !duplicate.status.success() && stderr(&duplicate).contains("another worktree operation"),
        "{}",
        text(&duplicate)
    );
    chasm.ok(&["worktree", "merge", "other", "--into", "release", "--keep"]);
    assert_eq!(hooks(), format!("first {initial}\nother {initial}\n"));
    std::fs::write(chasm.home.path().join("release"), "").unwrap();
    for child in [first, second, third] {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }
    assert_eq!(
        hooks(),
        format!(
            "first {initial}\nother {initial}\nsecond {}\nthird {}\n",
            chasm.rev("first"),
            chasm.rev("second")
        )
    );
    assert_eq!(chasm.rev("main"), chasm.rev("third"));
}

#[test]
fn a_failed_merge_releases_the_next_live_waiter() {
    let chasm = Chasm::start("cancel");
    for name in ["first", "canceled", "next"] {
        chasm.worktree(name);
    }
    chasm.branch_hooks(MERGE_BARRIER);
    let initial = chasm.rev("main");
    let mut first = start_merge(&chasm, "first", 0);
    let mut canceled = start_merge(&chasm, "canceled", 1);
    let mut next = start_merge(&chasm, "next", 2);
    canceled.kill().unwrap();
    canceled.wait().unwrap();
    std::fs::write(chasm.home.path().join("fail"), "").unwrap();
    std::fs::write(chasm.home.path().join("release"), "").unwrap();
    assert!(!first.wait().unwrap().success());
    assert!(
        std::fs::read_to_string(chasm.home.path().join("first.stderr"))
            .unwrap()
            .contains("gate failed")
    );
    assert!(next.wait().unwrap().success());
    assert_eq!(chasm.rev("main"), chasm.rev("next"));
    assert_eq!(
        std::fs::read_to_string(chasm.home.path().join("hooks")).unwrap(),
        format!("first {initial}\nnext {initial}\n")
    );
}

#[test]
fn explicit_rebase_overrides_project_fast_forward_only() {
    let chasm = Chasm::start("fast");
    let path = chasm.worktree("feat");
    chasm.commit(&chasm.repo, "other", "diverged");
    let main = chasm.rev("main");
    let out = chasm.run(&["worktree", "merge", "feat", "--no-rebase"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(stderr(&out).contains("--no-rebase"), "{}", text(&out));
    assert_eq!(chasm.rev("main"), main);
    assert!(path.exists());

    std::fs::write(path.join(".chasm.yaml"), "worktree: {rebase: false}").unwrap();
    let out = chasm.run(&["worktree", "merge", "feat"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert_eq!(chasm.rev("main"), main);
    assert!(stderr(&out).contains("--rebase"), "{}", text(&out));
    chasm.ok(&["worktree", "merge", "feat", "--rebase", "--keep"]);
    assert_eq!(chasm.rev("main"), chasm.rev("feat"));
}

#[test]
fn rebase_follows_the_recorded_base_and_set_base_changes_it() {
    let chasm = Chasm::start("rebase");
    let path = chasm.worktree("feat");
    chasm.advance_main();
    let out = chasm.ok(&["worktree", "rebase", "feat"]);
    assert!(out.contains("rebased feat onto main"), "{out}");
    assert!(path.join("main.txt").exists());
    let out = chasm.ok(&["worktree", "rebase", "feat"]);
    assert!(out.contains("already on main"), "{out}");

    // Run from inside the worktree, onto a revision given.
    chasm.git(&chasm.repo, &["branch", "other", "main"]);
    chasm.commit(&chasm.repo, "main2.txt", "m\n");
    chasm.git(&chasm.repo, &["checkout", "-q", "other"]);
    chasm.commit(&chasm.repo, "other.txt", "o\n");
    chasm.git(&chasm.repo, &["checkout", "-q", "main"]);
    let out = chasm.run_in(&path, &["worktree", "set-base", "other"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        chasm.git(&chasm.repo, &["config", "branch.feat.chasm-base"]),
        "other"
    );
    let out = chasm.run_in(&path, &["worktree", "rebase"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(path.join("other.txt").exists());
    assert!(!path.join("main2.txt").exists());

    let out = chasm.run_in(&path, &["worktree", "rebase", "--onto", "main"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(path.join("main2.txt").exists());

    let out = chasm.run(&["worktree", "set-base", "nonesuch", "feat"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("isn't a local branch"),
        "{}",
        text(&out)
    );

    // A rebase that conflicts stops, and is left for the user.
    let path = chasm.worktree("clash");
    chasm.commit(&path, "README", "feature\n");
    chasm.commit(&chasm.repo, "README", "main\n");
    let out = chasm.run_in(&path, &["worktree", "rebase"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        stderr(&out).contains("chasm worktree rebase --continue"),
        "{}",
        text(&out)
    );
    let marker = chasm.git(&path, &["rev-parse", "--git-path", "rebase-merge"]);
    assert!(path.join(marker).exists());
    let out = chasm.run_in(&path, &["worktree", "rebase"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("operation in progress"),
        "{}",
        text(&out)
    );

    // It goes on once the conflict is resolved, not before.
    let out = chasm.run_in(&path, &["worktree", "rebase", "--continue"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(stderr(&out).contains("README"), "{}", text(&out));
    std::fs::write(path.join("README"), "both\n").unwrap();
    let out = chasm.run_in(&path, &["worktree", "rebase", "--continue"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(chasm.git(&path, &["show", "clash:README"]), "both");
    assert_eq!(chasm.git(&path, &["status", "--porcelain"]), "");
}

#[test]
fn list_and_path_describe_the_worktrees() {
    let chasm = Chasm::start("list");
    let path = chasm.worktree("feat");
    chasm.advance_main();
    std::fs::write(path.join("feat.txt"), "dirty\n").unwrap();

    let out = chasm.ok(&["worktree", "list"]);
    let line = out.lines().find(|l| l.starts_with("feat\t")).unwrap();
    assert!(line.contains("\tmain\t"), "{out}");
    assert!(line.contains("1 changed"), "{out}");
    assert!(line.contains("1 ahead, 1 behind"), "{out}");
    assert!(line.ends_with(path.to_str().unwrap()), "{out}");

    let json = chasm.ok(&["worktree", "list", "--json"]);
    let rows: Vec<serde_json::Value> = json
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["main"], true);
    assert_eq!(rows[1]["branch"], "feat");
    assert_eq!(rows[1]["base"], "main");
    assert_eq!(rows[1]["changed"], 1);
    assert_eq!(rows[1]["ahead"], 1);
    assert_eq!(rows[1]["behind"], 1);

    assert_eq!(
        chasm.ok(&["worktree", "path", "feat"]).trim(),
        path.to_str().unwrap()
    );
    assert_eq!(
        chasm.ok(&["worktree", "path", "main"]).trim(),
        chasm.repo.to_str().unwrap()
    );
    assert!(
        !chasm
            .run(&["worktree", "path", "nonesuch"])
            .status
            .success()
    );

    // A file stands for the project it is in.
    let out = chasm.ok(&[
        "ctl",
        "act",
        "new-worktree",
        "--project",
        chasm.repo.join("README").to_str().unwrap(),
        "from-file",
    ]);
    assert!(out.contains("from-file"), "{out}");
}

#[test]
fn remove_stops_for_what_would_be_lost_unless_forced() {
    let chasm = Chasm::start("remove");
    let path = chasm.worktree("feat");
    let out = chasm.run(&["worktree", "remove", "feat"]);
    assert!(!out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("1 unpushed commit"), "{}", text(&out));
    assert!(stdout.contains("not removed: -f to"), "{}", text(&out));
    assert!(path.exists());

    // Kept branch: its commit isn't lost, so nothing stops it.
    let out = chasm.run(&["worktree", "remove", "feat", "--keep-branch"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!path.exists());
    assert!(chasm.branch_exists("feat"));

    let path = chasm.worktree("two");
    std::fs::write(path.join("scratch"), "u\n").unwrap();
    let out = chasm.run(&["worktree", "remove", "two"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(path.exists());
    let out = chasm.run(&["worktree", "remove", "two", "-f"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!path.exists());
    assert!(!chasm.branch_exists("two"));

    // Merged and clean, so it goes without -f.
    let path = chasm.worktree("three");
    chasm.ok(&["worktree", "merge", "three", "--keep"]);
    chasm.ok(&["worktree", "remove", "three"]);
    assert!(!path.exists());
}

/// From a terminal of the worktree itself: the command asking and the
/// prompt's gitstatusd need no `-f`, a background job does.
#[test]
fn remove_from_its_own_terminal_stops_only_for_other_commands() {
    let chasm = Chasm::start("own-terminal");
    let path = chasm.worktree("own");
    let out = chasm.home.path().join("out");
    let script = chasm.home.path().join("script");
    let (bin, log) = (chasm_bin(), out.display());
    // `sh script` is an ancestor of the command too. The job's group and
    // parent end, as gitstatusd's do.
    // Removal is asked once both jobs run under their names and chasmd has
    // attached, so it can read the run's processes.
    std::fs::write(
        &script,
        format!(
            "(bash -c 'echo $$ >\"{log}.pid\"; exec -a gitstatusd sleep 300' &)\n\
             sleep 300 & job=$!\n\
             named() {{ case \"$(ps -o args= -p \"$1\")\" in \"$2\"*) ;; *) false ;; esac; }}\n\
             tries=0\n\
             until named \"$(cat '{log}.pid')\" gitstatusd && named $job sleep &&\n\
             \x20 '{bin}' terminal list | grep -q running || [ $tries -ge 200 ]; do\n\
             \x20 tries=$((tries + 1)); sleep 0.05\n\
             done\n\
             '{bin}' worktree remove own --keep-branch >'{log}.busy' 2>&1\n\
             echo \"exit $?\" >>'{log}.busy'\n\
             kill $job; wait $job 2>/dev/null\n\
             '{bin}' worktree remove own --keep-branch >'{log}.idle' 2>&1\n\
             echo \"exit $?\" >>'{log}.idle'\n",
            bin = Path::new(&bin).display(),
        ),
    )
    .unwrap();
    chasm.ok(&[
        "terminal",
        "create",
        "--worktree",
        path.to_str().unwrap(),
        "--command",
        &format!("sh '{}'; true", script.display()),
    ]);
    let read = |name: &str| {
        std::fs::read_to_string(format!("{log}.{name}")).unwrap_or_else(|e| e.to_string())
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "not removed: {}\n{}",
            read("busy"),
            read("idle")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let busy = read("busy");
    assert!(busy.contains("stops: sleep (in a shell)\n"), "{busy}");
    assert!(busy.contains("not removed: -f to stop 1"), "{busy}");
    assert!(busy.contains("exit 1"), "{busy}");
    let idle = read("idle");
    assert!(!idle.contains("stops:"), "{idle}");
    assert!(!idle.contains("not removed"), "{idle}");
}

#[test]
fn a_failing_pre_merge_hook_shows_its_output_and_merges_nothing() {
    let chasm = Chasm::start("hook");
    let path = chasm.worktree("feat");
    chasm.branch_hooks("pre_merge:\n  - echo lint says no; exit 3\n");
    let main = chasm.rev("main");
    let out = chasm.run(&["worktree", "merge", "feat"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(stderr(&out).contains("lint says no"), "{}", text(&out));
    assert_eq!(chasm.rev("main"), main);
    assert!(path.exists());
}
