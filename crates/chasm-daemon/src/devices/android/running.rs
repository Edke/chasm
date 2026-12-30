use super::{
    disk::{Avd, no_link},
    *,
};
use chasm_device_android::{controller::Controller, host::Discovery, proto::VmRunState};
use chasm_run::{
    listen::{self, ListenReader},
    procs::exe_path,
    session_dir::write_json_atomic,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, TcpStream};

const STATE: &str = "launch.json";
const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
const DISCOVERY: &str = "Library/Caches/TemporaryItems/avd/running";

#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub pid: u32,
    pub start_us: u64,
    pub launch_home: PathBuf,
    pub avd_dir: PathBuf,
    pub adb_serial: String,
    pub adb_port: u16,
    pub grpc_port: u16,
    console: u16,
    server: i32,
    server_start: u64,
}

fn emulator(p: &sample::Proc) -> bool {
    !p.zombie && (p.name == "emulator" || p.name.starts_with("qemu-system-"))
}

fn listens(pid: i32, ports: &[u16]) -> bool {
    ListenReader::default()
        .listeners(pid)
        .is_some_and(|sockets| {
            ports
                .iter()
                .all(|port| sockets.iter().any(|s| s.port == *port && s.addr == LOCAL))
        })
}

fn owned(pid: i32, start: u64, home: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    sample::proc(pid).is_some_and(|p| p.start_us == start && p.uid == uid && !p.zombie)
        && sample::ArgsReader::new()
            .ok()
            .and_then(|mut r| r.env(pid))
            .and_then(|e| e.get("HOME").cloned())
            .is_some_and(|h| Path::new(&h) == home)
}

fn unverified() -> DriverError {
    failed("Cannot verify Android emulator ownership")
}

fn rpc<T, E: std::fmt::Display>(f: impl Future<Output = std::result::Result<T, E>>) -> Result<T> {
    async_io::block_on(futures_lite::future::or(
        async { f.await.map_err(failed) },
        async {
            async_io::Timer::after(Duration::from_secs(2)).await;
            Err(DriverError::TimedOut("contact Android emulator"))
        },
    ))
}

impl Launch {
    pub fn dead(&self) -> bool {
        !chasm_core::os::process_alive(self.pid)
            || sample::proc(self.pid as i32)
                .is_some_and(|p| p.zombie || p.start_us != self.start_us)
    }

