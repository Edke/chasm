//! The macOS kernel's answers, through `libproc`, `sysctl` and Mach.

use std::ffi::{CStr, OsStr};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::listen::{Listener, local};
use crate::procs::ArgsEnv;
use crate::sample::{OwnMemory, Pressure, Proc, Usage};

/// `kern.bootsessionuuid`: changes on every boot.
pub fn boot_session_uuid() -> io::Result<String> {
    let name = c"kern.bootsessionuuid";
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `buf` is valid for `len` bytes and `name` is NUL-terminated.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let value = CStr::from_bytes_until_nul(&buf[..len])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(value.to_string_lossy().into_owned())
}

/// When this boot started, in microseconds since the epoch.
pub fn boot_time_us() -> Option<u64> {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = size_of::<libc::timeval>();
    // SAFETY: `tv` and `len` describe a writable buffer of `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut tv).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && tv.tv_sec > 0).then(|| tv.tv_sec as u64 * 1_000_000 + tv.tv_usec as u64)
}

/// Every pid on the system.
pub fn all_pids() -> io::Result<Vec<i32>> {
    // SAFETY: a null buffer asks for the number of pids.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    // Leave room for processes started since.
    let mut pids = vec![0i32; count as usize + 256];
    let size = (pids.len() * size_of::<i32>()) as i32;
    // SAFETY: `pids` is valid for `size` bytes.
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(n as usize);
    Ok(pids)
}

/// Process `pid` as the kernel describes it, or `None` if it is gone.
pub fn proc(pid: i32) -> Option<Proc> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` is valid for `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: the kernel filled all `size` bytes.
    let info = unsafe { info.assume_init() };
    let name = match text(&info.pbi_name) {
        [] => text(&info.pbi_comm),
        name => name,
    };
    Some(Proc {
        pid,
        ppid: info.pbi_ppid as i32,
        uid: info.pbi_uid,
        pgid: info.pbi_pgid as i32,
        tpgid: info.e_tpgid as i32,
        start_us: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        zombie: info.pbi_status == libc::SZOMB,
        name: String::from_utf8_lossy(name).into_owned(),
    })
}

/// The kernel's short name for `pid`, or `None` if it is gone.
pub fn proc_name(pid: i32) -> Option<String> {
    proc(pid).map(|p| p.name)
}

/// `PROC_PIDCOALITIONINFO`, from XNU's private `sys/proc_info_private.h`.
const PROC_PIDCOALITIONINFO: libc::c_int = 20;

/// `struct proc_pidcoalitioninfo`.
#[repr(C)]
#[derive(Default)]
struct CoalitionInfo {
    /// By type: resource, then jetsam.
    ids: [u64; 2],
    reserved: [u64; 3],
}

/// The resource coalition of `pid`, or `None` if it is gone or the kernel
/// doesn't answer as expected.
pub fn coalition(pid: i32) -> Option<u64> {
    let mut info = CoalitionInfo::default();
    let size = size_of::<CoalitionInfo>() as i32;
    // SAFETY: `info` is valid for `size` bytes, and any bytes are valid
    // for it.
    let n =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDCOALITIONINFO, 0, (&raw mut info).cast(), size) };
    (n == size && info.ids[0] != 0).then_some(info.ids[0])
}

