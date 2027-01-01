#![cfg(unix)]
//! The lifecycle on throwaway repositories, with an environment built from
//! scratch so the user's git and workmux configuration never leak in.
//! Hooks run through a `hook_shell` that records each call.

#![allow(clippy::disallowed_methods)]

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chasm_catalog::{Catalog, Project, Tools};
use chasm_worktree::inspect::{self, Upstream};
use chasm_worktree::land::{self, LandRequest, Landed};
use chasm_worktree::remove::{self, BranchOutcome, RemoveError};
use chasm_worktree::snapshot::{self, EXPIRY_MS};
use chasm_worktree::{CreatePlan, CreateRequest, FailKind, Source, Step, StepCtx, create, list};

mod support;
use support::{link_script, real_git};

/// Records its call, then runs the command with sh.
const RECORDER: &str = r#"#!/bin/sh
cmd="$2"
{
  printf 'cmd=%s\n' "$cmd"
  printf 'cwd=%s\n' "$(pwd -P)"
  printf 'handle=%s wm=%s path=%s root=%s config=%s\n' "$CHASM_HANDLE" "$CHASM_HANDLE" "$CHASM_WORKTREE" "$CHASM_PROJECT_ROOT" "$CHASM_CONFIG_DIR"
} >> "$RECORD"
exec sh -c "$cmd"
"#;

const NOW: i64 = 1_796_563_845_000;

struct Sandbox {
    _dir: tempfile::TempDir,
    tools: Tools,
    root: PathBuf,
}

