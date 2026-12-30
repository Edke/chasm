//! Exercise the installed binaries without opening a native window.

use crate::support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use support::{Chasm, text};

#[test]
fn installed_daemon_finds_new_companions_after_exchange() {
    let fixture = Chasm::prepare("install", 1);
    let home = fixture.home.path();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = home.join("distribution");
    let dest = home.join("lib $test 50%");
    let bin = home.join(".local/bin");
    let name = format!("chasm-{}", fixture.channel);
    let app = dest.join(&name);
    let cli = bin.join(&name);
    fs::create_dir(&source).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::rename(home.join("claude"), bin.join("claude")).unwrap();
    fs::copy(root.join("scripts/install-linux"), source.join("install")).unwrap();
    for size in [32, 48, 64, 128, 256, 512] {
        let icon = format!("chasm-{size}.png");
        fs::copy(root.join("assets/icon").join(&icon), source.join(&icon)).unwrap();
    }
    for notice in ["LICENSE", "THIRD_PARTY_LICENSES"] {
        fs::write(source.join(notice), "notice\n").unwrap();
    }
    fs::copy(
        root.join("scripts/chasm-file-picker"),
        source.join("chasm-file-picker"),
    )
    .unwrap();
    fs::copy(support::chasm_bin(), source.join("chasm")).unwrap();
    for (key, name) in [("CHASMD_BIN", "chasmd"), ("CHASM_SHIM_BIN", "chasm-shim")] {
        let (_, path) = fixture.vars.iter().find(|(k, _)| *k == key).unwrap();
        fs::copy(path, source.join(name)).unwrap();
    }
    let helper = source.join("chasm-webkit");
    fs::write(
        &helper,
        "#!/bin/sh\necho \"chasm-webkit $(\"$(dirname \"$0\")/chasm\" --version | cut -d' ' -f2-)\"\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    // The installer checks the helper against the digest the app was built with.
    let digest = Command::new("sha256sum").arg(&helper).output().unwrap();
    assert!(digest.status.success(), "{}", text(&digest));
    let digest = String::from_utf8(digest.stdout).unwrap();
    let digest = digest.split_whitespace().next().unwrap();
    // A windowless launcher probe using the same sibling and channel lookup.
    let probe = source.join("chasm-app");
    fs::write(
        &probe,
        format!(
            "#!/bin/sh\ncli=\"$(dirname \"$0\")/chasm\"\n\
         if [ \"$1\" = --version ]; then echo \"chasm-app $(\"$cli\" --version | cut -d' ' -f2-)\"; exit; fi\n\
         if [ \"$1\" = --print-webkit-helper-sha256 ]; then echo {digest}; exit; fi\n\
         exec \"$cli\" ctl start\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
    let tools = home.join("tools");
    fs::create_dir(&tools).unwrap();
    for tool in ["git", "dirname", "gio", "desktop-file-validate", "tee"] {
        std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), tools.join(tool)).unwrap();
    }
    let run = |cmd: &mut Command| {
        let out = cmd
            .env_clear()
            .env("HOME", home)
            .env("PATH", &tools)
            .current_dir(&fixture.repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        String::from_utf8(out.stdout).unwrap()
    };
    let install = |args: &[&str]| {
        run(Command::new(source.join("install"))
            .args(["--channel", &fixture.channel, "--dest"])
            .arg(&dest)
            .arg("--bin-dir")
            .arg(&bin)
            .args(args))
    };
    let chasm = |args: &[&str]| run(Command::new(&cli).args(args));
    install(&[]);
    let paths = chasm(&["ctl", "channel"]);
    assert!(paths.starts_with(&format!("channel={}\n", fixture.channel)));
    let data = Path::new(
        paths
            .lines()
            .find_map(|s| s.strip_prefix("data_dir="))
            .unwrap(),
    );
    assert!(data.starts_with(home));
    let entry = home.join(format!(
        ".local/share/applications/fi.zendit.chasm.{}.desktop",
        fixture.channel
    ));
    if Path::new("/usr/bin/desktop-file-validate").exists() {
        run(Command::new("desktop-file-validate").arg(&entry));
    }
    if Path::new("/usr/bin/gio").exists() {
        run(Command::new("gio").arg("launch").arg(&entry));
    } else {
        run(&mut Command::new(app.join("chasm-app")));
    }
    let pid = |s: String| {
        s.lines()
            .find(|s| s.starts_with("pid="))
            .unwrap()
            .to_owned()
    };
    let first = pid(chasm(&["ctl", "status"]));
    assert_eq!(pid(chasm(&["ctl", "start"])), first);
    chasm(&["ctl", "project", "add", "."]);
    install(&[]);
    assert_eq!(pid(chasm(&["ctl", "status"])), first);
    let terminal = || {
        chasm(&[
            "terminal",
            "create",
            "--wait",
            "--command",
            "echo \"$SHELL\"; command -v chasm; command -v chasm-file-picker; command -v claude",
        ])
    };
    let output = terminal();
    assert!(
        output.contains(&format!(
            "\n{}/chasm\n{}/chasm-file-picker\n{}/claude\n",
            app.display(),
            app.display(),
            bin.display()
        )),
        "{output}"
    );
    assert!(Path::new(output.lines().next().unwrap()).is_file());
    chasm(&["ctl", "session", "new"]);
    for _ in 0..100 {
        if !fixture.sessions().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!fixture.sessions().is_empty());
    chasm(&["ctl", "restart"]);
    let status = chasm(&["ctl", "status"]);
    assert!(status.contains("state=attached"), "{status}");
    assert_ne!(pid(status), first);
    assert_eq!(terminal(), output);
    chasm(&["ctl", "stop"]);
    install(&["--uninstall"]);
    install(&["--uninstall"]);
    assert!(!app.exists() && !cli.is_symlink() && !entry.is_symlink());
    assert!(data.join("chasm.sqlite").is_file());
}

/// A headless install on a server whose `systemctl` starts and stops the
/// chasmd its unit names, as systemd does.
struct Server {
    fixture: Chasm,
    source: std::path::PathBuf,
    app: std::path::PathBuf,
}

impl Server {
    fn install(name: &str) -> Self {
        let fixture = Chasm::prepare(name, 1);
        let home = fixture.home.path();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = home.join("distribution");
        fs::create_dir(&source).unwrap();
        // The installer, polling for the chasmd it started more often.
        let installer = fs::read_to_string(root.join("scripts/install-linux")).unwrap();
        assert!(installer.contains("START_POLL = 0.5\n"));
        write_program(
            &source.join("install"),
            &installer.replace("START_POLL = 0.5\n", "START_POLL = 0.05\n"),
        );
        fs::copy(support::chasm_bin(), source.join("chasm")).unwrap();
        for (key, name) in [("CHASMD_BIN", "chasmd"), ("CHASM_SHIM_BIN", "chasm-shim")] {
            let (_, path) = fixture.vars.iter().find(|(k, _)| *k == key).unwrap();
            fs::copy(path, source.join(name)).unwrap();
        }
        let tools = home.join("tools");
        fs::create_dir(&tools).unwrap();
        write_program(
            &tools.join("systemctl"),
            r#"#!/bin/sh
for unit; do :; done
exe=$(sed -n 's/^ExecStart="\(.*\)"$/\1/p' "$HOME/.config/systemd/user/$unit")
stop() {
  [ -e "$HOME/pid" ] || return 0
  kill "$(cat "$HOME/pid")" 2>/dev/null
  while kill -0 "$(cat "$HOME/pid")" 2>/dev/null; do sleep 0.05; done
  rm "$HOME/pid"
}
case "$2" in
  start|restart|enable) stop; setsid "$exe" >"$HOME/log" 2>&1 </dev/null & echo $! >"$HOME/pid" ;;
  stop|disable) stop ;;
  show) kill -0 "$(cat "$HOME/pid")" 2>/dev/null ||
    printf 'ActiveState=failed\nResult=exit-code\nExecMainCode=1\nExecMainStatus=1\n' ;;
esac
exit 0
"#,
        );
        let app = home.join(format!(".local/lib/chasm-{}", fixture.channel));
        let server = Self {
            fixture,
            source,
            app,
        };
        let out = server.run_installer();
        assert!(out.status.success(), "{}", text(&out));
        server
    }

    fn env(&self, cmd: &mut Command) -> std::process::Output {
        let home = self.fixture.home.path();
        cmd.env_clear()
            .envs(self.fixture.vars.iter().map(|(k, v)| (k, v)))
            .env_remove("CHASMD_BIN")
            .env_remove("CHASM_SHIM_BIN")
            .env("HOME", home)
            .env("CHASM_CHANNEL", &self.fixture.channel)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", home.join("tools").display()),
            )
            .current_dir(&self.fixture.repo)
            .output()
            .unwrap()
    }

    fn run_installer(&self) -> std::process::Output {
        self.env(Command::new(self.source.join("install")).args([
            "--headless",
            "--channel",
            &self.fixture.channel,
        ]))
    }

    fn chasm(&self, args: &[&str]) -> String {
        let out = self.env(Command::new(self.app.join("chasm")).args(args));
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Makes the distribution's chasmd one that runs `body` and exits with 1.
    fn break_daemon(&self, body: &str) {
        let version = self.env(Command::new(self.source.join("chasm")).arg("--version"));
        let version = String::from_utf8(version.stdout).unwrap();
        let build = version.trim().strip_prefix("chasm ").unwrap();
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && echo 'chasmd {build}' && exit\n{body}\nexit 1\n"
        );
        write_program(&self.source.join("chasmd"), &script);
    }

    fn database(&self) -> std::path::PathBuf {
        let data = self
            .fixture
            .home
            .path()
            .join(".local/share/chasm")
            .join(&self.fixture.channel);
        data.join("chasm.sqlite")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let pid = fs::read_to_string(self.fixture.home.path().join("pid"));
        if let Ok(pid) = pid {
            let _ = Command::new("kill").arg(pid.trim()).output();
        }
    }
}

