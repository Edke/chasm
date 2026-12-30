//! Personal workspace workflows on an isolated channel.
use crate::support;
use serde_json::Value;
use support::{Chasm, text};

fn rows(g: &Chasm) -> Vec<Value> {
    g.ok(&["pane", "list", "--json"])
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}
fn id(g: &Chasm, args: &[&str]) -> String {
    g.ok(args).trim().to_owned()
}
fn fails(g: &Chasm, args: &[&str], status: i32) {
    let out = g.run(args);
    assert_eq!(out.status.code(), Some(status), "{}", text(&out));
    assert!(out.stdout.is_empty(), "{}", text(&out));
}

#[test]
fn nested_panes_keep_identity_selection_and_names() {
    let g = Chasm::start("panes", 0);
    fails(&g, &["pane", "find", "--name", "dev"], 3);
    fails(&g, &["pane", "find", "--name", " "], 2);
    let chat = id(&g, &["pane", "new", "--new-agent", "--focus"]);
    let server = id(
        &g,
        &[
            "pane",
            "split",
            "right",
            "--name",
            " dev ",
            "--pane",
            &chat,
            "--command",
            "exec sleep 90",
            "--size",
            "35%",
        ],
    );
    g.ok(&["pane", "zoom", &chat]);
    let logs = id(
        &g,
        &[
            "pane",
            "split",
            "down",
            "--pane",
            &server,
            "--name",
            "logs",
            "--command",
            "exec sleep 90",
        ],
    );
    let start = rows(&g);
    assert_eq!(start.len(), 3);
    let list = g.ok(&["pane", "list"]);
    assert!(list.starts_with(&format!(
        "Window {} (active tab)",
        start[0]["window"].as_str().unwrap()
    )));
    assert_eq!(
        list.lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["PANE", "SELECTED", "KIND", "STATE", "NAME"]
    );
    assert!(list.contains(&format!("{chat}  yes")));
    assert!(list.contains(&format!("{server}  -")));
    assert_eq!(start[0]["selected"], true);
    assert_eq!(start[0]["zoomed"], true);
    assert_eq!(start[0]["active_worktree"], true);
    assert_eq!(start[2]["path"][0]["ratio"], 650);
    assert_eq!(start[2]["path"][1]["side"], "second");
    assert_eq!(
        id(&g, &["pane", "find", "--name", "dev", "--kind", "command"]),
        server
    );
    assert_eq!(id(&g, &["pane", "neighbor", &logs, "up"]), server);
    fails(&g, &["pane", "neighbor", &logs, "down"], 3);
    g.ok(&["pane", "unzoom", &chat]);
    g.ok(&["pane", "resize", &logs, "--height", "40%"]);
    g.ok(&["pane", "resize", &chat, "--width", "30%"]);
    let resized = rows(&g);
    assert_eq!(resized[1]["path"][0]["ratio"], 300);
    assert_eq!(resized[1]["path"][1]["ratio"], 600);
    g.ok(&["pane", "swap", &chat, &server]);
    g.ok(&["pane", "rotate", &chat, "--back"]);
    g.ok(&["pane", "rename", &logs, "dev"]);
    let duplicate = ["pane", "find", "--name", "dev"];
    fails(&g, &duplicate, 4);
    let error = String::from_utf8(g.run(&duplicate).stderr).unwrap();
    assert!(
        error.contains("2 panes named “dev”") && error.contains(&server) && error.contains(&logs)
    );
    g.ok(&["pane", "rename", &logs, "server\nother"]);
    assert!(g.ok(&["pane", "list"]).contains("server\\nother"));
    assert!(rows(&g).iter().any(|r| r["name"] == "server\nother"));
    g.ok(&["pane", "rename", &logs, "--clear"]);
    g.ok(&["pane", "move", &server, "--new-tab", "--focus"]);
    let moved = rows(&g);
    assert_eq!(moved[2]["terminal"], start[1]["terminal"]);
    assert_eq!(moved[2]["name"], "dev");
    assert_eq!(moved[2]["active_tab"], true);
    fails(
        &g,
        &[
            "pane",
            "find",
            "--name",
            "dev",
            "--window",
            start[0]["window"].as_str().unwrap(),
        ],
        3,
    );
    g.ok(&["pane", "move", &server, "--beside", &chat, "--side", "left"]);
    g.ok(&["pane", "focus", &chat]);
    assert!(rows(&g).iter().all(|r| r["window"] == start[0]["window"]));
    fails(
        &g,
        &[
            "pane",
            "new",
            "--terminal",
            start[1]["terminal"].as_str().unwrap(),
        ],
        1,
    );
    for p in [&server, &logs, &chat] {
        g.ok(&["pane", "close", p]);
    }
    assert!(rows(&g).is_empty());
    fails(&g, &["pane", "split", "right", "--pane", &chat], 1);
    fails(&g, &["pane", "replace", "--here", "--new-agent"], 1);
}