impl Sandbox {
    fn new(workmux_yaml: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("chasm wt ")
            .tempdir()
            .unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        for sub in ["bin", "home", "xdg"] {
            fs::create_dir_all(base.join(sub)).unwrap();
        }
        link_script(&base.join("bin/recorder"), RECORDER);
        // Ahead of /usr/bin, whose git on macOS is a slower stand-in.
        std::os::unix::fs::symlink(real_git(), base.join("bin/git")).unwrap();
        let mut path = OsString::from(base.join("bin"));
        path.push(":/usr/bin:/bin");
        let env: Vec<(OsString, OsString)> = vec![
            ("PATH".into(), path),
            ("HOME".into(), base.join("home").into()),
            ("XDG_CONFIG_HOME".into(), base.join("xdg").into()),
            ("RECORD".into(), base.join("record").into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_AUTHOR_NAME".into(), "t".into()),
            ("GIT_AUTHOR_EMAIL".into(), "t@t".into()),
            ("GIT_COMMITTER_NAME".into(), "t".into()),
            ("GIT_COMMITTER_EMAIL".into(), "t@t".into()),
        ];
        let converted = chasm_worktree::workmux::convert(workmux_yaml, None).unwrap();
        let mut worktree = chasm_config::parse(&converted.personal, "test", &base)
            .config
            .unwrap()
            .worktree
            .defaults;
        worktree.hook_shell = vec!["recorder".into(), "-c".into()];
        let tools = Tools {
            worktree,
            git: "git".into(),
            env,
            lease: None,
        };
        let root = base.join("repo");
        fs::create_dir(&root).unwrap();
        let sb = Self {
            _dir: dir,
            tools,
            root,
        };
        sb.git(&sb.root, &["init", "-q", "-b", "main"]);
        fs::write(sb.root.join("README"), "hello\n").unwrap();
        fs::write(
            sb.root.join(".gitignore"),
            "*.log\n.env\nhistory/\nnode_modules/\n",
        )
        .unwrap();
        fs::write(sb.root.join(".chasm.yaml"), converted.project).unwrap();
        sb.git(&sb.root, &["add", "-A"]);
        sb.git(&sb.root, &["commit", "-q", "-m", "init"]);
        sb
    }

    fn base(&self) -> PathBuf {
        self.root.parent().unwrap().to_path_buf()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env_clear()
            .envs(self.tools.env.iter().cloned())
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn project(&self) -> Project {
        Catalog::load(&self.tools, &self.root).unwrap().project
    }

    fn record(&self) -> String {
        fs::read_to_string(self.base().join("record")).unwrap_or_default()
    }

    fn plan(&self, branch: &str) -> CreatePlan {
        create::plan(
            &self.tools,
            &self.project(),
            &CreateRequest {
                branch: Some(branch),
                generated: None,
                base: None,
                start: None,
            },
        )
        .unwrap()
    }

    /// Runs every step; the index and error of the first that fails.
    fn create(
        &self,
        plan: &CreatePlan,
        from: usize,
    ) -> (Vec<String>, Result<(), (usize, chasm_worktree::StepError)>) {
        if from == 0 {
            plan.place(&self.tools).unwrap();
        }
        self.run_steps(plan, from)
    }

    fn run_steps(
        &self,
        plan: &CreatePlan,
        from: usize,
    ) -> (Vec<String>, Result<(), (usize, chasm_worktree::StepError)>) {
        let stop = AtomicBool::new(false);
        let mut lines = Vec::new();
        let mut on_line = |l: &str| lines.push(l.to_owned());
        let mut ctx = StepCtx {
            tools: &self.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut on_line,
            on_progress: &mut |_| {},
            on_spawn: &mut |_| {},
        };
        for i in from..plan.steps.len() {
            match plan.run(i, &mut ctx) {
                Ok(None) => {}
                Ok(Some(warning)) => (ctx.on_line)(&format!("chasm warns: {warning}")),
                Err(e) => return (lines, Err((i, e))),
            }
        }
        (lines, Ok(()))
    }

    fn created(&self, branch: &str) -> PathBuf {
        let plan = self.plan(branch);
        let (_, result) = self.create(&plan, 0);
        result.unwrap();
        plan.path
    }

    /// Rebases the worktree at `path` onto its base.
    fn rebase(&self, path: &Path) -> Result<land::Rebased, chasm_worktree::StepError> {
        let project = self.project();
        let worktrees = chasm_catalog::list_worktrees(&self.tools, &project).unwrap();
        let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
        let stop = AtomicBool::new(false);
        let mut ctx = StepCtx {
            tools: &self.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut |_| {},
            on_progress: &mut |_| {},
            on_spawn: &mut |_| {},
        };
        land::rebase(&project, worktree, None, &mut ctx)
    }

    /// Merges the worktree at `path` into its base as the app does.
    fn merge_into_base(&self, path: &Path) -> Result<land::Merged, land::MergeRefused> {
        self.merge(path, None)
    }

    /// Merges the worktree at `path` into `into`, else its base, rebasing
    /// it first if it has to be.
    fn merge(&self, path: &Path, into: Option<&str>) -> Result<land::Merged, land::MergeRefused> {
        let project = self.project();
        let worktrees = chasm_catalog::list_worktrees(&self.tools, &project).unwrap();
        let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
        let stop = AtomicBool::new(false);
        let mut ctx = StepCtx {
            tools: &self.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut |_| {},
            on_progress: &mut |_| {},
            on_spawn: &mut |_| {},
        };
        let options = land::MergeOptions {
            into,
            rebase: Some(true),
            no_verify: false,
            rebase_busy: false,
        };
        land::merge(
            &project,
            worktree,
            &options,
            &mut ctx,
            &mut |_| {},
            &mut || Ok(false),
        )
    }

    /// Merges the worktree at `path` into its base with no rebase option
    /// given; the lines it printed too.
    fn merge_default(
        &self,
        path: &Path,
    ) -> (Vec<String>, Result<land::Merged, land::MergeRefused>) {
        let project = self.project();
        let worktrees = chasm_catalog::list_worktrees(&self.tools, &project).unwrap();
        let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
        let stop = AtomicBool::new(false);
        let mut lines = Vec::new();
        let mut on_line = |l: &str| lines.push(l.to_owned());
        let mut ctx = StepCtx {
            tools: &self.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut on_line,
            on_progress: &mut |_| {},
            on_spawn: &mut |_| {},
        };
        let options = land::MergeOptions::default();
        let result = land::merge(
            &project,
            worktree,
            &options,
            &mut ctx,
            &mut |_| {},
            &mut || Ok(false),
        );
        (lines, result)
    }

    /// The base of the worktree at `path`.
    fn branch_base(&self, path: &Path) -> Option<String> {
        let project = self.project();
        let worktrees = chasm_catalog::list_worktrees(&self.tools, &project).unwrap();
        let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
        land::base(&self.tools, &project, worktree).map(|base| base.name().to_owned())
    }

    /// Merges the worktree at `path`.
    fn land(
        &self,
        path: &Path,
        rebase: bool,
        no_verify: bool,
    ) -> Result<Landed, chasm_worktree::StepError> {
        let project = self.project();
        let worktrees = chasm_catalog::list_worktrees(&self.tools, &project).unwrap();
        let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
        let stop = AtomicBool::new(false);
        let mut on_line = |_: &str| {};
        let mut ctx = StepCtx {
            tools: &self.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut on_line,
            on_progress: &mut |_| {},
            on_spawn: &mut |_| {},
        };
        land::land(
            &project,
            &LandRequest {
                worktree,
                into: None,
                rebase: Some(rebase),
                no_verify,
            },
            &mut ctx,
        )
    }

    fn remove(
        &self,
        path: &Path,
        token: &inspect::Token,
        delete_branch: bool,
    ) -> Result<remove::Removed, RemoveError> {
        let plan = remove::plan(&self.tools, &self.project(), path, delete_branch).unwrap();
        let stop = AtomicBool::new(false);
        let mut on_line = |_: &str| {};
        let mut ctx = StepCtx {
            tools: &self.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut on_line,
            on_progress: &mut |_| {},
            on_spawn: &mut |_| {},
        };
        plan.run(token, None, NOW, &mut ctx, &mut |_| {}, &mut || {})
    }
}

#[test]
fn create_copies_links_and_runs_hooks_in_the_configured_shell() {
    let sb = Sandbox::new(
        "files:\n  copy: ['conf/*.toml', missing.txt, 'nomatch/*.x']\n  symlink: [history/, .env]\npost_create:\n  - echo one\n  - echo two >&2\n",
    );
    fs::create_dir_all(sb.root.join("conf")).unwrap();
    fs::write(sb.root.join("conf/a.toml"), "a").unwrap();
    fs::write(sb.root.join("conf/b.txt"), "b").unwrap();
    fs::create_dir(sb.root.join("history")).unwrap();
    fs::write(sb.root.join(".env"), "SECRET=1").unwrap();

    let plan = sb.plan("feature/Login");
    assert!(!plan.steps.contains(&chasm_worktree::Step::Name));
    assert_eq!(plan.handle, "feature-login");
    assert_eq!(plan.path, sb.base().join("repo__worktrees/feature-login"));
    assert_eq!(plan.steps.len(), 4, "{:?}", plan.steps);
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert!(lines.contains(&"one".to_owned()), "{lines:?}");
    assert!(lines.contains(&"two".to_owned()), "{lines:?}");

    let wt = &plan.path;
    assert_eq!(sb.git(wt, &["branch", "--show-current"]), "feature/Login");
    assert_eq!(
        sb.git(&sb.root, &["config", "branch.feature/Login.chasm-base"]),
        "main"
    );
    assert_eq!(fs::read_to_string(wt.join("conf/a.toml")).unwrap(), "a");
    assert!(!wt.join("conf/b.txt").exists());
    assert_eq!(
        fs::read_link(wt.join("history")).unwrap(),
        Path::new("../../repo/history")
    );
    assert_eq!(fs::read_to_string(wt.join(".env")).unwrap(), "SECRET=1");

    let record = sb.record();
    let real = fs::canonicalize(wt).unwrap();
    assert!(record.contains("cmd=echo one\n"), "{record}");
    assert!(
        record.contains(&format!("cwd={}\n", real.display())),
        "{record}"
    );
    assert!(
        record.contains(&format!(
            "handle=feature-login wm=feature-login path={} root={} config={}",
            wt.display(),
            sb.root.display(),
            wt.display()
        )),
        "{record}"
    );
}

/// Links lead to the main checkout, so they outlive the worktree another was
/// created from.
#[test]
fn links_survive_the_worktree_they_were_created_from() {
    let sb = Sandbox::new("");
    let nested = sb.root.join("pkg");
    fs::create_dir(&nested).unwrap();
    let symlink = "worktree: {files: {symlink: [AGENTS.md, .env, history, only-here]}}";
    for dir in [&sb.root, &nested] {
        fs::write(dir.join(".chasm.yaml"), symlink).unwrap();
    }
    fs::write(
        sb.root.join(".gitignore"),
        "AGENTS.md\n.env\nhistory\nonly-here\nCLAUDE.local.md\n",
    )
    .unwrap();
    sb.git(&sb.root, &["add", "-A"]);
    sb.git(&sb.root, &["commit", "-qm", "configs"]);
    // The user's own link, to a file outside the repository.
    let env = sb.base().join("shared.env");
    fs::write(&env, "one").unwrap();
    for dir in [&sb.root, &nested] {
        fs::write(dir.join("AGENTS.md"), "rules").unwrap();
        fs::write(dir.join("CLAUDE.local.md"), "notes").unwrap();
        fs::create_dir(dir.join("history")).unwrap();
        fs::write(dir.join("history/plan.md"), "plan").unwrap();
        std::os::unix::fs::symlink(&env, dir.join(".env")).unwrap();
    }

    let start = |branch: &str, start: &Path| {
        let request = CreateRequest {
            branch: Some(branch),
            generated: None,
            base: None,
            start: Some(start),
        };
        let plan = create::plan(&sb.tools, &sb.project(), &request).unwrap();
        sb.create(&plan, 0).1.unwrap();
        plan.path
    };
    for rel in ["", "pkg"] {
        let first = start(&format!("first{rel}"), &sb.root.join(rel));
        // Files of the first worktree's own, in place of a link and beside.
        let agents = first.join(rel).join("AGENTS.md");
        fs::remove_file(&agents).unwrap();
        fs::write(&agents, "its own").unwrap();
        fs::write(first.join(rel).join("only-here"), "its own").unwrap();
        let second = start(&format!("second{rel}"), &first.join(rel));
        sb.git(
            &sb.root,
            &["worktree", "remove", "--force", first.to_str().unwrap()],
        );

        let read = |name: &str| fs::read_to_string(second.join(rel).join(name)).unwrap();
        assert_eq!(read("AGENTS.md"), "rules");
        assert_eq!(read("CLAUDE.local.md"), "notes");
        assert_eq!(read("history/plan.md"), "plan");
        assert_eq!(read(".env"), "one");
        let only = second.join(rel).join("only-here");
        assert!(only.symlink_metadata().is_err());

        // Pointing the main checkout's link elsewhere takes effect here too.
        let moved = sb.base().join("moved.env");
        fs::write(&moved, "two").unwrap();
        let own = sb.root.join(rel).join(".env");
        fs::remove_file(&own).unwrap();
        std::os::unix::fs::symlink(&moved, &own).unwrap();
        assert_eq!(read(".env"), "two");
    }
}

#[test]
fn a_failing_hook_keeps_the_worktree_and_runs_again_alone() {
    let sb = Sandbox::new(
        "post_create:\n  - echo first >> hooks.out\n  - test -e ok || { echo installing; exit 3; }\n",
    );
    let plan = sb.plan("flaky");
    let (lines, result) = sb.create(&plan, 0);
    let (step, error) = result.unwrap_err();
    assert_eq!(step, 2);
    assert_eq!(error.kind, FailKind::Failed);
    assert_eq!(error.exit_code, Some(3));
    assert!(lines.contains(&"installing".to_owned()));
    assert!(plan.path.join("README").exists(), "the worktree stays");

    fs::write(plan.path.join("ok"), "").unwrap();
    let (_, result) = sb.create(&plan, step);
    result.unwrap();
    assert_eq!(
        fs::read_to_string(plan.path.join("hooks.out")).unwrap(),
        "first\n",
        "the earlier hook didn't run again"
    );
    // The worktree step finds its own worktree.
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert!(lines.contains(&"the worktree exists already".to_owned()));
}

#[test]
fn a_hook_is_stopped_by_its_flag_and_its_timeout() {
    let sb = Sandbox::new("post_create:\n  - echo started; sleep 60\n");
    let plan = sb.plan("slow");
    let stop = AtomicBool::new(false);
    let started = Instant::now();
    let mut on_line = |l: &str| {
        if l == "started" {
            stop.store(true, Ordering::Relaxed);
        }
    };
    let mut ctx = StepCtx {
        tools: &sb.tools,
        timeout: Duration::from_secs(60),
        stop: &stop,
        on_line: &mut on_line,
        on_progress: &mut |_| {},
        on_spawn: &mut |_| {},
    };
    plan.run(0, &mut ctx).unwrap();
    assert_eq!(plan.run(1, &mut ctx).unwrap_err().kind, FailKind::Stopped);
    let never = AtomicBool::new(false);
    let mut quiet = |_: &str| {};
    let mut ctx = StepCtx {
        tools: &sb.tools,
        timeout: Duration::from_millis(300),
        stop: &never,
        on_line: &mut quiet,
        on_progress: &mut |_| {},
        on_spawn: &mut |_| {},
    };
    assert_eq!(plan.run(1, &mut ctx).unwrap_err().kind, FailKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_refresh_resolves_recorded_bases_and_each_checkouts_default_like_single_lookups() {
    let sb = Sandbox::new("");
    sb.git(&sb.root, &["branch", "release"]);
    sb.git(
        &sb.root,
        &["update-ref", "refs/remotes/origin/release", "HEAD"],
    );
    for branch in ["topic.One", "two", "three", "four", "five"] {
        sb.git(
            &sb.root,
            &["worktree", "add", "-qb", branch, &format!("../{branch}")],
        );
    }
    for (branch, base) in [
        ("topic.One", "main"),
        ("topic.One", "origin/release"),
        ("two", "origin/release"),
        ("three", "missing"),
        ("four", "missing"),
    ] {
        sb.git(
            &sb.root,
            &[
                "config",
                "--add",
                &format!("branch.{branch}.workmux-base"),
                base,
            ],
        );
    }
    fs::write(
        sb.base().join("three/.chasm.yaml"),
        "worktree: {main_branch: release}\n",
    )
    .unwrap();
    let catalog = Catalog::load(&sb.tools, &sb.root).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut targets = land::Targets::read(&sb.tools, &catalog.project, deadline);
    for w in &catalog.worktrees {
        let expected = land::base(&sb.tools, &catalog.project, w);
        assert_eq!(
            targets.target_by(w, None, Some(deadline)).unwrap(),
            expected,
            "{:?}",
            w.branch
        );
    }
}

/// A base recorded by workmux or an older Chasm counts until Chasm records
/// one, in single lookups and in a refresh, whichever key git lists first.
#[test]
fn a_workmux_base_counts_until_chasm_records_one() {
    let sb = Sandbox::new("");
    for branch in ["dev", "other"] {
        sb.git(&sb.root, &["branch", branch]);
    }
    let dir = sb.base().join("topic");
    sb.git(
        &sb.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            dir.to_str().unwrap(),
        ],
    );
    let check = |expected: &str| {
        let catalog = Catalog::load(&sb.tools, &sb.root).unwrap();
        let topic = (catalog.worktrees.iter())
            .find(|w| w.branch_name() == Some("topic"))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let single = land::base(&sb.tools, &catalog.project, topic);
        let refreshed = land::Targets::read(&sb.tools, &catalog.project, deadline)
            .target_by(topic, None, Some(deadline))
            .unwrap();
        assert_eq!(single.as_ref().map(|t| t.name()), Some(expected));
        assert_eq!(refreshed, single);
    };
    let old = "branch.topic.workmux-base";
    check("main");
    sb.git(&sb.root, &["config", old, "dev"]);
    check("dev");
    create::set_base(&sb.tools, &sb.root, "topic", "other").unwrap();
    check("other");
    assert_eq!(sb.git(&sb.root, &["config", old]), "dev", "left as it was");
    sb.git(&sb.root, &["config", "--unset", old]);
    sb.git(&sb.root, &["config", old, "dev"]);
    check("other");
}

#[test]
fn bases_can_be_remote_tracking_and_taken_branches_are_refused() {
    let sb = Sandbox::new("");
    let remote = sb.base().join("remote.git");
    sb.git(
        &sb.base(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    sb.git(
        &sb.root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    sb.git(&sb.root, &["push", "-q", "origin", "main"]);
    sb.git(
        &sb.root,
        &["commit", "-q", "--allow-empty", "-m", "local only"],
    );
    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("from-remote"),
            generated: None,
            base: Some("origin/main"),
            start: None,
        },
    )
    .unwrap();
    sb.create(&plan, 0).1.unwrap();
    assert_eq!(
        sb.git(&plan.path, &["rev-parse", "HEAD"]),
        sb.git(&sb.root, &["rev-parse", "origin/main"])
    );
    // --no-track: a remote base isn't the new branch's upstream.
    assert_eq!(
        sb.git(
            &sb.root,
            &["config", "--get-regexp", "^branch\\.from-remote\\."]
        ),
        "branch.from-remote.chasm-base origin/main"
    );

    let err = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("main"),
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap_err();
    assert!(err.contains("already checked out"), "{err}");
    sb.git(&sb.root, &["branch", "there"]);
    let err = plan_named(&sb, "there", Some("origin/main")).unwrap_err();
    assert!(err.contains("no new base"), "{err}");
    fs::create_dir_all(sb.base().join("repo__worktrees/busy")).unwrap();
    fs::write(sb.base().join("repo__worktrees/busy/x"), "").unwrap();
    let err = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("busy"),
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap_err();
    assert!(err.contains("isn't empty"), "{err}");
}

#[test]
fn a_conflicted_worktree_is_inspected_without_a_token() {
    let sb = Sandbox::new("");
    let wt = sb.created("work");
    fs::write(wt.join("README"), "theirs\n").unwrap();
    sb.git(&wt, &["commit", "-q", "-am", "theirs"]);
    fs::write(sb.root.join("README"), "ours\n").unwrap();
    sb.git(&sb.root, &["commit", "-q", "-am", "ours"]);
    let merged = std::process::Command::new("git")
        .env_clear()
        .envs(sb.tools.env.iter().cloned())
        .current_dir(&wt)
        .args(["merge", "-q", "main"])
        .output()
        .unwrap();
    assert!(!merged.status.success(), "the merge conflicts");

    let found = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert_eq!(found.conflicted, ["README"]);
    assert!(found.token.is_none(), "a snapshot can't keep conflicts");
}

#[test]
fn inspection_finds_what_removal_would_lose() {
    let sb = Sandbox::new("");
    let remote = sb.base().join("remote.git");
    sb.git(
        &sb.base(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    sb.git(
        &sb.root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    sb.git(&sb.root, &["push", "-q", "origin", "main"]);
    let wt = sb.created("work");
    let project = sb.project();

    let clean = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert!(clean.changed.is_empty() && clean.untracked.is_empty() && clean.ignored.is_empty());
    assert_eq!(clean.unpushed_count, 0, "main is on the remote");
    assert_eq!(clean.upstream, Upstream::None);
    assert!(!clean.main);

    fs::write(wt.join("README"), "changed\n").unwrap();
    fs::write(wt.join("new.txt"), "new\n").unwrap();
    fs::write(wt.join("debug.log"), "ignored\n").unwrap();
    sb.git(
        &wt,
        &["commit", "-q", "--allow-empty", "-m", "unpushed work"],
    );
    let dirty = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(dirty.changed, ["README"]);
    assert_eq!(dirty.untracked, ["new.txt"]);
    assert_eq!(dirty.ignored, ["debug.log"]);
    assert_eq!(dirty.unpushed_count, 1);
    assert_eq!(dirty.unpushed[0].subject, "unpushed work");
    assert_ne!(
        dirty.token.as_ref().unwrap().work_tree,
        clean.token.as_ref().unwrap().work_tree
    );
    // The worktree's own index is untouched.
    assert_eq!(sb.git(&wt, &["diff", "--cached", "--name-only"]), "");

    sb.git(&wt, &["push", "-q", "-u", "origin", "work"]);
    sb.git(&sb.root, &["push", "-q", "origin", "--delete", "work"]);
    let gone = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(
        gone.upstream,
        Upstream::Gone {
            name: "origin/work".into()
        }
    );

    sb.git(&wt, &["checkout", "-q", "--detach"]);
    let detached = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(detached.upstream, Upstream::Detached);
    assert_eq!(detached.branch, None);
    assert!(
        inspect::inspect(&sb.tools, &project, &sb.root)
            .unwrap()
            .main
    );
}

#[test]
fn commits_another_branch_has_are_not_lost() {
    let sb = Sandbox::new("");
    // No remote at all: main alone keeps its commits.
    let wt = sb.created("polish");
    let project = sb.project();
    let at_main = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(at_main.unpushed_count, 0, "main has every commit");
    assert!(at_main.unpushed.is_empty());

    sb.git(&wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
    let ahead = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(ahead.unpushed_count, 1);
    assert_eq!(ahead.unpushed[0].subject, "only here");

    // Another branch at it keeps it too, and so does a tag.
    sb.git(&wt, &["branch", "keeper"]);
    let kept = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(kept.unpushed_count, 0);
    sb.git(&wt, &["tag", "v1"]);
    sb.git(&wt, &["branch", "-D", "keeper"]);
    let tagged = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(tagged.unpushed_count, 0);
    // Losing what kept it stops a removal checked against the token.
    sb.git(&wt, &["tag", "-d", "v1"]);
    let alone = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(
        kept.token
            .as_ref()
            .unwrap()
            .changes(alone.token.as_ref().unwrap()),
        ["a commit is no longer on another branch, a tag or a remote"]
    );
    assert!(
        alone
            .token
            .as_ref()
            .unwrap()
            .changes(kept.token.as_ref().unwrap())
            .is_empty(),
        "fewer is fine"
    );

    // What the snapshot of a removed worktree keeps is no such loss.
    let beside = sb.created("beside");
    sb.git(&beside, &["reset", "-q", "--hard", "polish"]);
    let shared = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(shared.unpushed_count, 0, "beside has it");
    let shown = inspect::inspect(&sb.tools, &project, &beside).unwrap();
    sb.remove(&beside, &shown.token.unwrap(), true).unwrap();
    let left = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!((left.unpushed_count, left.snapshotted), (1, 1));
    let shared = shared.token.unwrap();
    assert!(shared.changes(left.token.as_ref().unwrap()).is_empty());

    // Detached, only the branches count.
    sb.git(&wt, &["checkout", "-q", "--detach"]);
    sb.git(
        &wt,
        &["commit", "-q", "--allow-empty", "-m", "on no branch"],
    );
    let detached = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(detached.branch, None);
    assert_eq!(detached.unpushed_count, 1);
}

#[test]
fn links_and_workmux_prompts_are_not_lost() {
    let sb = Sandbox::new("");
    let wt = sb.created("linked");
    let project = sb.project();
    let shared = sb.base().join("shared-history");
    fs::create_dir(&shared).unwrap();
    fs::write(
        shared.join("plan.md"),
        "plan
",
    )
    .unwrap();
    // As workmux links its shared directory.
    std::os::unix::fs::symlink(&shared, wt.join("history")).unwrap();
    fs::create_dir(wt.join(".workmux")).unwrap();
    fs::write(
        wt.join(".workmux/PROMPT-linked.md"),
        "do it
",
    )
    .unwrap();
    // A link isn't a directory to git, so `history/` doesn't cover it.
    fs::write(sb.root.join(".git/info/exclude"), ".workmux/\nhistory\n").unwrap();

    let found = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert!(found.ignored.is_empty(), "{:?}", found.ignored);

    // Anything else under .workmux/ is kept in the list.
    fs::write(
        wt.join(".workmux/PROMPT-notes.txt"),
        "mine
",
    )
    .unwrap();
    fs::write(
        wt.join("debug.log"),
        "log
",
    )
    .unwrap();
    let found = inspect::inspect(&sb.tools, &project, &wt).unwrap();
    assert_eq!(found.ignored, [".workmux/", "debug.log"]);
}

#[test]
fn restores_a_removed_gasm_checkout_without_expiring_its_ref() {
    let sb = Sandbox::new("");
    let branch = "review-issue-12-e5zrfa";
    let reference = "refs/gasm/removed/review-issue-12-e5zrfa-20261213T143939Z";
    let head = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    let tree = sb.git(&sb.root, &["rev-parse", "HEAD^{tree}"]);
    let path = sb
        .root
        .parent()
        .unwrap()
        .join("repo__worktrees")
        .join(branch);
    let message = format!(
        "gasm: removed worktree {branch}\n\nGasm-Snapshot: 1\nGasm-Handle: {branch}\nGasm-Path: {}\nGasm-Removed-Ms: {NOW}\nGasm-Index-Tree: {tree}\nGasm-Branch: {branch}\nGasm-Head: {head}\nGasm-Reason: manual",
        path.display()
    );
    let index = sb.git(
        &sb.root,
        &["commit-tree", &tree, "-p", &head, "-m", "index"],
    );
    let oid = sb.git(
        &sb.root,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-p",
            &index,
            "-m",
            &message,
        ],
    );
    sb.git(&sb.root, &["update-ref", reference, &oid]);
    assert!(
        snapshot::expire(&sb.tools, &sb.root, NOW + EXPIRY_MS + 1, |_| false)
            .unwrap()
            .is_empty()
    );
    let found = snapshot::find(&sb.tools, &sb.root, reference).unwrap();
    assert_eq!(found.path, path);
    let mut invalid = found.clone();
    invalid.index_tree = head.clone();
    assert!(snapshot::restore_plan(&sb.tools, &sb.project(), &invalid).is_err());
    let plan = snapshot::restore_plan(&sb.tools, &sb.project(), &found).unwrap();
    assert_eq!(plan.branch, branch);
    sb.create(&plan, 0).1.unwrap();
    assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), head);
}

#[test]
fn a_restore_on_its_own_branch_goes_back_to_its_former_path_when_free() {
    let sb = Sandbox::new("");
    let wt = sb.created("topic");
    let found = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    let removed = sb.remove(&wt, found.token.as_ref().unwrap(), true).unwrap();
    // A worktree whose directory isn't named for its branch.
    let mut snap = removed.snapshot.clone();
    snap.path = wt.with_file_name("renamed-dir");
    snap.handle = "renamed-dir".into();
    let plan = snapshot::restore_plan(&sb.tools, &sb.project(), &snap).unwrap();
    assert_eq!((plan.branch.as_str(), &plan.path), ("topic", &snap.path));
    assert_eq!(plan.handle, "renamed-dir");
    // Taken, it goes where the config puts the branch.
    fs::create_dir(&snap.path).unwrap();
    fs::write(snap.path.join("x"), "").unwrap();
    let plan = snapshot::restore_plan(&sb.tools, &sb.project(), &snap).unwrap();
    assert_eq!((plan.branch.as_str(), &plan.path), ("topic", &wt));
}

#[test]
fn a_snapshot_restores_staged_unstaged_untracked_and_unpushed_work() {
    // Copying tracked.sh or gone.txt on restore would put back the main
    // worktree's; .env is ignored, so it is filled in.
    let sb = Sandbox::new("files:\n  copy: [tracked.sh, gone.txt, .env]\n  symlink: [history/]\n");
    fs::create_dir(sb.root.join("history")).unwrap();
    fs::write(sb.root.join("tracked.sh"), "v1\n").unwrap();
    fs::write(sb.root.join("gone.txt"), "x\n").unwrap();
    sb.git(&sb.root, &["add", "-A"]);
    fs::write(sb.root.join(".env"), "MAIN=1\n").unwrap();
    sb.git(&sb.root, &["commit", "-q", "-m", "files"]);
    let wt = sb.created("topic");
    sb.git(
        &wt,
        &["commit", "-q", "--allow-empty", "-m", "local commit"],
    );
    let head = sb.git(&wt, &["rev-parse", "HEAD"]);
    fs::write(wt.join("tracked.sh"), "staged\n").unwrap();
    sb.git(&wt, &["add", "tracked.sh"]);
    fs::write(wt.join("tracked.sh"), "on disk\n").unwrap();
    fs::set_permissions(wt.join("tracked.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(wt.join("gone.txt")).unwrap();
    fs::create_dir(wt.join("notes")).unwrap();
    fs::write(wt.join("notes/idea.md"), "untracked\n").unwrap();
    fs::write(wt.join(".env"), "SECRET=1\n").unwrap();
    let status_before = sb.git(&wt, &["status", "--porcelain"]);

    let found = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    let removed = sb.remove(&wt, found.token.as_ref().unwrap(), true).unwrap();
    assert!(!wt.exists());
    assert_eq!(
        removed.branch,
        BranchOutcome::Deleted {
            name: "topic".into()
        }
    );
    let snap = &removed.snapshot;
    assert!(
        snap.reference
            .starts_with("refs/chasm/removed/topic-20261206T"),
        "{}",
        snap.reference
    );
    assert_eq!(snap.head.as_deref(), Some(head.as_str()));
    // The secret, ignored, isn't in it.
    let files = sb.git(&sb.root, &["ls-tree", "-r", "--name-only", &snap.oid]);
    assert!(!files.contains(".env"), "{files}");
    assert!(files.contains("notes/idea.md"));

    let listed = snapshot::list(&sb.tools, &sb.root).unwrap();
    assert_eq!(listed, std::slice::from_ref(snap));
    let plan = snapshot::restore_plan(&sb.tools, &sb.project(), &listed[0]).unwrap();
    assert_eq!(plan.branch, "topic", "the deleted branch's name is free");
    assert!(
        plan.steps
            .iter()
            .all(|s| !matches!(s, chasm_worktree::Step::Hook { .. }))
    );
    sb.create(&plan, 0).1.unwrap();
    let back = &plan.path;
    assert_eq!(
        sb.git(back, &["rev-parse", "HEAD"]),
        head,
        "the unpushed commit"
    );
    assert_eq!(sb.git(back, &["status", "--porcelain"]), status_before);
    assert_eq!(sb.git(back, &["show", ":tracked.sh"]), "staged");
    assert_eq!(
        fs::read_to_string(back.join("tracked.sh")).unwrap(),
        "on disk\n"
    );
    assert!(
        fs::metadata(back.join("tracked.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100
            != 0
    );
    assert!(
        back.join("history")
            .symlink_metadata()
            .unwrap()
            .is_symlink(),
        "files ran"
    );
    assert!(
        !back.join("gone.txt").exists(),
        "a deleted file stays deleted"
    );
    assert_eq!(fs::read_to_string(back.join(".env")).unwrap(), "MAIN=1\n");

    // Restoring again picks a free branch.
    let again = snapshot::restore_plan(&sb.tools, &sb.project(), &listed[0]).unwrap();
    assert_eq!(again.branch, "topic-restored");

    assert!(
        snapshot::expire(&sb.tools, &sb.root, NOW + EXPIRY_MS, |_| false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        snapshot::expire(&sb.tools, &sb.root, NOW + EXPIRY_MS + 1, |_| false).unwrap(),
        std::slice::from_ref(&snap.reference)
    );
    assert!(snapshot::list(&sb.tools, &sb.root).unwrap().is_empty());
}

#[test]
fn restoring_a_snapshot_keeps_its_recorded_base_while_that_branch_exists() {
    let sb = Sandbox::new("");
    sb.git(&sb.root, &["branch", "onboarding-landing"]);

    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("webgl-perf"),
            generated: None,
            base: Some("onboarding-landing"),
            start: None,
        },
    )
    .unwrap();
    sb.create(&plan, 0).1.unwrap();
    let wt = plan.path;
    sb.git(&wt, &["commit", "-q", "--allow-empty", "-m", "perf"]);

    let found = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    let removed = sb.remove(&wt, found.token.as_ref().unwrap(), true).unwrap();
    assert_eq!(
        removed.branch,
        BranchOutcome::Deleted {
            name: "webgl-perf".into()
        }
    );

    let base_of = |branch: &str| {
        let project = sb.project();
        let worktrees = chasm_catalog::list_worktrees(&sb.tools, &project).unwrap();
        let listed = list::list(&sb.tools, &project, &worktrees);
        listed
            .into_iter()
            .find(|e| e.branch.as_deref() == Some(branch))
            .unwrap()
            .base
    };

    // Restoring by snapshot::restore_plan keeps the base while it exists.
    let listed = snapshot::list(&sb.tools, &sb.root).unwrap();
    let restore = snapshot::restore_plan(&sb.tools, &sb.project(), &listed[0]).unwrap();
    sb.create(&restore, 0).1.unwrap();
    assert_eq!(base_of("webgl-perf").as_deref(), Some("onboarding-landing"));

    // Restoring a second time under a suffixed branch name keeps the base too.
    let again = snapshot::restore_plan(&sb.tools, &sb.project(), &listed[0]).unwrap();
    assert_eq!(again.branch, "webgl-perf-restored");
    sb.create(&again, 0).1.unwrap();
    assert_eq!(
        base_of("webgl-perf-restored").as_deref(),
        Some("onboarding-landing")
    );

    // Restoring through own::plan_return also keeps the base when the branch was deleted.
    let found = inspect::inspect(&sb.tools, &sb.project(), &restore.path).unwrap();
    sb.remove(&restore.path, found.token.as_ref().unwrap(), true)
        .unwrap();
    let returned = chasm_worktree::own::plan_return(
        &sb.tools,
        &sb.project(),
        &chasm_worktree::own::Gone {
            path: &restore.path,
            made: "webgl-perf",
            branch: Some("webgl-perf"),
            head: listed[0].head.as_deref(),
            snapshot: Some(&listed[0]),
        },
    )
    .unwrap();
    sb.create(&returned, 0).1.unwrap();
    assert_eq!(base_of("webgl-perf").as_deref(), Some("onboarding-landing"));

    // Once the base branch is deleted, restoring falls back to main without writing stale config.
    let found = inspect::inspect(&sb.tools, &sb.project(), &returned.path).unwrap();
    sb.remove(&returned.path, found.token.as_ref().unwrap(), true)
        .unwrap();
    let found = inspect::inspect(&sb.tools, &sb.project(), &again.path).unwrap();
    sb.remove(&again.path, found.token.as_ref().unwrap(), true)
        .unwrap();
    sb.git(&sb.root, &["branch", "-D", "onboarding-landing"]);

    let restore = snapshot::restore_plan(&sb.tools, &sb.project(), &listed[0]).unwrap();
    sb.create(&restore, 0).1.unwrap();
    assert_eq!(base_of("webgl-perf").as_deref(), Some("main"));
    assert!(
        !Command::new("git")
            .env_clear()
            .envs(sb.tools.env.iter().cloned())
            .current_dir(&sb.root)
            .args(["config", "--local", "--get", "branch.webgl-perf.chasm-base"])
            .output()
            .unwrap()
            .status
            .success(),
        "deleted base should not be written to git config"
    );

    // A snapshot written before Chasm-Base existed still parses and restores.
    let head = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    let tree = sb.git(&sb.root, &["rev-parse", "HEAD^{tree}"]);
    let legacy_path = sb.base().join("repo__worktrees").join("legacy-wt");
    let index = sb.git(&sb.root, &["commit-tree", &tree, "-p", &head, "-m", "idx"]);
    let msg = format!(
        "chasm: removed worktree legacy-wt\n\nChasm-Snapshot: 1\nChasm-Handle: legacy-wt\nChasm-Path: {}\nChasm-Removed-Ms: {NOW}\nChasm-Index-Tree: {tree}\nChasm-Branch: legacy-wt\nChasm-Head: {head}\n",
        legacy_path.display()
    );
    let oid = sb.git(
        &sb.root,
        &["commit-tree", &tree, "-p", &head, "-p", &index, "-m", &msg],
    );
    let legacy_ref = "refs/chasm/removed/legacy-wt-20261206T120000Z";
    sb.git(&sb.root, &["update-ref", legacy_ref, &oid]);
    let legacy = snapshot::find(&sb.tools, &sb.root, legacy_ref).unwrap();
    assert_eq!(legacy.base, None);
    let legacy_plan = snapshot::restore_plan(&sb.tools, &sb.project(), &legacy).unwrap();
    sb.create(&legacy_plan, 0).1.unwrap();
    assert_eq!(base_of("legacy-wt").as_deref(), Some("main"));
}

/// The branches of `snapshots` that landed on the project's base, and the
/// base's name.
fn landed(sb: &Sandbox, snapshots: &[snapshot::Snapshot]) -> Option<(Vec<String>, String)> {
    let by = Instant::now() + Duration::from_secs(30);
    let found = chasm_worktree::landed::landed(&sb.tools, &sb.project(), snapshots, by).unwrap()?;
    let mut branches: Vec<String> = (snapshots.iter())
        .filter(|s| found.references.contains(&s.reference))
        .map(|s| s.branch.clone().unwrap())
        .collect();
    branches.sort();
    Some((branches, found.base))
}

#[test]
fn a_snapshot_landed_if_the_base_has_all_it_held() {
    let sb = Sandbox::new("");
    let lines = |first: &str, last: &str| {
        let middle: String = (0..20).map(|n| format!("line {n}\n")).collect();
        format!("{first}\n{middle}{last}\n")
    };
    let file = sb.root.join("file.txt");
    fs::write(&file, lines("first", "last")).unwrap();
    sb.git(&sb.root, &["add", "-A"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "file"]);
    let commit = |dir: &Path, name: &str, text: &str| {
        fs::write(dir.join(name), text).unwrap();
        sb.git(dir, &["add", "-A"]);
        sb.git(dir, &["commit", "-q", "-m", name]);
    };
    let names = [
        "altered",
        "empty",
        "forwarded",
        "half",
        "merged",
        "picked",
        "rebased",
        "same",
        "staged",
        "unmerged",
        "untracked",
    ];
    let wt: std::collections::HashMap<&str, PathBuf> =
        names.iter().map(|name| (*name, sb.created(name))).collect();

    commit(&wt["forwarded"], "forwarded.txt", "f\n");
    sb.git(&sb.root, &["merge", "-q", "--ff-only", "forwarded"]);
    // On main the file has another first line by the time it is applied,
    // so its blobs differ and only the change is the same.
    commit(&wt["rebased"], "file.txt", &lines("first", "rebased"));
    commit(&wt["picked"], "picked.txt", "p\n");
    commit(&wt["half"], "half.txt", "h\n");
    commit(&wt["altered"], "altered.txt", "a\n");
    commit(&wt["unmerged"], "unmerged.txt", "u\n");
    sb.git(
        &wt["empty"],
        &["commit", "-q", "--allow-empty", "-m", "nothing"],
    );
    commit(&sb.root, "file.txt", &lines("other", "last"));
    for branch in ["rebased", "picked", "half"] {
        sb.git(&sb.root, &["cherry-pick", branch]);
    }
    commit(&wt["half"], "more.txt", "m\n");
    // The same subject and file, but not the same change.
    commit(&sb.root, "altered.txt", "b\n");
    sb.git(
        &wt["merged"],
        &["merge", "-q", "--no-ff", "unmerged", "-m", "merge"],
    );
    // At a commit main has, with files or an index of its own.
    fs::write(wt["untracked"].join("notes.md"), "n\n").unwrap();
    fs::write(wt["staged"].join("README"), "staged\n").unwrap();
    sb.git(&wt["staged"], &["add", "README"]);
    fs::write(wt["staged"].join("README"), "hello\n").unwrap();

    for name in names {
        let found = inspect::inspect(&sb.tools, &sb.project(), &wt[name]).unwrap();
        snapshot::take(&sb.tools, &sb.root, &found, &Default::default(), NOW).unwrap();
    }
    let mut listed = snapshot::list(&sb.tools, &sb.root).unwrap();
    assert_eq!(listed.len(), names.len());
    let all = ["empty", "forwarded", "picked", "rebased", "same"].map(str::to_owned);
    assert_eq!(
        landed(&sb, &listed),
        Some((all.to_vec(), "main".to_owned()))
    );

    // One whose HEAD can't be read doesn't count, and leaves the others be.
    let same = (listed.iter_mut()).find(|s| s.branch.as_deref() == Some("same"));
    same.unwrap().head = Some("0123456789abcdef0123456789abcdef01234567".into());
    assert_eq!(landed(&sb, &listed).unwrap().0, all[..4]);

    // Nor does any without a base branch to compare with.
    sb.git(&sb.root, &["branch", "-m", "main", "trunk"]);
    assert_eq!(landed(&sb, &listed), None);
    // The remote's copy of it is enough.
    sb.git(
        &sb.root,
        &["update-ref", "refs/remotes/origin/main", "trunk"],
    );
    sb.git(
        &sb.root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    assert_eq!(landed(&sb, &listed).unwrap().0, all[..4]);
}

#[test]
fn removal_stops_for_a_file_written_after_the_inspection() {
    let sb = Sandbox::new("");
    let wt = sb.created("raced");
    fs::write(wt.join("README"), "dirty\n").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    // Written again: the same path is still just "modified".
    fs::write(wt.join("README"), "dirtier\n").unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Changed {
            changes,
            inspection,
            snapshot,
        }) => {
            assert_eq!(changes, ["files changed"]);
            assert_eq!(inspection.changed, ["README"]);
            assert!(snapshot.is_none());
        }
        other => panic!("{other:?}"),
    }
    assert!(wt.exists());
    assert!(snapshot::list(&sb.tools, &sb.root).unwrap().is_empty());

    fs::write(wt.join("later.txt"), "new\n").unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Changed { changes, .. }) => assert_eq!(changes, ["files changed"]),
        other => panic!("{other:?}"),
    }
    let fresh = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    let removed = sb
        .remove(&wt, fresh.token.as_ref().unwrap(), false)
        .unwrap();
    assert_eq!(removed.branch, BranchOutcome::Kept);
    assert!(!wt.exists());
    assert_eq!(sb.git(&sb.root, &["branch", "--list", "raced"]), "raced");
}

#[test]
fn pre_remove_runs_and_new_work_it_leaves_stops_the_removal() {
    let sb = Sandbox::new(
        "pre_remove:\n  - rm -rf node_modules; echo cleaned\n  - test ! -e write-me || echo surprise > hook-made.txt\n",
    );
    let wt = sb.created("hooked");
    fs::create_dir(wt.join("node_modules")).unwrap();
    fs::write(wt.join("node_modules/x.js"), "").unwrap();
    sb.git(
        &sb.root,
        &["config", "workmux.worktree.hooked.mode", "window"],
    );

    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert_eq!(shown.ignored, ["node_modules/"]);
    let removed = sb
        .remove(&wt, shown.token.as_ref().unwrap(), false)
        .unwrap();
    assert!(!wt.exists(), "deleting ignored files in the hook is fine");
    assert!(
        sb.record()
            .contains("cmd=rm -rf node_modules; echo cleaned")
    );
    let cwd_line = format!("cwd={}", wt.display());
    assert!(sb.record().contains(&cwd_line));
    assert_eq!(removed.config_error, None);
    let left = Command::new("git")
        .env_clear()
        .envs(sb.tools.env.iter().cloned())
        .current_dir(&sb.root)
        .args(["config", "--get-regexp", "^workmux\\.worktree\\.hooked\\."])
        .output()
        .unwrap();
    assert!(left.stdout.is_empty(), "workmux's config is cleared");

    let wt = sb.created("hooked2");
    fs::write(wt.join("write-me"), "").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), true) {
        Err(RemoveError::Changed {
            changes, snapshot, ..
        }) => {
            assert_eq!(changes, ["files changed to what the snapshot doesn't have"]);
            assert!(snapshot.is_some(), "the snapshot stays");
        }
        other => panic!("{other:?}"),
    }
    assert!(wt.join("hook-made.txt").exists());
}

/// A `pre_remove` hook that fails leaves the worktree, and with it no
/// snapshot to list as removed; one that changed files first keeps the
/// snapshot of what it changed.
#[test]
fn a_failing_pre_remove_hook_keeps_a_snapshot_only_of_what_it_changed() {
    let sb =
        Sandbox::new("pre_remove:\n  - test ! -e edit-me || echo edited > README\n  - exit 3\n");
    let wt = sb.created("failing");
    fs::write(wt.join("README"), "dirty\n").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Failed { snapshot, .. }) => assert!(snapshot.is_none()),
        other => panic!("{other:?}"),
    }
    assert!(wt.exists());
    assert!(snapshot::list(&sb.tools, &sb.root).unwrap().is_empty());

    fs::write(wt.join("edit-me"), "").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Failed { snapshot, .. }) => assert!(snapshot.is_some()),
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read_to_string(wt.join("README")).unwrap(), "edited\n");
    assert_eq!(snapshot::list(&sb.tools, &sb.root).unwrap().len(), 1);

    // A hook that moved to another branch keeps it too: its snapshot
    // names the branch it was on.
    let sb = Sandbox::new("pre_remove:\n  - git switch -q -c renamed\n  - exit 3\n");
    let wt = sb.created("switching");
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Failed { snapshot, .. }) => assert!(snapshot.is_some()),
        other => panic!("{other:?}"),
    }
    assert_eq!(snapshot::list(&sb.tools, &sb.root).unwrap().len(), 1);
}

