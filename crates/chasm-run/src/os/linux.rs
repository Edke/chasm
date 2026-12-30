//! The Linux kernel's answers, read from `/proc`.
//!
//! A process's start time is its `starttime` in clock ticks after boot, plus
//! the boot time in whole seconds. `/proc/stat` derives its boot time from
//! the wall clock, so it moves whenever that is stepped: by NTP, or on every
//! resume from suspend. Start times read by different processes must
//! compare equal, as recorded ones must, so the first chasm process to read
//! the boot time on a boot pins it for every later one ([`boot_secs`]).
//! Rounding down both fields can put them almost a second plus a tick early.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::listen::{Listener, local};
use crate::procs::ArgsEnv;
use crate::sample::{Pressure, Proc, Usage};

/// `/proc/sys/kernel/random/boot_id`: changes on every boot.
pub fn boot_session_uuid() -> io::Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

/// When this boot started, in microseconds since the epoch, to the second.
pub fn boot_time_us() -> Option<u64> {
    boot_secs().map(|s| s * 1_000_000)
}

/// The boot time this boot's chasm processes share, read once: the `btime`
/// of `/proc/stat` as the first of them to ask read it, pinned in the
/// user's private directory under `/tmp`, else this process's own reading.
fn boot_secs() -> Option<u64> {
    static BOOT: OnceLock<Option<u64>> = OnceLock::new();
    *BOOT.get_or_init(|| {
        let kernel = kernel_boot_secs()?;
        // SAFETY: no preconditions.
        let uid = unsafe { libc::geteuid() };
        let dir = PathBuf::from(format!("/tmp/chasm-{uid}"));
        Some(
            boot_session_uuid()
                .ok()
                .and_then(|boot| pinned_boot_secs(&dir, uid, &boot, kernel))
                .unwrap_or(kernel),
        )
    })
}

/// `btime` of `/proc/stat`.
fn kernel_boot_secs() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    stat.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|s| s.trim().parse().ok())
}

/// The boot time pinned in `dir` for boot `boot`, pinning `kernel` if none
/// is: whichever process pins first wins, and every one reads its value.
/// `None` if `dir` isn't `uid`'s alone or can't be written.
fn pinned_boot_secs(dir: &std::path::Path, uid: u32, boot: &str, kernel: u64) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let _ = chasm_core::os::private_dir().create(dir);
    let meta = std::fs::symlink_metadata(dir).ok()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return None;
    }
    let name = format!("boot-time-{boot}");
    let path = dir.join(&name);
    let read = || -> Option<u64> { std::fs::read_to_string(&path).ok()?.trim().parse().ok() };
    if let Some(secs) = read() {
        return Some(secs);
    }
    // Written whole before it is linked into place, so no reader sees it
    // half written; a link fails where another process pinned first.
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{kernel}\n")).ok()?;
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {
            // Earlier boots' pins are no use now.
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let other = entry.file_name();
                let other = other.to_string_lossy();
                if other.starts_with("boot-time-") && other != name && !other.ends_with(".tmp") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            Some(kernel)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read(),
        Err(_) => None,
    }
}

/// How far the wall clock is ahead of start times, in whole seconds: how
/// much it was stepped forward since the boot time was pinned. 0 if it was
/// stepped back, which only makes start times later.
pub(crate) fn clock_stepped_us() -> u64 {
    match (kernel_boot_secs(), boot_secs()) {
        (Some(kernel), Some(pinned)) => kernel.saturating_sub(pinned) * 1_000_000,
        _ => 0,
    }
}

/// Clock ticks per second, as `/proc` counts times.
fn ticks_per_sec() -> u64 {
    static HZ: OnceLock<u64> = OnceLock::new();
    // SAFETY: no preconditions.
    *HZ.get_or_init(|| match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        n if n > 0 => n as u64,
        _ => 100,
    })
}

fn ticks_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(ticks_per_sec())) as u64
}

/// Round down to the same tick boundary as the start time in `proc`.
pub(crate) fn floor_to_tick_us(us: u64) -> u64 {
    let fraction = us % 1_000_000;
    let ticks = fraction * ticks_per_sec() / 1_000_000;
    us - fraction + ticks_ns(ticks) / 1000
}

/// Every pid on the system.
pub fn all_pids() -> io::Result<Vec<i32>> {
    Ok(std::fs::read_dir("/proc")?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect())
}

/// The fields of `/proc/<pid>/stat` after the name, the first being the
/// state (field 3), and the name.
fn stat(pid: i32) -> Option<(String, Vec<String>)> {
    let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    // The name is in parentheses and may hold spaces and parentheses itself.
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let name = raw.get(open + 1..close)?.to_owned();
    let fields = raw[close + 1..]
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    Some((name, fields))
}