/// The bytes of a C string in a fixed array, up to its NUL or the array's
/// end.
fn text(array: &[libc::c_char]) -> &[u8] {
    // SAFETY: a C char array is bytes.
    let bytes = unsafe { std::slice::from_raw_parts(array.as_ptr().cast::<u8>(), array.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

/// The executable process `pid` runs.
pub fn exe_path(pid: i32) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is valid for its length.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(OsStr::from_bytes(&buf)))
}

/// The working directory of `pid`, or `None` if it is gone, not this
/// user's, or has none the kernel can name.
pub fn cwd(pid: i32) -> Option<PathBuf> {
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: `info` is valid for `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: the kernel filled all `size` bytes.
    let info = unsafe { info.assume_init() };
    let path = std::str::from_utf8(text(info.pvi_cdir.vip_path.as_flattened())).ok()?;
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Whether `pid` is alive. The kernel doesn't say why it named no working
/// directory, so a live process counts as hiding it.
pub fn hides_cwd(pid: i32) -> bool {
    proc(pid).is_some()
}

/// Reads processes' arguments and environments, reusing one buffer.
pub struct ArgsBuf {
    buf: Vec<u8>,
}

impl ArgsBuf {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            buf: vec![0; argmax()?],
        })
    }

    /// The arguments and environment entries of `pid`, or `None` if they
    /// can't be read: it is gone or not this user's. macOS withholds the
    /// environment of its platform binaries (`/bin/sleep`, `/bin/zsh`).
    pub fn read(&mut self, pid: i32) -> Option<ArgsEnv<'_>> {
        let mut len = self.buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: `buf` is valid for `len` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                self.buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        split_procargs(&self.buf[..len])
    }
}

/// `KERN_ARGMAX`: the size of the largest `KERN_PROCARGS2` buffer.
fn argmax() -> io::Result<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut argmax: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: `argmax` is valid for `len` bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    usize::try_from(argmax).map_err(|_| io::Error::other("negative KERN_ARGMAX"))
}

/// The arguments and environment entries of a `KERN_PROCARGS2` buffer, or
/// `None` if it is cut short before the last argument.
///
/// Layout: native `i32` argc, the executable path and its NUL, NUL padding,
/// `argc` NUL-terminated arguments, then NUL-terminated environment entries
/// up to an empty one or the end of the buffer. An empty first argument
/// can't be told from the padding, so the arguments then start one late.
fn split_procargs(buf: &[u8]) -> Option<ArgsEnv<'_>> {
    let (argc, rest) = buf.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    let mut strings = rest.split(|&b| b == 0);
    // The executable path, then its padding as empty strings.
    strings.next()?;
    let mut strings = strings.skip_while(|s| s.is_empty());
    let mut args = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        args.push(strings.next()?);
    }
    Some((args, strings.take_while(|s| !s.is_empty()).collect()))
}

/// What `pid` has used, or `None` if it is gone or not this user's.
pub fn usage(pid: i32) -> Option<Usage> {
    let mut info = MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `info` is valid for a `rusage_info_v2`, the flavor asked.
    let rc = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: the kernel filled it.
    let info = unsafe { info.assume_init() };
    Some(Usage {
        cpu_ns: ticks_ns(info.ri_user_time.saturating_add(info.ri_system_time)),
        child_cpu_ns: ticks_ns(
            info.ri_child_user_time
                .saturating_add(info.ri_child_system_time),
        ),
        footprint: info.ri_phys_footprint,
    })
}

/// The resident memory of `pid` in bytes, or `None` if it is gone or not
/// this user's.
pub fn resident(pid: i32) -> Option<u64> {
    let mut info = MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: `info` is valid for `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: the kernel filled all `size` bytes.
    (n == size).then(|| unsafe { info.assume_init() }.pti_resident_size)
}

/// What this process's own footprint is made of: the kernel's ledgers of
/// it and what the allocator has handed out.
pub fn own_memory() -> Option<OwnMemory> {
    let mut info = MaybeUninit::<TaskVmInfo>::zeroed();
    let mut count = (size_of::<TaskVmInfo>() / size_of::<libc::natural_t>()) as u32;
    // SAFETY: `info` is valid for `count` natural_t, the flavor asked, and
    // `mach_task_self_` is this task's port, set before `main`.
    let rc = unsafe {
        libc::task_info(
            mach_task_self_,
            TASK_VM_INFO,
            info.as_mut_ptr().cast(),
            &raw mut count,
        )
    };
    // A kernel too old for the ledgers fills fewer fields.
    if rc != libc::KERN_SUCCESS || count < TASK_VM_INFO_REV3_COUNT {
        return None;
    }
    // SAFETY: the kernel filled the fields up to revision 3.
    let info = unsafe { info.assume_init() };
    let ledger = |n: i64| u64::try_from(n).unwrap_or(0);
    let mut heap = MaybeUninit::<libc::malloc_statistics_t>::zeroed();
    // SAFETY: a null zone sums every zone; `heap` is writable.
    unsafe { libc::malloc_zone_statistics(std::ptr::null_mut(), heap.as_mut_ptr()) };
    // SAFETY: filled above.
    let heap = unsafe { heap.assume_init() };
    Some(OwnMemory {
        footprint: info.phys_footprint,
        surfaces: ledger(info.ledger_purgeable_nonvolatile)
            + ledger(info.ledger_purgeable_novolatile_compressed),
        graphics: ledger(info.ledger_tag_graphics_footprint)
            + ledger(info.ledger_tag_graphics_footprint_compressed),
        heap: heap.size_in_use as u64,
        heap_charged: malloc_charged(),
    })
}

/// The bytes of the allocator's regions the footprint counts: dirty or
/// compressed pages, in use or kept after they were freed. Only those
/// regions' pages are looked at; the others are told apart by their tag.
fn malloc_charged() -> u64 {
    /// `VM_MEMORY_MALLOC*` (`mach/vm_statistics.h`): the default, small,
    /// large, huge, tiny, large-reusable, large-reused, nano, medium and
    /// guarded zones.
    const MALLOC_TAGS: [u32; 10] = [1, 2, 3, 4, 7, 8, 9, 11, 12, 13];
    // SAFETY: no preconditions.
    let page = unsafe { libc::vm_page_size } as u64;
    let mut charged = 0;
    let mut address: u64 = 0;
    loop {
        let mut size: u64 = 0;
        let mut depth: u32 = 0;
        let mut short = MaybeUninit::<SubmapShortInfo>::zeroed();
        let mut count = (size_of::<SubmapShortInfo>() / 4) as u32;
        // SAFETY: `short` is valid for `count` natural_t; the short flavor
        // counts no pages.
        let rc = unsafe {
            mach_vm_region_recurse(
                mach_task_self_,
                &raw mut address,
                &raw mut size,
                &raw mut depth,
                short.as_mut_ptr().cast(),
                &raw mut count,
            )
        };
        if rc != libc::KERN_SUCCESS {
            break;
        }
        // SAFETY: filled by the kernel.
        let short = unsafe { short.assume_init() };
        if short.is_submap == 0 && MALLOC_TAGS.contains(&short.user_tag) {
            let mut at = address;
            let mut len: u64 = 0;
            let mut depth: u32 = 0;
            let mut info = MaybeUninit::<SubmapInfo>::zeroed();
            let mut count = (size_of::<SubmapInfo>() / 4) as u32;
            // SAFETY: as above, for the long flavor.
            let rc = unsafe {
                mach_vm_region_recurse(
                    mach_task_self_,
                    &raw mut at,
                    &raw mut len,
                    &raw mut depth,
                    info.as_mut_ptr().cast(),
                    &raw mut count,
                )
            };
            if rc == libc::KERN_SUCCESS && at == address {
                // SAFETY: filled by the kernel.
                let info = unsafe { info.assume_init() };
                charged += u64::from(info.pages_dirtied + info.pages_swapped_out) * page;
            }
        }
        address = address.saturating_add(size);
    }
    charged
}

/// `struct vm_region_submap_short_info_64` (`mach/vm_region.h`).
#[repr(C, packed(4))]
struct SubmapShortInfo {
    protection: i32,
    max_protection: i32,
    inheritance: u32,
    offset: u64,
    user_tag: u32,
    ref_count: u32,
    shadow_depth: u16,
    external_pager: u8,
    share_mode: u8,
    is_submap: i32,
    behavior: i32,
    object_id: u32,
    user_wired_count: u16,
    flags: u16,
}

/// `struct vm_region_submap_info_64` (`mach/vm_region.h`), its v0 fields.
#[repr(C, packed(4))]
struct SubmapInfo {
    protection: i32,
    max_protection: i32,
    inheritance: u32,
    offset: u64,
    user_tag: u32,
    pages_resident: u32,
    pages_shared_now_private: u32,
    pages_swapped_out: u32,
    pages_dirtied: u32,
    ref_count: u32,
    shadow_depth: u16,
    external_pager: u8,
    share_mode: u8,
    is_submap: i32,
    behavior: i32,
    object_id: u32,
    user_wired_count: u16,
    flags: u16,
}

const TASK_VM_INFO: libc::task_flavor_t = 22;
/// `task_vm_info` up to its revision 3 ledgers, in `natural_t`.
const TASK_VM_INFO_REV3_COUNT: u32 = (size_of::<TaskVmInfo>() / 4) as u32;

/// `struct task_vm_info` (`mach/task_info.h`) through revision 3, which
/// `#pragma pack(4)` lays out.
#[repr(C, packed(4))]
struct TaskVmInfo {
    virtual_size: u64,
    region_count: i32,
    page_size: i32,
    resident_size: u64,
    resident_size_peak: u64,
    device: u64,
    device_peak: u64,
    internal: u64,
    internal_peak: u64,
    external: u64,
    external_peak: u64,
    reusable: u64,
    reusable_peak: u64,
    purgeable_volatile_pmap: u64,
    purgeable_volatile_resident: u64,
    purgeable_volatile_virtual: u64,
    compressed: u64,
    compressed_peak: u64,
    compressed_lifetime: u64,
    phys_footprint: u64,
    min_address: u64,
    max_address: u64,
    ledger_phys_footprint_peak: i64,
    ledger_purgeable_nonvolatile: i64,
    ledger_purgeable_novolatile_compressed: i64,
    ledger_purgeable_volatile: i64,
    ledger_purgeable_volatile_compressed: i64,
    ledger_tag_network_nonvolatile: i64,
    ledger_tag_network_nonvolatile_compressed: i64,
    ledger_tag_network_volatile: i64,
    ledger_tag_network_volatile_compressed: i64,
    ledger_tag_media_footprint: i64,
    ledger_tag_media_footprint_compressed: i64,
    ledger_tag_media_nofootprint: i64,
    ledger_tag_media_nofootprint_compressed: i64,
    ledger_tag_graphics_footprint: i64,
    ledger_tag_graphics_footprint_compressed: i64,
    ledger_tag_graphics_nofootprint: i64,
    ledger_tag_graphics_nofootprint_compressed: i64,
    ledger_tag_neural_footprint: i64,
    ledger_tag_neural_footprint_compressed: i64,
    ledger_tag_neural_nofootprint: i64,
    ledger_tag_neural_nofootprint_compressed: i64,
}

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

// Declared here: `libc` deprecates its own declarations of these.
unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::c_int;
    fn mach_host_self() -> libc::mach_port_t;
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_region_recurse(
        task: libc::mach_port_t,
        address: *mut u64,
        size: *mut u64,
        depth: *mut u32,
        info: *mut i32,
        count: *mut u32,
    ) -> libc::kern_return_t;
}

