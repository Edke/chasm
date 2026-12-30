//! What Tab offers. The scripts the shells source are driven by hand in
//! real shells; here their side of the conversation is spoken.

use crate::support;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use support::{Chasm, chasm_bin};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A `chasm` with nothing of the user's in reach and no chasmd.
fn alone(home: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(chasm_bin());
    cmd.current_dir(dir)
        .env("HOME", home)
        .env("CHASM_CHANNEL", format!("test-tab-{}", std::process::id()))
        .env("CHASM_CONFIG", home.join("config.yaml"))
        .env_remove("CHASM_SESSION")
        .env_remove("CHASM_WORKTREE");
    cmd
}

/// Gives `cmd` as long to look values up as a busy machine may need, rather
/// than the moment a prompt can spare.
fn patient(mut cmd: Command) -> Command {
    cmd.env("CHASM_COMPLETE_WAIT_MS", "60000");
    cmd
}

/// The values `cmd` offers for the last of `words`, each with its
/// description, as fish reads them.
fn described(cmd: Command, words: &[&str]) -> Vec<(String, String)> {
    in_time(patient(cmd), words)
}

/// [`described`], in the time `cmd` allows.
fn in_time(mut cmd: Command, words: &[&str]) -> Vec<(String, String)> {
    let out = cmd
        .env("COMPLETE", "fish")
        .args(["--", "chasm"])
        .args(words)
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    (String::from_utf8(out.stdout).unwrap().lines())
        .map(|line| {
            let (value, help) = line.split_once('\t').unwrap_or((line, ""));
            (value.to_owned(), help.to_owned())
        })
        .collect()
}

fn offered(cmd: Command, words: &[&str]) -> Vec<String> {
    let found = described(cmd, words).into_iter();
    found.map(|(value, _)| value).collect()
}

/// A home and a directory in no repository.
fn empty() -> (tempfile::TempDir, tempfile::TempDir) {
    (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap())
}

