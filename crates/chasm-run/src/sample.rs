//! Process queries for sampling what processes use: the process table,
//! each process's CPU time, memory footprint, session, working directory
//! and arguments, and the host's memory. Nothing is signalled.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use crate::os;

/// A process of the table [`processes`] reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub uid: u32,
    pub pgid: i32,
    /// The foreground process group of its controlling terminal; 0 without
    /// one.
    pub tpgid: i32,
    /// Start time in microseconds since the Unix epoch.
    pub start_us: u64,
    pub zombie: bool,
    /// The kernel's short name for it: its executable's, up to 32 bytes on
    /// macOS and 15 on Linux.
    pub name: String,
}

/// Every process on the system the kernel describes to this user.
pub fn processes() -> io::Result<Vec<Proc>> {
    #[cfg(windows)]
    return os::snapshot(None);
    #[cfg(unix)]
    Ok(os::all_pids()?
        .into_iter()
        .filter(|&pid| pid > 1)
        .filter_map(os::proc)
        .collect())
}

/// Process `pid`, or `None` if it is gone.
pub fn proc(pid: i32) -> Option<Proc> {
    os::proc(pid)
}

/// The kernel's short name for `pid`, or `None` if it is gone.
pub fn proc_name(pid: i32) -> Option<String> {
    os::proc_name(pid)
}

/// When `pid` started, in microseconds since the Unix epoch, or `None` if
/// it is gone: with the pid, which process it is.
pub fn start_us(pid: i32) -> Option<u64> {
    os::proc(pid).map(|p| p.start_us)
}

/// The coalition macOS counts `pid` in: launchd starts every app and
/// service in a new one, and what they start stays in it whatever becomes
/// of its parent, group or session. `None` if it can't be read, and on
/// other systems.
pub fn coalition(pid: i32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    return os::coalition(pid);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// The session of `pid`, or `None` if it is gone.
#[cfg(windows)]
pub fn sid(_: i32) -> Option<i32> {
    None
}
#[cfg(unix)]
pub fn sid(pid: i32) -> Option<i32> {
    // SAFETY: no preconditions.
    let sid = unsafe { libc::getsid(pid) };
    (sid > 0).then_some(sid)
}

/// What a process has used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// CPU time it ran, user and system, in nanoseconds.
    pub cpu_ns: u64,
    /// CPU time of the children it has reaped, in nanoseconds.
    pub child_cpu_ns: u64,
    /// Physical footprint in bytes, as Activity Monitor's Memory column; its
    /// resident memory on Linux.
    pub footprint: u64,
}

/// What `pid` has used, or `None` if it is gone or not this user's.
pub fn usage(pid: i32) -> Option<Usage> {
    os::usage(pid)
}

/// The resident memory of `pid` in bytes, or `None` if it is gone or not
/// this user's.
pub fn resident(pid: i32) -> Option<u64> {
    os::resident(pid)
}

/// What this process's own footprint is made of, as the kernel's ledgers
/// and the allocator count it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnMemory {
    /// The physical footprint, as [`Usage::footprint`] reads it.
    pub footprint: u64,
    /// Purgeable memory kept non-volatile, compressed or not: in a GPUI
    /// app chiefly the IOSurfaces its windows draw into.
    pub surfaces: u64,
    /// Memory the GPU driver tags as graphics, compressed or not: textures
    /// and buffers.
    pub graphics: u64,
    /// Bytes the allocator has handed out and not had back.
    pub heap: u64,
    /// What the allocator's own regions are charged: `heap`, and memory
    /// freed but kept for reuse.
    pub heap_charged: u64,
}

/// What this process's own memory is made of, or `None` where the kernel
/// doesn't say (Linux).
pub fn own_memory() -> Option<OwnMemory> {
    os::own_memory()
}

/// The working directory of `pid`, or `None` if it is gone, not this
/// user's, or has none the kernel can name.
pub fn cwd(pid: i32) -> Option<PathBuf> {
    os::cwd(pid)
}