#[test]
fn a_locked_worktree_is_refused_before_its_hooks_run() {
    let sb = Sandbox::new("pre_remove:\n  - echo ran\n");
    let wt = sb.created("locked");
    sb.git(
        &sb.root,
        &[
            "worktree",
            "lock",
            "--reason",
            "on a usb disk",
            &wt.to_string_lossy(),
        ],
    );
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Failed {
            step: 0,
            error,
            snapshot: None,
        }) => {
            assert!(error.message.contains("on a usb disk"), "{}", error.message);
        }
        other => panic!("{other:?}"),
    }
    assert!(!sb.record().contains("cmd=echo ran"));
    assert!(snapshot::list(&sb.tools, &sb.root).unwrap().is_empty());
}

#[test]
fn copying_never_writes_through_a_symlink_the_branch_has() {
    let sb = Sandbox::new("files:\n  copy: [settings.json, conf]\n");
    let outside = sb.base().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("settings.json"), "theirs\n").unwrap();
    sb.git(&sb.root, &["checkout", "-q", "-b", "linked"]);
    std::os::unix::fs::symlink(outside.join("settings.json"), sb.root.join("settings.json"))
        .unwrap();
    std::os::unix::fs::symlink(&outside, sb.root.join("conf")).unwrap();
    sb.git(&sb.root, &["add", "-A"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "links"]);
    sb.git(&sb.root, &["checkout", "-q", "main"]);
    fs::write(sb.root.join("settings.json"), "ours\n").unwrap();
    fs::create_dir(sb.root.join("conf")).unwrap();
    fs::write(sb.root.join("conf/settings.json"), "ours\n").unwrap();

    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("from-linked"),
            generated: None,
            base: Some("linked"),
            start: None,
        },
    )
    .unwrap();
    sb.create(&plan, 0).1.unwrap();
    assert_eq!(
        fs::read_to_string(outside.join("settings.json")).unwrap(),
        "theirs\n"
    );
    let copied = plan.path.join("settings.json");
    assert!(!copied.symlink_metadata().unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&copied).unwrap(), "ours\n");
    assert!(
        !plan
            .path
            .join("conf")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
}

#[test]
fn a_worktree_dir_through_a_symlink_plans_the_path_git_lists() {
    let sb = Sandbox::new("worktree_dir: ../link/trees\n");
    fs::create_dir(sb.base().join("real")).unwrap();
    std::os::unix::fs::symlink(sb.base().join("real"), sb.base().join("link")).unwrap();
    let plan = sb.plan("linked-dir");
    assert_eq!(plan.path, sb.base().join("real/trees/linked-dir"));
    sb.create(&plan, 0).1.unwrap();
    // Run again, the step finds the worktree it made.
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert!(
        lines.iter().any(|l| l == "the worktree exists already"),
        "{lines:?}"
    );
}

