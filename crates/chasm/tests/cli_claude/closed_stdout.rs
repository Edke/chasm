//! A closed stdout, as `chasm … | head` leaves it, ends chasm as SIGPIPE
//! ends other CLIs: no message and no crash report.

use crate::support;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{Chasm, chasm_bin, text};

const SIGPIPE: i32 = 13;

/// Runs `cmd` with its stdout a pipe nothing reads any more.
fn closed(mut cmd: Command) -> Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    cmd.stdout(writer).stderr(Stdio::piped());
    cmd.spawn().unwrap().wait_with_output().unwrap()
}

fn assert_quiet(out: &Output, home: &Path, channel: &str) {
    assert_eq!(out.status.signal(), Some(SIGPIPE), "{}", text(out));
    // What the command says of its own on stderr, such as `ctl watch`'s
    // progress, stays; nothing about the pipe joins it.
    let stderr = String::from_utf8_lossy(&out.stderr);
    for word in ["panicked", "Broken pipe", "Error"] {
        assert!(!stderr.contains(word), "{}", text(out));
    }
    let crashes = chasm_core::channel::ChannelPaths::new(
        chasm_core::channel::Channel::parse(channel).unwrap(),
        home,
        0,
    )
    .crashes_dir();
    assert!(!crashes.exists(), "a crash report in {}", crashes.display());
}

#[test]
fn printing_to_a_closed_stdout_ends_chasm_quietly() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = chasm_fake::locate::channel_command(chasm_bin());
    cmd.arg("skill")
        .env("HOME", home.path())
        .env("CHASM_CHANNEL", "test-closed-stdout");
    assert_quiet(&closed(cmd), home.path(), "test-closed-stdout");
}

#[test]
fn doctor_ends_quietly_on_a_closed_pipe() {
    let c = Chasm::prepare("closed-doctor", 0);
    for args in [&["doctor"][..], &["doctor", "--json"]] {
        assert_quiet(&closed(c.command(args)), c.home.path(), &c.channel);
    }
}

#[test]
fn writing_to_a_closed_stdout_ends_chasm_quietly() {
    let chasm = Chasm::start("closed-stdout", 0);
    let out = closed(chasm.command(&["ctl", "watch", "workspace"]));
    assert_quiet(&out, chasm.home.path(), &chasm.channel);
    let cmd = chasm.command(&["terminal", "create", "--wait", "--command", "echo out"]);
    assert_quiet(&closed(cmd), chasm.home.path(), &chasm.channel);
}
