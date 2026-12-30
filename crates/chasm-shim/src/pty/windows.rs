use super::*;
use chasm_core::os::Signal;
use chasm_run::procs::Job;
use std::os::windows::{
    ffi::OsStrExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::ExitStatusExt,
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::{Console::*, Threading::*},
};

pub(super) struct Master {
    console: Mutex<Option<HPCON>>,
    job: Job,
}
impl Geometry {
    fn coord(self) -> COORD {
        COORD {
            X: self.cols as i16,
            Y: self.rows as i16,
        }
    }
}
impl Master {
    pub(super) fn resize(&self, size: Geometry) {
        if let Some(handle) = *self.console.lock().unwrap() {
            // SAFETY: the lock keeps the console open through the resize.
            let hr = unsafe { ResizePseudoConsole(handle, size.coord()) };
            if hr < 0 {
                log!("cannot resize ConPTY: {hr:#x}");
            }
        }
    }
    pub(super) fn close(&self) {
        if let Err(e) = self.job.terminate() {
            log!("cannot end terminal job: {e}");
        }
        if let Some(handle) = self.console.lock().unwrap().take() {
            // SAFETY: take transfers sole ownership. The reader keeps draining.
            unsafe { ClosePseudoConsole(handle) };
        }
    }
}
impl Drop for Master {
    fn drop(&mut self) {
        if self.console.get_mut().unwrap().is_some() {
            self.close()
        }
    }
}

pub(super) struct Process(OwnedHandle);
impl Process {
    pub(super) fn wait(&self) -> io::Result<ExitStatus> {
        let mut code = 0;
        // SAFETY: this process handle stays live and code is writable.
        unsafe {
            if WaitForSingleObject(self.0.as_raw_handle(), INFINITE) != WAIT_OBJECT_0
                || GetExitCodeProcess(self.0.as_raw_handle(), &mut code) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(ExitStatus::from_raw(code))
    }
}

pub(super) fn spawn(
    dir: &Path,
    intent: &Intent,
    boot: String,
    size: Geometry,
) -> Result<(Master, io::PipeReader, io::PipeWriter, Process, ChildInfo), String> {
    let err = |e: io::Error| e.to_string();
    Job::protect_shim().map_err(err)?;
    let job = Job::create(&intent.run_token).map_err(err)?;
    let (input, writer) = io::pipe().map_err(err)?;
    let (reader, output) = io::pipe().map_err(err)?;
    let mut handle = 0;
    // SAFETY: both pipe ends live through creation. ConPTY keeps its own copies.
    let hr = unsafe {
        CreatePseudoConsole(
            size.coord(),
            input.as_raw_handle(),
            output.as_raw_handle(),
            0,
            &mut handle,
        )
    };
    if hr < 0 {
        return Err(format!("CreatePseudoConsole: {hr:#x}"));
    }
    drop((input, output));
    let master = Master {
        console: Mutex::new(Some(handle)),
        job,
    };
    let (child, thread, pid) =
        create(intent, handle).map_err(|e| format!("cannot start terminal: {e}"))?;
    let result = common::resume_recorded(dir, intent, boot, &master.job, &child.0, pid, || {
        // SAFETY: the primary thread was created suspended and is still owned.
        match unsafe { ResumeThread(thread.as_raw_handle()) } {
            1 => Ok(()),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("unexpected primary thread suspend count")),
        }
    });
    match result {
        Ok(info) => Ok((master, reader, writer, child, info)),
        Err(e) => {
            // SAFETY: the child is still suspended, possibly outside the run job.
            unsafe { TerminateProcess(child.0.as_raw_handle(), 1) };
            let _ = child.wait();
            common::unrecord(dir);
            Err(e)
        }
    }
}

// Windows argv quoting doubles backslashes before quotes and the closing quote.
fn quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        out.extend(std::iter::repeat_n(
            '\\',
            if c == '"' { slashes * 2 + 1 } else { slashes },
        ));
        out.push(c);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