#[test]
fn the_main_worktree_cant_be_removed() {
    let sb = Sandbox::new("");
    let err = remove::plan(&sb.tools, &sb.project(), &sb.root, false).unwrap_err();
    assert!(err.contains("main worktree"), "{err}");
}

#[test]
fn real_workmux_files_convert_to_valid_native_projects() {
    for file in fs::read_dir("tests/fixtures").unwrap() {
        let path = file.unwrap().path();
        if path.to_string_lossy().ends_with(".workmux.yaml") {
            let text = fs::read_to_string(path).unwrap();
            let out = chasm_worktree::workmux::convert(&text, Some("claude")).unwrap();
            chasm_config::worktree::parse_project(&out.project, &Default::default()).unwrap();
        }
    }
}

#[test]
fn an_unnamed_worktree_gets_a_temporary_branch_renamed_by_its_last_step() {
    let sb = Sandbox::new("post_create:\n  - echo set up\n");
    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: None,
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap();
    assert!(plan.branch.starts_with("wt-"), "{}", plan.branch);
    assert_eq!(plan.handle, plan.branch);
    assert_eq!(plan.steps.last(), Some(&chasm_worktree::Step::Name));
    let (_, result) = sb.create(&plan, 0);
    let (at, _) = result.unwrap_err();
    assert_eq!(at, plan.steps.len() - 1, "the caller runs the naming step");

    let named = plan.rename_branch(&sb.tools, "Fix Login").unwrap();
    assert_eq!(named.as_deref(), Ok("fix-login"));
    assert_eq!(
        sb.git(&plan.path, &["symbolic-ref", "--short", "HEAD"]),
        "fix-login"
    );
    assert!(
        plan.path.ends_with(&plan.handle),
        "the directory keeps its name"
    );
    assert_eq!(
        sb.git(&sb.root, &["config", "branch.fix-login.chasm-base"]),
        "main",
        "the recorded base follows the branch"
    );

    // A second one asking for the same name gets the next free one.
    let other = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some(""),
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap();
    assert_ne!(other.branch, plan.branch);
    let _ = sb.create(&other, 0);
    assert_eq!(
        other
            .rename_branch(&sb.tools, "fix-login")
            .unwrap()
            .as_deref(),
        Ok("fix-login-2")
    );

    // A name a branch's path is under gives way too.
    sb.git(&sb.root, &["branch", "docs/intro"]);
    let third = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some(""),
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap();
    let _ = sb.create(&third, 0);
    assert_eq!(
        third.rename_branch(&sb.tools, "docs").unwrap().as_deref(),
        Ok("docs-2")
    );
}

#[test]
fn a_generated_name_names_the_branch_and_directory_made_free() {
    let sb = Sandbox::new("worktree_prefix: pre-\npost_create:\n  - echo set up\n");
    let generated = |wanted: &str| {
        create::plan(
            &sb.tools,
            &sb.project(),
            &CreateRequest {
                branch: None,
                generated: Some(wanted),
                base: None,
                start: None,
            },
        )
        .unwrap()
    };
    let plan = generated("Fix Login");
    assert_eq!(plan.branch, "fix-login");
    assert_eq!(
        plan.handle, "pre-fix-login",
        "the config's handle rules apply"
    );
    assert!(plan.path.ends_with("pre-fix-login"));
    assert!(
        !plan.steps.contains(&chasm_worktree::Step::Name),
        "nothing is left to rename"
    );
    assert!(matches!(plan.source, create::Source::NewBranch { .. }));
    let (_, result) = sb.create(&plan, 0);
    result.unwrap();
    assert_eq!(
        sb.git(&plan.path, &["symbolic-ref", "--short", "HEAD"]),
        "fix-login"
    );

    // A branch, a branch below the name, and a directory each take one.
    assert_eq!(generated("fix-login").branch, "fix-login-2");
    sb.git(&sb.root, &["branch", "docs/intro"]);
    assert_eq!(generated("docs").branch, "docs-2");
    let dir = plan.path.parent().unwrap().join("pre-notes");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("left"), "").unwrap();
    assert_eq!(generated("notes").branch, "notes-2");

    // Nothing usable falls back to a temporary branch, named later.
    let fallback = generated("?!");
    assert!(
        create::is_temporary(&fallback.branch),
        "{}",
        fallback.branch
    );
    assert_eq!(fallback.steps.last(), Some(&chasm_worktree::Step::Name));
}

#[test]
fn a_pushed_or_switched_temporary_branch_keeps_its_name() {
    let sb = Sandbox::new("");
    let unnamed = || {
        let plan = create::plan(
            &sb.tools,
            &sb.project(),
            &CreateRequest {
                branch: None,
                generated: None,
                base: None,
                start: None,
            },
        )
        .unwrap();
        let _ = sb.create(&plan, 0);
        plan
    };
    let pushed = unnamed();
    sb.git(
        &sb.root,
        &[
            "update-ref",
            &format!("refs/remotes/origin/{}", pushed.branch),
            "HEAD",
        ],
    );
    let kept = pushed.rename_branch(&sb.tools, "late-name").unwrap();
    assert!(kept.unwrap_err().contains("pushed"));

    let switched = unnamed();
    sb.git(&switched.path, &["switch", "-q", "-c", "elsewhere"]);
    let kept = switched.rename_branch(&sb.tools, "late-name").unwrap();
    assert!(kept.unwrap_err().contains("elsewhere"));
    assert_eq!(
        sb.git(&sb.root, &["branch", "--list", "late-name"]),
        "",
        "nothing was renamed"
    );
}

#[test]
fn copying_spares_the_worktrees_git_and_never_copies_into_itself() {
    let sb = Sandbox::new("files:\n  copy: ['*']\n");
    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("everything"),
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap();
    sb.create(&plan, 0).1.unwrap();
    assert!(
        plan.path.join(".git").is_file(),
        "the worktree's .git is a gitfile"
    );
    let head = sb.git(&plan.path, &["symbolic-ref", "--short", "HEAD"]);
    assert_eq!(head.trim(), "everything");

    // A link to the directory that holds the worktrees.
    fs::write(
        sb.root.join(".chasm.yaml"),
        "worktree: {files: {copy: [up]}}",
    )
    .unwrap();
    std::os::unix::fs::symlink("..", sb.root.join("up")).unwrap();
    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("looping"),
            generated: None,
            base: None,
            start: None,
        },
    )
    .unwrap();
    let (_, err) = sb.create(&plan, 0).1.unwrap_err();
    assert!(err.message.contains("holds the new worktree"), "{err:?}");
    assert!(plan.path.join("up").symlink_metadata().is_err());
}

/// A worktree as a `git worktree add` leaves it when it stops partway:
/// locked as `initializing`, its index lock old, no index, and only some
/// of its files written.
fn interrupted_checkout(sb: &Sandbox, name: &str) -> PathBuf {
    for i in 0..6 {
        fs::write(sb.root.join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
    }
    sb.git(&sb.root, &["add", "-A"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "files"]);
    let wt = sb.base().join(name);
    sb.git(
        &sb.root,
        &[
            "worktree",
            "add",
            "-q",
            "--no-checkout",
            "-b",
            name,
            &wt.to_string_lossy(),
        ],
    );
    let admin = PathBuf::from(sb.git(&wt, &["rev-parse", "--absolute-git-dir"]));
    let _ = fs::remove_file(admin.join("index"));
    fs::write(admin.join("locked"), "initializing").unwrap();
    let lock = admin.join("index.lock");
    fs::write(&lock, "").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&lock)
        .unwrap()
        .set_modified(old)
        .unwrap();
    // As checked out, then the user's own work.
    fs::write(wt.join("README"), "hello\n").unwrap();
    fs::write(wt.join("f0.txt"), "0\n").unwrap();
    fs::write(wt.join("f1.txt"), "changed\n").unwrap();
    fs::write(wt.join("new.txt"), "mine\n").unwrap();
    wt
}

#[test]
fn an_interrupted_checkout_counts_only_real_work_and_is_removed_unlocked() {
    let sb = Sandbox::new("");
    let wt = interrupted_checkout(&sb, "half");
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert!(shown.interrupted);
    assert_eq!(shown.locked.as_deref(), Some("initializing"));
    assert_eq!(shown.changed, ["f1.txt"], "missing files are no change");
    assert_eq!(shown.untracked, ["new.txt"]);
    assert!(shown.unlocks());
    let light = inspect::light(&sb.tools, &wt, Some("half"), Some("initializing"), false).unwrap();
    assert!(light.interrupted);
    assert!(light.unlocks(Some("initializing")));
    assert_eq!(light.changed, ["f1.txt"]);
    assert_eq!(light.untracked, ["new.txt"]);

    let removed = sb.remove(&wt, shown.token.as_ref().unwrap(), true).unwrap();
    assert!(!wt.exists());
    let listed = sb.git(&sb.root, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("half"), "{listed}");

    // Restored, it is a whole checkout with the work it had.
    let plan = snapshot::restore_plan(&sb.tools, &sb.project(), &removed.snapshot).unwrap();
    sb.create(&plan, 0).1.unwrap();
    let back = &plan.path;
    assert_eq!(
        fs::read_to_string(back.join("f1.txt")).unwrap(),
        "changed\n"
    );
    assert_eq!(fs::read_to_string(back.join("f5.txt")).unwrap(), "5\n");
    assert_eq!(fs::read_to_string(back.join("new.txt")).unwrap(), "mine\n");
    let status = sb.git(back, &["status", "--porcelain"]);
    assert_eq!(status, "M f1.txt\n?? new.txt", "{status}");
}

#[test]
fn a_lock_for_another_reason_still_refuses_an_interrupted_checkout() {
    let sb = Sandbox::new("");
    let wt = interrupted_checkout(&sb, "usb");
    let admin = PathBuf::from(sb.git(&wt, &["rev-parse", "--absolute-git-dir"]));
    fs::write(admin.join("locked"), "on a usb disk").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert!(shown.interrupted, "most of its files are missing");
    assert!(!shown.unlocks());
    assert!(
        sb.remove(&wt, shown.token.as_ref().unwrap(), false)
            .is_err()
    );
    assert!(wt.exists());
}

#[test]
fn removal_sets_the_worktree_aside_and_git_forgets_it() {
    let sb = Sandbox::new("");
    let wt = sb.created("aside");
    fs::create_dir_all(wt.join("node_modules/a")).unwrap();
    fs::write(wt.join("node_modules/a/i.js"), "1").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert_eq!(shown.ignored, ["node_modules/"]);
    sb.remove(&wt, shown.token.as_ref().unwrap(), false)
        .unwrap();
    assert!(!wt.exists());
    let listed = sb.git(&sb.root, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("aside"), "{listed}");
    let trash = chasm_worktree::trash::dir(&sb.root.join(".git"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read_dir(&trash).is_ok_and(|mut d| d.next().is_some()) {
        assert!(Instant::now() < deadline, "the trash wasn't emptied");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// git takes the config's lock, or the packed refs', and gives up if another
/// has it: removals of one repository's worktrees at the same time never
/// meet there. This git keeps them longer, so that any two would.
#[test]
fn removals_at_the_same_time_take_turns_at_what_git_locks() {
    let mut sb = Sandbox::new("");
    let names = ["one", "two", "three", "four"];
    let shown = names.map(|name| {
        let wt = sb.created(name);
        sb.git(&wt, &["commit", "-q", "--allow-empty", "-m", name]);
        let found = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
        (wt, found.token.unwrap())
    });
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join("git");
    link_script(
        &git,
        r#"#!/bin/sh
case "$*" in
  *--remove-section*|*--unset-all*|*"update-ref -d"*)
    mkdir "$0.lock" || { echo "fatal: locked: File exists" >&2; exit 128; }
    sleep 0.05
    git "$@"
    code=$?
    rmdir "$0.lock"
    exit $code ;;
esac
exec git "$@"
"#,
    );
    sb.tools.git = git;
    let sb = &sb;
    std::thread::scope(|scope| {
        let removals = shown.map(|(wt, token)| scope.spawn(move || sb.remove(&wt, &token, true)));
        for (removal, name) in removals.into_iter().zip(names) {
            let removed = removal.join().unwrap().unwrap();
            let name = name.to_owned();
            assert_eq!(removed.branch, BranchOutcome::Deleted { name });
        }
    });
    let config = fs::read_to_string(sb.root.join(".git/config")).unwrap();
    assert!(!config.contains("[branch "), "{config}");
    let kept = snapshot::list(&sb.tools, &sb.root).unwrap();
    assert_eq!(kept.len(), 4);
}

#[test]
fn a_finished_checkout_missing_most_files_keeps_its_staged_work() {
    let sb = Sandbox::new("");
    let wt = sb.created("gutted");
    fs::write(wt.join("README"), "staged\n").unwrap();
    sb.git(&wt, &["add", "README"]);
    fs::remove_file(wt.join("README")).unwrap();
    fs::remove_file(wt.join(".gitignore")).unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert!(!shown.interrupted, "it has an index");
    let removed = sb
        .remove(&wt, shown.token.as_ref().unwrap(), false)
        .unwrap();
    let staged = sb.git(
        &sb.root,
        &["show", &format!("{}:README", removed.snapshot.index_tree)],
    );
    assert_eq!(staged, "staged");
}

#[test]
fn a_checkout_still_being_written_is_not_unlocked() {
    let sb = Sandbox::new("");
    let wt = interrupted_checkout(&sb, "busy");
    let admin = PathBuf::from(sb.git(&wt, &["rev-parse", "--absolute-git-dir"]));
    fs::write(admin.join("index.lock"), "").unwrap();
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert!(!shown.interrupted, "a fresh index lock is git writing");
    assert!(!shown.unlocks());
    assert!(
        sb.remove(&wt, shown.token.as_ref().unwrap(), false)
            .is_err()
    );
    assert!(wt.exists());
}

#[test]
fn a_lock_a_hook_takes_stops_the_removal() {
    let sb = Sandbox::new("pre_remove:\n  - git worktree lock --reason mine \"$CHASM_WORKTREE\"\n");
    let wt = sb.created("relocked");
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Changed { changes, .. }) => {
            assert!(changes.iter().any(|c| c.contains("locked")), "{changes:?}")
        }
        other => panic!("{other:?}"),
    }
    assert!(wt.exists());
}

#[test]
fn no_verify_skips_the_hooks_and_a_failing_hook_stops_the_merge() {
    let sb = Sandbox::new("pre_merge:\n  - exit 3\n");
    let path = sb.created("feat");
    fs::write(path.join("f"), "1").unwrap();
    sb.git(&path, &["add", "f"]);
    sb.git(&path, &["commit", "-q", "-m", "f"]);
    let main = sb.git(&sb.root, &["rev-parse", "main"]);

    let err = sb.land(&path, false, false).unwrap_err();
    assert_eq!(err.exit_code, Some(3));
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), main);

    sb.land(&path, false, true).unwrap();
    assert_ne!(sb.git(&sb.root, &["rev-parse", "main"]), main);
}

#[test]
fn a_diverged_branch_needs_a_rebase_and_hooks_see_the_rebased_tree() {
    let sb = Sandbox::new("pre_merge:\n  - test -f main-file\n");
    let path = sb.created("feat");
    fs::write(path.join("f"), "1").unwrap();
    sb.git(&path, &["add", "f"]);
    sb.git(&path, &["commit", "-q", "-m", "f"]);
    fs::write(sb.root.join("main-file"), "m").unwrap();
    sb.git(&sb.root, &["add", "main-file"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "m"]);

    let err = sb.land(&path, false, false).unwrap_err();
    assert!(err.message.contains("--no-rebase"), "{}", err.message);
    assert!(sb.record().is_empty(), "no hook ran before the check");

    let merged = sb.merge_default(&path).1.unwrap();
    assert!(merged.rebased);
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), merged.head);
    assert_eq!(
        sb.git(&sb.root, &["rev-list", "--merges", "--count", "main"]),
        "0"
    );
}

/// A `pre_merge` hook that commits `file` to main the first time it runs.
fn advancing_hook(file: &str) -> String {
    format!(
        "pre_merge:\n  - 'test -f \"$CHASM_PROJECT_ROOT/.git/moved\" || {{ touch \
         \"$CHASM_PROJECT_ROOT/.git/moved\" && echo main > \"$CHASM_PROJECT_ROOT/{file}\" && \
         git -C \"$CHASM_PROJECT_ROOT\" add {file} && git -C \"$CHASM_PROJECT_ROOT\" commit -qm \
         moved; }}'\n"
    )
}

#[test]
fn a_base_that_moves_during_the_hooks_is_rebased_onto_and_checked_again() {
    let sb = Sandbox::new(&advancing_hook("moved"));
    let path = sb.created("feat");
    fs::write(path.join("f"), "1").unwrap();
    sb.git(&path, &["add", "f"]);
    sb.git(&path, &["commit", "-q", "-m", "f"]);

    let (lines, merged) = sb.merge_default(&path);
    let merged = merged.unwrap();
    let moved = sb.git(&sb.root, &["rev-parse", "--short=7", "main~1"]);
    assert!(
        lines.contains(&format!("main moved; rebased onto {moved}, checking again")),
        "{lines:?}"
    );
    assert!(merged.rebased);
    assert_eq!(sb.record().matches("cmd=").count(), 2, "the hook ran again");
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), merged.head);
    assert!(sb.root.join("moved").exists() && sb.root.join("f").exists());
}

