//! Each binary's panic hook writes a crash report with a symbolized
//! backtrace, whatever `RUST_BACKTRACE` says, and `chasm ctl crashes` lists
//! the reports.

use std::path::{Path, PathBuf};

use chasm_fake::locate::cargo_bin;

const CHANNEL: &str = "test-crash";

fn run(exe: &Path, binary: &str, home: &Path) -> String {
    // Debug builds leave line tables in the object files, whose paths a
    // build may record relative to the profile's target directory.
    let target = Path::new(env!("CARGO_BIN_EXE_chasm")).parent().unwrap();
    let mut command = chasm_fake::locate::channel_command(exe);
    // cargo_bin copies the executable to fixtures/bin, leaving its PDB in debug.
    #[cfg(windows)]
    if let Some(fixtures) = exe.parent().and_then(Path::parent)
        && fixtures.ends_with("fixtures")
    {
        let debug = fixtures.join("debug");
        command.env(
            "_NT_SYMBOL_PATH",
            std::env::join_paths([debug.clone(), debug.join("deps")]).unwrap(),
        );
    }
    let out = command
        .current_dir(target)
        .env("HOME", home)
        .env("CHASM_CHANNEL", CHANNEL)
        .env("CHASM_TEST_PANIC", binary)
        .env("RUST_BACKTRACE", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{binary} exited cleanly");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn crashes_dir(home: &Path) -> PathBuf {
    chasm_core::channel::ChannelPaths::new(
        chasm_core::channel::Channel::parse(CHANNEL).unwrap(),
        home,
        0,
    )
    .crashes_dir()
}

#[test]
fn panics_leave_a_report_with_source_lines() {
    let home = tempfile::tempdir().unwrap();
    let binaries = [
        ("chasm", chasm_bin()),
        (
            "chasmd",
            cargo_bin("chasm-daemon", "chasmd", "CHASM_TEST_CHASMD_BIN"),
        ),
        (
            "chasm-shim",
            cargo_bin("chasm-shim", "chasm-shim", "CHASM_TEST_SHIM_BIN"),
        ),
    ];
    for (binary, exe) in &binaries {
        let stderr = run(exe, binary, home.path());
        assert!(stderr.contains("crash log written to"), "{stderr}");
        let report = std::fs::read_dir(crashes_dir(home.path()))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains(&format!("Z-{binary}-"))
            })
            .unwrap_or_else(|| panic!("no report for {binary}"));
        let text = std::fs::read_to_string(&report).unwrap();
        assert!(
            text.starts_with(&format!("{binary} panicked at ")),
            "{text}"
        );
        for field in [
            "build: ",
            "pid: ",
            "thread: main\n",
            "channel: test-crash\n",
        ] {
            assert!(text.contains(field), "{field} missing: {text}");
        }
        let (_, backtrace) = text.split_once("\nbacktrace:\n").unwrap();
        assert!(
            backtrace.lines().any(|l| l.trim_start().starts_with("at ")
                && l.replace('\\', "/").contains("src/crash.rs:")),
            "no file:line frame for {binary}: {backtrace}"
        );
    }

    let out = chasm_fake::locate::channel_command(chasm_bin())
        .args(["ctl", "crashes"])
        .env("HOME", home.path())
        .env_remove("CHASM_TEST_PANIC")
        .env("CHASM_CHANNEL", CHANNEL)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    for (binary, _) in &binaries {
        assert!(
            stdout.contains(&format!("  {binary}  {binary} panicked at ")),
            "{stdout}"
        );
    }
}

/// The `chasm` under test; see [`chasm_fake::locate::own_bin`].
fn chasm_bin() -> PathBuf {
    chasm_fake::locate::own_bin("CHASM_TEST_CHASM_BIN", env!("CARGO_BIN_EXE_chasm"))
}
