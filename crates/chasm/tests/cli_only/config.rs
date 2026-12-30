//! `chasm config` reads the file named by `CHASM_CONFIG` for its channel.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use crate::support;

use support::chasm_bin;

fn chasm_config(file: &Path, args: &[&str]) -> Output {
    Command::new(chasm_bin())
        .arg("config")
        .args(args)
        .env("CHASM_CHANNEL", "test-config")
        .env("CHASM_CONFIG", file)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

#[test]
fn check_prints_problems_and_fails_on_errors() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yaml");
    let shown = file.display();

    let out = chasm_config(&file, &["check"]);
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        format!("{shown}: no such file; every setting has its default\n")
    );

    fs::write(&file, "editr: zed\n").unwrap();
    let out = chasm_config(&file, &["check"]);
    assert!(out.status.success(), "a warning isn't an error");
    assert_eq!(
        stdout(&out),
        format!("{shown}:1: warning: editr: unknown key\n")
    );

    fs::write(&file, "retention:\n  keep: soon\n").unwrap();
    let out = chasm_config(&file, &["check"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stdout(&out),
        format!(
            "{shown}:2: retention.keep: expected a duration like 7d, 10m or 30s, not \"soon\"\n"
        )
    );
}

/// chasmd counts the rows a profile the checked file lacks owns.
#[test]
fn check_and_edit_warn_of_rows_owned_by_a_profile_the_file_lacks() {
    let chasm = support::Chasm::prepare("owners", 0);
    let file = chasm.home.path().join("config.yaml");
    fs::write(&file, "profiles:\n  work: {}\n  gone: {}\n").unwrap();
    let run = |args: &[&str]| {
        chasm
            .command(args)
            .env("CHASM_CONFIG", &file)
            .env_remove("VISUAL")
            .env("EDITOR", "true")
            .output()
            .unwrap()
    };
    let notes = chasm.home.path().join("notes");
    fs::create_dir(&notes).unwrap();
    for args in [
        &["ctl", "start"][..],
        &["ctl", "profile", "place", notes.to_str().unwrap(), "gone"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", support::text(&out));
    }
    fs::write(&file, "profiles:\n  work: {}\n").unwrap();
    for args in [&["config", "check"][..], &["config", "edit"]] {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: a warning isn't an error");
        let text = stdout(&out);
        assert!(
            text.contains("warning: ") && text.contains("gone"),
            "{args:?}: {text}"
        );
    }
}

#[test]
fn import_is_exclusive_and_project_inspection_never_runs_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap()
            .success()
    );
    let run = |args: &[&str]| {
        Command::new(chasm_bin())
            .arg("config")
            .args(args)
            .current_dir(dir)
            .env("HOME", dir)
            .env("CHASM_CHANNEL", "test-config")
            .env("XDG_CONFIG_HOME", dir)
            .env("CHASM_CONFIG", dir.join("personal"))
            .output()
            .unwrap()
    };
    let legacy = dir.join(".workmux.yaml");
    let native = dir.join(".chasm.yaml");
    let text = "post_create: ['touch ran', 'echo $WM_HANDLE']\nworktree_prefix: personal\n";
    fs::write(&legacy, text).unwrap();
    assert!(stdout(&run(&["import", "workmux"])).contains("CHASM_HANDLE"));
    assert!(!native.exists());
    let write = || run(&["import", "workmux", "--write"]);
    let out = write();
    assert!(out.status.success(), "{out:?}");
    assert!(!fs::read_to_string(&native).unwrap().contains("personal"));
    assert!(stdout(&run(&["show", "--project"])).contains(".chasm.yaml"));
    assert!(run(&["check", "--project"]).status.success());
    fs::write(&native, "ci: {notify_success: yes}").unwrap();
    assert!(!run(&["check", "--project"]).status.success());
    assert!(!write().status.success());
    assert_eq!(
        fs::read_to_string(&native).unwrap(),
        "ci: {notify_success: yes}"
    );
    assert_eq!(fs::read_to_string(&legacy).unwrap(), text);
    fs::remove_file(&native).unwrap();
    fs::write(legacy, "merge_strategy: squash").unwrap();
    assert!(!write().status.success());
    assert!(!native.exists() && !dir.join("ran").exists());
}