#[test]
fn a_base_that_moves_during_the_hooks_into_a_conflict_stops_the_merge() {
    let sb = Sandbox::new(&advancing_hook("README"));
    let path = sb.created("feat");
    fs::write(path.join("README"), "feature\n").unwrap();
    sb.git(&path, &["commit", "-qam", "f"]);
    let feat = sb.git(&path, &["rev-parse", "HEAD"]);

    let (_, result) = sb.merge_default(&path);
    assert_eq!(
        result,
        Err(land::MergeRefused::Conflict {
            into: "main".into(),
            conflicts: vec!["README".into()],
        })
    );
    assert_eq!(
        sb.git(&sb.root, &["log", "-1", "--format=%s", "main"]),
        "moved"
    );
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);
    assert_eq!(land::stopped_rebase(&sb.tools, &path), None);
}

#[test]
fn a_rebase_counts_its_commits_and_a_conflict_names_its_files() {
    let sb = Sandbox::new("");
    let path = sb.created("feat");
    assert_eq!(sb.branch_base(&path).as_deref(), Some("main"));
    assert_eq!(sb.branch_base(&sb.root), None);
    for n in ["a", "b"] {
        fs::write(path.join(n), n).unwrap();
        sb.git(&path, &["add", n]);
        sb.git(&path, &["commit", "-q", "-m", n]);
    }
    let done = sb.rebase(&path).unwrap();
    assert_eq!((done.before == done.after, done.commits), (true, Some(2)));

    fs::write(sb.root.join("m"), "m").unwrap();
    sb.git(&sb.root, &["add", "m"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "m"]);
    let done = sb.rebase(&path).unwrap();
    assert_eq!((done.before == done.after, done.commits), (false, Some(2)));
    assert_eq!(land::stopped_rebase(&sb.tools, &path), None);

    fs::write(path.join("README"), "feature\n").unwrap();
    sb.git(&path, &["commit", "-qam", "f"]);
    fs::write(sb.root.join("README"), "main\n").unwrap();
    sb.git(&sb.root, &["commit", "-qam", "m2"]);
    let err = sb.rebase(&path).unwrap_err();
    assert!(err.message.contains("--continue"), "{}", err.message);
    assert_eq!(
        land::stopped_rebase(&sb.tools, &path),
        Some(vec!["README".to_owned()])
    );
}

/// Merges the worktree at `path`, stopping once `when` says so of a line it
/// printed or, as "passed", of a hook that passed.
fn merge_stopped(sb: &Sandbox, path: &Path, when: &str) -> FailKind {
    let project = sb.project();
    let worktrees = chasm_catalog::list_worktrees(&sb.tools, &project).unwrap();
    let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
    let stop = AtomicBool::new(false);
    let saw = |what: &str| {
        if what.starts_with(when) {
            stop.store(true, Ordering::Relaxed);
        }
    };
    let mut ctx = StepCtx {
        tools: &sb.tools,
        timeout: Duration::from_secs(30),
        stop: &stop,
        on_line: &mut |l| saw(l),
        on_progress: &mut |_| {},
        on_spawn: &mut |_| {},
    };
    let mut progress = |p: land::Progress<'_>| {
        if p == land::Progress::HookPassed {
            saw("passed");
        }
    };
    let options = land::MergeOptions::default();
    match land::merge(
        &project,
        worktree,
        &options,
        &mut ctx,
        &mut progress,
        &mut || Ok(false),
    ) {
        Err(land::MergeRefused::Failed(e)) => e.kind,
        other => panic!("not stopped: {other:?}"),
    }
}

/// A merge stopped after its last hook passed, or while it rebases, moves
/// nothing but the branch it may have rebased, and leaves no rebase behind.
#[test]
fn a_merge_stopped_before_it_lands_leaves_the_target_and_a_clean_worktree() {
    let sb = Sandbox::new("pre_merge:\n  - echo checked\n");
    let path = sb.created("feat");
    fs::write(path.join("f"), "1").unwrap();
    sb.git(&path, &["add", "f"]);
    sb.git(&path, &["commit", "-q", "-m", "f"]);
    let main = || sb.git(&sb.root, &["rev-parse", "main"]);
    let clean = || {
        assert_eq!(sb.git(&path, &["status", "--porcelain"]), "");
        assert_eq!(sb.git(&path, &["symbolic-ref", "--short", "HEAD"]), "feat");
        assert_eq!(land::stopped_rebase(&sb.tools, &path), None);
    };
    let before = main();
    assert_eq!(merge_stopped(&sb, &path, "passed"), FailKind::Stopped);
    assert_eq!(main(), before);
    clean();

    fs::write(sb.root.join("m"), "m").unwrap();
    sb.git(&sb.root, &["add", "m"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "m"]);
    let (before, hooks) = (main(), sb.record());
    assert_eq!(merge_stopped(&sb, &path, "rebasing"), FailKind::Stopped);
    assert_eq!(main(), before);
    assert_eq!(sb.record(), hooks, "no hook starts once stopped");
    clean();
    assert_eq!(fs::read_to_string(path.join("f")).unwrap(), "1");

    fs::write(path.join("README"), "feature\n").unwrap();
    sb.git(&path, &["commit", "-qam", "theirs"]);
    let feat = sb.git(&path, &["rev-parse", "HEAD"]);
    fs::write(sb.root.join("README"), "main\n").unwrap();
    sb.git(&sb.root, &["commit", "-qam", "ours"]);
    let before = main();
    assert_eq!(merge_stopped(&sb, &path, "rebasing"), FailKind::Stopped);
    assert_eq!(main(), before);
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);
    clean();
}

/// A `pre_merge` hook that commits `file` to the branch the first `times`
/// times it runs.
fn committing_hook(times: usize) -> String {
    format!(
        "pre_merge:\n  - 'n=$(ls \"$CHASM_PROJECT_ROOT/.git\" | grep -c ^ran-); test $n -ge \
         {times} || {{ touch \"$CHASM_PROJECT_ROOT/.git/ran-$n\" && echo $n > late-$n && git add \
         late-$n && git -c user.name=t -c user.email=t@t commit -qm late-$n; }}'\n"
    )
}

/// A branch `feat` a commit ahead of main, and with `diverged` one behind.
fn ahead(sb: &Sandbox, diverged: bool) -> PathBuf {
    let path = sb.created("feat");
    fs::write(path.join("f"), "1").unwrap();
    sb.git(&path, &["add", "f"]);
    sb.git(&path, &["commit", "-q", "-m", "f"]);
    if diverged {
        fs::write(sb.root.join("m"), "m").unwrap();
        sb.git(&sb.root, &["add", "m"]);
        sb.git(&sb.root, &["commit", "-q", "-m", "m"]);
    }
    path
}

/// Merges the worktree at `path` into its base while `at_work` says whether
/// an agent works there.
fn merge_beside(
    sb: &Sandbox,
    path: &Path,
    rebase_busy: bool,
    at_work: &mut land::AtWork<'_>,
) -> Result<land::Merged, land::MergeRefused> {
    let project = sb.project();
    let worktrees = chasm_catalog::list_worktrees(&sb.tools, &project).unwrap();
    let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
    let stop = AtomicBool::new(false);
    let mut ctx = StepCtx {
        tools: &sb.tools,
        timeout: Duration::from_secs(30),
        stop: &stop,
        on_line: &mut |_| {},
        on_progress: &mut |_| {},
        on_spawn: &mut |_| {},
    };
    let options = land::MergeOptions {
        rebase_busy,
        ..Default::default()
    };
    land::merge(&project, worktree, &options, &mut ctx, &mut |_| {}, at_work)
}

fn held() -> Result<land::Merged, land::MergeRefused> {
    Err(land::MergeRefused::AgentAtWork {
        into: "main".into(),
    })
}

#[test]
fn only_a_rebase_is_refused_under_an_agent_at_work_until_agreed_to() {
    let sb = Sandbox::new("pre_merge:\n  - echo checked\n");
    let path = ahead(&sb, false);
    let feat = sb.git(&path, &["rev-parse", "HEAD"]);
    let merged = merge_beside(&sb, &path, false, &mut || Ok(true)).unwrap();
    assert!(merged.moved && !merged.rebased);
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);

    fs::write(path.join("g"), "1").unwrap();
    sb.git(&path, &["add", "g"]);
    sb.git(&path, &["commit", "-q", "-m", "g"]);
    fs::write(sb.root.join("m"), "m").unwrap();
    sb.git(&sb.root, &["add", "m"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "m"]);
    let feat = sb.git(&path, &["rev-parse", "HEAD"]);
    let (main, hooks) = (sb.git(&sb.root, &["rev-parse", "main"]), sb.record());
    assert_eq!(merge_beside(&sb, &path, false, &mut || Ok(true)), held());
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), main);
    assert_eq!(sb.record(), hooks, "no hook ran");

    let merged = merge_beside(&sb, &path, true, &mut || Ok(true)).unwrap();
    assert!(merged.moved && merged.rebased);
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), merged.head);
}

#[test]
fn a_base_that_moves_during_the_hooks_asks_before_rebasing_under_an_agent() {
    let sb = Sandbox::new(&advancing_hook("moved"));
    let path = ahead(&sb, false);
    let feat = sb.git(&path, &["rev-parse", "HEAD"]);
    assert_eq!(merge_beside(&sb, &path, false, &mut || Ok(true)), held());
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);
    let subject = sb.git(&sb.root, &["log", "-1", "--format=%s", "main"]);
    assert_eq!(subject, "moved");
}

/// What an agent commits while the hooks run lands only once they passed on
/// it too; a hook's own commit lands as it is.
#[test]
fn commits_made_during_the_hooks_are_checked_before_they_land() {
    for (at_work, runs) in [(true, 2), (false, 1)] {
        let sb = Sandbox::new(&committing_hook(1));
        let path = ahead(&sb, false);
        let merged = merge_beside(&sb, &path, false, &mut || Ok(at_work)).unwrap();
        assert_eq!(merged.subjects, ["f", "late-0"]);
        assert_eq!(sb.record().matches("cmd=").count(), runs);
    }

    let sb = Sandbox::new(&committing_hook(99));
    let path = ahead(&sb, false);
    let main = sb.git(&sb.root, &["rev-parse", "main"]);
    let msg = refused(merge_beside(&sb, &path, false, &mut || Ok(true)));
    assert!(msg.contains("kept committing to feat"), "{msg}");
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), main);
}

#[test]
fn a_branch_switched_during_the_hooks_stops_the_merge() {
    let sb = Sandbox::new("pre_merge:\n  - git switch -q -c other\n");
    let path = ahead(&sb, false);
    let main = sb.git(&sb.root, &["rev-parse", "main"]);
    let msg = refused(merge_beside(&sb, &path, false, &mut || Ok(true)));
    assert!(msg.contains("feat is no longer checked out"), "{msg}");
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), main);
}

/// An edit made after the merge looked for uncommitted changes stops the
/// rebase, also with git set to stash such edits.
#[test]
fn an_edit_just_before_the_rebase_is_never_stashed() {
    let sb = Sandbox::new("");
    let path = ahead(&sb, true);
    sb.git(&sb.root, &["config", "rebase.autoStash", "true"]);
    let feat = sb.git(&path, &["rev-parse", "HEAD"]);
    refused(merge_beside(&sb, &path, false, &mut || {
        fs::write(path.join("README"), "edited\n").unwrap();
        Ok(false)
    }));
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);
    assert_eq!(fs::read_to_string(path.join("README")).unwrap(), "edited\n");
    assert_eq!(sb.git(&path, &["stash", "list"]), "");
}

/// The message of a merge refused as failed.
fn refused(result: Result<land::Merged, land::MergeRefused>) -> String {
    match result {
        Err(land::MergeRefused::Failed(e)) => e.message,
        other => panic!("not refused as failed: {other:?}"),
    }
}

#[test]
fn merging_into_the_base_rebases_and_fast_forwards_it() {
    let sb = Sandbox::new("");
    let path = sb.created("feat");
    assert!(!sb.merge_into_base(&path).unwrap().moved);

    for n in ["a", "b"] {
        fs::write(path.join(n), n).unwrap();
        sb.git(&path, &["add", n]);
        sb.git(&path, &["commit", "-q", "-m", n]);
    }
    fs::write(sb.root.join("m"), "m").unwrap();
    sb.git(&sb.root, &["add", "m"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "m"]);

    let merged = sb.merge_into_base(&path).unwrap();
    let head = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    assert_eq!(
        merged,
        land::Merged {
            branch: "feat".into(),
            into: "main".into(),
            moved: true,
            commits: Some(2),
            rebased: true,
            head: head.trim().to_owned(),
            subjects: vec!["a".into(), "b".into()],
        }
    );
    assert_eq!(head, sb.git(&path, &["rev-parse", "HEAD"]));
    assert!(sb.root.join("a").exists(), "main's checkout is updated");
    assert!(path.exists(), "the worktree stays");
    // Merging again changes nothing.
    let again = sb.merge_into_base(&path).unwrap();
    assert!(!again.moved, "{again:?}");
}

#[test]
fn a_conflicting_merge_into_the_base_is_aborted_and_moves_nothing() {
    let sb = Sandbox::new("");
    let path = sb.created("feat");
    fs::write(path.join("README"), "feature\n").unwrap();
    sb.git(&path, &["commit", "-qam", "f"]);
    fs::write(sb.root.join("README"), "main\n").unwrap();
    fs::write(sb.root.join("m"), "m").unwrap();
    sb.git(&sb.root, &["add", "m"]);
    sb.git(&sb.root, &["commit", "-qam", "m"]);
    fs::write(path.join("notes"), "not added\n").unwrap();
    let (feat, main) = (
        sb.git(&path, &["rev-parse", "HEAD"]),
        sb.git(&sb.root, &["rev-parse", "HEAD"]),
    );

    assert_eq!(
        merge_beside(&sb, &path, true, &mut || Ok(true)),
        Err(land::MergeRefused::Conflict {
            into: "main".into(),
            conflicts: vec!["README".into()],
        })
    );
    assert_eq!(sb.git(&path, &["rev-parse", "HEAD"]), feat);
    assert_eq!(sb.git(&path, &["symbolic-ref", "--short", "HEAD"]), "feat");
    assert_eq!(sb.git(&sb.root, &["rev-parse", "HEAD"]), main);
    assert_eq!(land::stopped_rebase(&sb.tools, &path), None);
    assert_eq!(sb.git(&path, &["status", "--porcelain"]), "?? notes");
    assert_eq!(
        fs::read_to_string(path.join("README")).unwrap(),
        "feature\n"
    );
    assert!(!path.join("m").exists());
}

#[test]
fn rebase_conflicts_matches_git_rebase_including_cherry_picks_and_intermediate_commits() {
    let sb = Sandbox::new("");
    let project = sb.project();
    let check = |path: &Path, rebase: Option<bool>| {
        let wt = chasm_catalog::list_worktrees(&sb.tools, &project)
            .unwrap()
            .into_iter()
            .find(|w| w.path == path)
            .unwrap();
        land::rebase_conflicts(&sb.tools, &project, &wt, "main", rebase, None).unwrap()
    };

    // 1. Direct conflict reports the conflicting file without touching the worktree.
    let direct = sb.created("direct");
    fs::write(direct.join("README"), "direct\n").unwrap();
    sb.git(&direct, &["commit", "-qam", "direct"]);

    // 2. Intermediate conflict reverted by a later commit still conflicts on rebase.
    let reverted = sb.created("reverted");
    let orig_readme = fs::read_to_string(reverted.join("README")).unwrap();
    fs::write(reverted.join("README"), "conflict-step\n").unwrap();
    sb.git(&reverted, &["commit", "-qam", "c1"]);
    fs::write(reverted.join("README"), &orig_readme).unwrap();
    sb.git(&reverted, &["commit", "-qam", "c2-revert"]);

    // 3. Cherry-picked commit followed by an edit to the same lines applies cleanly.
    let cherry = sb.created("cherry");
    fs::write(cherry.join("cherry.txt"), "v1\n").unwrap();
    sb.git(&cherry, &["add", "cherry.txt"]);
    sb.git(&cherry, &["commit", "-qm", "c1"]);
    let c1 = sb.git(&cherry, &["rev-parse", "HEAD"]);
    fs::write(cherry.join("cherry.txt"), "v2\n").unwrap();
    sb.git(&cherry, &["commit", "-qam", "c2"]);

    // Advance main: conflicting README edit + cherry-pick of c1.
    fs::write(sb.root.join("README"), "main\n").unwrap();
    sb.git(&sb.root, &["commit", "-qam", "main-readme"]);
    sb.git(&sb.root, &["cherry-pick", &c1]);

    let found = check(&direct, None).unwrap();
    assert_eq!(found.conflicts, vec!["README".to_owned()]);
    assert_eq!(land::stopped_rebase(&sb.tools, &direct), None);
    // --no-rebase skips the rebase conflict check.
    assert_eq!(check(&direct, Some(false)), None);

    let found = check(&reverted, None).unwrap();
    assert_eq!(found.conflicts, vec!["README".to_owned()]);

    // Tip-only merge-tree would falsely conflict on cherry.txt; commit-by-commit
    // skips c1 just as git rebase does, and the real merge succeeds.
    let found = check(&cherry, None).unwrap();
    assert!(found.conflicts.is_empty(), "{found:?}");
    let (_, merged) = sb.merge_default(&cherry);
    assert!(merged.is_ok(), "{merged:?}");
}