/// An agent knows its terminals by their IDs, and its own pane only by its
/// session.
#[test]
fn a_running_terminal_moves_from_its_tab_beside_the_callers_chat() {
    let g = Chasm::start("move-pane", 0);
    let chat: Value =
        serde_json::from_str(&g.ok(&["pane", "new", "--new-agent", "--json"])).unwrap();
    let made: Value = serde_json::from_str(&g.ok(&[
        "terminal",
        "create",
        "--json",
        "--command",
        "i=0; while :; do i=$((i+1)); echo count-$i; sleep 0.1; done",
    ]))
    .unwrap();
    let terminal = made["terminal"].as_str().unwrap();
    let own = |var: &str, value: &Value, args: &[&str]| {
        g.command(args)
            .env_remove("CHASM_PANE")
            .env(var, value.as_str().unwrap())
            .output()
            .unwrap()
    };
    let count = || {
        g.ok(&["terminal", "read", terminal])
            .lines()
            .filter_map(|l| l.trim().strip_prefix("count-")?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
    };
    let counts_past = |n: u32| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while count() <= n {
            assert!(std::time::Instant::now() < deadline, "stuck at {n}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    counts_past(0);
    // The output can be read before chasmd has attached to the run, which
    // shows as starting until then.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let tabs = loop {
        let tabs = rows(&g);
        if tabs[1]["state"] == "running" {
            break tabs;
        }
        assert!(std::time::Instant::now() < deadline, "{tabs:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_ne!(tabs[0]["window"], tabs[1]["window"]);

    let to_chat = ["pane", "move", terminal, "--side", "down", "--size", "30%"];
    let out = g
        .command(&to_chat)
        .env_remove("CHASM_PANE")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("pass --beside"), "{}", text(&out));
    let unknown = "01JEB6Q9X1Y2Z3A4B5C6D7E8F8";
    let out = own(
        "CHASM_SESSION",
        &chat["session"],
        &["pane", "move", unknown, "--side", "down"],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("no pane or terminal {unknown}")),
        "{}",
        text(&out)
    );
    fails(&g, &["pane", "move", terminal], 2);
    fails(
        &g,
        &["pane", "move", terminal, "--new-tab", "--side", "up"],
        2,
    );
    assert_eq!(rows(&g), tabs);

    let before = count();
    let out = own("CHASM_SESSION", &chat["session"], &to_chat);
    assert!(out.status.success(), "{}", text(&out));
    let split = rows(&g);
    assert_eq!(split.len(), 2);
    assert!(split.iter().all(|r| r["window"] == chat["window"]));
    assert_eq!(split[1]["pane"], made["pane"]);
    assert_eq!(split[1]["terminal"], made["terminal"]);
    assert_eq!(split[1]["run"], made["run"]);
    assert_eq!(split[1]["path"][0]["axis"], "vertical");
    assert_eq!(split[1]["path"][0]["side"], "second");
    assert_eq!(split[1]["path"][0]["ratio"], 700);
    counts_past(before);

    g.ok(&["pane", "move", terminal, "--new-tab"]);
    assert_ne!(rows(&g)[1]["window"], chat["window"]);
    let out = own(
        "CHASM_PANE",
        &chat["pane"],
        &["pane", "move", terminal, "--side", "left"],
    );
    assert!(out.status.success(), "{}", text(&out));
    let split = rows(&g);
    assert_eq!(split[0]["pane"], made["pane"]);
    assert_eq!(split[1]["window"], split[0]["window"]);
}

#[test]
fn replace_in_a_real_pty_keeps_the_shell_and_its_job() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let mut g = Chasm::prepare("replace", 0);
    let shell = g.home.path().join("test-shell");
    fs::write(
        &shell,
        r#"#!/bin/sh
echo original-scrollback
sleep 90 &
job=$!
echo "$$ $job" >before
CHASM_RUN_ID=invalid chasm pane replace --here --new-agent 2>invalid && exit 1
chasm pane replace --here --new-agent --harness codex 2>missing && exit 1
chasm pane replace --here --new-agent --json </dev/null >reply 2>error || exit 1
kill -0 "$job" && echo "$$ $job" >after
wait
"#,
    )
    .unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
    let config = g.home.path().join("config.yaml");
    fs::write(
        &config,
        format!("terminal:\n  shell: {}\n", shell.display()),
    )
    .unwrap();
    g.vars.push(("CHASM_CONFIG", config.into()));
    g.vars
        .push(("CHASM_CODEX_BIN", g.home.path().join("no-codex").into()));
    fixture_cli(&mut g);
    g.up();
    let chat = id(&g, &["pane", "new", "--new-agent"]);
    let shell = id(
        &g,
        &[
            "pane", "split", "right", "--pane", &chat, "--focus", "--size", "35%", "--name", "old",
        ],
    );
    let file = |s: &str| fs::read_to_string(g.repo.join(s)).unwrap_or_default();
    // The shell starts the CLI three times, which a loaded CI machine can
    // take seconds over.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while file("after").is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    let panes = rows(&g);
    assert!(
        !file("after").is_empty(),
        "before: {:?}, invalid: {:?}, missing: {:?}, reply: {:?}, error: {:?}, panes: {panes:?}",
        file("before"),
        file("invalid"),
        file("missing"),
        file("reply"),
        file("error"),
    );
    assert_eq!(file("before"), file("after"));
    assert!(
        file("missing").to_lowercase().contains("codex"),
        "{}",
        file("missing")
    );
    assert!(!file("missing").contains("HarnessUnavailable"));
    assert!(!file("invalid").is_empty());
    let reply: Value = serde_json::from_str(&file("reply")).unwrap();
    assert_eq!(panes.len(), 3);
    assert_eq!(panes[0]["pane"], chat);
    assert_eq!(panes[1]["pane"], reply["pane"]);
    assert_eq!(panes[1]["selected"], true);
    assert_eq!(panes[1]["path"][0]["ratio"], 650);
    assert_eq!(panes[2]["pane"], shell);
    assert_eq!(panes[2]["window"], reply["shell_window"]);
    assert_eq!(panes[2]["name"], "old");
    assert_eq!(panes[2]["state"], "running");
    assert_eq!(panes[2]["active_tab"], false);
}

fn fixture_cli(g: &mut Chasm) {
    let cli = g.home.path().join("chasm");
    std::os::unix::fs::symlink(support::chasm_bin(), &cli).unwrap();
    g.vars.push(("CHASM_CLI_BIN", cli.into()));
}

#[test]
fn personal_script_reenters_chasmd_and_reuses_panes() {
    use chasm_client::ctl::{Request, Response, request};
    use chasm_core::channel::{Channel, ChannelPaths};
    use chasm_protocol::{layout::Binding, pane::Launch};
    use std::os::unix::fs::MetadataExt;
    let mut g = Chasm::prepare("shortcut", 0);
    fixture_cli(&mut g);
    let config = g.home.path().join("config.yaml");
    let script = r#"test -z "$CHASM_SESSION" && test -n "$CHASM_CHAT" || exit 9
find_or_start() {
    chasm pane find --name "$1" --kind command && return 0
    status=$?
    if [ "$status" != 3 ]; then return "$status"; fi
    chasm pane split "$3" --name "$1" --pane "$2" --command 'exec sleep 90'
}
server=$(find_or_start dev-server "$CHASM_PANE" right) || exit 10
find_or_start dev-logs "$server" down"#;
    let def = chasm_config::Script {
        title: "dev".into(),
        command: "exec /bin/sh './my script'".into(),
    };
    std::fs::write(g.repo.join("my script"), script).unwrap();
    std::fs::write(
        &config,
        format!(
            "terminal:\n  shell: /bin/sh\nscripts:\n  dev:\n    command: {}\n",
            def.command
        ),
    )
    .unwrap();
    g.vars.push(("CHASM_CONFIG", config.into()));
    g.up();
    let paths = ChannelPaths::new(
        Channel::parse(&g.channel).unwrap(),
        g.home.path(),
        g.home.path().metadata().unwrap().uid(),
    );
    let chat = id(&g, &["pane", "new", "--new-agent", "--focus"]);
    let first = rows(&g).remove(0);
    let call = Launch {
        name: "dev".into(),
        expected: def,
        profile: chasm_config::IMPLICIT_PROFILE.into(),
        worktree: serde_json::from_value(first["worktree"].clone()).unwrap(),
        window: first["window"].as_str().unwrap().parse().unwrap(),
        pane: chat.parse().unwrap(),
        binding: Binding::Agent {
            session: first["session"].as_str().unwrap().parse().unwrap(),
        },
    };
    let run = |call: &Launch| request(&paths, &Request::RunScript(Box::new(call.clone()))).unwrap();
    let mut stale = call.clone();
    stale.expected.command = "touch untrusted".into();
    assert!(matches!(run(&stale), Response::Error(_)));
    assert!(!g.repo.join("untrusted").exists());
    // The app of another machine brings its own definition, run in the
    // worktree with the pane's variables.
    let mut given = call.clone();
    given.name = "elsewhere".into();
    given.expected.command = r#"echo "$PWD $CHASM_PANE" > given"#.into();
    let fetch = |call: &Launch| {
        let request = serde_json::json!({ "RunScript": { "call": call } }).to_string();
        let out = g.run(&["ctl", "fetch", &request]);
        String::from_utf8(out.stdout).unwrap()
    };
    let answer: Value = serde_json::from_str(&fetch(&given)).unwrap();
    assert_eq!(answer, serde_json::json!({ "RunScript": {} }));
    let wrote = std::fs::read_to_string(g.repo.join("given")).unwrap();
    assert_eq!(wrote.trim(), format!("{} {chat}", given.worktree.path));
    std::fs::remove_file(g.repo.join("given")).unwrap();
    given.expected.command = "echo no such thing >&2; exit 9".into();
    let failed = fetch(&given);
    assert!(
        failed.contains("exited with status 9 — no such thing"),
        "{failed}"
    );
    assert_eq!(run(&call), Response::Done);
    let before = rows(&g);
    assert_eq!(before.len(), 3);
    assert_eq!(before[0]["selected"], true);
    assert_eq!(before[2]["name"], "dev-logs");
    assert_eq!(run(&call), Response::Done);
    assert_eq!(rows(&g).len(), 3);
    g.ok(&["pane", "close", before[2]["pane"].as_str().unwrap()]);
    assert_eq!(run(&call), Response::Done);
    let after = rows(&g);
    assert_eq!(after[1]["pane"], before[1]["pane"]);
    assert_ne!(after[2]["pane"], before[2]["pane"]);
    g.ok(&["pane", "close", &chat]);
    assert!(matches!(run(&call), Response::Error(_)));
}

#[test]
fn scripts_can_swap_back_and_racing_lookups_report_ambiguity() {
    let mut g = Chasm::prepare("race-pane", 0);
    fixture_cli(&mut g);
    g.up();
    let chat = id(&g, &["pane", "new", "--new-agent", "--focus"]);
    let run = |script: &str| {
        std::process::Command::new("/bin/bash")
            .current_dir(&g.repo)
            .env("HOME", g.home.path())
            .env("CHASM_CHANNEL", &g.channel)
            .env("CHASM_PANE", &chat)
            .env("CHASM_WORKTREE", &g.repo)
            .env_remove("CHASM_SESSION")
            .env("PATH", format!("{}:/bin:/usr/bin", g.home.path().display()))
            .args(["-ec", script])
            .output()
            .unwrap()
    };
    let swapped = run(r#"chat=$CHASM_PANE
shell=$(chasm pane split right --pane "$chat" --name scratch --focus)
chasm pane swap "$chat" "$shell"
chasm pane focus "$chat""#);
    assert!(swapped.status.success(), "{}", text(&swapped));
    let after = rows(&g);
    assert_eq!(after[1]["pane"], chat);
    assert_eq!(after[1]["selected"], true);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                let miss = run("chasm pane find --name same");
                barrier.wait();
                assert_eq!(miss.status.code(), Some(3));
                let made = run("chasm pane split down --name same --new-agent");
                assert!(made.status.success(), "{}", text(&made));
            });
        }
    });
    fails(&g, &["pane", "find", "--name", "same"], 4);
    let other = g.home.path().join("other project");
    assert!(
        std::process::Command::new("git")
            .current_dir(&g.repo)
            .args(["worktree", "add", "-q", "-b", "other"])
            .arg(&other)
            .status()
            .unwrap()
            .success()
    );
    let path = other.to_str().unwrap();
    fails(
        &g,
        &["pane", "find", "--worktree", path, "--name", "same"],
        3,
    );
    fails(&g, &["pane", "focus", "--worktree", path, &chat], 1);
    let other_chat = id(
        &g,
        &["pane", "new", "--worktree", path, "--new-agent", "--focus"],
    );
    assert_ne!(other_chat, chat);
    assert_eq!(rows(&g)[0]["active_worktree"], false);
    g.ok(&["pane", "focus", &chat]);
    assert_eq!(rows(&g)[0]["active_worktree"], true);
}