/// Field `n` of `/proc/<pid>/stat`, counted from 1 as proc(5) does, from
/// the fields [`stat`] returns.
fn field<T: std::str::FromStr>(fields: &[String], n: usize) -> Option<T> {
    fields.get(n.checked_sub(3)?)?.parse().ok()
}

/// Whose `pid` is, as far as its user may look into it: its effective uid,
/// shown as the owner of the files in `/proc/<pid>`, unless it made itself
/// non-dumpable (as `sshd-session` and `ssh-agent` do; then they are
/// root's, though `/proc/<pid>` itself may not say so) or holds a
/// capability its user lacks (as `systemd --user` does). The kernel hides
/// such a process's working directory and environment from its user as
/// from anyone else, so it counts as root's.
fn euid(pid: i32) -> Option<u32> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let mut file = std::fs::File::open(format!("/proc/{pid}/status")).ok()?;
    let owner = file.metadata().ok()?.uid();
    // Root's whatever its capabilities.
    if owner == 0 {
        return Some(0);
    }
    let mut status = String::new();
    file.read_to_string(&mut status).ok()?;
    let mine = *OWN_CAPS.get_or_init(|| {
        let own = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        permitted_caps(&own).unwrap_or(0)
    });
    let caps = permitted_caps(&status)?;
    Some(if caps & !mine != 0 { 0 } else { owner })
}

static OWN_CAPS: OnceLock<u64> = OnceLock::new();

/// The permitted capabilities in process `status` text.
fn permitted_caps(status: &str) -> Option<u64> {
    let caps = status.lines().find_map(|l| l.strip_prefix("CapPrm:"))?;
    u64::from_str_radix(caps.trim(), 16).ok()
}

/// Process `pid` as the kernel describes it, or `None` if it is gone.
pub fn proc(pid: i32) -> Option<Proc> {
    let (name, fields) = stat(pid)?;
    let state = fields.first()?.as_str();
    let starttime: u64 = field(&fields, 22)?;
    let start_us = boot_secs()? * 1_000_000 + ticks_ns(starttime) / 1000;
    let tpgid: i32 = field(&fields, 8)?;
    Some(Proc {
        pid,
        ppid: field(&fields, 4)?,
        uid: euid(pid)?,
        pgid: field(&fields, 5)?,
        tpgid: tpgid.max(0),
        start_us,
        zombie: matches!(state, "Z" | "X"),
        name,
    })
}

