#![cfg(unix)]
//! `chasm agent` against a live chasmd whose agents are fake-claude.

#[path = "agent/automation.rs"]
mod automation;
#[path = "agent/machines.rs"]
mod machines;
#[path = "agent/secret.rs"]
mod secret;
mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use chasm_protocol::{ClientMsg, ServerMsg, Topic};
use support::{Chasm, text};

/// The address `new` printed.
fn started(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("started "))
        .unwrap_or_else(|| panic!("no address in {stdout:?}"))
        .to_owned()
}

#[test]
fn new_then_send_wait_prints_the_reply_and_exits_done() {
    let chasm = Chasm::start("new", 1);
    let out = chasm.ok(&["agent", "new", "done first"]);
    let agent = started(&out);
    assert_eq!(agent, "proj");
    assert!(
        out.contains("\nsent: proj started a turn for it\n"),
        "{out}"
    );

    let out = chasm.run(&[
        "agent",
        "send",
        &agent,
        "--wait",
        "--timeout",
        "60s",
        "done again",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("done again"), "{stdout}");
    assert!(stdout.contains("reply:"), "{stdout}");

    let list = chasm.ok(&["agent", "list"]);
    assert!(list.contains("proj"), "{list}");
    assert!(list.contains("idle"), "{list}");

    // A prompt the agent stops on for the user.
    let out = chasm.run(&[
        "agent",
        "send",
        &agent,
        "--wait",
        "--timeout",
        "60s",
        "approval please",
    ]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("[1] approval: Bash"),
        "{}",
        text(&out)
    );
    chasm.ok(&["agent", "approve", &agent]);
    let out = chasm.run(&["agent", "wait", &agent, "--timeout", "60s"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    // A question, which waits for the user's answer.
    let out = chasm.run(&[
        "agent",
        "send",
        &agent,
        "--wait",
        "--timeout",
        "60s",
        "question",
    ]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Which database should the cache use?"),
        "{}",
        text(&out)
    );
    let read = read_agent(&chasm, &agent);
    assert_eq!(read["requests"].as_array().map(Vec::len), Some(1), "{read}");
    chasm.ok(&["agent", "answer", &agent, "SQLite"]);
    wait_agent(&chasm, &agent, 0);
    let read = read_agent(&chasm, &agent);
    assert_eq!(read["requests"].as_array().map(Vec::len), Some(0), "{read}");
    let timeline = chasm.ok(&["ctl", "timeline", &ids(&chasm)[0]]);
    assert!(
        timeline.contains("The user answered:") && timeline.contains("SQLite"),
        "{timeline}"
    );
}

/// `read <agent>#<n>`, or a prompt's mention `@session:<id>#<n>`, prints
/// turn n alone, counting from 1; a turn the agent hasn't had fails.
#[test]
fn read_with_a_turn_prints_that_turn_alone() {
    let chasm = Chasm::start("read-turn", 1);
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done first"]);
    for prompt in ["done second", "done third"] {
        let args = [
            "agent",
            "send",
            "proj",
            "--wait",
            "--timeout",
            "60s",
            prompt,
        ];
        chasm.ok(&args);
    }
    let second = chasm.ok(&["agent", "read", "proj#2"]);
    assert!(second.starts_with("proj: turn 2 of 3, "), "{second}");
    assert!(second.contains("prompt:\n  done second\n"), "{second}");
    assert!(second.contains("reply:"), "{second}");
    assert_eq!(second.matches("prompt:").count(), 1, "{second}");
    assert!(!second.contains("done third"), "{second}");

    let id = &ids(&chasm)[0];
    let first = chasm.ok(&["agent", "read", &format!("@session:{id}#1")]);
    assert!(first.contains("prompt:\n  done first\n"), "{first}");
    assert_eq!(first.matches("prompt:").count(), 1, "{first}");
    let json = chasm.ok(&["agent", "read", &format!("{id}#3"), "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["total_turns"], 3);
    assert_eq!(json["turn"]["n"], 3);
    assert_eq!(json["turn"]["prompt"]["text"], "done third");

    let out = chasm.run(&["agent", "read", "proj#4"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("proj has no turn 4: it has 3"),
        "{}",
        text(&out)
    );
}

#[test]
fn new_reads_the_prompt_from_stdin() {
    use std::io::Write as _;
    use std::process::Stdio;

    let chasm = Chasm::start("new-stdin", 1);
    let run = |input: &str| {
        let mut child = chasm
            .command(&["agent", "new", "--wait", "--timeout", "60s"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let out = run("");
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("the prompt is empty"), "{}", text(&out));

    let out = run("done `from` $stdin\n");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(started(&stdout), "proj");
    assert!(stdout.contains("done `from` $stdin"), "{stdout}");
}

/// The session IDs of the agents started so far, in order.
fn ids(chasm: &Chasm) -> Vec<String> {
    chasm.sessions().lines().map(str::to_owned).collect()
}

/// `send` says whether the prompt started a turn, was steered into the
/// running one, or waits behind it: an agent's message steers, the user's
/// queues. An agent's prompt names its sender, which can't be itself.
#[test]
fn send_says_how_the_prompt_was_delivered() {
    let chasm = Chasm::start("delivery", 2);
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done first"]);
    let out = chasm.ok(&["agent", "new", "work"]);
    assert_eq!(started(&out), "proj/2");
    assert!(
        out.contains("\nsent: proj/2 started a turn for it\n"),
        "{out}"
    );
    let me = ids(&chasm)[0].clone();

    let out = chasm.ok(&["agent", "send", "proj/2", "done later"]);
    assert_eq!(
        out.trim(),
        "queued until proj/2's turn ends (0 ahead): it hasn't seen it yet"
    );
    let out = chasm
        .command(&["agent", "send", "proj/2", "done now"])
        .env("CHASM_SESSION", &me)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "steered into proj/2's running turn: it sees it once its current step ends"
    );
    let out = chasm
        .command(&["agent", "send", "proj/2", "--queue", "--json", "done after"])
        .env("CHASM_SESSION", &me)
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["result"], "queued", "{}", text(&out));

    let out = chasm
        .command(&["agent", "send", "proj/1", "done again"])
        .env("CHASM_SESSION", ids(&chasm)[1].as_str())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "sent: proj/1 started a turn for it",
        "{}",
        text(&out)
    );

    let ids = ids(&chasm);
    assert_eq!(ids.len(), 2, "each run knows its session: {ids:?}");
    let sender_id = &ids[1];
    assert_eq!(
        chasm
            .ok(&["agent", "list", "--json"])
            .lines()
            .filter(|l| l.contains(sender_id.as_str()))
            .count(),
        1
    );
    let read = read_until(&chasm, "proj/1", "prompt (from agent proj/2):");
    assert!(read.contains("prompt (from agent proj/2):"), "{read}");
    // The header names the sender, and no way to answer it: the turn's
    // end is reported back.
    assert!(
        read.contains("[Message from agent proj/2, sent through chasm.]"),
        "{read}"
    );
    let timeline = chasm.ok(&["ctl", "timeline", &ids[0]]);
    assert!(
        timeline.contains(&format!("from {sender_id}")),
        "{timeline}"
    );

    // Sending to yourself is refused.
    let out = chasm
        .command(&["agent", "send", "proj/1", "done hi"])
        .env("CHASM_SESSION", &ids[0])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{}", text(&out));
}

/// The end of a turn an agent's prompt sent with `--report` started is
/// reported to that agent, and an agent waiting on another stops waiting once the report reaches
/// it, exiting 6.
#[test]
fn a_report_reaches_the_agent_that_prompted_and_ends_its_wait() {
    let chasm = Chasm::start("report", 3);
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done boss"]);
    chasm.ok(&["agent", "new", "work"]);
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done worker"]);
    let boss = ids(&chasm)[0].clone();

    // The boss waits on proj/2, whose turn doesn't end, and proj/3 is
    // prompted once the wait follows the boss.
    let mut sent = false;
    let mut wait = chasm.command(&["agent", "wait", "proj/2", "--timeout", "60s"]);
    let (waiting, _) = trace_command(&chasm, wait.env("CHASM_SESSION", &boss), |msg| {
        if !sent
            && matches!(
                msg,
                ClientMsg::Subscribe {
                    topic: Topic::Timeline { .. },
                    ..
                }
            )
        {
            sent = true;
            let out = chasm
                .command(&["agent", "send", "--report", "proj/3", "done the task"])
                .env("CHASM_SESSION", &boss)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", text(&out));
        }
        false
    });
    assert!(sent);

    let out = waiting.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "stopped waiting: chasm's report on agent proj/3 reached you; it follows this output"
    );
    let read = chasm.ok(&["agent", "read", "proj/1"]);
    assert!(read.contains("prompt (from chasm):"), "{read}");
    assert!(
        read.contains("[Agent proj finished its turn, sent through chasm.]"),
        "{read}"
    );
}

/// A background command that outlasts the wait for it is reported once it
/// does, also by a chasmd that restarted meanwhile, and its outcome once
/// it ends.
#[test]
fn a_background_command_that_outlasts_its_wait_is_reported_across_a_restart() {
    let mut chasm = Chasm::prepare("report-outlasts", 2);
    chasm.vars.push(("CHASM_TEST_WORK_WAIT_MS", "3000".into()));
    chasm.up();
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done boss"]);
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done worker"]);
    let boss = ids(&chasm)[0].clone();
    let over = chasm.fake.path().join("over");
    let task = format!(
        "background while [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.1; done",
        chasm.fake.path().display(),
        over.display()
    );
    let began = std::time::Instant::now();
    let out = chasm
        .command(&["agent", "send", "--report", "proj/2", &task])
        .env("CHASM_SESSION", &boss)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let read = read_until(&chasm, "proj/2", "Started.");
    assert!(read.contains("Started."), "{read}");

    chasm.ok(&["ctl", "restart"]);
    let finished = "[Agent proj finished its turn, sent through chasm.]";
    let read = read_all_until(&chasm, "proj/1", &[finished, "Started."]);
    assert!(began.elapsed().as_secs() >= 3, "{read}");
    std::fs::write(over, "").unwrap();
    let read = read_all_until(&chasm, "proj/1", &["The background command ended."]);
    assert_eq!(read.matches(finished).count(), 2, "{read}");
}

/// Each agent's worktree, by address, from `agent list --json`.
fn worktrees(chasm: &Chasm, args: &[&str]) -> Vec<(String, String)> {
    let mut all = vec!["agent", "list", "--json"];
    all.extend(args);
    chasm
        .ok(&all)
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            (
                v["address"].as_str().unwrap().to_owned(),
                v["worktree"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

#[test]
fn remove_rejects_an_id_that_is_another_worktrees_handle() {
    let chasm = Chasm::start("remove-id-collision", 2);
    chasm.ok(&[
        "agent",
        "new",
        "--branch",
        "owner",
        "--wait",
        "--timeout",
        "60s",
        "done owner",
    ]);
    let sessions = chasm.sessions();
    let id = sessions.lines().next().unwrap().to_ascii_lowercase();
    chasm.ok(&[
        "agent",
        "new",
        "--branch",
        &id,
        "--wait",
        "--timeout",
        "60s",
        "done handle",
    ]);
    let listed = worktrees(&chasm, &[]);
    let (_, owner) = listed
        .iter()
        .find(|(address, _)| address == "owner")
        .unwrap();
    let (_, other) = listed
        .iter()
        .find(|(_, path)| Path::new(path).ends_with(&id))
        .unwrap();
    assert!(chasm.ok(&["agent", "read", &id]).contains("done owner"));

    let out = chasm.run(&["agent", "remove", &id, "-f"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(
            "names both an agent and a different worktree. Use `chasm worktree remove` with the worktree path."
        ),
        "{}",
        text(&out)
    );
    assert!(Path::new(owner).is_dir());
    assert!(Path::new(other).is_dir());
    assert!(chasm.ok(&["agent", "read", &id]).contains("done owner"));

    chasm.ok(&["worktree", "remove", other, "--force"]);
    assert!(Path::new(owner).is_dir());
    assert!(!Path::new(other).exists());
}

#[test]
fn list_here_and_remove_follow_the_worktree() {
    let chasm = Chasm::start("remove", 2);
    let wait = ["--wait", "--timeout", "60s"];
    let main = started(&chasm.ok(&[&["agent", "new"][..], &wait, &["done main"]].concat()));
    let other = started(
        &chasm.ok(&[
            &["agent", "new", "--branch", "other"][..],
            &wait,
            &["done other"],
        ]
        .concat()),
    );
    assert_eq!((main.as_str(), other.as_str()), ("proj", "other"));
    let all = worktrees(&chasm, &[]);
    assert_eq!(all.len(), 2, "{all:?}");
    let other_path = all.iter().find(|(a, _)| *a == "other").unwrap().1.clone();

    // --here is the worktree holding the current directory, or
    // CHASM_WORKTREE's.
    let here: Vec<String> = worktrees(&chasm, &["--here"])
        .into_iter()
        .map(|(a, _)| a)
        .collect();
    assert_eq!(here, ["proj"]);
    let out = chasm
        .command(&["agent", "list", "--here"])
        .env("CHASM_WORKTREE", &other_path)
        .output()
        .unwrap();
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", text(&out));
    let rows: Vec<&str> = listed.lines().filter(|l| l.starts_with("  ")).collect();
    assert!(
        rows.len() == 1 && rows[0].ends_with(" ago  other"),
        "{listed}"
    );

    // The main worktree isn't removed.
    let out = chasm.run(&["agent", "remove", "proj", "-f"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("main worktree"), "{}", text(&out));

    // Work only there stops it until -f.
    std::fs::write(Path::new(&other_path).join("notes.txt"), "only here").unwrap();
    let out = chasm.run(&["agent", "remove", "other"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let shown = text(&out);
    assert!(shown.contains("only here: 1 untracked"), "{shown}");
    assert!(shown.contains("? notes.txt"), "{shown}");
    assert!(shown.contains("branch other is deleted too"), "{shown}");
    assert!(shown.contains("archives: other"), "{shown}");
    assert!(shown.contains("not removed: -f"), "{shown}");
    assert!(Path::new(&other_path).exists());

    let removed = chasm.ok(&["agent", "remove", "other", "-f"]);
    assert!(
        removed.contains("removed other; restore it with: chasm worktree restore "),
        "{removed}"
    );
    assert!(!Path::new(&other_path).exists());
    // The branch is deleted, as `chasm worktree remove` deletes it, and the
    // agent is archived.
    let branches = Command::new("git")
        .current_dir(&chasm.repo)
        .args(["branch", "--list", "other"])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&branches.stdout).contains("other"));
    let live: Vec<String> = worktrees(&chasm, &[]).into_iter().map(|(a, _)| a).collect();
    assert_eq!(live, ["proj"]);
    assert_eq!(worktrees(&chasm, &["--archived"]).len(), 2);
}

#[test]
fn a_claude_session_from_history_resumes_as_an_agent() {
    let chasm = Chasm::prepare("resume", 1);
    let id = "3f2a9c1e-0000-4000-8000-000000000001";
    let cwd = chasm.repo.display().to_string();
    let line = |kind: &str, ts: &str, text: &str| {
        let content = match kind {
            "assistant" => serde_json::json!([{ "type": "text", "text": text }]),
            _ => serde_json::json!(text),
        };
        serde_json::json!({
            "type": kind,
            "sessionId": id,
            "cwd": cwd,
            "timestamp": ts,
            "message": { "id": text, "content": content },
        })
        .to_string()
            + "\n"
    };
    let dir = chasm.home.path().join(".claude/projects/-proj");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.jsonl")),
        line("user", "2026-01-01T00:00:00Z", "refactor the zebra parser")
            + &line(
                "assistant",
                "2026-01-01T00:00:01Z",
                "The zebra parser is tidy now",
            ),
    )
    .unwrap();
    chasm.up();

    let reference = format!("claude:{id}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let found = chasm.ok(&["history", "search", "zebra"]);
        if found.contains(&reference) {
            assert!(found.contains("refactor the zebra parser"), "{found}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never indexed: {found:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let shown = chasm.ok(&["history", "show", &reference]);
    assert!(shown.contains("--- turn 1"), "{shown}");
    assert!(shown.contains("The zebra parser is tidy now"), "{shown}");
    let index = chasm.ok(&["history", "show", &reference, "--index"]);
    assert!(
        index.contains("    1  ")
            && index.contains(
                "\"refactor the zebra parser\" → \"The zebra parser is tidy now\" (28 chars)"
            ),
        "{index}"
    );

    let resumed = chasm.ok(&["agent", "resume", &reference]);
    assert!(resumed.contains("resumed as proj"), "{resumed}");
    let out = chasm.run(&[
        "agent",
        "send",
        "proj",
        "--wait",
        "--timeout",
        "60s",
        "done more",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

/// `chasm worktree clean` lists the included candidates with their size
/// and holds, and with -f removes the ones nothing holds.
#[test]
fn clean_lists_then_removes_what_nothing_holds() {
    let chasm = Chasm::start("clean", 0);
    let old = "2020-01-01T00:00:00Z";
    let git = |dir: &Path, args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env("GIT_COMMITTER_DATE", old)
                .env("GIT_AUTHOR_DATE", old)
                .status()
                .unwrap()
                .success()
        )
    };
    // Everything here was last touched years ago: both are idle. `kept`
    // has a commit only it has.
    git(
        &chasm.repo,
        &["commit", "-q", "--amend", "--allow-empty", "-m", "init"],
    );
    let (spare, kept) = (
        chasm.home.path().join("spare"),
        chasm.home.path().join("kept"),
    );
    for (name, path) in [("spare", &spare), ("kept", &kept)] {
        git(
            &chasm.repo,
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
    }
    git(&kept, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    for name in ["spare", "kept"] {
        let git_dir = chasm.repo.join(".git/worktrees").join(name);
        let aged = [
            git_dir.join("index"),
            git_dir.join("HEAD"),
            git_dir.join("logs/HEAD"),
            chasm.home.path().join(name),
        ];
        assert!(
            Command::new("touch")
                .args(["-t", "202001010000"])
                .args(&aged)
                .status()
                .unwrap()
                .success()
        );
    }
    chasm.ok(&["ctl", "project", "refresh"]);

    // Merged is the default reason: idle isn't included.
    assert_eq!(chasm.ok(&["worktree", "clean"]), "");
    let listed = chasm.ok(&["worktree", "clean", "--include", "idle"]);
    assert!(listed.contains("idle\tspare\t"), "{listed}");
    assert!(
        listed.contains("idle\tkept\t") && listed.contains("  held: 1 unpushed commit"),
        "{listed}"
    );

    // Not the worktree whose terminal it runs in, which would end it.
    let out = chasm
        .command(&["worktree", "clean", "--include", "idle", "-f"])
        .env("CHASM_WORKTREE", std::fs::canonicalize(&spare).unwrap())
        .output()
        .unwrap();
    assert!(
        text(&out).contains("  held: this command runs in it"),
        "{}",
        text(&out)
    );
    assert!(spare.exists());

    let json = chasm.ok(&["worktree", "clean", "--include", "idle", "--json", "-f"]);
    let rows: Vec<serde_json::Value> = json
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let row = |b: &str| rows.iter().find(|r| r["branch"] == b).unwrap();
    assert_eq!(row("spare")["removed"]["Ok"], "removed", "{json}");
    assert!(row("kept")["removed"].is_null(), "{json}");
    assert!(!spare.exists());
    assert!(kept.exists());
    // Not merged, its branch stays.
    git(
        &chasm.repo,
        &["rev-parse", "--verify", "-q", "refs/heads/spare"],
    );
    let removed = chasm.ok(&["worktree", "removed"]);
    assert!(removed.contains("spare"), "{removed}");
}

#[test]
fn new_takes_a_model_and_effort_and_refuses_unknown_ones() {
    let chasm = Chasm::start("choices", 3);
    for (args, wants) in [
        (&["--model", "gpt"][..], "unknown model \"gpt\""),
        (&["--effort", "huge"][..], "unknown effort \"huge\""),
        (
            &["--harness", "pi", "--effort", "ultra"][..],
            "unknown effort \"ultra\" for pi; one of off, minimal",
        ),
        (
            &["--harness", "pi", "--model", "gpt"][..],
            "use <provider>/<model>",
        ),
    ] {
        let out = chasm.run(&[&["agent", "new"][..], args, &["done x"]].concat());
        assert!(!out.status.success(), "{}", text(&out));
        assert!(text(&out).contains(wants), "{}", text(&out));
    }
    // Nothing was created for them.
    assert_eq!(chasm.sessions(), "");

    let info = |nth: usize| -> serde_json::Value {
        let id = chasm.sessions().lines().nth(nth).unwrap().to_owned();
        serde_json::from_str(&chasm.ok(&["ctl", "session", "info", &id, "--json"])).unwrap()
    };
    chasm.ok(&[
        "agent",
        "new",
        "--model",
        "opus",
        "--effort",
        "low",
        "--wait",
        "--timeout",
        "60s",
        "done x",
    ]);
    let first = info(0);
    assert_eq!(first["model"], "claude-opus-5-5", "{first}");
    assert_eq!(first["effort"], "low", "{first}");

    // A new worktree's first turn takes them too, and its branch starts
    // from --base.
    let other = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(&chasm.repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    other(&["branch", "other"]);
    other(&["worktree", "add", "-q", "--detach", "../elsewhere", "other"]);
    std::fs::write(chasm.repo.join("../elsewhere/marker"), "").unwrap();
    other(&["-C", "../elsewhere", "add", "marker"]);
    other(&["-C", "../elsewhere", "commit", "-q", "-m", "marker"]);
    other(&["-C", "../elsewhere", "branch", "-f", "other", "HEAD"]);
    chasm.ok(&[
        "agent",
        "new",
        "--branch",
        "w",
        "--base",
        "other",
        "--model",
        "opus",
        "--effort",
        "low",
        "--wait",
        "--timeout",
        "60s",
        "done y",
    ]);
    let second = info(1);
    assert_eq!(second["model"], "claude-opus-5-5", "{second}");
    assert_eq!(second["effort"], "low", "{second}");
    let branch = second["worktree"].as_str().unwrap();
    assert!(Path::new(branch).join("marker").exists(), "{second}");

    let out = chasm.run(&["agent", "new", "--branch", "v", "--model", "gpt", "done z"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("unknown model"), "{}", text(&out));
    assert!(worktrees(&chasm, &[]).iter().all(|(a, _)| a != "v"));
}

/// A harness whose agent lists its models has a model or effort checked
/// against that list, the composer's picker's, before anything starts.
#[test]
fn new_refuses_a_model_or_effort_the_harness_does_not_list() {
    let mut chasm = Chasm::prepare("listed", 0);
    let dirs = chasm.fake_harnesses();
    chasm.up();
    let config = chasm.home.path().join("config.yaml");
    std::fs::write(
        &config,
        "agents:\n  presets:\n    bad: { harness: codex, model: nope }\n",
    )
    .unwrap();
    let codex_efforts = "for codex on gpt-6.2-sol; one of low, medium, high";
    for (args, wants) in [
        (
            &["--harness", "codex", "--model", "nope"][..],
            "unknown model \"nope\" for codex; one of gpt-6.2-sol, gpt-6-astra".to_owned(),
        ),
        // Without a model, the effort is the default model's.
        (
            &["--harness", "codex", "--effort", "xhigh"][..],
            format!("unknown effort \"xhigh\" {codex_efforts}"),
        ),
        (
            &[
                "--harness",
                "codex",
                "--model",
                "gpt-6.2-sol",
                "--effort",
                "xhigh",
            ][..],
            format!("unknown effort \"xhigh\" {codex_efforts}"),
        ),
        (
            &["--harness", "codex", "--branch", "w", "--model", "nope"][..],
            "unknown model \"nope\" for codex".to_owned(),
        ),
        (
            &["--agent", "bad"][..],
            "unknown model \"nope\" for codex".to_owned(),
        ),
        (
            &["--harness", "pi", "--model", "openai/nope"][..],
            "unknown model \"openai/nope\" for pi; one of openai/gpt-6.2-sol, local/tiny"
                .to_owned(),
        ),
        (
            &["--harness", "agy", "--model", "gemini-9"][..],
            "unknown model \"gemini-9\" for agy; one of gemini-4-neon, gemini-pro-orchestrator"
                .to_owned(),
        ),
        (
            &[
                "--harness",
                "agy",
                "--model",
                "gemini-4-neon",
                "--effort",
                "medium",
            ][..],
            "unknown effort \"medium\" for agy on gemini-4-neon; one of low, high".to_owned(),
        ),
    ] {
        let out = chasm
            .command(&[&["agent", "new"][..], args, &["done x"]].concat())
            .env("CHASM_CONFIG", &config)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(text(&out).contains(&wants), "{args:?}: {}", text(&out));
    }
    // No agent started: each harness ran only to list its models.
    for (name, dir) in &dirs {
        let ran: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|f| f.starts_with("record-"))
            .collect();
        assert!(ran.is_empty(), "{name} ran: {ran:?}");
    }
    assert_eq!(worktrees(&chasm, &[]), []);
    let listed = Command::new("git")
        .current_dir(&chasm.repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
}

/// An agent that refuses chasm's handshake, as agy does signed out or too
/// old, fails its start at once, saying why, and shows that it needs the
/// user: chasm stops its run, but nobody asked for that.
#[test]
fn new_fails_at_once_when_the_agent_refuses_the_handshake() {
    for (scenario, why, state) in [
        ("signed-out", "it is signed out", "needs-you"),
        ("old-version", "its run was lost", "failed"),
    ] {
        let mut chasm = Chasm::prepare(scenario, 0);
        let dirs = chasm.fake_harnesses();
        let (_, agy) = dirs.iter().find(|(name, _)| *name == "agy").unwrap();
        chasm_fake::agy::install(scenario, agy).unwrap();
        chasm.up();
        let began = std::time::Instant::now();
        let out = chasm.run(&["agent", "new", "--harness", "agy", "done x"]);
        assert!(!out.status.success(), "{scenario}: {}", text(&out));
        assert!(
            text(&out).contains(&format!("did not start its turn: {why}")),
            "{scenario}: {}",
            text(&out)
        );
        assert!(began.elapsed().as_secs() < 30, "{scenario}: {}", text(&out));
        let read = chasm.ok(&["agent", "list", "--json"]);
        assert!(
            read.contains(&format!("\"state\":\"{state}\"")),
            "{scenario}: {read}"
        );
    }
}

#[test]
fn new_fails_at_once_with_the_reason_when_the_agent_cannot_launch() {
    let chasm = Chasm::start("nolaunch", 1);
    let claude = chasm.home.path().join("claude");
    let mode = |m| std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(m)).unwrap();
    // Without claude installed no agent is made.
    mode(0o644);
    let out = chasm.run(&["agent", "new", "done first"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("claude is not installed"),
        "{}",
        text(&out)
    );
    assert!(text(&out).contains("not an executable"), "{}", text(&out));

    // One installed but unable to run fails its agent's start at once.
    std::fs::write(&claude, "#!/nonexistent/interpreter\n").unwrap();
    mode(0o755);
    let began = std::time::Instant::now();
    let out = chasm.run(&["agent", "new", "done first"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("never started"), "{}", text(&out));
    assert!(began.elapsed().as_secs() < 30, "{}", text(&out));
}

/// An agent started with --detach, here or in a new worktree, is no child
/// of the agent that started it and owes it no report; its first prompt
/// still says who sent it. A plain `new` from the same agent makes a child,
/// which reports. Without `--report`, a message is reported back only from
/// such a child.
#[test]
fn a_detached_agent_has_no_parent_and_reports_nothing() {
    let chasm = Chasm::start("detach", 5);
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done boss"]);
    let boss = ids(&chasm)[0].clone();
    let from_boss = |args: &[&str]| {
        let out = chasm
            .command(args)
            .env("CHASM_SESSION", &boss)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    };
    let wait = ["--wait", "--timeout", "60s"];
    from_boss(&[&["agent", "new", "--detach"], &wait[..], &["done alone"]].concat());
    from_boss(
        &[
            &["agent", "new", "--detach", "--branch", "solo"],
            &wait[..],
            &["done solo"],
        ]
        .concat(),
    );
    for address in ["proj/2", "solo"] {
        let read = chasm.ok(&["agent", "read", address]);
        assert!(!read.contains("parent:"), "{read}");
        assert!(
            read.contains(
                "[Message from agent proj/1, sent through chasm. It started this session"
            ),
            "{read}"
        );
        let json = chasm.ok(&["agent", "read", address, "--json"]);
        assert!(json.contains("\"parent\":null"), "{json}");
    }

    // The workers' reports are the only ones the boss gets.
    from_boss(&[&["agent", "new"], &wait[..], &["done worker"]].concat());
    from_boss(&[
        "agent", "new", "--branch", "kid", "--model", "opus", "--effort", "low", "done b",
    ]);
    // Wait outside the boss's session: the previous agent's automatic
    // report to it would otherwise cut the wait short.
    chasm.ok(&["agent", "wait", "kid", "--timeout", "60s"]);
    for address in ["proj/3", "kid"] {
        let read = chasm.ok(&["agent", "read", address]);
        assert!(read.contains("\nparent: proj/1\n"), "{read}");
        let json = chasm.ok(&["agent", "read", address, "--json"]);
        assert!(json.contains(&format!("\"parent\":\"{boss}\"")), "{json}");
    }
    // Started from outside an agent, it has none.
    assert!(!chasm.ok(&["agent", "read", "proj/1"]).contains("parent:"));

    let reports = || {
        chasm
            .ok(&["agent", "read", "proj/1", "--turns", "10"])
            .matches("finished its turn, sent through chasm.]")
            .count()
    };
    let await_reports = |n: usize| {
        let began = std::time::Instant::now();
        while reports() < n && began.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    await_reports(2);
    // A message to an agent the boss didn't start isn't reported; one to
    // its own worker is.
    from_boss(&[&["agent", "send"][..], &wait, &["proj/2", "done other"]].concat());
    from_boss(&[&["agent", "send"][..], &wait, &["proj/3", "done again"]].concat());
    await_reports(3);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(reports(), 3);

    // --children lists the caller's own agents, in any worktree, with the
    // model and effort they run.
    let out = chasm
        .command(&["agent", "list", "--children", "--json"])
        .env("CHASM_SESSION", &boss)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let children: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut addresses: Vec<&str> = children
        .iter()
        .map(|c| c["address"].as_str().unwrap())
        .collect();
    addresses.sort();
    assert_eq!(addresses, ["kid", "proj/3"], "{children:?}");
    let kid = children.iter().find(|c| c["address"] == "kid").unwrap();
    assert_eq!(kid["model"], "claude-opus-5-5", "{kid}");
    assert_eq!(kid["effort"], "low", "{kid}");
    // Outside an agent there is no caller to have children.
    let out = chasm.run(&["agent", "list", "--children"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("run it in an agent"), "{}", text(&out));
}

#[test]
fn a_worker_merges_while_agents_in_the_base_work_or_wait_on_requests() {
    let chasm = Chasm::start("merge-nested", 4);
    chasm.ok(&["agent", "new", "work"]);
    let boss = ids(&chasm)[0].clone();
    let start = |parent: &str, flag: &str| {
        let out = chasm
            .command(&[
                "agent",
                "new",
                flag,
                "kid",
                "--wait",
                "--timeout",
                "60s",
                "done",
            ])
            .env("CHASM_SESSION", parent)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        ids(&chasm).pop().unwrap()
    };
    let middle = start(&boss, "--branch");
    let worker = start(&middle, "--worktree");
    chasm.ok(&["agent", "send", &worker, "work"]);
    let path = chasm.ok(&["worktree", "path", "kid"]);
    let path = Path::new(path.trim());
    std::fs::write(path.join("result"), "merged").unwrap();
    for args in [&["add", "result"][..], &["commit", "-q", "-m", "kid"]] {
        let status = Command::new("git")
            .current_dir(path)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    let merge = || {
        chasm
            .command(&["worktree", "merge", "kid", "--keep"])
            .current_dir(path)
            .env("CHASM_SESSION", &worker)
            .output()
            .unwrap()
    };
    let busy = || {
        let out = merge();
        assert!(!out.status.success(), "{}", text(&out));
        // It names the agent at work and its checkout.
        let said = format!("kid/1 in {} is working", path.display());
        assert!(text(&out).contains(&said), "{}", text(&out));
    };
    // Even the worker's parent blocks a rewrite of the source.
    chasm.ok(&["agent", "send", &middle, "work"]);
    busy();
    chasm.ok(&["agent", "send", &middle, "--interrupt", "--wait", "done"]);
    // Leave an unrelated agent working in the base through the fast-forward.
    chasm.ok(&["agent", "new", "work"]);

    // An open request in the source blocks rewriting its branch.
    let out = chasm.run(&["agent", "send", &middle, "--wait", "approval"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let out = merge();
    assert!(!out.status.success(), "{}", text(&out));
    let said = format!("kid/1 in {} waits on a request", path.display());
    assert!(text(&out).contains(&said), "{}", text(&out));
    chasm.ok(&["agent", "send", &middle, "--interrupt", "--wait", "done"]);

    // A coordinator's open question in the base doesn't block the merge.
    let out = chasm.run(&["agent", "send", &boss, "--interrupt", "--wait", "question"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));

    let out = merge();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(chasm.repo.join("result")).unwrap(),
        "merged"
    );
}

/// What `agent read` prints for `address` once it contains `wanted`,
/// within 30 seconds.
fn read_until(chasm: &Chasm, address: &str, wanted: &str) -> String {
    let began = std::time::Instant::now();
    loop {
        let read = chasm.ok(&["agent", "read", address]);
        if read.contains(wanted) || began.elapsed().as_secs() > 30 {
            return read;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// A chasmd whose agent `proj` started the worker `kid` in a worktree,
/// which merges it in the foreground, then runs `after` in the same turn.
fn merging(name: &str, after: &str) -> Chasm {
    merging_in(Chasm::start(name, 2), after)
}

/// [`merging`], with the chasmd of `chasm`, just started.
fn merging_in(chasm: Chasm, after: &str) -> Chasm {
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done boss"]);
    let fake = chasm.fake.path().display().to_string();
    let merge = format!(
        "run touch fix; git add fix; git -c user.name=t -c user.email=t@t commit -q -m fix; \
         '{}' worktree merge || exit 1; {}",
        support::chasm_bin().display(),
        after.replace("FAKE", &fake),
    );
    let out = chasm
        .command(&["agent", "new", "--branch", "kid", &merge])
        .env("CHASM_SESSION", &ids(&chasm)[0])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    chasm
}

/// Whether the worktree of `kid` is there.
fn kid_stays(chasm: &Chasm) -> bool {
    chasm.ok(&["worktree", "list"]).contains("kid")
}

fn wait_until_gone(chasm: &Chasm) {
    let began = std::time::Instant::now();
    while kid_stays(chasm) {
        assert!(began.elapsed().as_secs() < 30, "the worktree stays");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// What the worker changes after the merge keeps the worktree.
#[test]
fn a_merged_worktree_changed_since_stays() {
    let commit = "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m more";
    for (name, change) in [("merge-file", "echo > late"), ("merge-commit", commit)] {
        let chasm = merging(name, change);
        let read = read_until(&chasm, "proj", FINISHED);
        assert!(read.contains("Done."), "{read}");
        wait_logged(&chasm, "its merged worktree stays");
        assert!(kid_stays(&chasm), "{change}");
    }
}

/// Waits for chasmd's log to say `said`.
fn wait_logged(chasm: &Chasm, said: &str) {
    let uid = std::os::unix::fs::MetadataExt::uid(&chasm.home.path().metadata().unwrap());
    let paths = chasm_core::channel::ChannelPaths::new(
        chasm_core::channel::Channel::parse(&chasm.channel).unwrap(),
        chasm.home.path(),
        uid,
    );
    let log = paths.data_dir.join(chasm_core::daemon::LOG_FILE);
    wait_for(said, || {
        std::fs::read_to_string(&log).is_ok_and(|log| log.contains(said))
    });
}

/// The removal outlives a restart of chasmd before the turn's end.
#[test]
fn a_merged_worktree_removal_outlives_a_daemon_restart() {
    let after = "touch FAKE/merged; while [ -d FAKE ] && [ ! -e FAKE/go ]; do sleep 0.05; done";
    let chasm = merging("merge-busy", after);
    let began = std::time::Instant::now();
    while !chasm.fake.path().join("merged").exists() {
        assert!(began.elapsed().as_secs() < 30, "it didn't merge");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    chasm.ok(&["ctl", "restart"]);
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(kid_stays(&chasm), "removed under the turn");
    std::fs::write(chasm.fake.path().join("go"), "").unwrap();
    let read = read_until(&chasm, "proj", FINISHED);
    assert!(read.contains("Done."), "{read}");
    assert!(!read.contains(MERGED), "{read}");
    wait_until_gone(&chasm);
    let kid = chasm.ok(&["agent", "read", &ids(&chasm)[1]]);
    assert!(kid.contains("Done."), "{kid}");
}

/// Waits in `pre_merge` for the test's `verdict`, having told the fake
/// agent's `land` turn that the merge is under way.
const JUDGED_MERGE: &str = r#"pre_merge:
  - |
    touch "FAKE/went"
    while [ -d "FAKE" ] && [ ! -e "FAKE/verdict" ]; do sleep 0.05; done
    verdict=$(cat "FAKE/verdict"); rm "FAKE/verdict"
    [ "$verdict" = pass ]
"#;

/// Past the grace [`landing`] shortens, with room for a report to arrive.
const PAST_GRACE: std::time::Duration = std::time::Duration::from_millis(2500);

/// A chasmd whose first agent, `proj`, started the agent `kid` in a
/// worktree, prompted by `from` (`proj/1` or `proj/2`) to write a report
/// and merge the worktree in the background, with `flags`. Returns once
/// that turn ended, the merge still waiting for its verdict.
fn landing(name: &str, from: usize, flags: &str) -> Chasm {
    let mut chasm = Chasm::prepare(name, 3);
    chasm.vars.push(("CHASM_TEST_WAKE_GRACE_MS", "1500".into()));
    let fake = chasm.fake.path().display().to_string();
    let hooks = JUDGED_MERGE.replace("FAKE", &fake);
    let config = chasm_worktree::workmux::convert(&hooks, None).unwrap();
    std::fs::write(chasm.repo.join(".chasm.yaml"), config.project).unwrap();
    let git = "git -c user.name=t -c user.email=t@t";
    let committed = Command::new("sh")
        .args(["-c", &format!("git add -A && {git} commit -q -m hooks")])
        .current_dir(&chasm.repo)
        .status()
        .unwrap();
    assert!(committed.success());
    chasm.up();
    for boss in ["done one", "done two"] {
        chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", boss]);
    }
    let bosses = ids(&chasm);
    let as_boss = |n: usize, args: &[&str]| {
        let out = (chasm
            .command(args)
            .env("CHASM_SESSION", &bosses[n])
            .output())
        .unwrap();
        assert!(out.status.success(), "{}", text(&out));
    };
    let wait = ["--wait", "--timeout", "60s"];
    let merge = format!(
        "land [ -e fix ] || {{ touch fix; git add fix; {git} commit -q -m fix; }}; \
         '{}' worktree merge {flags}",
        support::chasm_bin().display()
    );
    let new = ["agent", "new", "--branch", "kid"];
    if from == 1 {
        as_boss(0, &[&new[..], &[&merge]].concat());
    } else {
        as_boss(0, &[&new[..], &wait, &["done"]].concat());
        as_boss(from - 1, &["agent", "send", "--report", "kid", &merge]);
    }
    let read = read_until(&chasm, "kid", "It runs in the background");
    assert!(read.contains("It runs in the background"), "{read}");
    chasm
}

fn judge(chasm: &Chasm, verdict: &str) {
    let path = chasm.fake.path().join("verdict");
    std::fs::write(path.with_extension("new"), verdict).unwrap();
    std::fs::rename(path.with_extension("new"), path).unwrap();
}

/// Every prompt and reply of `address`.
fn read_all(chasm: &Chasm, address: &str) -> String {
    chasm.ok(&["agent", "read", address, "--turns", "50"])
}

/// [`read_all`] once it contains each of `wanted`, in any order.
fn read_all_until(chasm: &Chasm, address: &str, wanted: &[&str]) -> String {
    let began = std::time::Instant::now();
    loop {
        let read = read_all(chasm, address);
        if wanted.iter().all(|w| read.contains(w)) {
            return read;
        }
        assert!(began.elapsed().as_secs() < 30, "{wanted:?}: {read}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

const MERGED: &str = ") merged its worktree, sent through chasm.]";
const FINISHED: &str = "[Agent kid finished its turn, sent through chasm.]";

/// The end of a merge run in the background wakes the worker: a merge that
/// fails is tried again in that turn. The worktree waits for the turn the
/// merge's end starts, whose reply is the one report, to the agent that
/// asked for the work, here another than the worker's parent.
#[test]
fn a_background_merge_retried_in_a_later_turn_is_reported_once() {
    let chasm = landing("land-retry", 2, "");
    judge(&chasm, "fail");
    let read = read_until(&chasm, "kid", "It runs again");
    assert!(read.contains("It runs again"), "{read}");
    assert!(kid_stays(&chasm));
    judge(&chasm, "pass");
    let read = read_all_until(&chasm, "proj/2", &[FINISHED]);
    assert!(read.contains("The background command ended."), "{read}");
    wait_until_gone(&chasm);
    std::thread::sleep(PAST_GRACE);
    let read = read_all(&chasm, "proj/2");
    assert_eq!(read.matches(FINISHED).count(), 1, "{read}");
    assert_eq!(read.matches(MERGED).count(), 0, "{read}");
}

/// A merge that keeps the worktree leaves the worker to report itself.
#[test]
fn a_background_merge_that_keeps_the_worktree_leaves_the_turns_report() {
    let chasm = landing("land-keep", 1, "--keep");
    judge(&chasm, "pass");
    let wanted = [FINISHED, "The background command ended.", MERGED];
    let read = read_all_until(&chasm, "proj/1", &wanted);
    assert!(read.contains("its worktree stays"), "{read}");
    assert_eq!(read.matches(FINISHED).count(), 1, "{read}");
}

/// Quotes `s` as one POSIX shell word.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Gives `chasmd` a wrapper named `chasm` in its own directory, so `chasmd`
/// puts only that directory on its children's `PATH`.
fn fixture_cli(chasm: &mut Chasm) {
    let dir = chasm.home.path().join("cli");
    std::fs::create_dir(&dir).unwrap();
    let cli = dir.join("chasm");
    let real = support::chasm_bin();
    let script = format!(
        "#!/bin/sh\nexec {} \"$@\"\n",
        sh_quote(&real.to_string_lossy()),
    );
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    chasm.vars.push(("CHASM_CLI_BIN", cli.into()));
}

/// Writes `home/.config/chasm/config.yaml` and pins `CHASM_CONFIG` to it
/// before `chasmd` starts, so the invoking environment cannot affect either
/// the daemon or nested CLIs (which discover the same path via `HOME`).
fn write_config(chasm: &mut Chasm, yaml: &str) {
    let path = chasm.home.path().join(".config/chasm/config.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, yaml).unwrap();
    chasm.vars.push(("CHASM_CONFIG", path.into()));
}

/// Removes `path` on drop so a detached worker gate exits if a test unwinds.
struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Polls `check` until it returns `true`, or panics after 60 seconds with
/// `what`.
fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let began = std::time::Instant::now();
    while !check() {
        assert!(
            began.elapsed().as_secs() < 60,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Returns the JSON lines of `chasm agent list --json` (plus any extra flags).
fn list_json(chasm: &Chasm, extra: &[&str]) -> Vec<serde_json::Value> {
    let mut args = vec!["agent", "list", "--json"];
    args.extend_from_slice(extra);
    chasm
        .ok(&args)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Reads `agent`'s JSON view including up to 20 turns.
fn read_agent(chasm: &Chasm, address: &str) -> serde_json::Value {
    serde_json::from_str(&chasm.ok(&["agent", "read", address, "--turns", "20", "--json"])).unwrap()
}

/// Waits for `agent` and asserts the expected exit code, returning stdout.
fn wait_agent(chasm: &Chasm, address: &str, expected_exit: i32) -> String {
    let out = chasm.run(&["agent", "wait", address, "--timeout", "60s"]);
    assert_eq!(out.status.code(), Some(expected_exit), "{}", text(&out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Counts occurrences of `needle` across every turn prompt in `read`'s JSON.
fn prompt_count(read: &serde_json::Value, needle: &str) -> usize {
    read["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| {
            t["prompt"]["text"]
                .as_str()
                .is_some_and(|s| s.contains(needle))
        })
        .count()
}

/// A worker gated on disk until the coordinator has been idle-stopped
/// stages and commits `worker-marker`, then runs `chasm worktree merge`.
/// The report of the worker's turn, and no other, wakes the stopped
/// coordinator and runs its next turn.
#[test]
fn a_worker_merge_wakes_an_idle_stopped_coordinator() {
    let mut chasm = Chasm::prepare("coord-wake", 3);
    fixture_cli(&mut chasm);
    write_config(&mut chasm, "agents:\n  idle_stop: 1h\n");
    // fake-claude writes transcripts (needed for resume) only when
    // CLAUDE_CONFIG_DIR is set.
    let claude_dir = chasm.home.path().join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    chasm.vars.push(("CLAUDE_CONFIG_DIR", claude_dir.into()));
    chasm.up();

    let ready = chasm.fake.path().join("worker-ready");
    let _ready_guard = RemoveOnDrop(ready.clone());
    let go = chasm.fake.path().join("worker-go");
    let ready_q = sh_quote(&ready.to_string_lossy());
    let go_q = sh_quote(&go.to_string_lossy());
    // Self-terminating gate: exits if the test removes `ready` or after 60s.
    let worker_prompt = format!(
        "run printf \"done\\n\" > worker-marker && touch {ready_q} && \
         i=0; while [ ! -f {go_q} ]; do \
           [ -f {ready_q} ] || exit 1; \
           [ \"$i\" -lt 1200 ] || exit 1; \
           i=$((i + 1)); sleep 0.05; \
         done && \
         git add worker-marker && \
         git -c user.name=t -c user.email=t@t commit -q -m worker && \
         chasm worktree merge worker",
    );
    let coord_prompt = format!(
        "run chasm agent new --branch worker {}",
        sh_quote(&worker_prompt)
    );
    let out = chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", &coord_prompt]);
    assert_eq!(started(&out), "proj", "{out}");

    wait_for("worker gate ready file", || ready.exists());
    let agents = list_json(&chasm, &[]);
    let boss_id = agents.iter().find(|a| a["address"] == "proj").unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let worker = agents.iter().find(|a| a["address"] == "worker").unwrap();
    let worker_id = worker["session"].as_str().unwrap().to_owned();
    let worker_wt = std::path::PathBuf::from(worker["worktree"].as_str().unwrap());
    wait_agent(&chasm, "proj", 0);
    assert_eq!(chasm.sessions().lines().count(), 2, "{}", chasm.sessions());

    // Capture the coordinator's live run before idle-stop.
    let before_info: serde_json::Value =
        serde_json::from_str(&chasm.ok(&["ctl", "session", "info", &boss_id, "--json"])).unwrap();
    let initial_run = before_info["runs"]
        .as_array()
        .and_then(|runs| runs.iter().find(|r| r["current"] == true))
        .expect("missing current run")["run"]
        .as_str()
        .unwrap()
        .to_owned();

    // Stop the idle coordinator's shim/run before releasing the worker.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let future_ms = (now_ms + 2 * 60 * 60 * 1000).to_string();
    let stopped = chasm.ok(&["ctl", "idle-stop", "--now-ms", &future_ms]);
    assert!(
        stopped.lines().any(|l| l.trim() == boss_id),
        "idle-stop did not stop coordinator {boss_id}: {stopped:?}"
    );
    wait_for("coordinator run to idle-stop", || {
        let info: serde_json::Value =
            serde_json::from_str(&chasm.ok(&["ctl", "session", "info", &boss_id, "--json"]))
                .unwrap();
        let terminated = info["runs"].as_array().is_some_and(|runs| {
            runs.iter().any(|r| {
                r["run"] == initial_run.as_str()
                    && r["current"] == true
                    && r["pid"].is_null()
                    && r["state"]
                        .as_str()
                        .is_some_and(|s| s == "killed by signal 15" || s.starts_with("exited "))
            })
        });
        terminated && read_agent(&chasm, "proj")["agent"]["state"] == "idle"
    });

    // Release the worker to commit and merge.
    std::fs::write(&go, "").unwrap();

    let began = std::time::Instant::now();
    loop {
        let last_boss = read_agent(&chasm, "proj");
        let turn_ready = last_boss["agent"]["state"] == "idle"
            && last_boss["queued"] == 0
            && last_boss["turns"].as_array().is_some_and(|t| t.len() == 2)
            && last_boss["turns"][1]["prompt"]["text"]
                .as_str()
                .is_some_and(|s| s.contains("finished its turn, sent through chasm.]"))
            && last_boss["turns"][1]["reply"] == "Done. Everything is in place.";
        let worker_removed = !worker_wt.exists()
            && list_json(&chasm, &["--archived"])
                .iter()
                .any(|a| a["session"] == worker_id.as_str() && a["state"] == "archived");
        if turn_ready && worker_removed {
            break;
        }
        if began.elapsed().as_secs() >= 30 {
            let worker_read = chasm.run(&["agent", "read", "worker", "--tools", "--turns", "5"]);
            let list = chasm.ok(&["agent", "list", "--archived"]);
            let info = chasm.ok(&["ctl", "session", "info", &boss_id, "--json"]);
            panic!(
                "timed out waiting for the worker's report and resumed turn\n\
                 sessions:\n{}\n\
                 list:\n{list}\n\
                 boss info:\n{info}\n\
                 boss:\n{last_boss}\n\
                 worker:\n{}",
                chasm.sessions(),
                text(&worker_read)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // Wait for any queued/in-flight coordinator work to settle before counting.
    wait_agent(&chasm, "proj", 0);
    let final_boss = read_agent(&chasm, "proj");
    assert_eq!(
        final_boss["turns"].as_array().map(Vec::len),
        Some(2),
        "{final_boss}"
    );
    assert_eq!(
        prompt_count(&final_boss, "finished its turn, sent through chasm.]"),
        1,
        "expected exactly one report:\n{final_boss}"
    );
    assert_eq!(
        prompt_count(&final_boss, "merged its worktree"),
        0,
        "expected no report of the merge itself:\n{final_boss}"
    );
    assert_eq!(
        final_boss["turns"][1]["reply"], "Done. Everything is in place.",
        "{final_boss}"
    );
    assert_eq!(
        std::fs::read_to_string(chasm.repo.join("worker-marker")).unwrap(),
        "done\n"
    );
    // Coordinator resumed in a new process/run.
    let boss_runs = chasm
        .sessions()
        .lines()
        .filter(|l| l.trim() == boss_id)
        .count();
    assert_eq!(boss_runs, 2, "{}", chasm.sessions());
}

/// Records the command's first connection, stopping chasmd if requested.
/// A reconnect goes straight to chasmd.
fn trace_command(
    chasm: &Chasm,
    command: &mut Command,
    stop_after: impl FnMut(&ClientMsg) -> bool,
) -> (std::process::Child, Vec<ClientMsg>) {
    trace_both(chasm, command, stop_after, |_| {})
}

/// [`trace_command`], with `on_reply` called for each message of chasmd's
/// once the command was sent it.
fn trace_both(
    chasm: &Chasm,
    command: &mut Command,
    mut stop_after: impl FnMut(&ClientMsg) -> bool,
    mut on_reply: impl FnMut(&ServerMsg) + Send,
) -> (std::process::Child, Vec<ClientMsg>) {
    use chasm_protocol::wire;
    use std::io;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};

    let timeout = Duration::from_secs(30);
    let mut daemon = UnixStream::connect(&chasm.socket).unwrap();
    let original = chasm.socket.with_file_name("original.sock");
    std::fs::rename(&chasm.socket, &original).unwrap();
    let listener = UnixListener::bind(&chasm.socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut waiting = command
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + timeout;
    let mut waiter = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("the waiter did not connect: {e}"),
        }
    };
    // BSD sockets inherit the listener's nonblocking flag on accept.
    waiter.set_nonblocking(false).unwrap();
    std::fs::rename(original, &chasm.socket).unwrap();
    for socket in [&daemon, &waiter] {
        socket.set_read_timeout(Some(timeout)).unwrap();
        socket.set_write_timeout(Some(timeout)).unwrap();
    }
    let mut messages = Vec::new();
    std::thread::scope(|scope| {
        let mut replies = daemon.try_clone().unwrap();
        let mut client = waiter.try_clone().unwrap();
        scope.spawn(move || {
            let mut forward = || -> Result<(), wire::Error> {
                while let Some(msg) = wire::read::<ServerMsg>(&mut replies)? {
                    wire::write(&mut client, &msg)?;
                    on_reply(&msg);
                }
                Ok(())
            };
            // The CLI can exit while chasmd still sends updates, and a chasmd
            // that stops can leave a message half sent.
            if let Err(e) = forward().map_err(wire::io_error) {
                assert!(
                    matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::UnexpectedEof
                    ),
                    "{e}"
                );
            }
        });
        loop {
            let msg = match wire::read::<ClientMsg>(&mut waiter).map_err(wire::io_error) {
                Ok(Some(msg)) => msg,
                Ok(None) => break,
                // On Linux, a command that exits with updates unread resets
                // the connection, once all it sent was read here.
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    while waiting.try_wait().unwrap().is_none() {
                        assert!(Instant::now() < deadline, "reset by a command that runs on");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    break;
                }
                Err(e) => panic!("{e}"),
            };
            wire::write(&mut daemon, &msg).unwrap();
            let stop = stop_after(&msg);
            messages.push(msg);
            if stop {
                chasm.ok(&["ctl", "stop"]);
                return;
            }
        }
        daemon.shutdown(std::net::Shutdown::Write).unwrap();
    });
    (waiting, messages)
}

/// The subscriptions still active just before a request.
fn followed_before(messages: &[ClientMsg], request: impl Fn(&ClientMsg) -> bool) -> Vec<Topic> {
    let end = messages.iter().rposition(request).unwrap();
    let mut topics = std::collections::HashMap::new();
    for msg in &messages[..end] {
        match msg {
            ClientMsg::Subscribe { sub, topic } => {
                topics.insert(sub, topic.clone());
            }
            ClientMsg::Unsubscribe { sub } => {
                // Resolving names and checking the target before sending
                // need snapshots, but neither needs a timeline.
                let topic = topics.remove(sub).unwrap();
                assert!(!matches!(topic, Topic::Timeline { .. }), "{topic:?}");
            }
            _ => {}
        }
    }
    topics.into_values().collect()
}

#[test]
fn wait_ends_with_the_first_agent_done_unless_all_are_asked_for() {
    let chasm = Chasm::start("wait-first", 3);
    chasm.ok(&["agent", "new", "work"]);
    chasm.ok(&["agent", "new", "--wait", "done second"]);
    chasm.ok(&["agent", "new", "--wait", "done caller"]);
    let out = chasm
        .command(&[
            "agent",
            "wait",
            "proj/1",
            "proj/2",
            "--timeout",
            "15s",
            "--json",
        ])
        .env("CHASM_SESSION", &ids(&chasm)[2])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["agent"], "proj/2");
    assert_eq!(json["outcome"], "done");

    // The first target stays busy. With --all its timeout wins.
    let all = chasm.run(&[
        "agent",
        "wait",
        "proj/1",
        "proj/2",
        "--all",
        "--timeout",
        "1s",
    ]);
    assert_eq!(all.status.code(), Some(5), "{}", text(&all));
    let stdout = String::from_utf8_lossy(&all.stdout);
    assert!(stdout.contains("timed out waiting on proj/1"), "{stdout}");
    assert!(stdout.contains("done second"), "{stdout}");
}

#[test]
fn send_follows_the_prompt_before_sending_it() {
    let chasm = Chasm::start("wait-fence", 1);
    chasm.ok(&["agent", "new", "--wait", "done first"]);
    let session = ids(&chasm)[0].parse().unwrap();
    for flags in [&["--wait"][..], &[]] {
        let mut command = chasm.command(&["agent", "send", "proj", "done again"]);
        let (sending, messages) = trace_command(&chasm, command.args(flags), |_| false);
        let out = sending.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let topics = followed_before(&messages, |msg| {
            matches!(
                msg,
                ClientMsg::Act {
                    action: chasm_protocol::Action::Send { .. },
                    ..
                }
            )
        });
        assert_eq!(topics.len(), 3, "{topics:?}");
        assert!(topics.contains(&Topic::Index {}));
        assert!(topics.contains(&Topic::Live { session }));
        assert!(topics.contains(&Topic::Timeline {
            session,
            scope: chasm_model::ScopeId::Main {},
            tail: 64,
        }));
    }
}

/// A CLI waiting on all turns reads both replies after chasmd restarts.
#[test]
fn wait_rides_out_a_chasmd_restart_quietly() {
    let chasm = Chasm::start("wait-restart", 2);
    chasm.ok(&["agent", "new", "--wait", "done first"]);
    chasm.ok(&[
        "agent",
        "new",
        "run while test ! -f finish && test -d .git; do sleep 0.02; done",
    ]);
    let mut live = 0;
    let (waiting, _) = trace_command(
        &chasm,
        &mut chasm.command(&[
            "agent",
            "wait",
            "proj/1",
            "proj/2",
            "--all",
            "--timeout",
            "15s",
        ]),
        |msg| {
            if matches!(
                msg,
                ClientMsg::Subscribe {
                    topic: Topic::Live { .. },
                    ..
                }
            ) {
                live += 1;
            }
            live == 2
        },
    );
    assert_eq!(live, 2);
    chasm.ok(&["ctl", "start"]);
    std::fs::write(chasm.repo.join("finish"), "").unwrap();
    let out = waiting.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (first, second) = stdout.split_once("proj/2:").expect(&stdout);
    assert!(first.contains("done first"), "{stdout}");
    assert!(second.contains("Done."), "{stdout}");
    assert!(out.stderr.is_empty(), "{}", text(&out));
}

/// A chasmd that starts lists the agents before it has read which worktrees
/// they are in, which their addresses need.
#[test]
fn agents_keep_their_addresses_while_a_restarted_chasmd_reads_the_worktrees() {
    use chasm_protocol::{Row, TopicSnapshot};

    let mut chasm = Chasm::prepare("unread", 2);
    // Lists no worktrees while `gate` is there.
    let bin = chasm.home.path().join("bin");
    let gate = bin.join("gate");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::var("PATH").unwrap();
    std::fs::write(
        bin.join("git"),
        format!(
            "#!/bin/sh\nPATH='{path}'\ncase \"$*\" in *'worktree list'*)\n\
             while [ -e '{}' ]; do sleep 0.05; done;; esac\nexec git \"$@\"\n",
            gate.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    chasm
        .vars
        .push(("PATH", format!("{}:{path}", bin.display()).into()));
    chasm.up();
    chasm.ok(&["agent", "new", "--wait", "done first"]);
    chasm.ok(&["agent", "new", "--wait", "done second"]);

    chasm.ok(&["ctl", "stop"]);
    std::fs::write(&gate, "").unwrap();
    chasm.ok(&["ctl", "start"]);
    let (waiting, _) = trace_both(
        &chasm,
        &mut chasm.command(&[
            "agent",
            "wait",
            "proj/1",
            "proj/2",
            "--all",
            "--timeout",
            "15s",
        ]),
        |_| false,
        // The worktrees are read only once the command has the agents
        // without them.
        |msg| {
            if let ServerMsg::Snapshot {
                body: TopicSnapshot::Index { rows },
                ..
            } = msg
                && gate.exists()
            {
                assert!(
                    rows.iter()
                        .any(|r| matches!(r, Row::Project(p) if p.worktrees_unread)),
                    "{rows:?}"
                );
                std::fs::remove_file(&gate).unwrap();
            }
        },
    );
    let out = waiting.wait_with_output().unwrap();
    assert!(!gate.exists());
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (first, second) = stdout.split_once("proj/2:").expect(&stdout);
    assert!(first.starts_with("proj/1:"), "{stdout}");
    assert!(first.contains("done first"), "{stdout}");
    assert!(second.contains("done second"), "{stdout}");
}

/// The prompt a `send --wait` waits on is no longer the newest row when
/// chasmd restarts in its turn.
#[test]
fn send_wait_hears_its_turn_end_across_a_chasmd_restart() {
    let chasm = Chasm::start("send-restart", 1);
    chasm.ok(&["agent", "new", "--wait", "done first"]);
    let prompt = "run while test ! -f finish && test -d .git; do sleep 0.02; done";
    let (sending, _) = trace_command(
        &chasm,
        &mut chasm.command(&[
            "agent",
            "send",
            "proj",
            "--wait",
            "--timeout",
            "15s",
            prompt,
        ]),
        |msg| {
            let sent = matches!(
                msg,
                ClientMsg::Act {
                    action: chasm_protocol::Action::Send { .. },
                    ..
                }
            );
            if sent {
                // Its command runs, a row after the prompt's.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while !chasm
                    .ok(&["agent", "read", "proj", "--tools"])
                    .contains("Bash")
                {
                    assert!(std::time::Instant::now() < deadline, "no command runs");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            sent
        },
    );
    chasm.ok(&["ctl", "start"]);
    std::fs::write(chasm.repo.join("finish"), "").unwrap();
    let out = sending.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Done."), "{stdout}");
    assert!(out.stderr.is_empty(), "{}", text(&out));
}

#[test]
fn a_command_fails_at_once_with_a_hint_when_chasmd_is_not_running() {
    let chasm = Chasm::prepare("down", 0);
    let started = std::time::Instant::now();
    let out = chasm.run(&["agent", "list"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("isn't running on channel"), "{stderr}");
    assert!(stderr.contains("chasm ctl start"), "{stderr}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn a_new_agent_takes_the_calling_session_s_harness_and_the_harness_s_own_model_and_effort() {
    let mut chasm = Chasm::prepare("inherit", 3);
    // These cases exercise an unavailable Pi, even on a developer's PATH.
    chasm
        .vars
        .push(("CHASM_PI_BIN", chasm.home.path().join("missing-pi").into()));
    chasm.up();
    let config = chasm.home.path().join("config.yaml");
    std::fs::write(&config, "agents:\n  default_harness: pi\n").unwrap();
    // What a new Claude chat starts with.
    let claude = chasm.home.path().join(".claude");
    std::fs::create_dir(&claude).unwrap();
    std::fs::write(
        claude.join("settings.json"),
        r#"{"model": "sonnet", "modelSettings": {"sonnet": {"effortLevel": "medium"}}}"#,
    )
    .unwrap();
    let run = |args: &[&str], caller: Option<&str>| {
        let mut cmd = chasm.command(args);
        cmd.env("CHASM_CONFIG", &config);
        if let Some(caller) = caller {
            cmd.env("CHASM_SESSION", caller);
        }
        cmd.output().unwrap()
    };
    let wait = ["--wait", "--timeout", "60s"];

    // Outside an agent session the config's default harness is taken,
    // and chasm says where it came from when it can't run it.
    let out = run(&["agent", "new", "done x"], None);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("pi is from agents.default_harness; pass --harness"),
        "{}",
        text(&out)
    );
    assert_eq!(chasm.sessions(), "");

    let flags = ["--harness", "claude", "--model", "opus", "--effort", "low"];
    let out = run(
        &[&["agent", "new"][..], &flags, &wait, &["done first"]].concat(),
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains("\nas claude · opus · low (from flags)\n"),
        "{}",
        text(&out)
    );
    let parent = chasm.sessions().lines().next().unwrap().to_owned();

    // Inside it, its harness carries over, but its model and effort
    // don't: the new agent starts on Claude's settings, as a new chat.
    let out = run(
        &[&["agent", "new"][..], &wait, &["done second"]].concat(),
        Some(&parent),
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains(
            "\nas claude (from the calling session) · sonnet · medium (from claude's settings)\n"
        ),
        "{}",
        text(&out)
    );
    let id = chasm.sessions().lines().nth(1).unwrap().to_owned();
    let info: serde_json::Value =
        serde_json::from_str(&chasm.ok(&["ctl", "session", "info", &id, "--json"])).unwrap();
    // It runs neither its caller's model nor its effort, whatever it
    // has reported of its own so far.
    assert_ne!(info["model"], "claude-opus-5-5", "{info}");
    assert_ne!(info["effort"], "low", "{info}");

    // Without --wait: chasm's report on the second agent reaches the
    // caller whenever it's ready, and would end a wait with exit 6.
    let out = run(
        &["agent", "new", "--json", "--effort", "high", "done third"],
        Some(&parent),
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let start = &json["start"];
    assert_eq!(start["harness"]["value"], "claude", "{json}");
    assert_eq!(start["harness"]["source"], "caller", "{json}");
    assert_eq!(start["model"]["value"], "sonnet", "{json}");
    assert_eq!(start["model"]["source"], "settings", "{json}");
    assert_eq!(start["effort"]["value"], "high", "{json}");
    assert_eq!(start["effort"]["source"], "flag", "{json}");

    // A harness flag is over the caller's.
    let out = run(
        &["agent", "new", "--harness", "pi", "done z"],
        Some(&parent),
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("chasm can't run pi"), "{}", text(&out));
    assert!(!text(&out).contains("pass --harness"), "{}", text(&out));
}

/// An added watch runs at once. Stopping it again changes nothing.
#[test]
fn an_added_watch_runs_at_once_and_can_be_stopped() {
    let chasm = Chasm::start("watch", 0);
    let new: serde_json::Value =
        serde_json::from_str(&chasm.ok(&["ctl", "act", "new-session", "--cwd", "."])).unwrap();
    let id = new["result"]["Done"]["created"]["Session"]["session"]
        .as_str()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("watch.json");
    let proposal = |argv: &str| {
        format!(
            r#"{{"title":"Issues","brief":"Only crashes on startup.","matches":"New crash reports",
                "trigger":{{"New":{{}}}},"lifetime":{{"Ongoing":{{}}}},"every_ms":900000,
                "model":{{"harness":"Claude","model":"haiku"}},
                "sources":[{{"source":"issues","argv":{argv},"records":"/data",
                  "key":{{"Pointer":{{"pointer":"/id"}}}},"coverage":"newest 30"}}]}}"#
        )
    };
    let file_arg = file.to_str().unwrap();
    let add = ["agent", "watch", "add", "--agent", id, "--file", file_arg];

    let list = ["agent", "watch", "list", "--agent", id];
    assert_eq!(chasm.ok(&list), "no watches\n");

    std::fs::write(&file, proposal(r#"["/bin/echo","{}"]"#)).unwrap();
    let out = chasm.ok(&add);
    let watch = out
        .strip_prefix("watch ")
        .and_then(|rest| rest.split(':').next())
        .unwrap_or_else(|| panic!("{out}"))
        .to_owned();
    assert!(out.contains("active"), "{out}");
    assert!(chasm.ok(&list).contains("  active  "));

    for (verb, says) in [("pause", "paused"), ("resume", "resumed")] {
        let out = chasm.ok(&["agent", "watch", verb, &watch, "--agent", id]);
        assert_eq!(out, format!("{says} {watch}\n"));
    }
    let other = chasm.run(&["agent", "watch", "stop", "nosuch", "--agent", id]);
    assert!(text(&other).contains("not found"), "{}", text(&other));
    for _ in 0..2 {
        let out = chasm.ok(&["agent", "watch", "stop", &watch, "--agent", id]);
        assert_eq!(out, format!("stopped {watch}\n"));
    }
}

/// A CI target is looked for in the repository the command runs in, from a
/// detached checkout too, and only one can be named.
#[test]
fn ci_watch_names_a_target_from_a_detached_checkout() {
    let mut chasm = Chasm::prepare("ci-target", 1);
    let gh = chasm.home.path().join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             *runs/5/attempts/1/jobs*) echo '{{\"total_count\":0,\"jobs\":[]}}';;\n\
             *repos/acme/widget/actions/runs/5) echo '{{\"name\":\"CI\",\"run_attempt\":1,\
             \"status\":\"queued\",\"head_sha\":\"{}\",\"check_suite_node_id\":\"CS\"}}';;\n\
             *) echo 'gh: Not Found (HTTP 404)' >&2; exit 1;;\nesac\n",
            "a".repeat(40)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    chasm.vars.push(("CHASM_GH_BIN", gh.into()));
    chasm.up();
    // The session's own project has no GitHub remote; this clone does.
    let release = chasm.home.path().join("release");
    for args in [
        &["clone", "-q", "proj", "release"][..],
        &["-C", "release", "checkout", "-q", "--detach"],
        &[
            "-C",
            "release",
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/widget",
        ],
    ] {
        let git = Command::new("git")
            .current_dir(chasm.home.path())
            .args(args)
            .status();
        assert!(git.unwrap().success(), "{args:?}");
    }
    chasm.ok(&["agent", "new", "--wait", "--timeout", "60s", "done first"]);
    let id = &ids(&chasm)[0];
    let watch = |args: &[&str]| {
        let args = [&["agent", "ci", "watch"], args].concat();
        chasm
            .command(&args)
            .current_dir(&release)
            .env("CHASM_SESSION", id)
            .output()
            .unwrap()
    };
    let out = watch(&["--run", "5"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("https://github.com/acme/widget/actions/runs/5"));
    let out = watch(&["--run", "6"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("no workflow run 6 in"),
        "{}",
        text(&out)
    );
    for args in [
        &["--run", "x"][..],
        &["--run", "5", "--tag", "v1"],
        &["--branch", "a", "--tag", "v1"],
    ] {
        assert_eq!(watch(args).status.code(), Some(2), "{args:?}");
    }
}

/// An agent that moves itself does so when its turn ends, and goes on in the
/// new worktree by itself; anyone else's moves at once when it is idle.
#[test]
fn an_agent_moves_itself_when_its_turn_ends_and_goes_on_there() {
    let mut chasm = Chasm::prepare("move", 3);
    // Where the fake keeps the transcript it goes on from.
    let config = chasm.fake.path().as_os_str().to_owned();
    chasm.vars.push(("CLAUDE_CONFIG_DIR", config));
    chasm.up();
    let wait = ["--wait", "--timeout", "60s"];
    let out = chasm.run(&[&["agent", "new"][..], &wait, &["approval please"]].concat());
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let id = chasm.sessions().lines().next().unwrap().to_owned();

    // Outside an agent, whom to move must be said.
    let out = chasm.run(&["agent", "move", "--branch", "topic"]);
    assert!(text(&out).contains("name the agent to move"), "{out:?}");
    let own = |args: &[&str]| {
        let out = chasm
            .command(&[&["agent", "move"], args].concat())
            .env("CHASM_SESSION", &id)
            .output()
            .unwrap();
        (out.status.success(), text(&out))
    };
    let (ok, said) = own(&["--worktree", "proj"]);
    assert!(
        !ok && said.contains("can't move it: it is in that worktree already"),
        "{said}"
    );
    let (ok, said) = own(&["--worktree", "proj", "--with-changes"]);
    assert!(!ok && said.contains("cannot be used with"), "{said}");
    let (ok, said) = own(&["--branch", "topic"]);
    assert!(
        ok && said.contains("you move to topic when this turn ends"),
        "{said}"
    );
    assert_eq!(worktrees(&chasm, &[])[0].0, "proj");

    chasm.ok(&["agent", "approve", &id]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while chasm.sessions().lines().filter(|s| *s == id).count() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "it didn't go on: {}",
            text(&chasm.run(&["agent", "read", &id, "--turns", "9"]))
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = chasm.run(&["agent", "wait", "topic", "--timeout", "60s"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    let out = chasm.ok(&["agent", "move", "topic", "--worktree", "proj"]);
    assert!(out.starts_with("moved topic to "), "{out}");
    assert!(out.trim_end().ends_with(", as proj"), "{out}");
    assert_eq!(worktrees(&chasm, &[])[0].0, "proj");
}

#[test]
fn codex_async_questions_show_in_list_and_read_and_take_answer() {
    let mut chasm = Chasm::prepare("codex-async-q", 1);
    let dirs = chasm.fake_harnesses();
    let (_, codex_dir) = dirs.iter().find(|(name, _)| *name == "codex").unwrap();
    std::fs::write(
        codex_dir.join("script-0"),
        include_str!("../../chasm-daemon/tests/daemon/async-questions.ndjson"),
    )
    .unwrap();
    chasm.up();

    let parent_out = chasm.ok(&["agent", "new", "done parent"]);
    let parent = started(&parent_out);
    wait_agent(&chasm, &parent, 0);
    let parent_id = ids(&chasm)[0].clone();

    // Parent starts a Codex worker; Turn 1 asks Q1 ("Which accent?") and ends.
    let new_worker = chasm
        .command(&[
            "agent",
            "new",
            "--harness",
            "codex",
            "Choose an accent colour",
        ])
        .env("CHASM_SESSION", &parent_id)
        .output()
        .unwrap();
    assert!(new_worker.status.success(), "{}", text(&new_worker));
    let worker = started(&String::from_utf8_lossy(&new_worker.stdout));

    let wait_for = |why: &str, mut cond: Box<dyn FnMut() -> bool>| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {why}:\nlist:\n{}\nread:\n{}",
                chasm.ok(&["agent", "list"]),
                chasm.ok(&["agent", "read", &worker]),
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };

    wait_for(
        "Q1 shown in read and list after turn 1 ends",
        Box::new(|| {
            let list = chasm.ok(&["agent", "list"]);
            let read = chasm.ok(&["agent", "read", &worker]);
            list.contains("needs you: question")
                && read.contains("[1] question: Which accent?")
                && read.contains("2) Blue")
        }),
    );

    // Parent answers Q1 by option number after Turn 1 ended.
    let answer_1 = chasm
        .command(&["agent", "answer", &worker, "2"])
        .env("CHASM_SESSION", &parent_id)
        .output()
        .unwrap();
    assert!(answer_1.status.success(), "{}", text(&answer_1));
    assert!(String::from_utf8_lossy(&answer_1.stdout).contains("answered"));

    // Turn 2 asks Q2 ("Any notes?") while still working.
    wait_for(
        "Q2 shown while working in list and read",
        Box::new(|| {
            let list = chasm.ok(&["agent", "list"]);
            let read = chasm.ok(&["agent", "read", &worker]);
            list.contains("· question") && read.contains("[1] question: Any notes?")
        }),
    );

    // Parent answers Q2 with free text while Turn 2 is running.
    let answer_2 = chasm
        .command(&["agent", "answer", &worker, "Keep it light."])
        .env("CHASM_SESSION", &parent_id)
        .output()
        .unwrap();
    assert!(answer_2.status.success(), "{}", text(&answer_2));

    // Answering again is refused.
    let second = chasm
        .command(&["agent", "answer", &worker, "Too late."])
        .env("CHASM_SESSION", &parent_id)
        .output()
        .unwrap();
    assert!(!second.status.success(), "{}", text(&second));

    wait_agent(&chasm, &worker, 0);
    let read = chasm.ok(&["agent", "read", &worker]);
    assert!(read.contains("Updated the palette."), "{read}");
    assert!(!read.contains("[1] question"), "{read}");
}