#[test]
fn merging_into_the_base_refuses_changes_and_a_base_checked_out_nowhere() {
    let sb = Sandbox::new("");
    let path = sb.created("feat");
    fs::write(path.join("f"), "1").unwrap();
    sb.git(&path, &["add", "f"]);
    sb.git(&path, &["commit", "-q", "-m", "f"]);

    fs::write(path.join("README"), "edited\n").unwrap();
    let msg = refused(sb.merge_into_base(&path));
    assert!(msg.contains("uncommitted"), "{msg}");
    sb.git(&path, &["checkout", "README"]);

    fs::write(sb.root.join("README"), "edited\n").unwrap();
    let msg = refused(sb.merge_into_base(&path));
    assert!(msg.contains("main's worktree has uncommitted"), "{msg}");
    sb.git(&sb.root, &["checkout", "README"]);

    sb.git(&sb.root, &["switch", "-q", "-c", "other"]);
    let msg = refused(sb.merge_into_base(&path));
    assert!(
        msg.contains("main isn't checked out: the main checkout is on other"),
        "{msg}"
    );
    // Named, it moves without a checkout.
    let merged = sb.merge(&path, Some("main")).unwrap();
    assert!(merged.moved, "{merged:?}");
    assert_eq!(
        sb.git(&sb.root, &["rev-parse", "main"]),
        sb.git(&path, &["rev-parse", "HEAD"])
    );
    assert!(!sb.root.join("f").exists());
}

#[test]
fn a_restore_fills_in_ignored_files_of_a_directory_the_snapshot_recreated() {
    let sb = Sandbox::new("files:\n  copy: [config/]\n");
    fs::write(
        sb.root.join(".gitignore"),
        "config/local.toml\nconfig/cache/\n",
    )
    .unwrap();
    fs::create_dir(sb.root.join("config")).unwrap();
    fs::write(sb.root.join("config/default.toml"), "main\n").unwrap();
    fs::write(sb.root.join("config/gone.toml"), "main\n").unwrap();
    sb.git(&sb.root, &["add", "-A"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "config"]);
    // Tracked in spite of the ignored directory they are in.
    fs::create_dir(sb.root.join("config/cache")).unwrap();
    for f in ["unstaged.toml", "staged.toml"] {
        fs::write(sb.root.join("config/cache").join(f), "main\n").unwrap();
        sb.git(&sb.root, &["add", "-f", &format!("config/cache/{f}")]);
    }
    sb.git(&sb.root, &["commit", "-q", "-m", "pinned"]);
    fs::write(sb.root.join("config/local.toml"), "secret\n").unwrap();
    fs::write(sb.root.join("config/cache/a.bin"), "a\n").unwrap();

    let wt = sb.created("cfg");
    assert_eq!(
        fs::read_to_string(wt.join("config/local.toml")).unwrap(),
        "secret\n"
    );
    fs::write(wt.join("config/default.toml"), "edited\n").unwrap();
    fs::remove_file(wt.join("config/gone.toml")).unwrap();
    fs::remove_file(wt.join("config/cache/unstaged.toml")).unwrap();
    sb.git(&wt, &["rm", "-q", "config/cache/staged.toml"]);
    fs::remove_file(wt.join("config/cache/a.bin")).unwrap();
    let found = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    let removed = sb.remove(&wt, found.token.as_ref().unwrap(), true).unwrap();

    let plan = snapshot::restore_plan(&sb.tools, &sb.project(), &removed.snapshot).unwrap();
    sb.create(&plan, 0).1.unwrap();
    let back = &plan.path;
    assert_eq!(
        fs::read_to_string(back.join("config/default.toml")).unwrap(),
        "edited\n",
        "the snapshot's file stays"
    );
    assert!(
        !back.join("config/gone.toml").exists(),
        "a deleted file stays deleted"
    );
    assert_eq!(
        fs::read_to_string(back.join("config/local.toml")).unwrap(),
        "secret\n",
        "the ignored file is copied in"
    );
    assert_eq!(
        fs::read_to_string(back.join("config/cache/a.bin")).unwrap(),
        "a\n"
    );
    for f in ["unstaged.toml", "staged.toml"] {
        assert!(
            !back.join("config/cache").join(f).exists(),
            "a deleted tracked {f} stays deleted though its directory is ignored"
        );
    }
}

#[test]
fn merging_into_the_base_never_overwrites_an_ignored_file_there() {
    let sb = Sandbox::new("");
    let path = sb.created("feat");
    fs::write(path.join(".env"), "FROM_BRANCH=1\n").unwrap();
    sb.git(&path, &["add", "-f", ".env"]);
    sb.git(&path, &["commit", "-q", "-m", "track .env"]);
    fs::write(sb.root.join(".env"), "LOCAL=1\n").unwrap();
    let main = sb.git(&sb.root, &["rev-parse", "HEAD"]);

    let msg = refused(sb.merge_into_base(&path));
    assert!(msg.contains(".env"), "{msg}");
    assert_eq!(
        fs::read_to_string(sb.root.join(".env")).unwrap(),
        "LOCAL=1\n"
    );
    assert_eq!(sb.git(&sb.root, &["rev-parse", "HEAD"]), main);
}

/// A worktree with the submodule `lib` populated.
fn with_submodule(sb: &Sandbox, branch: &str) -> PathBuf {
    let lib = sb.base().join("lib");
    if !lib.exists() {
        fs::create_dir(&lib).unwrap();
        sb.git(&lib, &["init", "-q", "-b", "main"]);
        fs::write(lib.join("lib.txt"), "v1\n").unwrap();
        sb.git(&lib, &["add", "-A"]);
        sb.git(&lib, &["commit", "-q", "-m", "lib"]);
        let url = lib.to_string_lossy().into_owned();
        sb.git(
            &sb.root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &url,
                "lib",
            ],
        );
        sb.git(&sb.root, &["commit", "-q", "-m", "add lib"]);
    }
    let wt = sb.created(branch);
    sb.git(
        &wt,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "-q",
            "--init",
        ],
    );
    wt
}

#[test]
fn an_untracked_nested_repository_stops_the_removal() {
    let sb = Sandbox::new("");
    let wt = sb.created("nested");
    let clean = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    let inner = wt.join("inner");
    fs::create_dir(&inner).unwrap();
    sb.git(&inner, &["init", "-q", "-b", "main"]);
    fs::write(inner.join("a.txt"), "mine\n").unwrap();
    sb.git(&inner, &["add", "-A"]);
    sb.git(&inner, &["commit", "-q", "-m", "inner"]);
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert_eq!(shown.nested, ["inner"]);
    assert!(shown.token.is_none(), "a snapshot can't keep its files");
    match sb.remove(&wt, clean.token.as_ref().unwrap(), false) {
        Err(RemoveError::Changed { changes, .. }) => {
            assert_eq!(changes.len(), 1, "{changes:?}");
            assert!(
                changes[0].contains("nested git repository inner"),
                "{changes:?}"
            );
            assert!(!changes[0].contains("has changes"), "{changes:?}");
        }
        other => panic!("{other:?}"),
    }
    assert!(inner.join("a.txt").exists());
}

fn commit_in_submodule(sb: &Sandbox, wt: &Path) {
    let lib = wt.join("lib");
    fs::write(lib.join("lib.txt"), "v2\n").unwrap();
    sb.git(&lib, &["add", "-A"]);
    sb.git(&lib, &["commit", "-q", "-m", "local"]);
}

#[test]
fn a_submodule_commit_only_the_worktree_has_stops_the_removal() {
    let sb = Sandbox::new("");
    // Uncommitted bump of the pointer.
    let wt = with_submodule(&sb, "bumped");
    let clean = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert!(clean.submodules.is_empty());
    commit_in_submodule(&sb, &wt);
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert_eq!(shown.submodules, ["lib"]);
    assert!(shown.token.is_none());
    assert!(matches!(
        sb.remove(&wt, clean.token.as_ref().unwrap(), false),
        Err(RemoveError::Changed { .. })
    ));

    // The bump committed: the status is empty, the commit still only here.
    sb.git(&wt, &["add", "lib"]);
    sb.git(&wt, &["commit", "-q", "-m", "bump lib"]);
    let status = sb.git(&wt, &["status", "--porcelain=v2"]);
    assert!(status.trim().is_empty(), "{status}");
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert_eq!(shown.submodules, ["lib"]);
    assert!(shown.token.is_none());
    let light = inspect::light(&sb.tools, &wt, Some("bumped"), None, false).unwrap();
    assert_eq!(light.local_submodules, ["lib"]);
}

#[test]
fn a_submodule_with_changes_stops_the_removal_before_and_after_pre_remove() {
    let sb = Sandbox::new("");
    let wt = with_submodule(&sb, "sub");
    for file in ["lib.txt", "new.txt"] {
        let clean = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
        fs::write(wt.join("lib").join(file), "mine\n").unwrap();
        let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
        assert_eq!(shown.submodules, ["lib"]);
        assert!(shown.token.is_none(), "a snapshot can't keep it");
        // A token from before the submodule changed shows it changed.
        match sb.remove(&wt, clean.token.as_ref().unwrap(), false) {
            Err(RemoveError::Changed {
                changes,
                inspection,
                snapshot: None,
            }) => {
                assert_eq!(
                    changes,
                    [
                        "submodule lib has changes a snapshot can't keep; commit or discard them first"
                    ]
                );
                assert_eq!(inspection.submodules, ["lib"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fs::read_to_string(wt.join("lib").join(file)).unwrap(),
            "mine\n"
        );
        sb.git(&wt.join("lib"), &["checkout", "-q", "."]);
        sb.git(&wt.join("lib"), &["clean", "-qfd"]);
    }

    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    assert!(shown.submodules.is_empty());
    sb.remove(&wt, shown.token.as_ref().unwrap(), false)
        .unwrap();
    assert!(!wt.exists());

    let sb = Sandbox::new("pre_remove:\n  - echo hook >> lib/lib.txt\n");
    let wt = with_submodule(&sb, "hooked");
    let shown = inspect::inspect(&sb.tools, &sb.project(), &wt).unwrap();
    match sb.remove(&wt, shown.token.as_ref().unwrap(), false) {
        Err(RemoveError::Changed {
            changes, snapshot, ..
        }) => {
            assert_eq!(
                changes,
                ["submodule lib has changes a snapshot can't keep; commit or discard them first"]
            );
            assert!(snapshot.is_some());
        }
        other => panic!("{other:?}"),
    }
    assert!(wt.join("lib/lib.txt").exists());
}

/// The log of the worktree at `path`, listing at most `limit` commits.
fn log_of(sb: &Sandbox, path: &Path, limit: usize) -> chasm_worktree::log::Log {
    let project = sb.project();
    let worktrees = chasm_catalog::list_worktrees(&sb.tools, &project).unwrap();
    let worktree = worktrees.iter().find(|w| w.path == path).unwrap();
    chasm_worktree::log::log(&sb.tools, &project, worktree, limit)
}

#[test]
fn a_worktrees_log_tells_its_own_commits_from_merged_and_fresh_ones() {
    let sb = Sandbox::new("");
    let fresh = sb.created("fresh");
    let log = log_of(&sb, &fresh, 8);
    assert_eq!(log.base.as_deref(), Some("main"));
    assert_eq!((log.ahead, log.behind), (Some(0), Some(0)));
    assert!(!log.moved, "a new branch has had no commits");
    assert!(log.commits.is_empty());
    assert_eq!(log.head.as_ref().unwrap().subject, "init");
    assert_eq!((log.changed, log.untracked), (Some(0), Some(0)));

    let path = sb.created("feat");
    for n in ["a", "b", "c"] {
        fs::write(path.join(n), n).unwrap();
        sb.git(&path, &["add", n]);
        sb.git(&path, &["commit", "-q", "-m", &format!("add {n}")]);
    }
    fs::write(sb.root.join("m"), "m").unwrap();
    sb.git(&sb.root, &["add", "m"]);
    sb.git(&sb.root, &["commit", "-q", "-m", "m"]);
    fs::write(path.join("a"), "changed").unwrap();
    fs::write(path.join("new"), "new").unwrap();

    let log = log_of(&sb, &path, 2);
    assert_eq!((log.ahead, log.behind), (Some(3), Some(1)));
    assert!(log.moved);
    let subjects: Vec<&str> = log.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(
        subjects,
        ["add c", "add b"],
        "newest first, up to the limit"
    );
    assert_eq!(log.head.as_ref(), log.commits.first());
    assert_eq!((log.changed, log.untracked), (Some(1), Some(1)));

    sb.git(&path, &["checkout", "-q", "--", "a"]);
    fs::remove_file(path.join("new")).unwrap();
    sb.merge_into_base(&path).unwrap();
    let log = log_of(&sb, &path, 8);
    assert_eq!((log.ahead, log.behind), (Some(0), Some(0)));
    assert!(log.moved, "its commits landed in its base");
    assert!(log.commits.is_empty());
    assert_eq!(log.head.as_ref().unwrap().subject, "add c");
    assert_eq!((log.changed, log.untracked), (Some(0), Some(0)));
}

#[test]
fn merge_refuses_main_detached_and_missing_worktrees() {
    let sb = Sandbox::new("");

    // Main worktree refused.
    let msg = refused(sb.merge_into_base(&sb.root));
    assert!(msg.contains("main worktree"), "{msg}");

    // Detached HEAD worktree refused.
    let detached = sb.created("det");
    sb.git(&detached, &["checkout", "-q", "--detach"]);
    let msg = refused(sb.merge_into_base(&detached));
    assert!(msg.contains("detached"), "{msg}");

    // Missing (prunable) worktree refused.
    let missing = sb.created("gone");
    fs::remove_dir_all(&missing).unwrap();
    let msg = refused(sb.merge_into_base(&missing));
    assert!(msg.contains("bare or its directory is gone"), "{msg}");

    // Implicit target refused when main checkout is detached; explicit target succeeds.
    let feat = sb.created("feat");
    fs::write(feat.join("f"), "1\n").unwrap();
    sb.git(&feat, &["add", "f"]);
    sb.git(&feat, &["commit", "-q", "-m", "f"]);
    sb.git(&sb.root, &["checkout", "-q", "--detach"]);
    let msg = refused(sb.merge_into_base(&feat));
    assert!(
        msg.contains("main isn't checked out: the main checkout is on a detached HEAD"),
        "{msg}"
    );
    let merged = sb.merge(&feat, Some("main")).unwrap();
    assert!(merged.moved);
    assert_eq!(
        sb.git(&sb.root, &["rev-parse", "main"]),
        sb.git(&feat, &["rev-parse", "HEAD"])
    );
}

#[test]
fn nested_scope_survives_branch_deletion_and_renamed_restore() {
    let sb = Sandbox::new("post_create: [false]");
    let nested = sb.root.join("pkg");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join(".chasm.yaml"),"worktree: {files: {copy: [.env]}, hooks: {post_create: [echo made], pre_merge: [echo landed], pre_remove: [echo cleaned]}}").unwrap();
    fs::write(nested.join(".env"), "local").unwrap();
    sb.git(&sb.root, &["add", "-A"]);
    sb.git(&sb.root, &["commit", "-qm", "nested"]);
    let project = sb.project();
    let plan = create::plan(
        &sb.tools,
        &project,
        &CreateRequest {
            branch: Some("nested"),
            start: Some(&nested),
            base: None,
            generated: None,
        },
    )
    .unwrap();
    sb.create(&plan, 0).1.unwrap();
    let wt = &plan.path;
    assert_eq!(fs::read_to_string(wt.join("pkg/.env")).unwrap(), "local");
    assert!(sb.record().contains("cmd=echo made"));
    sb.git(wt, &["commit", "--allow-empty", "-qm", "work"]);
    fs::write(nested.join(".chasm.yaml"),"worktree: {files: {copy: [.env]}, hooks: {pre_merge: [echo refreshed], pre_remove: [echo cleaned]}}").unwrap();
    sb.git(&sb.root, &["commit", "-qam", "updated hooks"]);
    sb.land(wt, true, false).unwrap();
    assert!(sb.record().contains("cmd=echo refreshed"));
    fs::write(
        wt.join("pkg/.chasm.yaml"),
        "worktree: {hooks: {pre_remove: [false]}}",
    )
    .unwrap();
    let found = inspect::inspect(&sb.tools, &project, wt).unwrap();
    let kept = sb.remove(wt, found.token.as_ref().unwrap(), true).unwrap();
    let before = sb.record();
    assert!(before.contains("cmd=echo cleaned"));
    sb.git(&sb.root, &["branch", "nested"]);
    let saved = snapshot::find(&sb.tools, &sb.root, &kept.snapshot.reference).unwrap();
    let restore = snapshot::restore_plan(&sb.tools, &project, &saved).unwrap();
    sb.create(&restore, 0).1.unwrap();
    assert_eq!(
        fs::read_to_string(restore.path.join("pkg/.env")).unwrap(),
        "local"
    );
    assert_eq!(before, sb.record());
    assert_eq!(
        chasm_worktree::config::scope(&restore.path)
            .unwrap()
            .unwrap(),
        Path::new("pkg")
    );
}

/// A remote `name` whose `branch` has a commit no local branch has.
fn fetched_branch(sb: &Sandbox, name: &str, branch: &str) {
    let remote = sb.base().join(format!("{name}.git"));
    let remote = remote.to_str().unwrap();
    sb.git(&sb.base(), &["init", "-q", "--bare", remote]);
    sb.git(&sb.root, &["remote", "add", name, remote]);
    sb.git(&sb.root, &["checkout", "-q", "-b", "theirs"]);
    sb.git(
        &sb.root,
        &["commit", "-q", "--allow-empty", "-m", "a colleague's"],
    );
    let to = format!("theirs:refs/heads/{branch}");
    sb.git(&sb.root, &["push", "-q", name, "main", &to]);
    sb.git(&sb.root, &["checkout", "-q", "main"]);
    sb.git(&sb.root, &["branch", "-q", "-D", "theirs"]);
}

fn plan_named(sb: &Sandbox, branch: &str, base: Option<&str>) -> Result<CreatePlan, String> {
    let request = CreateRequest {
        branch: Some(branch),
        generated: None,
        base,
        start: None,
    };
    create::plan(&sb.tools, &sb.project(), &request)
}

#[test]
fn a_remotes_branch_is_checked_out_tracking_it() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "feat/topic");
    // The base it lands on is the main branch, not the one checked out.
    sb.git(&sb.root, &["checkout", "-q", "-b", "elsewhere"]);
    let plan = plan_named(&sb, "origin/feat/topic", None).unwrap();
    assert_eq!(plan.branch, "feat/topic");
    assert_eq!(plan.path, sb.base().join("repo__worktrees/feat-topic"));
    sb.create(&plan, 0).1.unwrap();
    // Run again, as a retry does.
    sb.create(&plan, 0).1.unwrap();
    assert_eq!(
        sb.git(&plan.path, &["rev-parse", "HEAD", "--abbrev-ref", "@{u}"]),
        format!(
            "{}\norigin/feat/topic",
            sb.git(&sb.root, &["rev-parse", "origin/feat/topic"])
        )
    );
    assert_eq!(sb.branch_base(&plan.path).as_deref(), Some("main"));
    // A plain push goes back to it.
    sb.git(
        &plan.path,
        &["commit", "-q", "--allow-empty", "-m", "reviewed"],
    );
    sb.git(&plan.path, &["push", "-q"]);
    assert_eq!(
        sb.git(&plan.path, &["rev-parse", "HEAD"]),
        sb.git(
            &sb.base().join("origin.git"),
            &["rev-parse", "refs/heads/feat/topic"]
        )
    );
    let err = plan_named(&sb, "origin/feat/topic", None).unwrap_err();
    assert!(err.contains("already checked out"), "{err}");
}