    // The launcher execs QEMU before QEMU publishes discovery and opens
    // its listeners. The first count after a daemon restart decides which
    // devices to recover. Count this slot without authorizing commands.
    fn starting(&self, sdk: &Sdk) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        now.saturating_sub(Duration::from_micros(self.start_us)) < Duration::from_secs(10)
            && owned(self.pid as i32, self.start_us, &self.launch_home)
            && exe_path(self.pid as i32).is_some_and(|path| {
                path == sdk.emulator || path.starts_with(sdk.root.join("emulator/qemu"))
            })
            && !listens(self.pid as i32, &self.ports())
    }

    pub fn server_ok(&self, sdk: &Sdk) -> bool {
        self.adb_port != 5037
            && owned(self.server, self.server_start, &self.launch_home)
            && exe_path(self.server).as_ref() == Some(&sdk.adb)
            && listens(self.server, &[self.adb_port])
    }

    fn ports(&self) -> [u16; 3] {
        [self.console, self.console + 1, self.grpc_port]
    }

    pub fn verify(&self, sdk: &Sdk, avd: &Avd) -> Result<Controller> {
        let pid = self.pid as i32;
        if !owned(pid, self.start_us, &avd.home)
            || !exe_path(pid).is_some_and(|exe| {
                exe.starts_with(sdk.root.join("emulator/qemu"))
                    && exe
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .starts_with("qemu-system-")
            })
            || !listens(pid, &self.ports())
        {
            return Err(unverified());
        }
        no_link(
            &avd.home
                .join(DISCOVERY)
                .join(format!("pid_{}.ini", self.pid)),
        )?;
        let record = Discovery::read(&avd.home, self.pid).map_err(|_| unverified())?;
        if record.avd_dir != avd.dir
            || record.avd_name != avd.id
            || record.console_port != self.console
            || record.adb_port != self.console + 1
            || record.grpc_port != self.grpc_port
        {
            return Err(unverified());
        }
        rpc(async {
            let client = Controller::connect(&record).await?;
            client.get_status().await.map(|_| client)
        })
    }

    fn retire(&self, avd: &Avd) -> Result<()> {
        if !self.dead() {
            return Err(unverified());
        }
        if chasm_core::os::process_alive(self.server as u32)
            && self.server_start == sample::start_us(self.server).unwrap_or_default()
        {
            if !self.server_ok(&sdk()?) {
                return Err(unverified());
            }
            // Bind the shutdown request to an accepted socket of this exact
            // server. An adb kill-server by port could hit a replacement.
            let mut socket = TcpStream::connect((LOCAL, self.adb_port)).map_err(failed)?;
            if !listen::accepted(self.server, &socket) {
                return Err(unverified());
            }
            socket.write_all(b"0009host:kill").map_err(failed)?;
            let start = Instant::now();
            while sample::start_us(self.server) == Some(self.server_start) {
                if start.elapsed() > Duration::from_secs(5) {
                    return Err(DriverError::TimedOut("stop private adb"));
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        if !chasm_core::os::process_alive(self.pid) {
            let _ = fs::remove_file(
                avd.home
                    .join(DISCOVERY)
                    .join(format!("pid_{}.ini", self.pid)),
            );
        }
        fs::remove_file(avd.home.join(STATE)).map_err(failed)
    }
}

impl Avd {
    pub fn record(&self) -> Result<Option<Launch>> {
        let file = self.home.join(STATE);
        no_link(&file)?;
        let bytes = match fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(failed(e)),
        };
        let run: Launch = serde_json::from_slice(&bytes).map_err(failed)?;
        if run.launch_home != self.home
            || run.avd_dir != self.dir
            || !(5554..=5680).contains(&run.console)
            || run.adb_serial != format!("emulator-{}", run.console)
            || run.pid == 1
            || (run.pid == 0 && run.start_us != 0)
            || run.pid > i32::MAX as u32
            || run.server < 2
        {
            return Err(unverified());
        }
        Ok(Some(run))
    }
    pub fn stopped(&self) -> Result<()> {
        // Also cover an interrupted spawn before the PID could be recorded.
        let mut reader = sample::ArgsReader::new().map_err(failed)?;
        for p in sample::processes()
            .map_err(failed)?
            .iter()
            .filter(|p| emulator(p))
        {
            if reader.args(p.pid).is_some_and(|args| {
                args.windows(2).any(|w| w[0] == "-avd" && w[1] == self.id)
                    || args.contains(&format!("@{}", self.id))
            }) || reader
                .env(p.pid)
                .is_some_and(|env| env.get("HOME").is_some_and(|h| Path::new(h) == self.home))
            {
                return Err(failed("Android device is still running"));
            }
        }
        if let Some(run) = self.record()? {
            run.retire(self)?;
        }
        Ok(())
    }
    pub fn stop(&self) -> Result<()> {
        let Some(run) = self.record()? else {
            return self.stopped();
        };
        if !run.dead() {
            let sdk = sdk()?;
            while run.starting(&sdk) {
                thread::sleep(Duration::from_millis(100));
            }
            if run.dead() {
                return self.stopped();
            }
            let ctl = run.verify(&sdk, self)?;
            rpc(ctl.set_vm_state(VmRunState { state: 5 }))?;
            let start = Instant::now();
            // The launcher can leave a short-lived emulator helper in its
            // process group after QEMU exits. It still uses this HOME.
            while !run.dead()
                || sample::processes()
                    .map_err(failed)?
                    .iter()
                    .any(|p| p.pgid == run.pid as i32 && emulator(p))
                || run
                    .ports()
                    .iter()
                    .any(|port| TcpStream::connect((LOCAL, *port)).is_ok())
            {
                if start.elapsed() > Duration::from_secs(30) {
                    return Err(DriverError::TimedOut("shut down Android emulator"));
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        self.stopped()
    }
}

fn free() -> Result<TcpListener> {
    TcpListener::bind((LOCAL, 0)).map_err(failed)
}

pub(super) fn pair(reserved: &[u16]) -> Result<u16> {
    (5554..=5680)
        .step_by(2)
        .find(|p| {
            !reserved.contains(p)
                && [*p, *p + 1]
                    .iter()
                    .all(|port| TcpListener::bind((LOCAL, *port)).is_ok())
        })
        .ok_or_else(|| failed("No free Android emulator ports"))
}

// Until the launch is recorded we keep the unreaped child handle, so an
// error can terminate only that child, even if it never bound its port.
struct Starting(std::process::Child);

impl Drop for Starting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Starting {
    fn keep(mut self) {
        thread::spawn(move || {
            let _ = self.0.wait();
        });
    }
}

fn spawn(cmd: &mut Command) -> Result<(Starting, i32, u64)> {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = Starting(chasm_core::spawn::spawn(cmd).map_err(failed)?);
    let pid = child.0.id() as i32;
    let start = sample::start_us(pid);
    Ok((
        child,
        pid,
        start.ok_or_else(|| failed("Android SDK process exited"))?,
    ))
}

impl AndroidDriver {
    pub(super) fn verified(&self, id: &str) -> Result<(Sdk, Launch)> {
        let sdk = sdk()?;
        let avd = self.avd(id)?;
        let run = avd.record()?.ok_or(DriverError::Gone)?;
        run.verify(&sdk, &avd)?;
        if !run.server_ok(&sdk) {
            return Err(failed("Cannot verify private adb server"));
        }
        Ok((sdk, run))
    }

    pub(super) fn count(&self) -> Result<HashMap<String, u64>> {
        let mut booted = HashMap::new();
        let mut external = HashMap::new();
        let mut serials = std::collections::HashSet::new();
        let mut verified = Vec::new();
        for p in sample::processes()
            .map_err(failed)?
            .into_iter()
            .filter(emulator)
        {
            external.insert(p.pid, p.start_us);
        }
        if let Ok(sdk) = sdk() {
            for id in self.ids()? {
                let Ok(avd) = self.avd(&id) else { continue };
                let Ok(Some(run)) = avd.record() else {
                    continue;
                };
                if run.server_ok(&sdk)
                    && let Ok(rows) = run.devices(&sdk)
                {
                    for serial in rows.lines().filter_map(|line| {
                        line.split_whitespace()
                            .next()?
                            .strip_prefix("emulator-")?
                            .parse::<u16>()
                            .ok()
                    }) {
                        serials.insert(serial);
                    }
                }
                if run.starting(&sdk) || run.verify(&sdk, &avd).is_ok() {
                    external.remove(&(run.pid as i32));
                    verified.push(run.console);
                    booted.insert(id, run.start_us);
                }
            }
        }
        for port in verified {
            serials.remove(&port);
        }
        for (pid, start) in external {
            if let Some(sockets) = ListenReader::default().listeners(pid) {
                for socket in sockets {
                    serials.remove(&socket.port);
                }
            }
            booted.insert(format!("external:{pid}"), start);
        }
        for serial in serials {
            booted.insert(format!("external:emulator-{serial}"), 0);
        }
        Ok(booted)
    }

    fn begin(&self, avd: &Avd, sdk: &Sdk) -> Result<Launch> {
        if let Some(run) = avd.record()?
            && !run.dead()
        {
            if !owned(run.pid as i32, run.start_us, &avd.home) {
                return Err(unverified());
            }
            return Ok(run);
        }
        avd.stopped()?;
        avd.check_disk()?;
        let reserved = self
            .ids()?
            .into_iter()
            .filter_map(|id| self.avd(&id).ok()?.record().ok()?)
            .filter(|run| !run.dead())
            .map(|r| r.console)
            .collect::<Vec<_>>();
        let console = pair(&reserved)?;
        let grpc = free()?;
        let grpc_port = grpc.local_addr().map_err(failed)?.port();
        let adb_port = free()?.local_addr().map_err(failed)?.port();
        let (adb, server, server_start) = spawn(
            avd.command(sdk, &sdk.adb)
                .env("ADB_LOCAL_TRANSPORT_MAX_PORT", "1")
                .args(["-P", &adb_port.to_string(), "server", "nodaemon"]),
        )?;
        // A crash before QEMU starts must still leave a way to retire adb.
        let mut run = Launch {
            pid: 0,
            start_us: 0,
            launch_home: avd.home.clone(),
            avd_dir: avd.dir.clone(),
            adb_serial: format!("emulator-{console}"),
            adb_port,
            grpc_port,
            console,
            server,
            server_start,
        };
        write_json_atomic(&avd.home, STATE, &run).map_err(failed)?;
        let start = Instant::now();
        while !listens(server, &[adb_port]) {
            if sample::proc(server).is_none_or(|p| p.zombie || p.start_us != server_start)
                || start.elapsed() > Duration::from_secs(5)
            {
                return Err(failed("Cannot start private adb server"));
            }
            thread::sleep(Duration::from_millis(20));
        }
        drop(grpc);
        let (emulator, pid, start_us) = spawn(
            avd.command(sdk, &sdk.emulator)
                .env("ANDROID_ADB_SERVER_PORT", adb_port.to_string())
                .args([
                    "-avd",
                    &avd.id,
                    "-no-window",
                    "-no-audio",
                    "-no-boot-anim",
                    "-no-snapshot",
                    "-no-metrics",
                    "-ports",
                    &format!("{console},{}", console + 1),
                    "-grpc",
                    &grpc_port.to_string(),
                    "-grpc-use-token",
                    "-feature",
                    "-Uwb,-BluetoothEmulation,-WiFiPacketStream",
                    "-gpu",
                    "host",
                ]),
        )?;
        run.pid = pid as u32;
        run.start_us = start_us;
        write_json_atomic(&avd.home, STATE, &run).map_err(failed)?;
        adb.keep();
        emulator.keep();
        Ok(run)
    }

    pub(super) fn start(&self, id: &str, limit: Duration, watch: &dyn Watch) -> Result<()> {
        let start = Instant::now();
        if watch.stopped() {
            return Err(DriverError::Stopped);
        }
        let sdk = sdk()?;
        let run = {
            let _guard = lock(&self.changes);
            let avd = self.avd(id)?;
            match self.begin(&avd, &sdk) {
                Ok(run) => run,
                Err(e) => {
                    let _ = avd.stopped();
                    return Err(e);
                }
            }
        };
        watch.says("Waiting for Android to boot");
        loop {
            if run.dead() {
                return Err(failed("Android emulator exited during boot"));
            }
            if watch.stopped() {
                return Err(DriverError::Stopped);
            }
            if start.elapsed() >= limit {
                return Err(DriverError::TimedOut("boot Android"));
            }
            if self.guest(id).and_then(|g| g.booted()).unwrap_or(false) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}
