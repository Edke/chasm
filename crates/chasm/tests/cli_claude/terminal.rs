//! `chasm terminal create` against a live chasmd.

use crate::support;

use std::process::Stdio;
use std::time::{Duration, Instant};

use chasm_protocol::layout::{Axis, Binding, Node, WorktreeLayout};
use support::{Chasm, text};

/// The layout of the repository's main checkout.
fn layout(chasm: &Chasm) -> WorktreeLayout {
    let snapshot: serde_json::Value =
        serde_json::from_str(&chasm.ok(&["ctl", "layout", "show"])).unwrap();
    snapshot["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row.get("WorktreeLayout"))
        .map(|l| serde_json::from_value::<WorktreeLayout>(l.clone()).unwrap())
        .find(|l| l.worktree.path.ends_with("/proj"))
        .unwrap()
}

#[test]
fn create_splits_the_callers_chat_and_close_restores_it() {
    let chasm = Chasm::start("split", 0);
    let help = chasm.ok(&["terminal", "create", "--help"]);
    assert!(
        help.contains("--split right") && help.contains("CHASM_SESSION"),
        "{help}"
    );
    chasm.ok(&[
        "ctl",
        "layout",
        "place",
        ".",
        "--new-agent",
        "--name",
        "Chat",
    ]);
    let before = layout(&chasm);
    let chat = &before.windows[0];
    let Binding::Agent { session } = before.bindings()[0] else {
        panic!()
    };
    let out = chasm
        .command(&[
            "terminal",
            "create",
            "--split",
            "right",
            "--name",
            "Server",
            "--command",
            "exec sleep 60",
            "--json",
        ])
        .env("CHASM_SESSION", session.to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let ids: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let after = layout(&chasm);
    assert_eq!(after.windows.len(), 1);
    let window = after.window(chat.id).unwrap();
    assert_eq!(ids["window"], chat.id.to_string());
    assert_eq!(window.name, chat.name);
    assert_eq!(window.selected, chat.selected);
    let Node::Split {
        axis: Axis::LeftRight,
        first,
        second,
        ..
    } = &window.root
    else {
        panic!()
    };
    assert_eq!(**first, chat.root);
    let id = ids["terminal"].as_str().unwrap();
    assert_eq!(
        **second,
        Node::leaf(
            ids["pane"].as_str().unwrap().parse().unwrap(),
            Binding::Terminal {
                terminal: id.parse().unwrap()
            },
        )
    );
    assert!(chasm.ok(&["terminal", "list"]).contains("Server"));
    chasm.ok(&["terminal", "close", id]);
    assert_eq!(layout(&chasm).windows, before.windows);

    let out = chasm
        .command(&[
            "terminal",
            "create",
            "--split",
            "up",
            "--wait",
            "--command",
            "echo ok",
        ])
        .env("CHASM_SESSION", session.to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(out.stdout, b"ok\n");
    let after = layout(&chasm);
    assert!(
        matches!(&after.windows[0].root, Node::Split { axis: Axis::TopBottom, second, .. } if **second == chat.root)
    );
}

#[test]
fn split_never_falls_back_to_the_selected_pane_or_a_new_tab() {
    let chasm = Chasm::start("no-split", 0);
    chasm.ok(&["ctl", "layout", "place", ".", "--new-agent"]);
    let before = layout(&chasm);
    for session in [None, Some("bad"), Some("01JEB6R2A1B2C3D4E5F6G7H8J0")] {
        let mut cmd = chasm.command(&[
            "terminal",
            "create",
            "--split",
            "right",
            "--command",
            "exec sleep 60",
        ]);
        if let Some(session) = session {
            cmd.env("CHASM_SESSION", session);
        }
        let out = cmd.output().unwrap();
        assert!(
            !out.status.success() && text(&out).contains("--split"),
            "{}",
            text(&out)
        );
    }
    assert_eq!(layout(&chasm), before);
    assert!(chasm.ok(&["terminal", "list"]).is_empty());

    // Nor beside a chat of another worktree than the one asked for.
    let Binding::Agent { session } = before.bindings()[0] else {
        panic!()
    };
    let other = chasm.home.path().join("other");
    let path = other.to_str().unwrap();
    assert!(
        std::process::Command::new("git")
            .current_dir(&chasm.repo)
            .args(["worktree", "add", "-q", path])
            .status()
            .unwrap()
            .success()
    );
    chasm.ok(&["ctl", "layout", "place", path, "--new-agent"]);
    let snapshot = || chasm.ok(&["ctl", "layout", "show"]);
    let shown = snapshot();
    let out = chasm
        .command(&[
            "terminal",
            "create",
            "--split",
            "down",
            "--worktree",
            path,
            "--command",
            "touch started",
            "--wait",
        ])
        .env("CHASM_SESSION", session.to_string())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out));
    assert!(text(&out).contains("--split"), "{}", text(&out));
    assert_eq!(snapshot(), shown);
    assert!(chasm.ok(&["terminal", "list", "--all"]).is_empty());
    assert!(!other.join("started").exists());

    chasm.ok(&[
        "terminal",
        "create",
        "--command",
        "true",
        "--remain-on-exit",
    ]);
    let after = layout(&chasm);
    assert_eq!(after.windows.len(), 2);
    assert_eq!(after.windows[0], before.windows[0]);
    assert_eq!(after.active, before.active);
}

fn wait(chasm: &Chasm, command: &str, more: &[&str]) -> std::process::Output {
    let mut args = vec!["terminal", "create", "--wait", "--command", command];
    args.extend(more);
    chasm.run(&args)
}

#[test]
fn create_wait_prints_the_output_and_exits_with_the_command_s_code() {
    let chasm = Chasm::start("wait", 0);
    // Started first, so that the rest runs while its timeout runs out.
    let mut timing_out = chasm.command(&[
        "terminal",
        "create",
        "--wait",
        "--command",
        "echo begun; sleep 60",
        "--timeout",
        "1s",
    ]);
    let started = Instant::now();
    let timing_out = timing_out
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let out = wait(&chasm, "echo out; echo err >&2; exit 7", &[]);
    assert_eq!(out.status.code(), Some(7), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "out\nerr\n");
    // No output is no output, not an error.
    let out = wait(&chasm, "true", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(out.stdout.is_empty(), "{}", text(&out));
    assert!(out.stderr.is_empty(), "{}", text(&out));
    // A signal that ends it gives 128 plus its number.
    let out = wait(&chasm, "kill -TERM $$", &[]);
    assert_eq!(out.status.code(), Some(128 + 15), "{}", text(&out));

    // 125 says that output was lost.
    // The command ends the `tee` capturing its output, a sibling under the
    // wrapper that is its shell's grandparent.
    let out = wait(
        &chasm,
        "echo one; w=$(ps -o ppid= -p $PPID | tr -d ' '); pkill -x -P \"$w\" tee; \
         sleep 0.2; echo two; exit 0",
        &[],
    );
    assert_eq!(out.status.code(), Some(125), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("output was lost"), "{stderr}");

    // At its timeout it gives up with 124 and the output so far.
    let out = timing_out.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", text(&out));
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "begun\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("timed out"), "{stderr}");
    assert!(stderr.contains("is still running"), "{stderr}");
}

#[test]
fn read_prints_screen_scrollback_json_and_exited_terminals() {
    let chasm = Chasm::start("read", 0);

    // Running terminal producing > 1 screen of output.
    let created: serde_json::Value = serde_json::from_str(&chasm.ok(&[
        "terminal",
        "create",
        "--name",
        "Logs",
        "--command",
        "i=1; while [ $i -le 120 ]; do echo \"row-$i\"; i=$((i+1)); done; exec sleep 60",
        "--json",
    ]))
    .unwrap();
    let id = created["terminal"].as_str().unwrap();

    // Wait until the loop has printed row-120.
    let deadline = Instant::now() + Duration::from_secs(20);
    let screen = loop {
        let out = chasm.ok(&["terminal", "read", id, "--lines", "0"]);
        if out.contains("row-120") {
            break out;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for output: {out:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // Visible screen only (--lines 0) does not include scrolled-off row-1.
    assert!(!screen.contains("row-1\n"), "{screen}");
    assert!(
        !screen.ends_with("\n\n"),
        "trailing blank lines trimmed: {screen:?}"
    );

    // Default (--lines 200) includes all 120 rows across scrollback and screen.
    let full = chasm.ok(&["terminal", "read", id]);
    assert!(full.contains("row-1\n"), "{full}");
    assert!(full.contains("row-120\n"), "{full}");
    assert_eq!(full.lines().filter(|&l| l == "row-100").count(), 1);

    // Bounded scrollback (--lines 10).
    let small = chasm.ok(&["terminal", "read", id, "--lines", "10"]);
    assert!(small.contains("row-120"), "{small}");
    assert!(!small.contains("row-1\n"), "{small}");

    // JSON output carries metadata and text.
    let json: serde_json::Value =
        serde_json::from_str(&chasm.ok(&["terminal", "read", id, "--lines", "15", "--json"]))
            .unwrap();
    assert_eq!(json["terminal"], id);
    assert_eq!(json["run"], 1);
    assert_eq!(json["alt_screen"], false);
    assert_eq!(json["scrollback_read"], 15);
    assert!(json["scrollback_total"].as_u64().unwrap() >= 90);
    assert!(json["text"].as_str().unwrap().contains("row-120"));

    chasm.ok(&["terminal", "close", id]);

    // Exited terminal with --remain-on-exit still returns its last screen.
    let exited: serde_json::Value = serde_json::from_str(&chasm.ok(&[
        "terminal",
        "create",
        "--remain-on-exit",
        "--command",
        "echo finished-marker",
        "--json",
    ]))
    .unwrap();
    let exited_id = exited["terminal"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let list = chasm.ok(&["terminal", "list"]);
        if list
            .lines()
            .any(|l| l.starts_with(exited_id) && l.contains("exited 0"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "terminal never exited: {list}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = chasm.ok(&["terminal", "read", exited_id]);
    assert!(out.contains("finished-marker"), "{out:?}");

    // Unknown terminal ID fails cleanly.
    let missing = chasm.run(&["terminal", "read", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]);
    assert!(!missing.status.success(), "{}", text(&missing));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("no terminal"),
        "{}",
        text(&missing)
    );
}
