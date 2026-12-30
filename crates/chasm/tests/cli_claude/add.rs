//! `chasm add` against a live chasmd whose agents are fake-claude.

use crate::support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use support::{Chasm, text};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Gives the project an `origin` whose `topic` has a commit nothing local
/// has.
fn with_origin(chasm: &Chasm) {
    let origin = chasm.home.path().join("origin.git");
    let origin = origin.to_str().unwrap();
    git(chasm.home.path(), &["init", "-q", "--bare", origin]);
    git(&chasm.repo, &["remote", "add", "origin", origin]);
    git(&chasm.repo, &["checkout", "-q", "-b", "topic"]);
    git(
        &chasm.repo,
        &["commit", "-q", "--allow-empty", "-m", "a colleague's"],
    );
    git(&chasm.repo, &["push", "-q", "origin", "main", "topic"]);
    git(&chasm.repo, &["checkout", "-q", "main"]);
    git(&chasm.repo, &["branch", "-q", "-D", "topic"]);
}

/// The path printed, alone on stdout.
fn path(out: &Output) -> PathBuf {
    assert!(out.status.success(), "{}", text(out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
    PathBuf::from(stdout.trim_end())
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The rows of `ctl layout show` of `kind`.
fn rows(chasm: &Chasm, kind: &str) -> Vec<serde_json::Value> {
    let shown: serde_json::Value =
        serde_json::from_str(&chasm.ok(&["ctl", "layout", "show"])).unwrap();
    let rows = shown["rows"].as_array().unwrap();
    rows.iter().filter_map(|r| r.get(kind).cloned()).collect()
}

/// Whether the app is on the worktree at `path`.
fn shows(chasm: &Chasm, path: &Path) -> bool {
    let path = serde_json::to_string(path.to_str().unwrap()).unwrap();
    rows(chasm, "WorkspaceSelection")
        .iter()
        .any(|r| r.to_string().contains(&path))
}

#[test]
fn a_remotes_branch_opens_with_an_agent_waiting() {
    let chasm = Chasm::start("add-remote", 1);
    with_origin(&chasm);
    let out = chasm.run(&["add", "origin/topic"]);
    let path = path(&out);
    assert_eq!(path.file_name().unwrap(), "topic");
    assert_eq!(
        git(&path, &["rev-parse", "--abbrev-ref", "HEAD", "@{u}"]),
        "topic\norigin/topic"
    );
    assert_eq!(git(&path, &["log", "-1", "--format=%s"]), "a colleague's");
    assert!(stderr(&out).contains("agent: claude"), "{}", text(&out));
    assert!(shows(&chasm, &path));
    let agents = chasm.ok(&["agent", "list"]);
    assert!(agents.contains("topic"), "{agents}");
    // Nothing was sent to it.
    let read = chasm.ok(&["agent", "read", "topic"]);
    assert!(!read.contains("prompt:"), "{read}");

    let out = chasm.run(&["worktree", "add", "origin/topic"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("already checked out"),
        "{}",
        text(&out)
    );
}

#[test]
fn a_new_branch_takes_a_prompt_and_can_stay_in_the_background() {
    let chasm = Chasm::start("add-new", 2);
    with_origin(&chasm);
    let out = chasm.run(&["add", "fix-x", "--background", "-p", "done fix it"]);
    let made = path(&out);
    assert!(!stderr(&out).contains("note:"), "{}", text(&out));
    assert!(!shows(&chasm, &made));
    let out = chasm.run(&["agent", "wait", "fix-x", "--timeout", "60s"]);
    assert!(text(&out).contains("done fix it"), "{}", text(&out));

    // A name only a remote has is a new branch, and says so.
    let out = chasm.run(&["add", "topic", "--background"]);
    let made = path(&out);
    assert!(stderr(&out).contains("use origin/topic"), "{}", text(&out));
    assert_eq!(git(&made, &["log", "-1", "--format=%s"]), "init");
}

#[test]
fn without_an_agent_it_opens_a_shell() {
    let chasm = Chasm::start("add-shell", 0);
    let out = chasm.run(&["add", "look", "--no-agent"]);
    let made = path(&out);
    assert!(shows(&chasm, &made));
    let layouts = rows(&chasm, "WorktreeLayout");
    let layout = layouts
        .iter()
        .find(|l| l.to_string().contains("look"))
        .unwrap_or_else(|| panic!("no tab: {layouts:?}"));
    assert_eq!(layout["windows"].as_array().unwrap().len(), 1, "{layout}");
    let agents = chasm.ok(&["agent", "list"]);
    assert!(!agents.contains("look"), "{agents}");

    // In the background, it only makes the worktree.
    let made = path(&chasm.run(&["add", "quiet", "--no-agent", "--background"]));
    assert!(made.is_dir() && !shows(&chasm, &made));
}

#[test]
fn an_agent_running_it_never_moves_the_app() {
    let chasm = Chasm::start("add-agent", 2);
    chasm.ok(&["agent", "new", "done first"]);
    let sessions = chasm.sessions();
    let me = sessions.lines().next().unwrap();
    let out = chasm
        .command(&["add", "side", "-p", "done aside"])
        .env("CHASM_SESSION", me)
        .output()
        .unwrap();
    assert!(!shows(&chasm, &path(&out)));
    // It is nobody's worker.
    let children = chasm
        .command(&["agent", "list", "--children"])
        .env("CHASM_SESSION", me)
        .output()
        .unwrap();
    assert!(!text(&children).contains("side"), "{}", text(&children));
}

#[test]
fn a_failed_hook_says_how_to_go_on() {
    let chasm = Chasm::start("add-hook", 1);
    std::fs::write(
        chasm.repo.join(".chasm.yaml"),
        "worktree:\n  hooks:\n    post_create:\n      - echo no network; exit 3\n",
    )
    .unwrap();
    let out = chasm.run(&["add", "broken"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(out.stdout.is_empty(), "{}", text(&out));
    assert!(err.contains("Check out files\n"), "{err}");
    assert!(err.contains("no network"), "{err}");
    assert!(err.contains("retry-worktree-op"), "{err}");
    // Its chat, which offers the retry, shows already.
    let home = std::fs::canonicalize(chasm.home.path()).unwrap();
    assert!(shows(&chasm, &home.join("proj__worktrees/broken")));
}

#[test]
fn a_remote_out_of_reach_warns_and_uses_the_copy_fetched_before() {
    let chasm = Chasm::start("add-offline", 2);
    with_origin(&chasm);
    let tip = git(&chasm.repo, &["rev-parse", "origin/topic"]);
    git(
        &chasm.repo,
        &["update-ref", "refs/remotes/origin/second", &tip],
    );
    git(
        &chasm.repo,
        &["remote", "set-url", "origin", "/nowhere.git"],
    );
    let out = chasm.run(&["add", "origin/topic"]);
    assert_eq!(git(&path(&out), &["rev-parse", "HEAD"]), tip);
    let err = stderr(&out);
    assert!(err.contains("Fetch origin/topic\n"), "{err}");
    assert_eq!(
        err.matches("warning: may be out of date: couldn't fetch origin/topic\n")
            .count(),
        1,
        "{err}"
    );

    let out = chasm.run(&["agent", "new", "--branch", "origin/second", "done it"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        stderr(&out).contains("may be out of date"),
        "{}",
        text(&out)
    );
}