fn create(intent: &Intent, handle: HPCON) -> io::Result<(Process, OwnedHandle, i32)> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let program = intent.argv.first().ok_or_else(invalid)?;
    let wide = |s: &std::ffi::OsStr| {
        let mut v: Vec<_> = s.encode_wide().collect();
        if v.contains(&0) {
            return Err(invalid());
        }
        v.push(0);
        Ok(v)
    };
    let exe = wide(program.as_ref())?;
    let cwd = intent
        .cwd
        .as_ref()
        .map(|p| {
            // cmd treats even local verbatim drive paths as UNC paths.
            let path = p
                .to_str()
                .and_then(|s| s.strip_prefix(r"\\?\"))
                .filter(|s| s.as_bytes().get(1) == Some(&b':'));
            wide(path.map_or(p.as_os_str(), std::ffi::OsStr::new))
        })
        .transpose()?;
    // cmd parses the entire tail after /s /c itself, including embedded quotes.
    let line = if let [_, flag, script] = intent.argv.as_slice()
        && Path::new(program)
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("cmd.exe"))
        && flag == "/c"
    {
        format!("{} /d /s /c \"{}\"", quote(program), script)
    } else {
        intent
            .argv
            .iter()
            .map(|s| quote(s))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut line = wide(line.as_ref())?;
    let mut vars = std::collections::BTreeMap::new();
    for (key, value) in std::env::vars_os()
        .chain([
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
        ])
        .chain(intent.env.iter().map(|(k, v)| (k.into(), v.into())))
        .chain([(RUN_TOKEN_ENV.into(), intent.run_token.clone().into())])
    {
        let mut entry = key.clone();
        entry.push("=");
        entry.push(value);
        vars.insert(key.to_ascii_uppercase(), wide(&entry)?);
    }
    let mut env: Vec<u16> = vars.into_values().flatten().collect();
    env.push(0);
    // The detached shim starts a process group with Ctrl-C disabled.
    // Console children inherit that setting unless the parent clears it.
    // SAFETY: a null handler changes only this process's ignore flag.
    if unsafe { SetConsoleCtrlHandler(None, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut bytes = 0;
    // SAFETY: the first call measures the list. Word-aligned storage backs it
    // until deletion. All strings and the environment are NUL terminated.
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut bytes);
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // Null standard handles let ConPTY supply all three streams instead
        // of copying the detached shim's NUL input and log file.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.lpAttributeList = list;
        let mut pi = PROCESS_INFORMATION::default();
        let ok = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            handle as _,
            size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) != 0
            && CreateProcessW(
                exe.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                env.as_ptr().cast(),
                cwd.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                &startup.StartupInfo,
                &mut pi,
            ) != 0;
        let error = io::Error::last_os_error();
        DeleteProcThreadAttributeList(list);
        if !ok {
            return Err(error);
        }
        Ok((
            Process(OwnedHandle::from_raw_handle(pi.hProcess)),
            OwnedHandle::from_raw_handle(pi.hThread),
            pi.dwProcessId as i32,
        ))
    }
}

// ConPTY has no foreground group. Approximate it with the newest process
// at the deepest level of the shell's live process tree.
pub(super) fn foreground(root: i32) -> Option<(i32, String)> {
    let rows = chasm_run::sample::processes().ok()?;
    let mut current = vec![rows.iter().find(|p| p.pid == root)?];
    let mut seen = std::collections::HashSet::from([root]);
    loop {
        let next: Vec<_> = rows
            .iter()
            .filter(|p| {
                current
                    .iter()
                    .any(|parent| parent.pid == p.ppid && parent.start_us <= p.start_us)
                    && seen.insert(p.pid)
            })
            .collect();
        if next.is_empty() {
            return current
                .iter()
                .max_by_key(|p| p.start_us)
                .map(|p| (p.pid, p.name.clone()));
        }
        current = next;
    }
}

impl Shim {
    pub(super) fn windows_signal(&self, id: u64, role: Role, sig: i32, target: Option<i32>) {
        let signal = Signal::from_raw(sig);
        let unavailable = target.is_some_and(|pid| {
            !matches!(signal, Some(Signal::Interrupt))
                || pid == self.info.pid
                || foreground(self.info.pid).is_none_or(|(fg, _)| fg != pid)
        });
        let st = self.state();
        let refusal = if role != Role::Controller || st.fence.controller != Some(id) {
            Some(Refusal::NotController)
        } else if st.child_exited {
            Some(Refusal::ChildExited)
        } else if unavailable {
            Some(Refusal::Unavailable)
        } else {
            match signal {
                Some(Signal::Interrupt) => self
                    .writes
                    .push(vec![3], Class::Reply)
                    .err()
                    .map(|_| Refusal::Unavailable),
                Some(_) => self
                    .master
                    .job
                    .terminate()
                    .err()
                    .map(|_| Refusal::Unavailable),
                None => Some(Refusal::BadRequest),
            }
        };
        drop(st);
        if let Some(reason) = refusal {
            self.reply(id, refused(reason, None, "cannot signal terminal"))
        }
    }

    pub(super) fn read_pipe(&self, mut pipe: io::PipeReader) {
        // Keep blocking reads outside the emulator lock and service deadlines
        // even when the child is silent. Bound read-ahead for busy terminals.
        let (tx, rx) = mpsc::sync_channel(2);
        thread::spawn(move || {
            loop {
                let mut buf = vec![0; MAX_LOCKED_READ];
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => buf.truncate(n),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log!("cannot read ConPTY: {e}");
                        break;
                    }
                }
                if tx.send(buf).is_err() {
                    break;
                }
            }
        });
        let mut reported = Reported::default();
        let mut meta_interval = META_INTERVAL;
        let mut next = Instant::now() + meta_interval;
        loop {
            let deadline = self
                .term()
                .core
                .sync_deadline()
                .map_or(next, |d| d.min(next));
            let data = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let mut term = self.term();
            let mut out = Vec::new();
            let mut read = 0;
            let ended = matches!(data, Err(mpsc::RecvTimeoutError::Disconnected));
            if let Ok(bytes) = data {
                read = bytes.len();
                term.core.feed(&bytes, &mut out);
                meta_interval = META_INTERVAL;
                let soon = Instant::now() + META_INTERVAL;
                if next > soon {
                    next = soon;
                }
            }
            if ended
                || term
                    .core
                    .sync_deadline()
                    .is_some_and(|d| d <= Instant::now())
            {
                term.core.stop_sync(&mut out);
            }
            if read > 0 || !out.is_empty() || ended {
                self.publish(Some(&term), read as u64, out);
            }
            drop(term);
            if ended {
                break;
            }
            let now = Instant::now();
            if now >= next {
                if self.report_meta(&mut reported) {
                    meta_interval = META_INTERVAL;
                } else {
                    meta_interval = (meta_interval * 2).min(MAX_META_INTERVAL);
                }
                next = now + meta_interval;
            }
        }
    }
}