/// The kernel's short name for `pid` (`/proc/<pid>/comm`), or `None` if it is gone.
pub fn proc_name(pid: i32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
    let bytes = raw.strip_suffix(b"\n").unwrap_or(&raw);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// The executable process `pid` runs.
pub fn exe_path(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// The working directory of `pid`, or `None` if it is gone or not this
/// user's.
pub fn cwd(pid: i32) -> Option<PathBuf> {
    let path = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    (!path.as_os_str().is_empty()).then_some(path)
}

/// Whether reading the working directory of `pid` is refused. An exiting
/// process has released it before it becomes a zombie, and reading it then
/// fails as not found instead.
pub fn hides_cwd(pid: i32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
        .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// Reads processes' arguments and environments, reusing one buffer.
pub struct ArgsBuf {
    buf: Vec<u8>,
}

impl ArgsBuf {
    pub fn new() -> io::Result<Self> {
        Ok(Self { buf: Vec::new() })
    }

    /// The arguments and environment entries of `pid`, or `None` if they
    /// can't be read: it is gone or not this user's. The environment is the
    /// one it started with.
    pub fn read(&mut self, pid: i32) -> Option<ArgsEnv<'_>> {
        use std::io::Read;
        self.buf.clear();
        std::fs::File::open(format!("/proc/{pid}/cmdline"))
            .ok()?
            .read_to_end(&mut self.buf)
            .ok()?;
        let split = self.buf.len();
        std::fs::File::open(format!("/proc/{pid}/environ"))
            .ok()?
            .read_to_end(&mut self.buf)
            .ok()?;
        let (args, env) = self.buf.split_at(split);
        // A kernel thread has no arguments.
        let args = entries(args);
        (!args.is_empty()).then(|| (args, entries(env)))
    }
}

/// The NUL-terminated strings of `buf`.
fn entries(buf: &[u8]) -> Vec<&[u8]> {
    match buf.strip_suffix(&[0]).unwrap_or(buf) {
        [] => Vec::new(),
        b => b.split(|&c| c == 0).collect(),
    }
}

/// What `pid` has used, or `None` if it is gone or not this user's.
pub fn usage(pid: i32) -> Option<Usage> {
    // SAFETY: no preconditions.
    if euid(pid)? != unsafe { libc::geteuid() } {
        return None;
    }
    let (_, fields) = stat(pid)?;
    let ticks = |a, b| -> Option<u64> {
        Some(field::<u64>(&fields, a)?.saturating_add(field(&fields, b)?))
    };
    Some(Usage {
        cpu_ns: ticks_ns(ticks(14, 15)?),
        child_cpu_ns: ticks_ns(ticks(16, 17)?),
        footprint: resident_bytes(&fields)?,
    })
}

/// Linux keeps no ledgers that split a process's memory this way.
pub fn own_memory() -> Option<crate::sample::OwnMemory> {
    None
}

/// The resident memory of `pid` in bytes, or `None` if it is gone.
pub fn resident(pid: i32) -> Option<u64> {
    resident_bytes(&stat(pid)?.1)
}

/// The resident set size in bytes: field 24 of `/proc/<pid>/stat`, in
/// pages, from the fields [`stat`] returns.
fn resident_bytes(fields: &[String]) -> Option<u64> {
    static PAGE: OnceLock<Option<u64>> = OnceLock::new();
    let page = (*PAGE.get_or_init(|| {
        // SAFETY: no preconditions.
        let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(n).ok().filter(|&n| n > 0)
    }))?;
    Some(field::<u64>(fields, 24)? * page)
}

/// How short of memory the host is, from the share of the last ten seconds
/// some or all tasks stalled on it (`/proc/pressure/memory`).
pub fn memory_pressure() -> Option<Pressure> {
    let psi = std::fs::read_to_string("/proc/pressure/memory").ok()?;
    let avg10 = |kind: &str| -> Option<f64> {
        let line = psi.lines().find(|l| l.starts_with(kind))?;
        line.split_whitespace()
            .find_map(|f| f.strip_prefix("avg10="))?
            .parse()
            .ok()
    };
    Some(if avg10("full")? >= 10.0 {
        Pressure::Critical
    } else if avg10("some")? >= 10.0 {
        Pressure::Warning
    } else {
        Pressure::Normal
    })
}

/// A value of `/proc/meminfo` text, in bytes.
fn meminfo(info: &str, key: &str) -> Option<u64> {
    let rest = info
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

/// The host's physical memory in bytes.
pub fn memory_size() -> Option<u64> {
    meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?, "MemTotal")
}

/// The host's memory in use, in bytes: all of it but what is available to
/// start new work without swapping.
pub fn memory_used() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    Some(meminfo(&info, "MemTotal")?.saturating_sub(meminfo(&info, "MemAvailable")?))
}

/// The host's online logical CPUs.
pub fn logical_cpus() -> Option<u32> {
    // SAFETY: no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u32::try_from(n).ok().filter(|&n| n > 0)
}

/// `CLOCK_BOOTTIME`, which keeps counting while the machine sleeps.
pub const MONOTONIC_CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

/// `TCP_LISTEN` in the `st` column of `/proc/net/tcp`.
const TCP_LISTEN: &str = "0A";

/// Reads processes' listening ports. Processes in one network namespace
/// share its socket tables, which are read once per sweep.
#[derive(Default)]
pub struct ListenReader {
    /// The local listening sockets of each network namespace read since
    /// the sweep began, keyed by what `/proc/<pid>/ns/net` links to, as
    /// (socket inode, listener).
    tables: HashMap<PathBuf, Vec<(u64, Listener)>>,
}

impl ListenReader {
    /// Starts a sweep: tables read before may have changed.
    pub fn begin_sweep(&mut self) {
        self.tables.clear();
    }

    /// The ports `pid` listens on, in no order and possibly repeated;
    /// `None` if its descriptors can't be read: it is gone or not this
    /// user's.
    pub fn listeners(&mut self, pid: i32) -> Option<Vec<(u64, Listener)>> {
        let inodes = socket_inodes(pid)?;
        if inodes.is_empty() {
            return Some(Vec::new());
        }
        let owned = |table: &[(u64, Listener)]| {
            table
                .iter()
                .filter(|(inode, _)| inodes.contains(inode))
                .copied()
                .collect()
        };
        // Without a namespace to key on, the table is read for this process
        // alone.
        let Ok(ns) = std::fs::read_link(format!("/proc/{pid}/ns/net")) else {
            return Some(owned(&net_listeners(pid)));
        };
        let table = self.tables.entry(ns).or_insert_with(|| net_listeners(pid));
        Some(owned(table))
    }
}

fn socket_inodes(pid: i32) -> Option<HashSet<u64>> {
    let mut inodes = HashSet::new();
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?.flatten() {
        let Ok(target) = std::fs::read_link(fd.path()) else {
            continue;
        };
        let target = target.as_os_str().as_bytes();
        if let Some(inode) = target
            .strip_prefix(b"socket:[")
            .and_then(|t| t.strip_suffix(b"]"))
            .and_then(|t| std::str::from_utf8(t).ok()?.parse::<u64>().ok())
        {
            inodes.insert(inode);
        }
    }

    Some(inodes)
}

pub fn accepted(pid: i32, server: std::net::SocketAddr, client: std::net::SocketAddr) -> bool {
    let Ok(ns) = std::fs::read_link(format!("/proc/{pid}/ns/net")) else {
        return false;
    };
    if std::fs::read_link("/proc/self/ns/net").ok() != Some(ns) {
        return false;
    }
    let Some(inodes) = socket_inodes(pid) else {
        return false;
    };
    ["tcp", "tcp6"].into_iter().any(|table| {
        let Ok(text) = std::fs::read_to_string(format!("/proc/self/net/{table}")) else {
            return false;
        };
        text.lines().skip(1).any(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let local = fields.next();
            let remote = fields.next();
            fields.next() == Some("01")
                && fields
                    .nth(5)
                    .and_then(|n| n.parse::<u64>().ok())
                    .is_some_and(|id| id != 0 && inodes.contains(&id))
                && local.and_then(endpoint) == Some(server)
                && remote.and_then(endpoint) == Some(client)
        })
    })
}