#[test]
fn branches_complete_from_what_was_fetched() {
    let home = tempfile::tempdir().unwrap();
    let (repo, origin) = (home.path().join("repo"), home.path().join("origin.git"));
    let at = origin.to_str().unwrap();
    git(home.path(), &["init", "-q", "--bare", at]);
    git(home.path(), &["init", "-q", "-b", "main", "repo"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    git(&repo, &["branch", "fix-login"]);
    git(&repo, &["branch", "topic"]);
    git(&repo, &["tag", "v1"]);
    git(&repo, &["remote", "add", "origin", at]);
    git(&repo, &["push", "-q", "origin", "main", "topic"]);
    git(&repo, &["branch", "-q", "-D", "topic"]);
    // Completing asks no remote.
    std::fs::remove_dir_all(&origin).unwrap();

    let named = |words: &[&str]| {
        let mut found = offered(alone(home.path(), &repo), words);
        found.sort();
        found
    };
    let all = ["fix-login", "main", "origin/topic"];
    assert_eq!(named(&["add", ""]), all);
    assert_eq!(named(&["worktree", "add", "fi"]), ["fix-login"]);
    assert_eq!(named(&["add", "origin/"]), ["origin/topic"]);
    let new = ["agent", "new", "--branch", "ori"];
    assert_eq!(named(&new), ["origin/topic"]);
    assert_eq!(named(&["add", "--base=fi"]), ["--base=fix-login"]);
    // A base may be any revision, one a local branch tracks too.
    let revisions = ["fix-login", "main", "origin/main", "origin/topic", "v1"];
    assert_eq!(named(&["add", "x", "--base", ""]), revisions);
    assert_eq!(named(&["worktree", "merge", "--into", ""]), all[..2]);
    assert_eq!(named(&["agent", "ci", "watch", "--tag", ""]), ["v1"]);
    assert_eq!(named(&["agent", "ci", "watch", "--branch", ""]), all[..2]);
    // `--project` names another repository than the one here.
    let (_, outside) = empty();
    let from = ["add", "--project", repo.to_str().unwrap(), "fi"];
    let found = offered(alone(home.path(), outside.path()), &from);
    assert_eq!(found, ["fix-login"]);
    // Outside a repository there is nothing to offer, and no error.
    let found = offered(alone(home.path(), outside.path()), &["add", ""]);
    assert_eq!(found, Vec::<String>::new());
}

#[test]
fn what_needs_no_chasmd_completes_without_one() {
    let (home, dir) = empty();
    let tab = |words: &[&str]| offered(alone(home.path(), dir.path()), words);
    let none = Vec::<String>::new();

    let commands = tab(&[""]);
    assert!(commands.contains(&"worktree".into()) && !commands.iter().any(|c| c.starts_with('-')));
    assert_eq!(tab(&["workt"]), ["worktree"]);
    assert_eq!(tab(&["agent", "new", "--harn"]), ["--harness"]);
    assert_eq!(tab(&["agent", "new", "--harness", "cl"]), ["claude"]);
    assert_eq!(tab(&["agent", "new", "--harness=cl"]), ["--harness=claude"]);
    assert_eq!(tab(&["pane", "split", "ri"]), ["right"]);
    assert_eq!(
        tab(&["agent", "new", "--harness", "pi", "--effort", "mi"]),
        ["minimal"]
    );
    assert_eq!(
        tab(&["worktree", "clean", "--include", "merged,g"]),
        ["merged,gone"]
    );
    assert_eq!(tab(&["docs", "worktr"]), ["worktrees"]);
    assert_eq!(
        tab(&["docs", "worktrees#30"]),
        ["worktrees#30-day-snapshots"]
    );
    assert_eq!(tab(&["changelog", "--since", "0.1.6"]), ["0.1.6"]);
    assert_eq!(tab(&["ctl", "watch", "w"]), ["workspace"]);
    // Flags where no value is due, else once a `-` is typed.
    assert_eq!(tab(&["doctor", ""]), ["--plain", "--json", "--help"]);
    assert!(tab(&["add", "x", "-"]).contains(&"--no-agent".into()));
    // Text of the user's own.
    assert_eq!(tab(&["agent", "new", ""]), none);
    assert_eq!(tab(&["add", "x", "--prompt", ""]), none);
    // A hidden command stays hidden, even alone.
    assert_eq!(tab(&["ctl", "stop-r"]), none);
}

#[test]
fn bash_gets_what_it_replaces_quoted() {
    let (home, dir) = empty();
    std::fs::create_dir(dir.path().join("my app")).unwrap();
    let tab = |line: &str, words: &[&str], word: &str, kind: &str| {
        let out = patient(alone(home.path(), dir.path()))
            .env("COMPLETE", "bash")
            .env("_CHASM_LINE", line)
            .env("_CHASM_POINT", line.len().to_string())
            .env("_CHASM_WORD", word)
            .env("_CHASM_TYPE", kind)
            .env("_CHASM_COLUMNS", "80")
            .arg("--")
            .args(words)
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let split = ["chasm", "agent", "new", "--harness", "=", "cl"];
    assert_eq!(
        tab("chasm agent new --harness=cl", &split, "cl", "9"),
        "claude \n"
    );
    assert_eq!(
        tab("chasm open my", &["chasm", "open", "my"], "my", "9"),
        "my\\ app/\n"
    );
    assert_eq!(
        tab("chasm open \"my", &["chasm", "open", "\"my"], "my", "9"),
        "my app/\n"
    );
    // Descriptions only where bash lists.
    let start = ["chasm", "ctl", "sta"];
    assert_eq!(tab("chasm ctl sta", &start, "sta", "9"), "start\nstatus\n");
    let listed = tab("chasm ctl sta", &start, "sta", "63");
    assert!(
        listed.starts_with("start   (Start the channel's chasmd"),
        "{listed}"
    );
}

/// A chasmd that accepts a connection and says nothing costs a moment, not
/// the prompt.
#[test]
fn a_chasmd_that_does_not_answer_is_given_up_on() {
    let chasm = Chasm::prepare("tab-mute", 0);
    let _mute = std::os::unix::net::UnixListener::bind(&chasm.socket).unwrap();
    let began = Instant::now();
    let found = in_time(chasm.command(&[]), &["agent", "read", ""]);
    assert_eq!(found, Vec::new());
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
}

#[test]
fn no_chasmd_is_started() {
    let chasm = Chasm::prepare("tab-none", 0);
    let agents = offered(chasm.command(&[]), &["agent", "read", ""]);
    assert_eq!(agents, Vec::<String>::new());
    assert!(!chasm.socket.exists());
}

#[test]
fn what_chasmd_knows_completes() {
    let chasm = Chasm::start("tab", 2);
    let tab = |words: &[&str]| described(chasm.command(&[]), words);
    let values = |words: &[&str]| offered(chasm.command(&[]), words);
    let none = Vec::<String>::new();

    // Agents: one idle after two turns, one asking a question.
    chasm.ok(&["agent", "new", "--wait", "done first"]);
    chasm.ok(&["agent", "send", "proj", "--wait", "done second"]);
    assert_eq!(values(&["agent", "read", ""]), ["proj"]);
    assert_eq!(values(&["agent", "read", "proj#"]), ["proj#2", "proj#1"]);
    let asked = chasm.run(&["agent", "new", "--wait", "question"]);
    assert_eq!(asked.status.code(), Some(3), "{}", support::text(&asked));
    let agents = tab(&["agent", "send", ""]);
    // The one that needs an answer first.
    assert_eq!(agents[0].0, "proj/2");
    assert!(agents[0].1.ends_with("(needs-you)"), "{agents:?}");
    assert_eq!(agents[1].0, "proj/1");
    assert_eq!(values(&["agent", "send", "proj/1", ""]), none);
    assert_eq!(values(&["agent", "wait", "proj/2", ""]), ["proj/1"]);
    assert_eq!(values(&["agent", "answer", ""]), ["proj/2"]);
    let options = tab(&["agent", "answer", "proj/2", ""]);
    let options: Vec<_> = options
        .iter()
        .map(|(v, h)| (v.as_str(), h.as_str()))
        .collect();
    let described = [
        ("SQLite", "A file next to the app"),
        ("Postgres", "The shared server"),
    ];
    assert_eq!(options, described);
    let requests = tab(&["agent", "deny", "proj/2", "--request", ""]);
    let question = "Which database should the cache use?";
    assert_eq!(requests, [("1".to_owned(), question.to_owned())]);

    // Whole IDs where a command takes only those.
    let list = chasm.ok(&["agent", "list", "--json"]);
    let ids: Vec<String> = (list.lines())
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .map(|v| v["session"].as_str().unwrap().to_owned())
        .collect();
    let mut sessions = values(&["ctl", "session", "info", ""]);
    assert_eq!(sessions.remove(0), "current");
    sessions.sort();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(sessions, sorted);

    // An archived agent is offered to `restore` alone.
    chasm.ok(&["agent", "archive", "proj/1"]);
    assert_eq!(values(&["agent", "send", ""]), ["proj"]);
    assert_eq!(values(&["agent", "restore", ""]).len(), 1);
    chasm.ok(&["agent", "restore", &values(&["agent", "restore", ""])[0]]);

    // Worktrees, by the names each command takes, and what removing kept.
    chasm.ok(&["add", "topic/one", "--no-agent"]);
    let linked = tab(&["worktree", "remove", ""]);
    assert_eq!(linked, [("topic-one".to_owned(), "topic/one".to_owned())]);
    assert_eq!(values(&["worktree", "remove", "topic/"]), ["topic/one"]);
    assert_eq!(values(&["worktree", "path", ""]), ["topic-one", "main"]);
    assert_eq!(
        values(&["agent", "new", "--worktree", "topic"]),
        ["topic-one"]
    );
    assert_eq!(values(&["agent", "remove", "topic"]), ["topic-one"]);
    let at = &values(&["terminal", "list", "--worktree", ""])[..];
    assert!(at.iter().any(|p| p.ends_with("/topic-one")), "{at:?}");
    chasm.ok(&["worktree", "remove", "topic-one", "-f"]);
    let kept = tab(&["worktree", "restore", ""]);
    assert_eq!(kept.len(), 1);
    assert!(kept[0].1.starts_with("topic/one, removed "), "{kept:?}");
    chasm.ok(&["worktree", "restore", &kept[0].0]);
}
