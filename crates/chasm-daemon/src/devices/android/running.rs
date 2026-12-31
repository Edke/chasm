use super::{
    disk::{Avd, no_link},
    *,
};
use chasm_device_android::{controller::Controller, host::Discovery, proto::VmRunState};
use chasm_run::{
    listen::{self, ListenReader},
    procs::{exe_path, started_wall_ms},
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
    pub server: i32,
    pub server_start: u64,
}

fn android_args(args: &[String]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.as_str(), "-avd" | "-android-ports"))
}

fn emulator(p: &sample::Proc) -> bool {
    if p.zombie || !(p.name == "emulator" || p.name.starts_with("qemu-system-")) {
        return false;
    }
    exe_path(p.pid).is_some_and(|path| {
        path.ends_with("emulator/emulator")
            || path.ancestors().any(|dir| dir.ends_with("emulator/qemu"))
    }) || sample::ArgsReader::new()
        .ok()
        .and_then(|mut r| r.args(p.pid))
        .is_some_and(|args| android_args(&args))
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

/// macOS describes no process that has exited, though its pid takes signals
/// until its parent reaps it.
fn dead(pid: i32, start: u64) -> bool {
    sample::proc(pid).is_none_or(|p| p.zombie || p.start_us != start)
}

// Check ownership again before each signal. A replacement listener or
// a recycled PID is never a reason to keep waiting or to signal it.
fn finish(pid: i32, start: u64, home: &Path, grace: Duration) -> Result<()> {
    for (signal, wait) in [
        (None, grace),
        (Some(libc::SIGTERM), Duration::from_secs(2)),
        (Some(libc::SIGKILL), Duration::from_secs(2)),
    ] {
        if dead(pid, start) {
            return Ok(());
        }
        if let Some(signal) = signal {
            if pid < 2 || start == 0 || !owned(pid, start, home) {
                return Err(unverified());
            }
            // SAFETY: positive, individually verified process ID.
            unsafe { libc::kill(pid, signal) };
        }
        let since = Instant::now();
        while since.elapsed() < wait {
            if dead(pid, start) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    Err(DriverError::TimedOut("stop Android SDK process"))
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
        dead(self.pid as i32, self.start_us)
    }

    // The launcher execs QEMU before QEMU publishes discovery and opens
    // its listeners. The first count after a daemon restart decides which
    // devices to recover. Count this slot without authorizing commands.
    fn starting(&self, sdk: &Sdk) -> bool {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        now_ms.saturating_sub(started_wall_ms(self.start_us)) < 10_000
            && owned(self.pid as i32, self.start_us, &self.launch_home)
            && exe_path(self.pid as i32).is_some_and(|path| {
                path == sdk.emulator || path.starts_with(sdk.root.join("emulator/qemu"))
            })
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

    pub fn discovery(&self, sdk: &Sdk, avd: &Avd) -> Result<Discovery> {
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
        if disk::normalized(&record.avd_dir) != avd.dir
            || record.avd_name != avd.id
            || record.console_port != self.console
            || record.adb_port != self.console + 1
            || record.grpc_port != self.grpc_port
        {
            return Err(unverified());
        }
        Ok(record)
    }

    pub fn verify(&self, sdk: &Sdk, avd: &Avd) -> Result<Controller> {
        let record = self.discovery(sdk, avd)?;
        rpc(async {
            let client = Controller::connect(&record).await?;
            client.get_status().await.map(|_| client)
        })
    }

    fn server_request(&self, sdk: &Sdk, request: &str) -> Result<()> {
        if !self.server_ok(sdk) {
            return Err(unverified());
        }
        let mut socket =
            TcpStream::connect_timeout(&(LOCAL, self.adb_port).into(), Duration::from_secs(1))
                .map_err(failed)?;
        if !listen::accepted(self.server, &socket) {
            return Err(unverified());
        }
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .map_err(failed)?;
        write!(socket, "{:04x}{request}", request.len()).map_err(failed)
    }

    fn start_server(&mut self, avd: &Avd, sdk: &Sdk) -> Result<Starting> {
        let (adb, server, server_start) = spawn(
            avd.command(sdk, &sdk.adb)
                .env("ADB_LOCAL_TRANSPORT_MAX_PORT", "1")
                .args(["-P", &self.adb_port.to_string(), "server", "nodaemon"]),
        )?;
        self.server = server;
        self.server_start = server_start;
        write_json_atomic(&avd.home, STATE, self).map_err(failed)?;
        let start = Instant::now();
        while !self.server_ok(sdk) {
            if dead(server, server_start) || start.elapsed() > Duration::from_secs(5) {
                return Err(failed("Cannot start private adb server"));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(adb)
    }

    fn retire(&self, avd: &Avd) -> Result<()> {
        if !self.dead() {
            return Err(unverified());
        }
        let sent = !dead(self.server, self.server_start)
            && sdk()
                .and_then(|s| self.server_request(&s, "host:kill"))
                .is_ok();
        finish(
            self.server,
            self.server_start,
            &avd.home,
            if sent {
                Duration::from_secs(5)
            } else {
                Duration::ZERO
            },
        )?;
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
        let mut run: Launch = serde_json::from_slice(&bytes).map_err(failed)?;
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
        // A crash can leave only the pre-spawn record. Prefer QEMU over
        // its launcher. Readers reconstruct it without racing the writer.
        if run.pid == 0
            && let Some(p) = sample::processes()
                .map_err(failed)?
                .into_iter()
                .filter(emulator)
                .filter(|p| owned(p.pid, p.start_us, &self.home))
                .max_by_key(|p| (p.name.starts_with("qemu-system-"), p.pid == p.pgid))
        {
            run.pid = p.pid as u32;
            run.start_us = p.start_us;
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
            let sent = sdk()
                .and_then(|s| run.verify(&s, self))
                .and_then(|ctl| rpc(ctl.set_vm_state(VmRunState { state: 5 })))
                .is_ok();
            finish(
                run.pid as i32,
                run.start_us,
                &self.home,
                if sent {
                    Duration::from_secs(30)
                } else {
                    Duration::ZERO
                },
            )?;
        }
        // A launcher helper may outlive QEMU and still use the same HOME.
        for p in sample::processes()
            .map_err(failed)?
            .iter()
            .filter(|p| emulator(p))
        {
            if owned(p.pid, p.start_us, &self.home) {
                finish(p.pid, p.start_us, &self.home, Duration::from_secs(1))?;
            }
        }
        self.stopped()
    }
}

fn free(reserved: &[u16]) -> Result<TcpListener> {
    loop {
        let socket = TcpListener::bind((LOCAL, 0)).map_err(failed)?;
        if !reserved.contains(&socket.local_addr().map_err(failed)?.port()) {
            return Ok(socket);
        }
    }
}

pub(super) fn pair(reserved: &[u16]) -> Result<u16> {
    (5554..=5680)
        .step_by(2)
        .find(|p| {
            [*p, *p + 1]
                .iter()
                .all(|port| !reserved.contains(port) && TcpListener::bind((LOCAL, *port)).is_ok())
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

    pub(super) fn count(&self, sdk: Option<&Sdk>) -> Result<HashMap<String, u64>> {
        let mut booted = HashMap::new();
        let mut external = HashMap::new();
        let processes = sample::processes().map_err(failed)?;
        for p in processes.iter().filter(|p| emulator(p)) {
            external.entry(p.pgid).or_insert(p.start_us);
        }
        if let Some(sdk) = sdk {
            for id in self.ids()? {
                let Ok(avd) = self.avd(&id) else { continue };
                let Ok(Some(run)) = avd.record() else {
                    continue;
                };
                if run.starting(sdk) || run.discovery(sdk, &avd).is_ok() {
                    if let Some(p) = processes.iter().find(|p| p.pid == run.pid as i32) {
                        external.remove(&p.pgid);
                    }
                    booted.insert(id, run.start_us);
                }
            }
        }
        for (group, start) in external {
            booted.insert(format!("external:{group}"), start);
        }
        Ok(booted)
    }

    fn reserved(&self) -> Result<Vec<u16>> {
        Ok(self
            .ids()?
            .into_iter()
            .filter_map(|id| self.paths(&id).ok()?.record().ok()?)
            .filter(|run| !run.dead())
            .flat_map(|r| [r.console, r.console + 1, r.grpc_port, r.adb_port])
            .collect())
    }

    fn begin(&self, avd: &Avd, sdk: &Sdk) -> Result<Launch> {
        if let Some(mut run) = avd.record()?
            && !run.dead()
        {
            if !owned(run.pid as i32, run.start_us, &avd.home) {
                return Err(unverified());
            }
            if !run.server_ok(sdk) {
                finish(run.server, run.server_start, &avd.home, Duration::ZERO)?;
                if run.adb_port == 5037 || TcpListener::bind((LOCAL, run.adb_port)).is_err() {
                    run.adb_port = free(&self.reserved()?)?
                        .local_addr()
                        .map_err(failed)?
                        .port();
                }
                let adb = run.start_server(avd, sdk)?;
                // A surviving emulator registered with the previous server.
                // Re-register only its verified ADB listener.
                run.discovery(sdk, avd)?;
                run.server_request(sdk, &format!("host:emulator:{}", run.console + 1))?;
                adb.keep();
            } else {
                write_json_atomic(&avd.home, STATE, &run).map_err(failed)?;
            }
            return Ok(run);
        }
        avd.stopped()?;
        avd.check_disk()?;
        let reserved = self.reserved()?;
        let console = pair(&reserved)?;
        let grpc = free(&reserved)?;
        let grpc_port = grpc.local_addr().map_err(failed)?.port();
        let adb_port = free(&reserved)?.local_addr().map_err(failed)?.port();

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
            server: 0,
            server_start: 0,
        };
        let adb = run.start_server(avd, sdk)?;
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
