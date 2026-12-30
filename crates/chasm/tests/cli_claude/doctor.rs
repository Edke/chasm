use crate::support;

use serde_json::Value;
use std::{fs, process::Command};
use support::Chasm;

fn report(chasm: &Chasm, command: &mut Command, code: i32) -> String {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        support::text(&output)
    );
    assert!(output.stderr.is_empty(), "{}", support::text(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    for private in [
        chasm.home.path().to_str().unwrap(),
        &chasm.channel,
        "private-id",
        "Private Name",
        "secret-token",
        "expected a duration",
        "PID ",
        "\x1b",
    ] {
        assert!(!text.contains(private), "{private} in {text}");
    }
    text
}

#[test]
fn invalid_channel_keeps_independent_checks_and_masks_input() {
    let c = Chasm::prepare("doctor-invalid", 0);
    let json = report(
        &c,
        c.command(&["doctor", "--json"])
            .env("CHASM_CHANNEL", "private-id/secret-token"),
        1,
    );
    let data: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(data["severity"], "error");
    let rows = data["findings"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["check"] == "channel" && r["severity"] == "error")
    );
    assert!(
        rows.iter()
            .any(|r| r["check"] == "git" && r["severity"] == "pass")
    );
    assert!(
        rows.iter()
            .any(|r| r["check"] == "status" && r["severity"] == "skipped")
    );
    assert!(rows.iter().any(|r| r["check"] == "app"));
    assert!(rows.iter().any(|r| r["check"] == "build"
        && r["label"] == "Running CLI version"
        && r["value"] == env!("CARGO_PKG_VERSION")));
    for flags in [
        &["doctor", "--plain", "--json"][..],
        &["doctor", "--secret-token"],
    ] {
        let out = c.run(flags);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("secret-token"));
    }
}

#[test]
fn reports_offline_config_errors_and_recovery_without_local_details() {
    let mut c = Chasm::prepare("doctor", 0);
    let file = c.home.path().join("private-id.yaml");
    c.vars.push(("CHASM_CONFIG", file.clone().into()));
    fs::write(&file, "retention:\n  keep: secret-token\n").unwrap();
    for flags in [
        &["doctor"][..],
        &["doctor", "--plain"],
        &["doctor", "--json"],
    ] {
        let text = report(&c, &mut c.command(flags), 1);
        if flags.contains(&"--json") {
            let data: Value = serde_json::from_str(&text).unwrap();
            assert!(
                data["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["check"] == "validation" && f["line"] == 2)
            );
        } else {
            assert!(text.contains("Configuration error · line 2"));
            assert!(text.contains("[FAIL]  Daemon status"));
            assert!(text.ends_with("Result: Failed\n"));
        }
        assert!(!c.socket.exists());
    }
    fs::write(
        &file,
        "profiles:\n  private-id:\n    label: Private Name\n    default: true\n",
    )
    .unwrap();
    c.up();
    let text = report(&c, &mut c.command(&["doctor"]), 0);
    assert!(text.contains("Connected"));
    assert!(text.contains("Profile 1 ·"));
    let column = |value: &str| {
        text.lines()
            .find_map(|line| line.strip_suffix(value))
            .unwrap()
            .chars()
            .count()
    };
    assert_eq!(column("Resolved"), column("Connected"));
    assert!(text.contains("\nDaemon\n"));
    assert!(text.contains("Result: Passed"));
    let json = report(&c, &mut c.command(&["doctor", "--json"]), 0);
    let data: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(data["state"], "complete");
    assert!(
        data["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["profile"] == 1)
    );
    let rows = data["findings"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["check"] == "daemon_config" && r["severity"] == "pass")
    );
    let other = c.home.path().join("secret-token.yaml");
    let json = report(
        &c,
        c.command(&["doctor", "--json"]).env("CHASM_CONFIG", other),
        0,
    );
    let data: Value = serde_json::from_str(&json).unwrap();
    let rows = data["findings"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["check"] == "daemon_config"
        && r["severity"] == "warning"
        && r["config_source"] == "daemon"));
    assert!(
        rows.iter()
            .any(|r| r["check"] == "validation" && r["config_source"] == "caller")
    );
}
