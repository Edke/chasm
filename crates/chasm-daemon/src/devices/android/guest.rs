use super::{running::Launch, *};
use chasm_device_android::host::AdbTarget;

pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
pub(super) fn package(text: &str) -> Result<&str> {
    if text.split('.').all(|segment| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    }) {
        Ok(text)
    } else {
        Err(failed("Invalid Android package name"))
    }
}
pub(super) fn activity<'a>(output: &'a str, bundle: &str) -> Result<&'a str> {
    output
        .lines()
        .map(str::trim)
        .find(|line| {
            line.split_once('/')
                .is_some_and(|(pkg, class)| pkg == bundle && !class.is_empty())
        })
        .ok_or_else(|| failed(format!("No launcher activity for {bundle}")))
}

pub(super) struct Guest {
    sdk: Sdk,
    run: Launch,
    transport: u64,
}

impl Launch {
    fn adb(&self, sdk: &Sdk, target: AdbTarget<'_>) -> Command {
        sdk.adb_command(
            &self.launch_home,
            self.avd_dir.parent().unwrap(),
            Some(self.adb_port),
            target,
        )
    }

    pub fn devices(&self, sdk: &Sdk) -> Result<String> {
        execute(
            self.adb(sdk, AdbTarget::Serial(&self.adb_serial))
                .args(["devices", "-l"]),
            Duration::from_secs(2),
        )
    }
}

impl AndroidDriver {
    pub(super) fn guest(&self, id: &str) -> Result<Guest> {
        let (sdk, run) = self.verified(id)?;
        let devices = run.devices(&sdk)?;
        let transport = devices
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                if fields.next()? != run.adb_serial || fields.next()? != "device" {
                    return None;
                }
                fields.find_map(|s| s.strip_prefix("transport_id:")?.parse().ok())
            })
            .ok_or_else(|| failed("Android device is offline"))?;
        let name = execute(
            run.adb(&sdk, AdbTarget::Transport(transport))
                .args(["emu", "avd", "name"]),
            Duration::from_secs(2),
        )?;
        if !run.server_ok(&sdk) || name.lines().next() != Some(id) {
            return Err(failed("Android emulator serial mismatch"));
        }
        Ok(Guest {
            sdk,
            run,
            transport,
        })
    }
}

impl Guest {
    pub fn command(&self) -> Result<Command> {
        if !self.run.server_ok(&self.sdk)
            || sample::start_us(self.run.pid as i32) != Some(self.run.start_us)
        {
            return Err(failed("Android transport changed"));
        }
        Ok(self
            .run
            .adb(&self.sdk, AdbTarget::Transport(self.transport)))
    }
    pub fn booted(&self) -> Result<bool> {
        // Android can report boot completion before the user is unlocked.
        // PackageManager then lists installed APKs but hides their activities.
        execute(
            self.command()?.args([
                "shell",
                r#"test "$(getprop sys.boot_completed)" = 1 && am get-started-user-state 0"#,
            ]),
            Duration::from_secs(2),
        )
        .map(|s| s == "RUNNING_UNLOCKED")
    }
    pub fn shell(&self, script: &str) -> Result<String> {
        execute(
            self.command()?.args(["shell", script]),
            Duration::from_secs(60),
        )
    }
    pub fn activity(&self, flags: &str) -> Result<()> {
        let text = self.shell(&format!("am start {flags}"))?;
        if text.lines().any(|s| s.starts_with("Error")) {
            return Err(failed(text));
        }
        Ok(())
    }
    pub fn launch(&self, bundle: &str) -> Result<u32> {
        let pkg = package(bundle)?;
        let resolved = self.shell(&format!(
            "cmd package resolve-activity --brief -a android.intent.action.MAIN \
             -c android.intent.category.LAUNCHER {pkg}"
        ))?;
        let component = activity(&resolved, pkg)?;
        self.activity(&format!("-W -S -n {}", quote(component)))?;
        self.pid(pkg)
            .ok_or_else(|| failed(format!("No running process for {pkg}")))
    }
    pub fn pid(&self, bundle: &str) -> Option<u32> {
        self.shell(&format!("pidof {}", package(bundle).ok()?))
            .ok()?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }
}
