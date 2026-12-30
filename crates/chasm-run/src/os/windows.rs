use crate::{
    listen::Listener,
    sample::{OwnMemory, Pressure, Proc, Usage},
};
use std::{io, path::PathBuf};

pub(crate) fn unsupported<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, FILETIME, INVALID_HANDLE_VALUE},
    System::{Diagnostics::ToolHelp::*, Threading::*},
};

fn creation(pid: u32) -> Option<u64> {
    // SAFETY: the owned process handle stays open for the query and all
    // four output pointers refer to separate writable FILETIMEs.
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if raw.is_null() {
            return None;
        }
        let process = OwnedHandle::from_raw_handle(raw);
        handle_creation(&process)
    }
}

pub(crate) fn handle_creation(process: &OwnedHandle) -> Option<u64> {
    // SAFETY: all four output buffers are writable for the call.
    unsafe {
        let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
        if GetProcessTimes(
            process.as_raw_handle(),
            &mut start,
            &mut end,
            &mut kernel,
            &mut user,
        ) == 0
        {
            return None;
        }
        let ticks = (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime);
        (ticks / 10).checked_sub(11_644_473_600_000_000)
    }
}

pub fn snapshot(only: Option<i32>) -> io::Result<Vec<Proc>> {
    let mut rows = Vec::new();
    // SAFETY: the snapshot is owned until enumeration ends. The entry
    // carries the size of the writable buffer passed to Toolhelp.
    unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(raw);
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while ok != 0 {
            let pid = entry.th32ProcessID as i32;
            if pid > 1
                && only.is_none_or(|id| id == pid)
                && let Some(start_us) = creation(entry.th32ProcessID)
            {
                let name = entry
                    .szExeFile
                    .split(|c| *c == 0)
                    .next()
                    .unwrap_or_default();
                rows.push(Proc {
                    pid,
                    ppid: entry.th32ParentProcessID as i32,
                    uid: 0,
                    pgid: 0,
                    tpgid: 0,
                    start_us,
                    zombie: false,
                    name: String::from_utf16_lossy(name),
                });
                if only.is_some() {
                    return Ok(rows);
                }
            }
            ok = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return Err(error);
        }
    }
    Ok(rows)
}
pub fn hides_cwd(_: i32) -> bool {
    false
}
pub fn logical_cpus() -> Option<u32> {
    std::thread::available_parallelism()
        .ok()?
        .get()
        .try_into()
        .ok()
}

pub struct ArgsBuf;
impl ArgsBuf {
    pub fn new() -> io::Result<Self> {
        unsupported()
    }
    pub fn read(&mut self, _: i32) -> Option<(Vec<&[u8]>, Vec<&[u8]>)> {
        None
    }
}
#[derive(Default)]
pub struct ListenReader;
impl ListenReader {
    pub fn begin_sweep(&mut self) {}
    pub fn listeners(&mut self, _: i32) -> Option<Vec<(u64, Listener)>> {
        None
    }
}
pub fn proc(pid: i32) -> Option<Proc> {
    snapshot(Some(pid)).ok()?.pop()
}
pub fn proc_name(pid: i32) -> Option<String> {
    proc(pid).map(|p| p.name)
}

#[test]
fn snapshot_matches_current_process() {
    let pid = std::process::id() as i32;
    let current = proc(pid).unwrap();
    assert!(current.start_us > 0);
    assert!(current.ppid > 0);
    assert!(current.name.ends_with(".exe"));
    assert!(
        snapshot(None).unwrap().iter().any(|row| row.pid == pid
            && row.start_us == current.start_us
            && row.name == current.name)
    );
}
pub fn usage(_: i32) -> Option<Usage> {
    None
}
pub fn resident(_: i32) -> Option<u64> {
    None
}
pub fn own_memory() -> Option<OwnMemory> {
    None
}
pub fn cwd(_: i32) -> Option<PathBuf> {
    None
}
pub fn memory_pressure() -> Option<Pressure> {
    None
}
pub fn memory_size() -> Option<u64> {
    None
}
pub fn memory_used() -> Option<u64> {
    None
}
