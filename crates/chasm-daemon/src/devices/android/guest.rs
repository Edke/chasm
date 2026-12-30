use super::{running::Launch, *};
use crate::devices::sim::AndroidProbeStage;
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
        self.launch_with_agent(bundle, None)?
            .ok_or_else(|| failed(format!("No running process for {bundle}")))
    }
    pub fn launch_with_agent(&self, bundle: &str, attach: Option<&str>) -> Result<Option<u32>> {
        let pkg = package(bundle)?;
        let resolved = self.shell(&format!(
            "cmd package resolve-activity --brief -a android.intent.action.MAIN \
             -c android.intent.category.LAUNCHER {pkg}"
        ))?;
        let component = activity(&resolved, pkg)?;
        let flags = match attach {
            Some(spec) => format!(
                "-W -S --attach-agent {} -n {}",
                quote(spec),
                quote(component)
            ),
            None => format!("-W -S -n {}", quote(component)),
        };
        self.activity(&flags)?;
        self.pid_within(pkg, Duration::from_secs(5))
    }
    pub fn attach_agent(&self, bundle: &str, attach: &str) -> Result<()> {
        let pkg = package(bundle)?;
        let text = self.shell(&format!(
            "cmd activity attach-agent {pkg} {}",
            quote(attach)
        ))?;
        if text.lines().any(|s| s.starts_with("Error")) {
            return Err(failed(text));
        }
        Ok(())
    }
    pub fn stage_probe(&self, bundle: &str) -> Result<AndroidProbeStage> {
        use std::io::Write as _;
        let pkg = package(bundle)?;
        if self.shell(&format!("run-as {pkg} true")).is_err() {
            return Ok(AndroidProbeStage::Unavailable(
                "it isn't a debuggable build".into(),
            ));
        }
        let abi = self.shell("getprop ro.product.cpu.abi")?.trim().to_owned();
        let Some(bytes) = chasm_device_probe::android::agent_for_abi(&abi) else {
            return Ok(AndroidProbeStage::Unavailable(format!(
                "ABI {abi} isn't supported"
            )));
        };
        let tmp_remote = chasm_device_probe::android::tmp_stage_path(&abi);
        let mut local = tempfile::NamedTempFile::new().map_err(failed)?;
        local.write_all(bytes).map_err(failed)?;
        local.flush().map_err(failed)?;
        execute(
            self.command()?
                .args(["push"])
                .arg(local.path())
                .arg(&tmp_remote),
            Duration::from_secs(15),
        )?;
        let filename = chasm_device_probe::android::AGENT_FILENAME;
        // Stage to a fresh file and atomically rename into place so a running
        // process with the previous `.so` mapped never hits SIGBUS on O_TRUNC.
        let data_dir = self.shell(&format!(
            "run-as {pkg} sh -c 'mkdir -p code_cache && tmp=\"code_cache/.{filename}.$$.tmp\" && cp {} \"$tmp\" && chmod 700 \"$tmp\" && mv -f \"$tmp\" code_cache/{filename} && pwd'",
            quote(&tmp_remote),
        ))?;
        let data_dir = data_dir.lines().last().unwrap_or("").trim();
        if data_dir.is_empty() {
            return Err(failed("could not determine app data directory"));
        }
        Ok(AndroidProbeStage::Staged {
            path: format!("{data_dir}/code_cache/{filename}"),
            abi,
        })
    }
    pub fn pid(&self, bundle: &str) -> Option<u32> {
        self.pid_within(bundle, Duration::from_secs(5))
            .ok()
            .flatten()
    }
    pub fn pid_within(&self, bundle: &str, limit: Duration) -> Result<Option<u32>> {
        let pkg = package(bundle)?;
        let mut cmd = self.command()?;
        // `pidof` exits 1 when the package is not running; `|| true` lets us
        // distinguish confirmed absence (empty stdout, exit 0) from adb errors.
        let out = execute(cmd.args(["shell", &format!("pidof {pkg} || true")]), limit)?;
        Ok(out.split_whitespace().next().and_then(|s| s.parse().ok()))
    }
}
