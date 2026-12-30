//! What `chasm statusbar` does without a chasmd.

use crate::support;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{chasm_bin, text};

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(chasm_bin());
    cmd.args(args)
        .env("HOME", home)
        .env("CHASM_CHANNEL", format!("test-bar-{}", std::process::id()))
        .env("CHASM_CONFIG", home.join("conf/config.yaml"))
        .env_remove("CHASM_SESSION");
    cmd
}

fn check(home: &Path, line: &str) -> Output {
    let mut child = command(home, &["statusbar", "check", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(line.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn a_line_is_checked_without_a_program() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("conf/statusbar");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("leaf.svg"), "<svg/>").unwrap();

    let line =
        "{\"bar\": [{\"icon\": \"leaf.svg\"}, \"81%\", {\"icon\": \"gone.svg\"}]}\nnot read\n";
    let out = text(&check(home.path(), line));
    let drawn = "exit Some(0)\nline: drawn\nbar: SVG icon, \"81%\"\nwarnings:\n  bar[2]: can't read gone.svg";
    assert!(out.starts_with(drawn), "{out}");

    let out = text(&check(home.path(), "connecting\n"));
    let failed = "exit Some(1)\nline: failed\nerror: not a line of JSON";
    assert!(out.starts_with(failed), "{out}");
}