/// Whether `pid` is alive and keeps its working directory from this user,
/// once [`cwd`] has named none. A process that is exiting has no working
/// directory left and hides nothing.
pub fn hides_cwd(pid: i32) -> bool {
    os::hides_cwd(pid)
}

/// Reads processes' arguments, reusing one buffer.
pub struct ArgsReader {
    buf: os::ArgsBuf,
}

impl ArgsReader {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            buf: os::ArgsBuf::new()?,
        })
    }

    /// The arguments of `pid`, its program first, or `None` if they can't
    /// be read: it is gone or not this user's.
    pub fn args(&mut self, pid: i32) -> Option<Vec<String>> {
        let (args, _) = self.buf.read(pid)?;
        Some(
            args.into_iter()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        )
    }

    /// The environment of `pid`, or `None` if it can't be read: it is gone
    /// or not this user's. A platform binary's reads empty on macOS.
    pub fn env(&mut self, pid: i32) -> Option<BTreeMap<String, String>> {
        let (_, env) = self.buf.read(pid)?;
        Some(
            env.into_iter()
                .filter_map(|entry| {
                    let entry = String::from_utf8_lossy(entry);
                    let (key, value) = entry.split_once('=')?;
                    Some((key.to_owned(), value.to_owned()))
                })
                .collect(),
        )
    }
}

/// How short of memory the host is, as the kernel reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
}

/// How short of memory the host is, or `None` if it can't be read.
pub fn memory_pressure() -> Option<Pressure> {
    os::memory_pressure()
}

/// The host's physical memory in bytes.
pub fn memory_size() -> Option<u64> {
    os::memory_size()
}

/// The host's memory in use, in bytes: on macOS as Activity Monitor's
/// Memory Used counts it.
pub fn memory_used() -> Option<u64> {
    os::memory_used()
}

/// How many bytes of memory the system holds in one, where it compresses
/// what isn't used: 1 or more, `None` if nothing is compressed or it can't
/// be read. macOS only.
pub fn compression_ratio() -> Option<f64> {
    #[cfg(target_os = "macos")]
    return os::compression_ratio();
    #[cfg(not(target_os = "macos"))]
    None
}

/// The host's logical CPUs.
pub fn logical_cpus() -> Option<u32> {
    os::logical_cpus()
}

/// Milliseconds on a clock that keeps counting while the machine sleeps,
/// from an arbitrary start.
#[cfg(windows)]
pub fn monotonic_ms() -> i64 {
    // SAFETY: GetTickCount64 takes no arguments.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() as i64 }
}
#[cfg(unix)]
pub fn monotonic_ms() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out pointer.
    unsafe { libc::clock_gettime(os::MONOTONIC_CLOCK, &mut ts) };
    ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn reads_this_process() {
        let me = std::process::id() as i32;
        let table = processes().unwrap();
        let p = table.iter().find(|p| p.pid == me).expect("listed");
        assert!(!p.zombie);
        assert!(!p.name.is_empty());
        assert_eq!(proc_name(me), Some(p.name.clone()));
        assert!(sid(me).is_some());
        // Burn a little CPU so it shows, well over Linux's 10 ms ticks.
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(50) {
            x = x.wrapping_add(std::hint::black_box(1));
        }
        let u = usage(me).unwrap();
        assert!(u.cpu_ns >= 20_000_000, "{u:?} {x}");
        assert!(u.footprint > 0);
        assert!(resident(me).unwrap() > 0);
        assert_eq!(cwd(me), std::env::current_dir().ok());
        let mut reader = ArgsReader::new().unwrap();
        assert!(!reader.args(me).unwrap().is_empty());
        let env = reader.env(me).unwrap();
        assert_eq!(env.get("PATH"), std::env::var("PATH").ok().as_ref());
        assert!(memory_size().unwrap() > 0);
        let used = memory_used().unwrap();
        assert!(used > 0 && used < memory_size().unwrap(), "{used}");
        assert!(logical_cpus().unwrap() > 0);
        assert!(memory_pressure().is_some());
    }
}