#[test]
fn a_remotes_branch_is_refused_where_it_would_be_another() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "topic");
    let err = plan_named(&sb, "origin/topic", Some("main")).unwrap_err();
    assert!(err.contains("takes no base"), "{err}");
    sb.git(&sb.root, &["remote", "set-head", "origin", "main"]);
    let err = plan_named(&sb, "origin/HEAD", None).unwrap_err();
    assert!(err.contains("isn't a branch"), "{err}");

    let note = |b: &str| create::new_branch_note(&sb.tools, &sb.root, b).unwrap();
    assert!(note("topic").unwrap().contains("use origin/topic"));
    assert_eq!(note("other"), None);
    assert_eq!(note("origin/topic"), None);
    sb.git(&sb.root, &["branch", "topic", "main"]);
    assert_eq!(note("topic"), None);
    let err = plan_named(&sb, "origin/topic", None).unwrap_err();
    assert!(err.contains("local branch topic exists"), "{err}");
}

#[test]
fn a_remotes_name_can_also_prefix_local_branches() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "team", "topic");
    sb.git(&sb.root, &["remote", "rename", "team", "group/core"]);
    let remote = sb.base().join("team.git");
    let add = ["remote", "add", "-f", "team", remote.to_str().unwrap()];
    sb.git(&sb.root, &add);
    let plan = plan_named(&sb, "team/mine", None).unwrap();
    assert_eq!(plan.branch, "team/mine");
    let note = create::new_branch_note(&sb.tools, &sb.root, "team/mine").unwrap();
    assert!(note.unwrap().contains("team has no branch mine"));
    assert!(matches!(plan.source, create::Source::NewBranch { .. }));
    let plan = plan_named(&sb, "group/core/topic", None).unwrap();
    assert_eq!(plan.branch, "topic");
    assert!(matches!(
        plan.source,
        create::Source::RemoteBranch { ref remote, .. } if remote == "group/core"
    ));
    // A local branch of the whole name is itself.
    sb.git(&sb.root, &["branch", "team/topic", "main"]);
    let plan = plan_named(&sb, "team/topic", None).unwrap();
    assert_eq!(plan.source, create::Source::Existing);
}

/// Commits to `branch` of the remote `name` behind the repository's back;
/// the new tip.
fn push_elsewhere(sb: &Sandbox, name: &str, branch: &str) -> String {
    let clone = sb.base().join(format!("{name}-clone"));
    let remote = sb.base().join(format!("{name}.git"));
    let args = ["clone", "-q", "-b", branch];
    let paths = [remote.to_str().unwrap(), clone.to_str().unwrap()];
    sb.git(&sb.base(), &[&args[..], &paths[..]].concat());
    sb.git(&clone, &["commit", "-q", "--allow-empty", "-m", "newer"]);
    sb.git(&clone, &["push", "-q"]);
    sb.git(&clone, &["rev-parse", "HEAD"])
}

#[test]
fn a_remotes_branch_is_fetched_before_it_is_checked_out() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "topic");
    let tip = push_elsewhere(&sb, "origin", "topic");
    assert_ne!(sb.git(&sb.root, &["rev-parse", "origin/topic"]), tip);
    let plan = plan_named(&sb, "origin/topic", None).unwrap();
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), tip);
    assert!(!lines.iter().any(|l| l.starts_with("chasm warns: ")));

    // One never fetched is found on the remote. The end of a longer name
    // isn't it.
    let origin = sb.base().join("origin.git");
    sb.git(&origin, &["branch", "nested/late", &tip]);
    let plan = plan_named(&sb, "origin/late", None).unwrap();
    let (step, err) = sb.create(&plan, 0).1.unwrap_err();
    assert_eq!((step, err.kind), (0, FailKind::Missing));
    assert_eq!(err.message, "origin has no branch late");
    let plan = plan_named(&sb, "origin/nested/late", None).unwrap();
    sb.create(&plan, 0).1.unwrap();
    assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), tip);
}

#[test]
fn an_unreachable_remotes_branch_is_the_copy_fetched_before() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "topic");
    let gone = sb.base().join("gone.git");
    sb.git(
        &sb.root,
        &["remote", "set-url", "origin", gone.to_str().unwrap()],
    );
    let plan = plan_named(&sb, "origin/topic", None).unwrap();
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert!(
        lines.iter().any(|l| l.starts_with("chasm warns: ")),
        "{lines:?}"
    );
    assert_eq!(
        sb.git(&plan.path, &["rev-parse", "HEAD"]),
        sb.git(&sb.root, &["rev-parse", "origin/topic"])
    );

    // With no copy there is nothing to check out, and git says why.
    let plan = plan_named(&sb, "origin/other", None).unwrap();
    let (step, err) = sb.create(&plan, 0).1.unwrap_err();
    assert_eq!((step, err.kind), (0, FailKind::Failed));
    assert!(err.message.contains("gone.git"), "{err}");
    // Under another remote's name, it is a new branch as ever.
    sb.git(&sb.root, &["remote", "rename", "origin", "team"]);
    let plan = plan_named(&sb, "team/other", None).unwrap();
    assert!(matches!(plan.source, create::Source::NewBranch { .. }));
}

/// What `git worktree list` says of the worktree at `path`.
fn listed(sb: &Sandbox, path: &Path) -> Option<chasm_catalog::Worktree> {
    let all = chasm_catalog::list_worktrees(&sb.tools, &sb.project()).unwrap();
    all.into_iter().find(|w| w.path == path)
}

#[test]
fn a_worktree_is_listed_before_it_has_its_files() {
    let sb = Sandbox::new("");
    let log = sb.base().join("checkouts");
    let hook = sb.root.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    sb.git(&sb.root, &["branch", "there", "main"]);
    let main = sb.git(&sb.root, &["rev-parse", "main"]);
    for (branch, shown) in [("new", "new"), ("there", "chasm-opening-there")] {
        let _ = fs::remove_file(&log);
        let plan = sb.plan(branch);
        assert!(plan.place(&sb.tools).unwrap());
        assert!(plan.place(&sb.tools).unwrap(), "placed once");
        let w = listed(&sb, &plan.path).unwrap();
        assert_eq!(w.branch_name(), Some(shown));
        assert!(!plan.path.join("README").exists());
        assert!(!log.exists(), "no checkout yet");

        // git stopped as it wrote the files leaves some, and its lock.
        fs::write(plan.path.join("README"), "ha").unwrap();
        let git_dir = sb.git(&plan.path, &["rev-parse", "--absolute-git-dir"]);
        fs::write(Path::new(&git_dir).join("index.lock"), "").unwrap();
        sb.run_steps(&plan, 0).1.unwrap();
        let w = listed(&sb, &plan.path).unwrap();
        assert_eq!(w.branch_name(), Some(branch));
        assert_eq!(w.head.as_deref(), Some(main.as_str()));
        assert_eq!(sb.git(&plan.path, &["status", "--porcelain"]), "");
        // As `git worktree add` tells the hook.
        let told = format!("{} {main} 1\n", "0".repeat(40));
        assert_eq!(fs::read_to_string(&log).unwrap(), told);
        assert!(!plan.place(&sb.tools).unwrap(), "it has its files");
        let branches = sb.git(&sb.root, &["branch", "--list", "chasm-opening-*"]);
        assert_eq!(branches, "");
    }

    // git that can't make an empty one makes it whole in the step.
    let plan = sb.plan("whole");
    sb.run_steps(&plan, 0).1.unwrap();
    let w = listed(&sb, &plan.path).unwrap();
    assert_eq!(w.branch_name(), Some("whole"));
    assert!(plan.path.join("README").exists());
}

#[test]
fn a_worktree_without_its_files_is_undone() {
    let sb = Sandbox::new("");
    sb.git(&sb.root, &["branch", "there", "main"]);
    for branch in ["new", "there"] {
        let plan = sb.plan(branch);
        assert!(plan.place(&sb.tools).unwrap());
        fs::write(plan.path.join("README"), "ha").unwrap();
        plan.unplace(&sb.tools).unwrap();
        assert!(!plan.path.exists());
        assert_eq!(listed(&sb, &plan.path), None);
        plan.unplace(&sb.tools).unwrap();
        // It can be made again.
        sb.create(&plan, 0).1.unwrap();
        plan.unplace(&sb.tools).unwrap();
    }
    let left = sb.git(&sb.root, &["branch", "--format=%(refname:short)"]);
    assert_eq!(left, "main\nthere", "only the branch made for it went");
}

#[test]
fn fetching_and_checking_out_tell_how_far_they_are() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "topic");
    push_elsewhere(&sb, "origin", "topic");
    // Git counts what it keeps as a pack, not the few objects it unpacks.
    sb.git(&sb.root, &["config", "fetch.unpackLimit", "1"]);
    let plan = plan_named(&sb, "origin/topic", None).unwrap();
    plan.place(&sb.tools).unwrap();
    let stop = AtomicBool::new(false);
    let mut lines = Vec::new();
    for step in [0, 1] {
        let mut last = None;
        let mut ctx = StepCtx {
            tools: &sb.tools,
            timeout: Duration::from_secs(30),
            stop: &stop,
            on_line: &mut |l| lines.push(l.to_owned()),
            on_progress: &mut |p| last = Some(p),
            on_spawn: &mut |_| {},
        };
        plan.run(step, &mut ctx).unwrap();
        let last = last.unwrap_or_else(|| panic!("step {step} told nothing"));
        assert_eq!(last.done, last.total);
    }
    assert!(!lines.iter().any(|l| l.contains('%')), "{lines:?}");
}

#[test]
fn a_new_branch_s_base_is_the_one_configured_else_the_one_checked_out() {
    let sb = Sandbox::new("");
    let base = || create::base(&sb.tools, &sb.project());
    assert_eq!(base().as_deref(), Some("main"));
    sb.git(&sb.root, &["checkout", "-q", "-b", "side"]);
    assert_eq!(base().as_deref(), Some("side"));
    std::fs::write(
        sb.root.join(".chasm.yaml"),
        "worktree:\n  base_branch: main\n",
    )
    .unwrap();
    assert_eq!(base().as_deref(), Some("main"));
    std::fs::remove_file(sb.root.join(".chasm.yaml")).unwrap();
    sb.git(&sb.root, &["checkout", "-q", "--detach"]);
    assert_eq!(base(), None);
}

#[test]
fn branches_to_check_out_are_local_ones_and_what_remotes_have() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "topic");
    fetched_branch(&sb, "fork-ada", "patch");
    let origin = sb.base().join("origin.git");
    sb.git(
        &sb.root,
        &["push", "-q", "origin", "origin/topic:refs/heads/gone"],
    );
    sb.git(&sb.root, &["remote", "set-head", "origin", "main"]);
    sb.git(&origin, &["branch", "-D", "gone"]);
    sb.git(&origin, &["branch", "late", "topic"]);
    let names = |ask: bool| {
        let found = list::checkouts(&sb.tools, &sb.project(), ask).unwrap();
        let mut names: Vec<_> = found.branches.iter().map(|b| b.name.clone()).collect();
        // Those of one second are in no order.
        let late = found.branches.first().filter(|b| b.at_ms.is_none());
        if ask && found.unreachable.is_empty() {
            assert_eq!(late.unwrap().name, "origin/late");
        } else {
            assert_eq!(late, None);
        }
        names.sort();
        (names, found.unreachable)
    };
    let as_fetched = ["main", "origin/gone", "origin/topic"].map(str::to_owned);
    assert_eq!(names(false), (as_fetched.to_vec(), vec![]));
    let now = ["main", "origin/late", "origin/topic"].map(str::to_owned);
    assert_eq!(names(true), (now.to_vec(), vec![]));

    let gone = sb.base().join("gone.git");
    let gone = gone.to_str().unwrap();
    sb.git(&sb.root, &["remote", "set-url", "origin", gone]);
    assert_eq!(
        names(true),
        (as_fetched.to_vec(), vec!["origin".to_owned()])
    );

    // A local branch stands for the remotes' of its name.
    sb.git(&sb.root, &["branch", "-q", "topic", "origin/topic"]);
    let local = ["main", "origin/gone", "topic"].map(str::to_owned);
    assert_eq!(names(false), (local.to_vec(), vec![]));
}

/// Commits to the remote's `main` behind the repository's back, which
/// tracks it; the new tip.
fn main_moves_on(sb: &Sandbox) -> String {
    fetched_branch(sb, "origin", "topic");
    sb.git(&sb.root, &["branch", "-q", "-u", "origin/main", "main"]);
    push_elsewhere(sb, "origin", "main")
}

fn warnings(lines: &[String]) -> Vec<&str> {
    (lines.iter())
        .filter_map(|l| l.strip_prefix("chasm warns: "))
        .collect()
}

fn commit_file(sb: &Sandbox, dir: &Path, file: &str) -> String {
    fs::write(dir.join(file), file).unwrap();
    sb.git(dir, &["add", "-A"]);
    sb.git(dir, &["commit", "-q", "-m", file]);
    sb.git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_new_branch_starts_from_the_remotes_newer_base() {
    let sb = Sandbox::new("");
    let tip = main_moves_on(&sb);
    let was = sb.git(&sb.root, &["rev-parse", "main"]);
    for (branch, base) in [("a", None), ("b", Some("origin/main"))] {
        let plan = plan_named(&sb, branch, base).unwrap();
        assert_eq!(
            plan.steps[0],
            create::Step::FetchBranch {
                name: "origin/main".into()
            }
        );
        let (lines, result) = sb.create(&plan, 0);
        result.unwrap();
        assert_eq!(warnings(&lines), [""; 0]);
        assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), tip);
        // It tracks nothing, so that a push makes its own branch.
        let config = sb.git(&sb.root, &["config", "--list", "--local"]);
        assert!(!config.contains(&format!("branch.{branch}.merge")));
        assert_eq!(sb.branch_base(&plan.path).as_deref(), Some("main"));
        // A retry of the steps finds it as it is.
        sb.create(&plan, 0).1.unwrap();
    }
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), was);
}

#[test]
fn a_new_branch_from_a_diverged_base_says_so() {
    let sb = Sandbox::new("");
    main_moves_on(&sb);
    let mine = commit_file(&sb, &sb.root, "mine");
    let plan = plan_named(&sb, "a", None).unwrap();
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert_eq!(
        warnings(&lines),
        ["started from main, which lacks 1 commit of origin/main"]
    );
    assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), mine);

    // With the remote's commit merged in, the base only has commits of its own.
    sb.git(&sb.root, &["merge", "-q", "--no-edit", "origin/main"]);
    let mine = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    let plan = plan_named(&sb, "b", None).unwrap();
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert_eq!(warnings(&lines), [""; 0]);
    assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), mine);
    assert_eq!(sb.branch_base(&plan.path).as_deref(), Some("main"));
}