fn endpoint(raw: &str) -> Option<std::net::SocketAddr> {
    let (addr, port) = raw.split_once(':')?;
    Some(std::net::SocketAddr::new(
        hex_addr(addr)?,
        u16::from_str_radix(port, 16).ok()?,
    ))
}

/// The local listening sockets in the network namespace of `pid`, as
/// (socket inode, listener).
fn net_listeners(pid: i32) -> Vec<(u64, Listener)> {
    let mut out = Vec::new();
    for table in ["tcp", "tcp6"] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")) else {
            continue;
        };
        out.extend(text.lines().skip(1).filter_map(tcp_listener));
    }
    out
}

/// The socket inode and listener a line of `/proc/net/tcp{,6}` describes,
/// if it is listening on a loopback or wildcard address.
fn tcp_listener(line: &str) -> Option<(u64, Listener)> {
    let cols: Vec<&str> = line.split_whitespace().collect();
    if *cols.get(3)? != TCP_LISTEN {
        return None;
    }
    let inode = cols.get(9)?.parse().ok()?;
    let socket = endpoint(cols.get(1)?)?;
    let (addr, port) = (socket.ip(), socket.port());
    (port != 0 && local(addr)).then_some((inode, Listener { port, addr }))
}

/// An address as `/proc/net/tcp{,6}` prints it: its bytes in 32-bit words,
/// each in hex as the host reads it.
fn hex_addr(hex: &str) -> Option<IpAddr> {
    let mut bytes = Vec::with_capacity(16);
    for i in (0..hex.len()).step_by(8) {
        let word = u32::from_str_radix(hex.get(i..i + 8)?, 16).ok()?;
        bytes.extend(word.to_ne_bytes());
    }
    match bytes.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).ok()?))),
        16 => {
            let v6 = Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?);
            Some(match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_boot_time_read_on_a_boot_stands_for_later_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("chasm");
        // SAFETY: no preconditions.
        let uid = unsafe { libc::geteuid() };
        assert_eq!(pinned_boot_secs(&dir, uid, "a", 100), Some(100));
        // The wall clock was stepped since: the kernel's boot time moved.
        assert_eq!(pinned_boot_secs(&dir, uid, "a", 101), Some(100));
        assert_eq!(pinned_boot_secs(&dir, uid, "a", 99), Some(100));
        // A new boot pins its own and forgets the old one's.
        assert_eq!(pinned_boot_secs(&dir, uid, "b", 200), Some(200));
        assert_eq!(pinned_boot_secs(&dir, uid, "b", 201), Some(200));
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["boot-time-b"]);
    }

    #[test]
    fn a_boot_time_is_not_pinned_in_a_directory_others_can_reach() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("chasm");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: no preconditions.
        let uid = unsafe { libc::geteuid() };
        assert_eq!(pinned_boot_secs(&dir, uid, "a", 100), None);
        assert_eq!(pinned_boot_secs(&dir, uid + 1, "a", 100), None);
    }
}