fn write_program(path: &Path, text: &str) {
    let _ = fs::remove_file(path);
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn an_update_whose_chasmd_dies_runs_the_previous_one_with_its_agents() {
    let server = Server::install("rollback");
    server.chasm(&["ctl", "project", "add", "."]);
    server.chasm(&["ctl", "session", "new"]);
    let run = || {
        let status = server.chasm(&["ctl", "status"]);
        let line = status.lines().find(|l| l.contains("state=attached"));
        line.and_then(|l| l.split_whitespace().find(|w| w.starts_with("child_pid=")))
            .map(str::to_owned)
    };
    let mut before = None;
    for _ in 0..200 {
        before = run();
        if before.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(before.is_some(), "{}", server.chasm(&["ctl", "status"]));

    server.break_daemon("");
    let out = server.run_installer();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(
        said.contains(
            "install: the new version didn't start, so the previous one runs again.\n\
             chasmd exited with status 1."
        ),
        "{said}"
    );
    assert_eq!(run(), before);
}

#[test]
fn a_converted_database_keeps_both_versions() {
    let server = Server::install("converted");
    let database = server.database();
    let version = || {
        let read = "import sqlite3, sys; \
                    print(*sqlite3.connect(sys.argv[1]).execute('PRAGMA user_version').fetchone())";
        let out = Command::new("/usr/bin/python3")
            .args(["-c", read])
            .arg(&database)
            .output()
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        out.trim().parse::<u32>().unwrap()
    };
    let old = version();
    server.break_daemon(&format!(
        "/usr/bin/python3 -c 'import sqlite3, sys; \
         sqlite3.connect(sys.argv[1]).execute(\"PRAGMA user_version = {}\")' '{}'",
        old + 1,
        database.display()
    ));
    let out = server.run_installer();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = String::from_utf8(out.stderr).unwrap();
    let kept = server
        .app
        .with_file_name(format!("chasm-{}.kept", server.fixture.channel));
    assert!(said.contains("already converted the database"), "{said}");
    assert!(said.contains(&kept.display().to_string()), "{said}");
    assert_eq!(version(), old + 1);

    // The kept chasmd is the one that worked, and still refuses the
    // database without touching it.
    let refused = server.env(&mut Command::new(kept.join("chasmd")));
    assert!(!refused.status.success());
    assert!(
        text(&refused).contains("from a newer chasmd"),
        "{}",
        text(&refused)
    );
    assert_eq!(version(), old + 1);
}