#[test]
fn a_new_branch_with_its_remote_out_of_reach_starts_from_the_newest_copy() {
    let sb = Sandbox::new("");
    let tip = main_moves_on(&sb);
    sb.git(&sb.root, &["fetch", "-q", "origin"]);
    let gone = sb.base().join("gone.git");
    let set = ["remote", "set-url", "origin", gone.to_str().unwrap()];
    sb.git(&sb.root, &set);
    let plan = plan_named(&sb, "a", None).unwrap();
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert_eq!(
        warnings(&lines),
        ["may be out of date: couldn't fetch origin/main"]
    );
    assert_eq!(sb.git(&plan.path, &["rev-parse", "HEAD"]), tip);
}

#[test]
fn a_base_that_tracks_nothing_isnt_fetched() {
    let sb = Sandbox::new("");
    let plan = plan_named(&sb, "a", None).unwrap();
    assert!(!(plan.steps.iter()).any(|s| matches!(s, create::Step::FetchBranch { .. })));
    // As one that tracks a local branch.
    sb.git(&sb.root, &["branch", "-q", "--track", "b", "main"]);
    let plan = plan_named(&sb, "c", Some("b")).unwrap();
    assert!(!(plan.steps.iter()).any(|s| matches!(s, create::Step::FetchBranch { .. })));
    // One whose remote branch is gone starts from the local one, silently.
    main_moves_on(&sb);
    let origin = sb.base().join("origin.git");
    sb.git(&origin, &["branch", "-m", "main", "trunk"]);
    let plan = plan_named(&sb, "d", None).unwrap();
    let (lines, result) = sb.create(&plan, 0);
    result.unwrap();
    assert_eq!(warnings(&lines), [""; 0]);
}

/// Has another process hold the config's lock, for `long` if given.
fn config_locked<T>(sb: &Sandbox, long: Option<Duration>, meanwhile: impl FnOnce() -> T) -> T {
    let lock = sb.root.join(".git/config.lock");
    fs::write(&lock, "").unwrap();
    std::thread::scope(|s| {
        if let Some(long) = long {
            let lock = &lock;
            s.spawn(move || {
                std::thread::sleep(long);
                fs::remove_file(lock).unwrap();
            });
        }
        meanwhile()
    })
}

#[test]
fn a_branch_renamed_while_the_config_is_locked_keeps_its_base() {
    let sb = Sandbox::new("");
    let mut plan = plan_named(&sb, "wt-temp", None).unwrap();
    sb.create(&plan, 0).1.unwrap();
    let state = || {
        (
            sb.git(&plan.path, &["symbolic-ref", "--short", "HEAD"]),
            sb.git(
                &sb.root,
                &["config", "--get-regexp", r"^branch\..*\.chasm-base$"],
            ),
        )
    };
    let named = |name: &str| (name.to_owned(), format!("branch.{name}.chasm-base main"));

    // Never let go of, it leaves the branch as it was.
    let kept = config_locked(&sb, None, || plan.rename_branch(&sb.tools, "login"));
    let why = kept.unwrap().unwrap_err();
    assert!(why.contains("could not lock config file"), "{why}");
    assert!(sb.root.join(".git/config.lock").exists());
    assert_eq!(state(), named("wt-temp"));

    let short = Some(Duration::from_millis(200));
    let renamed = config_locked(&sb, short, || plan.rename_branch(&sb.tools, "login"));
    assert_eq!(renamed.unwrap().as_deref(), Ok("login"));
    assert_eq!(state(), named("login"));

    // Undone, a branch leaves no base for the next of its name.
    plan.branch = "login".into();
    config_locked(&sb, short, || plan.unplace(&sb.tools)).unwrap();
    let config = fs::read_to_string(sb.root.join(".git/config")).unwrap();
    assert!(!config.contains("chasm-base"), "{config}");
}

#[test]
fn pull_requests_of_one_fork_checked_out_at_once_share_its_whole_remote() {
    let sb = Sandbox::new("");
    fetched_branch(&sb, "origin", "topic");
    fetched_branch(&sb, "ada", "patch");
    let url = sb.git(&sb.root, &["remote", "get-url", "ada"]);
    sb.git(&sb.root, &["remote", "remove", "ada"]);
    let plans = [1, 2, 3, 4].map(|number| {
        let mut plan = plan_named(&sb, &format!("pr-{number}"), Some("main")).unwrap();
        plan.source = Source::PullRequest {
            number,
            remote: "ada".into(),
            url: Some(url.clone()),
            push_remote: Some("ada".into()),
            head_ref: "patch".into(),
            base_remote: "origin".into(),
            base_ref: "main".into(),
            existing: false,
        };
        plan.steps = vec![Step::Fetch { number }, Step::Worktree];
        plan
    });
    config_locked(&sb, Some(Duration::from_millis(200)), || {
        std::thread::scope(|s| {
            for plan in &plans {
                s.spawn(|| sb.create(plan, 0).1.unwrap());
            }
        });
    });
    for plan in &plans {
        let key = |name: &str| format!("branch.{}.{name}", plan.branch);
        assert_eq!(
            sb.git(&sb.root, &["config", &key("chasm-base")]),
            "origin/main"
        );
        // Told only where the remote has what it fetches.
        assert_eq!(
            sb.git(&plan.path, &["rev-parse", "--abbrev-ref", "@{u}"]),
            "ada/patch"
        );
    }
    assert_eq!(
        sb.git(&sb.root, &["config", "--get-all", "remote.ada.fetch"]),
        "+refs/heads/*:refs/remotes/ada/*"
    );
    let local_config = || sb.git(&sb.root, &["config", "--local", "--list"]);
    let included = |branch: &str| format!("includeif.onbranch:{branch}.path=");
    for plan in &plans {
        let key = format!("branch.{}.pushRemote", plan.branch);
        assert_eq!(sb.git(&sb.root, &["config", &key]), "ada");
        let config = local_config();
        assert!(config.contains(&included(&plan.branch)), "{config}");
    }
    plain_pushes(&sb, &plans[0].path, &sb.base().join("ada.git"), "patch");

    // A removed checkout's config goes with its branch, or stays with it.
    for (plan, delete_branch) in [(&plans[0], true), (&plans[1], false)] {
        let found = inspect::inspect(&sb.tools, &sb.project(), &plan.path).unwrap();
        sb.remove(&plan.path, found.token.as_ref().unwrap(), delete_branch)
            .unwrap();
        let config = local_config();
        let branch = format!("branch.{}.", plan.branch);
        assert_eq!(config.contains(&branch), !delete_branch, "{config}");
        assert_eq!(
            config.contains(&included(&plan.branch)),
            !delete_branch,
            "{config}"
        );
    }
}

/// Plain pushes and a plain pull in a checkout of a fork's `head_ref` reach
/// it whatever `push.default` the user has, and add no branch to the fork.
fn plain_pushes(sb: &Sandbox, path: &Path, fork: &Path, head_ref: &str) {
    let global = sb.base().join("home/push.gitconfig");
    let git = |cwd: &Path, args: &[&str]| {
        Command::new("git")
            .env_clear()
            .envs(sb.tools.env.iter().cloned())
            .env("GIT_CONFIG_GLOBAL", &global)
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap()
    };
    let branches = || {
        sb.git(
            fork,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
    };
    let before = branches();
    for user in [None, Some("simple"), Some("current"), Some("matching")] {
        let text = user.map(|mode| format!("[push]\n\tdefault = {mode}\n"));
        fs::write(&global, text.unwrap_or_default()).unwrap();
        sb.git(path, &["commit", "-q", "--allow-empty", "-m", "review fix"]);
        let pushed = git(path, &["push", "-q"]);
        assert!(
            pushed.status.success(),
            "{user:?}: {}",
            String::from_utf8_lossy(&pushed.stderr)
        );
        assert_eq!(
            sb.git(fork, &["rev-parse", head_ref]),
            sb.git(path, &["rev-parse", "HEAD"]),
            "{user:?}"
        );
        assert_eq!(branches(), before, "{user:?}");
        // The main worktree's pushes are as the user has them.
        let main = git(&sb.root, &["config", "--get", "push.default"]);
        assert_eq!(
            String::from_utf8_lossy(&main.stdout).trim(),
            user.unwrap_or_default()
        );
    }
    let head = sb.git(path, &["rev-parse", "HEAD"]);
    sb.git(path, &["reset", "-q", "--hard", "HEAD~1"]);
    let pulled = git(path, &["pull", "-q", "--ff-only"]);
    assert!(
        pulled.status.success(),
        "{}",
        String::from_utf8_lossy(&pulled.stderr)
    );
    assert_eq!(sb.git(path, &["rev-parse", "HEAD"]), head);
}

/// A branch with a commit of its own that started from the remote's `main`,
/// one commit past the local one.
fn started_ahead(sb: &Sandbox) -> PathBuf {
    main_moves_on(sb);
    let path = sb.created("a");
    commit_file(sb, &path, "own");
    path
}

#[test]
fn merging_a_branch_ahead_of_its_base_brings_the_remotes_commits() {
    let sb = Sandbox::new("");
    let path = started_ahead(&sb);
    let log = log_of(&sb, &path, 10);
    assert_eq!((log.ahead, log.behind), (Some(1), Some(0)));
    let own: Vec<_> = log.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(own, ["own"]);
    let tip = sb.git(&path, &["rev-parse", "HEAD"]);
    let (lines, merged) = sb.merge_default(&path);
    let merged = merged.unwrap();
    assert_eq!(merged.commits, Some(1));
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), tip);
    assert!(
        (lines.iter()).any(|l| l.contains("1 commit of its remote branch")),
        "{lines:?}"
    );
    // Up to date with the remote but for the branch's commit.
    let ahead = ["rev-list", "--count", "origin/main..main"];
    assert_eq!(sb.git(&sb.root, &ahead), "1");
    assert_eq!(sb.git(&sb.root, &["status", "--porcelain"]), "");
}

#[test]
fn only_a_branchs_own_commits_move_onto_a_base_that_diverged() {
    for rebase_first in [false, true] {
        let sb = Sandbox::new("");
        let path = started_ahead(&sb);
        let mine = commit_file(&sb, &sb.root, "mine");
        if rebase_first {
            assert_eq!(sb.rebase(&path).unwrap().commits, Some(1));
            let onto = sb.git(&path, &["rev-parse", "HEAD~1"]);
            assert_eq!(onto, mine);
        }
        assert_eq!(sb.merge_into_base(&path).unwrap().commits, Some(1));
        let subjects = sb.git(&sb.root, &["log", "--format=%s", "-3", "main"]);
        assert_eq!(subjects, "own\nmine\ninit");
    }
}

/// A worktree started from the tip of an unfinished feature by its commit.
fn from_a_features_commit(sb: &Sandbox) -> (PathBuf, String) {
    sb.git(&sb.root, &["switch", "-qc", "feature"]);
    sb.git(
        &sb.root,
        &["commit", "-q", "--allow-empty", "-m", "unfinished"],
    );
    let commit = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    sb.git(&sb.root, &["switch", "-q", "main"]);
    let plan = create::plan(
        &sb.tools,
        &sb.project(),
        &CreateRequest {
            branch: Some("worker"),
            generated: None,
            base: Some(&commit[..9]),
            start: None,
        },
    )
    .unwrap();
    sb.create(&plan, 0).1.unwrap();
    (plan.path, commit)
}

/// A merge or rebase without a target would bring the feature into main.
#[test]
fn a_worktree_from_a_features_commit_needs_a_target() {
    let sb = Sandbox::new("");
    let (path, commit) = from_a_features_commit(&sb);
    sb.git(&path, &["commit", "-q", "--allow-empty", "-m", "own"]);
    let main = sb.git(&sb.root, &["rev-parse", "main"]);
    let error = refused(sb.merge_into_base(&path));
    assert!(error.contains(&commit[..7]), "{error}");
    assert!(error.contains("--into"), "{error}");
    let error = sb.rebase(&path).unwrap_err().message;
    assert!(error.contains(&commit[..7]), "{error}");
    assert!(error.contains("--onto"), "{error}");
    assert_eq!(sb.git(&sb.root, &["rev-parse", "main"]), main);

    // Named, a target is taken.
    assert_eq!(sb.merge(&path, Some("feature")).unwrap().commits, Some(1));

    // Once main has the commit, main is the base again.
    sb.git(&sb.root, &["merge", "-q", "--ff-only", "feature"]);
    assert_eq!(sb.branch_base(&path).as_deref(), Some("main"));
    assert_eq!(sb.merge_into_base(&path).unwrap().into, "main");
}

/// A worktree's base, the commits counted as its own in the list and the
/// log, and those of its diff stat.
fn counted(sb: &Sandbox, path: &Path) -> (String, u64, Vec<String>, u64, u64) {
    let catalog = Catalog::load(&sb.tools, &sb.root).unwrap();
    let at = (catalog.worktrees.iter())
        .position(|w| w.path == path)
        .unwrap();
    let worktree = &catalog.worktrees[at];
    let entry = list::list(&sb.tools, &catalog.project, &catalog.worktrees).swap_remove(at);
    let log = chasm_worktree::log::log(&sb.tools, &catalog.project, worktree, 10);
    assert_eq!((&log.base, log.ahead), (&entry.base, entry.ahead));
    let mut targets = vec![None; catalog.worktrees.len()];
    targets[at] = land::base(&sb.tools, &catalog.project, worktree);
    let stat = catalog
        .diff_stats(&sb.tools, Duration::from_secs(30), &targets)
        .swap_remove(at)
        .unwrap();
    (
        entry.base.unwrap(),
        entry.ahead.unwrap(),
        log.commits.into_iter().map(|c| c.subject).collect(),
        stat.commits,
        stat.branch.files,
    )
}

#[test]
fn a_worktree_from_a_features_commit_counts_only_its_own_changes() {
    let sb = Sandbox::new("");
    let add = |dir: &Path, name: &str| {
        fs::write(dir.join(name), name).unwrap();
        sb.git(dir, &["add", name]);
        sb.git(dir, &["commit", "-q", "-m", name]);
    };
    let (path, commit) = from_a_features_commit(&sb);
    let base = commit[..7].to_owned();
    assert_eq!(counted(&sb, &path), (base.clone(), 0, vec![], 0, 0));
    add(&path, "own");
    let own = (base, 1, vec!["own".to_owned()], 1, 1);
    assert_eq!(counted(&sb, &path), own);
    // The feature going on changes nothing.
    sb.git(&sb.root, &["switch", "-q", "feature"]);
    add(&sb.root, "more");
    sb.git(&sb.root, &["switch", "-q", "main"]);
    add(&sb.root, "on-main");
    assert_eq!(counted(&sb, &path), own);

    // Rebased off the commit, what main has isn't its own.
    let onto = ["rebase", "-q", "--onto", "main", &commit];
    sb.git(&path, &onto);
    assert_eq!(counted(&sb, &path), own);
    // Nor is it once git dropped the commit.
    sb.git(&sb.root, &["branch", "-D", "feature"]);
    for expire in [
        &["reflog", "expire", "--expire=now", "--all"][..],
        &["update-ref", "-d", "ORIG_HEAD"],
    ] {
        sb.git(&path, expire);
        sb.git(&sb.root, expire);
    }
    sb.git(&sb.root, &["gc", "-q", "--prune=now"]);
    assert_eq!(counted(&sb, &path), own);
    let error = refused(sb.merge_into_base(&path));
    assert!(error.contains("no longer in the repository"), "{error}");
}

/// Main merged into a branch doesn't make the feature it started from its
/// own.
#[test]
fn merging_main_into_a_worktree_from_a_commit_keeps_the_commit_as_its_start() {
    let sb = Sandbox::new("");
    let (path, commit) = from_a_features_commit(&sb);
    sb.git(
        &sb.root,
        &["commit", "-q", "--allow-empty", "-m", "on main"],
    );
    sb.git(&path, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
    let (base, ahead, subjects, commits, _) = counted(&sb, &path);
    assert_eq!((base.as_str(), ahead, commits), (&commit[..7], 1, 1));
    assert_eq!(subjects, ["merge"]);
}

#[test]
fn bases_that_are_part_of_main_or_name_nothing_mean_main() {
    let sb = Sandbox::new("");
    let first = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    sb.git(&sb.root, &["tag", "-a", "v1", "-m", "v1"]);
    sb.git(&sb.root, &["tag", "release/1"]);
    sb.git(&sb.root, &["commit", "-q", "--allow-empty", "-m", "second"]);
    // The remote's main is ahead of the local one.
    let theirs = sb.git(&sb.root, &["rev-parse", "HEAD"]);
    sb.git(
        &sb.root,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    sb.git(&sb.root, &["reset", "-q", "--hard", &first]);
    for (key, value) in [
        ("remote.origin.url", "nowhere"),
        ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
    ] {
        sb.git(&sb.root, &["config", key, value]);
    }
    // A remote's branch without a local one of its name.
    sb.git(&sb.root, &["switch", "-qc", "elsewhere"]);
    sb.git(&sb.root, &["commit", "-q", "--allow-empty", "-m", "third"]);
    sb.git(&sb.root, &["update-ref", "refs/remotes/origin/x", "HEAD"]);
    sb.git(&sb.root, &["switch", "-q", "main"]);
    sb.git(&sb.root, &["branch", "-qD", "elsewhere"]);
    let path = sb.created("topic");
    let short = &first[..9];
    for base in [
        &first,
        short,
        "v1",
        "release/1",
        &theirs,
        "origin/x",
        "gone",
        "gone/too",
    ] {
        create::set_base(&sb.tools, &sb.root, "topic", base).unwrap();
        assert_eq!(sb.branch_base(&path).as_deref(), Some("main"), "{base}");
    }
}