/// Mach absolute time units, as `proc_pid_rusage` counts CPU time, in
/// nanoseconds.
fn ticks_ns(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `info` is writable.
        let rc = unsafe { mach_timebase_info(&raw mut info) };
        if rc == 0 && info.numer > 0 && info.denom > 0 {
            (info.numer, info.denom)
        } else {
            (1, 1)
        }
    });
    (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
}

/// `kern.memorystatus_vm_pressure_level`, or `None` if it can't be read.
pub fn memory_pressure() -> Option<Pressure> {
    match sysctl_int::<i32>(c"kern.memorystatus_vm_pressure_level")? {
        1 => Some(Pressure::Normal),
        2 => Some(Pressure::Warning),
        4 => Some(Pressure::Critical),
        _ => None,
    }
}

/// The host's physical memory in bytes (`hw.memsize`).
pub fn memory_size() -> Option<u64> {
    sysctl_int::<u64>(c"hw.memsize")
}

fn vm_stats() -> Option<libc::vm_statistics64> {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // One send right for the process's life: each call would add one.
    // SAFETY: no preconditions.
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let mut stats = MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` is valid for `count` integers, as the flavor asks.
    let rc = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        )
    };
    // SAFETY: zeroed, then filled as far as the kernel knows the flavor.
    (rc == libc::KERN_SUCCESS).then(|| unsafe { stats.assume_init() })
}

/// The host's memory in use, in bytes, as Activity Monitor's Memory Used
/// counts it: app memory (anonymous pages less purgeable ones), wired
/// memory and what the compressor holds.
pub fn memory_used() -> Option<u64> {
    let stats = vm_stats()?;
    // SAFETY: a constant the kernel sets before the process runs.
    let page = unsafe { libc::vm_page_size } as u64;
    let pages = u64::from(
        stats
            .internal_page_count
            .saturating_sub(stats.purgeable_count),
    ) + u64::from(stats.wire_count)
        + u64::from(stats.compressor_page_count);
    Some(pages * page)
}

/// Pages in the compressor per page it takes.
pub fn compression_ratio() -> Option<f64> {
    let stats = vm_stats()?;
    let held = stats.total_uncompressed_pages_in_compressor;
    let taken = u64::from(stats.compressor_page_count);
    (taken > 0).then(|| (held as f64 / taken as f64).max(1.0))
}

/// The host's logical CPUs (`hw.logicalcpu`).
pub fn logical_cpus() -> Option<u32> {
    sysctl_int::<i32>(c"hw.logicalcpu").and_then(|n| u32::try_from(n).ok())
}

fn sysctl_int<T: Copy + Default>(name: &CStr) -> Option<T> {
    let mut value = T::default();
    let mut len = size_of::<T>();
    // SAFETY: `value` is valid for `len` bytes and `name` is NUL-terminated.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == size_of::<T>()).then_some(value)
}

/// `CLOCK_MONOTONIC`, which on macOS keeps counting while the Mac sleeps.
pub const MONOTONIC_CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;

/// `PROC_PIDFDSOCKETINFO`'s flavor of `proc_pidfdinfo`, and the size of
/// the `socket_fdinfo` it fills, from `<sys/proc_info.h>`.
const PROC_PIDFDSOCKETINFO: i32 = 3;
const SOCKET_FDINFO: usize = 792;
const PROX_FDTYPE_SOCKET: u32 = 2;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_LISTEN: i32 = 1;
const INI_IPV4: u8 = 0x1;
const INI_IPV6: u8 = 0x2;

/// Where `socket_fdinfo`'s fields sit: its `socket_info` after the
/// 24-byte `proc_fileinfo`, and the `tcp_sockinfo` in its union.
mod at {
    const PSI: usize = 24;
    pub const KIND: usize = PSI + 232;
    const PROTO: usize = PSI + 240;
    pub const FPORT: usize = PROTO;
    pub const GENERATION: usize = PROTO + 8;
    pub const FADDR: usize = PROTO + 32;
    pub const LPORT: usize = PROTO + 4;
    pub const VFLAG: usize = PROTO + 24;
    /// The local address: an `in6_addr`, or an IPv4 one in its last 4
    /// bytes.
    pub const LADDR: usize = PROTO + 48;
    pub const STATE: usize = PROTO + 80;
}

#[repr(C, align(8))]
struct SocketFdInfo([u8; SOCKET_FDINFO]);

impl SocketFdInfo {
    fn bytes<const N: usize>(&self, at: usize) -> [u8; N] {
        self.0[at..at + N].try_into().expect("in bounds")
    }

    fn i32(&self, at: usize) -> i32 {
        i32::from_ne_bytes(self.bytes(at))
    }

    /// The listener it describes, if it is a TCP socket listening on a
    /// loopback or wildcard address.
    fn listener(&self) -> Option<Listener> {
        if self.i32(at::KIND) != SOCKINFO_TCP || self.i32(at::STATE) != TSI_S_LISTEN {
            return None;
        }
        // A network-order port, widened to an int.
        let port = u16::from_be(self.i32(at::LPORT) as u16);
        let addr = self.address(at::LADDR)?;
        (port != 0 && local(addr)).then_some(Listener { port, addr })
    }

    fn address(&self, offset: usize) -> Option<IpAddr> {
        let flags = self.0[at::VFLAG];
        let six: [u8; 16] = self.bytes(offset);
        let addr = if flags & INI_IPV6 != 0 {
            let v6 = Ipv6Addr::from(six);
            match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            }
        } else if flags & INI_IPV4 != 0 {
            IpAddr::V4(Ipv4Addr::from(self.bytes::<4>(offset + 12)))
        } else {
            return None;
        };
        Some(addr)
    }
}

pub fn accepted(pid: i32, server: std::net::SocketAddr, client: std::net::SocketAddr) -> bool {
    let mut found = false;
    ListenReader::default()
        .visit(pid, |info| {
            found |= info.i32(at::KIND) == SOCKINFO_TCP
                && u16::from_be(info.i32(at::LPORT) as u16) == server.port()
                && u16::from_be(info.i32(at::FPORT) as u16) == client.port()
                && info.address(at::LADDR) == Some(server.ip())
                && info.address(at::FADDR) == Some(client.ip());
        })
        .is_some()
        && found
}

/// Reads processes' listening ports, reusing one buffer.
#[derive(Default)]
pub struct ListenReader {
    fds: Vec<libc::proc_fdinfo>,
}

impl ListenReader {
    /// Starts a sweep. Each process's sockets are read afresh, so nothing
    /// carries over.
    pub fn begin_sweep(&mut self) {}

    /// The ports `pid` listens on, in no order and possibly repeated;
    /// `None` if its descriptors can't be read: it is gone or not this
    /// user's.
    pub fn listeners(&mut self, pid: i32) -> Option<Vec<(u64, Listener)>> {
        let mut out = Vec::new();
        self.visit(pid, |info| {
            if let Some(l) = info.listener() {
                out.push((u64::from_ne_bytes(info.bytes(at::GENERATION)), l));
            }
        })?;
        Some(out)
    }

    fn visit(&mut self, pid: i32, mut inspect: impl FnMut(&SocketFdInfo)) -> Option<()> {
        let entry = size_of::<libc::proc_fdinfo>();
        // A first call says how many there are, plus room the kernel adds.
        // SAFETY: a null buffer asks for the size.
        let want =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if want <= 0 {
            return None;
        }
        // Room for some opened since; a full buffer may have left some
        // out, so it grows and reads again.
        let mut room = want as usize / entry + 16;
        let mut n = 0;
        for _ in 0..3 {
            if self.fds.len() < room {
                self.fds.resize(
                    room,
                    libc::proc_fdinfo {
                        proc_fd: 0,
                        proc_fdtype: 0,
                    },
                );
            }
            let bytes = i32::try_from(self.fds.len() * entry).ok()?;
            // SAFETY: `fds` holds `bytes` bytes of entries.
            n = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    self.fds.as_mut_ptr().cast(),
                    bytes,
                )
            };
            if n <= 0 {
                return None;
            }
            if (n as usize) < self.fds.len() * entry {
                break;
            }
            room = self.fds.len() * 2;
        }
        let mut info = SocketFdInfo([0; SOCKET_FDINFO]);
        for fd in &self.fds[..n as usize / entry] {
            if fd.proc_fdtype != PROX_FDTYPE_SOCKET {
                continue;
            }
            // SAFETY: `info` is valid for its size.
            let got = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    info.0.as_mut_ptr().cast(),
                    SOCKET_FDINFO as i32,
                )
            };
            // A descriptor closed since is no listener.
            if got <= 0 || got as usize != SOCKET_FDINFO {
                continue;
            }
            inspect(&info);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procargs2(exec: &str, pad: usize, args: &[&str], env: &[&str]) -> Vec<u8> {
        let mut buf = (args.len() as i32).to_ne_bytes().to_vec();
        buf.extend(exec.as_bytes());
        buf.extend(vec![0; 1 + pad]);
        for s in args.iter().chain(env) {
            buf.extend(s.as_bytes());
            buf.push(0);
        }
        buf
    }

    fn env_of(buf: &[u8]) -> Option<Vec<&[u8]>> {
        split_procargs(buf).map(|(_, env)| env)
    }

    #[test]
    fn procargs_split_into_arguments_and_environment() {
        let buf = procargs2("/bin/x", 3, &["x", "CHASM_RUN_ID=r1"], &["A=1"]);
        let (args, env) = split_procargs(&buf).unwrap();
        assert_eq!(args, [&b"x"[..], b"CHASM_RUN_ID=r1"]);
        assert_eq!(env, [&b"A=1"[..]]);
        let buf = procargs2("/bin/x", 0, &["x", ""], &["A=1", "B=2"]);
        assert_eq!(env_of(&buf).unwrap(), [&b"A=1"[..], b"B=2"]);
        let mut buf = procargs2("/bin/x", 2, &["x"], &["A=1", ""]);
        buf.extend(b"CHASM_RUN_ID=r1\0");
        assert_eq!(
            env_of(&buf).unwrap(),
            [&b"A=1"[..]],
            "past the end of the environment"
        );
        assert_eq!(env_of(&[1, 0]), None);
        assert_eq!(
            env_of(&procargs2("/bin/x", 0, &["x", "y"], &[])[..12]),
            None
        );
    }
}
