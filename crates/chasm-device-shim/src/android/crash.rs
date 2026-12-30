//! Parses Android Java (`AndroidRuntime`), native (`F/DEBUG`), and ANR
//! (`ActivityManager`) crash diagnostics from binary logcat entries.
//!
//! Safety rules:
//! - Discards unrelated guest helper / `uiautomator` crashes.
//! - Strips raw `MotionEvent` coordinates, touch positions, and pointer dumps
//!   from ANR summaries and parallel `WindowManager` / `InputDispatcher` logs.
//! - Never sets `Crash.file` to a guest filesystem path (`file: None`).
//! - Scrubs all known secrets before emitting.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chasm_device_protocol::journal::{Crash, LogLevel, LogLine};

use super::logcat::{BUFFER_CRASH, PRIO_FATAL, RawLogEntry};
use crate::secrets::Secrets;

const MAX_FRAMES: usize = 8;
const MAX_REPORT_BYTES: usize = 8192;

/// Outcome of feeding one [`RawLogEntry`] into [`CrashAssembler`].
#[derive(Debug, Default)]
pub struct Ingested {
    pub log: Option<LogLine>,
    pub crash: Option<Crash>,
}

/// Stateful assembler for multi-line Android crash dumps (`F/DEBUG`) and
/// single-record Java fatal exceptions & ANRs.
#[derive(Default)]
pub struct CrashAssembler {
    /// Active native `F/DEBUG` tombstone buffers keyed by reporter PID.
    native_dumps: HashMap<i32, NativeDump>,
}

struct NativeDump {
    lines: Vec<String>,
    process: Option<String>,
    reason: Option<String>,
    frames: Vec<String>,
    last_activity: Instant,
}

impl Default for NativeDump {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            process: None,
            reason: None,
            frames: Vec::new(),
            last_activity: Instant::now(),
        }
    }
}

impl CrashAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Processes one logcat entry, returning an optional scrubbed [`LogLine`]
    /// and/or [`Crash`].
    pub fn ingest(
        &mut self,
        entry: &RawLogEntry,
        process_name: String,
        subsystem: String,
        secrets: &Secrets,
    ) -> Ingested {
        let mut out = Ingested::default();

        // 1. Java fatal exceptions (`AndroidRuntime`).
        if entry.tag == "AndroidRuntime" && entry.message.contains("FATAL EXCEPTION") {
            if let Some(mut crash) = parse_java_crash(&entry.message, secrets) {
                scrub_crash(&mut crash, secrets);
                out.crash = Some(crash);
            }
            return out;
        }

        // 2. Native `F/DEBUG` tombstone backtraces.
        if entry.tag == "DEBUG" && (entry.priority >= PRIO_FATAL || entry.buffer_id == BUFFER_CRASH)
        {
            if let Some(mut crash) = self.ingest_native_debug(entry.pid, &entry.message, secrets) {
                scrub_crash(&mut crash, secrets);
                out.crash = Some(crash);
            }
            return out;
        }

        // 3. ANR summaries from `ActivityManager` (strip raw MotionEvent coordinates!).
        if entry.tag == "ActivityManager" && entry.message.contains("ANR in ") {
            let (mut crash, mut line) = parse_safe_anr(&entry.message);
            scrub_crash(&mut crash, secrets);
            scrub_log(&mut line, secrets);
            out.crash = Some(crash);
            out.log = Some(line);
            return out;
        }

        // 4. Drop raw MotionEvent / pointer coordinate chatter from system input logs.
        if is_sensitive_input_log(&entry.tag, &entry.message) {
            return out;
        }

        if entry.keep_by_default() {
            let mut line = entry.to_log_line(process_name, subsystem);
            scrub_log(&mut line, secrets);
            out.log = Some(line);
        }
        out
    }

    /// Flushes any pending native `F/DEBUG` dumps idle for at least `max_idle`.
    pub fn flush_idle(&mut self, max_idle: Duration, secrets: &Secrets) -> Vec<Crash> {
        let now = Instant::now();
        let ready: Vec<i32> = self
            .native_dumps
            .iter()
            .filter(|(_, d)| now.saturating_duration_since(d.last_activity) >= max_idle)
            .map(|(&pid, _)| pid)
            .collect();
        let mut crashes = Vec::new();
        for pid in ready {
            if let Some(dump) = self.native_dumps.remove(&pid)
                && let Some(mut crash) = finalize_native_dump(dump, secrets)
            {
                scrub_crash(&mut crash, secrets);
                crashes.push(crash);
            }
        }
        crashes
    }

    /// Flushes any pending native `F/DEBUG` dump (e.g. on EOF or read error).
    pub fn flush(&mut self, secrets: &Secrets) -> Vec<Crash> {
        let mut crashes = Vec::new();
        for (_, dump) in self.native_dumps.drain() {
            if let Some(mut crash) = finalize_native_dump(dump, secrets) {
                scrub_crash(&mut crash, secrets);
                crashes.push(crash);
            }
        }
        crashes
    }

    fn ingest_native_debug(
        &mut self,
        reporter_pid: i32,
        line: &str,
        secrets: &Secrets,
    ) -> Option<Crash> {
        let mut completed = None;
        if line.starts_with("*** *** *** ***") {
            if let Some(prev) = self.native_dumps.remove(&reporter_pid) {
                completed = finalize_native_dump(prev, secrets);
            }
            self.native_dumps
                .insert(reporter_pid, NativeDump::default());
        }
        let dump = self.native_dumps.entry(reporter_pid).or_default();
        dump.last_activity = Instant::now();
        if dump.lines.len() < 128 {
            dump.lines.push(line.to_owned());
        }
        if let Some(proc_name) = parse_native_cmdline(line) {
            dump.process = Some(proc_name);
        }
        if dump.reason.is_none()
            && (line.starts_with("signal ") || line.starts_with("Abort message:"))
        {
            dump.reason = Some(line.trim().to_owned());
        } else if let Some(existing) = &mut dump.reason
            && line.starts_with("Abort message:")
            && !existing.contains("Abort message:")
        {
            existing.push_str("; ");
            existing.push_str(line.trim());
        }
        if let Some(frame) = parse_native_frame(line)
            && dump.frames.len() < MAX_FRAMES * 2
        {
            dump.frames.push(frame);
        }
        completed
    }
}

/// Parses a Java `AndroidRuntime` fatal exception payload, scrubbing secrets
/// before truncating the report.
pub fn parse_java_crash(message: &str, secrets: &Secrets) -> Option<Crash> {
    let mut process = String::new();
    let mut reason = String::new();
    let mut caused_by = None;
    let mut all_frames = Vec::new();
    let mut app_frames = Vec::new();

    for raw_line in message.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("Process:") {
            let name = rest.split(',').next().unwrap_or("").trim();
            process = name.to_owned();
        } else if let Some(rest) = line.strip_prefix("Caused by:") {
            caused_by = Some(rest.trim().to_owned());
        } else if let Some(frame) = line.strip_prefix("at ") {
            let frame = frame.trim().to_owned();
            if !process.is_empty() && frame.starts_with(&process) {
                app_frames.push(frame.clone());
            }
            all_frames.push(frame);
        } else if reason.is_empty()
            && !line.is_empty()
            && !line.starts_with("FATAL EXCEPTION")
            && !line.starts_with("PID:")
            && (line.contains("Exception") || line.contains("Error"))
        {
            reason = line.to_owned();
        }
    }

    // Reject unrelated guest helper / uiautomator crashes.
    if is_ignored_helper_process(&process, message) {
        return None;
    }

    if let Some(cause) = caused_by {
        reason = cause;
    }
    if reason.is_empty() {
        reason = "Java fatal exception".to_owned();
    }

    let frames: Vec<String> = if !app_frames.is_empty() {
        app_frames.into_iter().take(MAX_FRAMES).collect()
    } else {
        all_frames.into_iter().take(MAX_FRAMES).collect()
    };

    let mut full_report = message.to_owned();
    secrets.known().hide(&mut full_report);
    let bundle =
        (!process.is_empty()).then(|| process.split(':').next().unwrap_or(&process).to_owned());
    Some(Crash {
        process: if process.is_empty() {
            "unknown".to_owned()
        } else {
            process
        },
        bundle,
        reason,
        frames,
        file: None,
        report: truncate_utf8(&full_report, MAX_REPORT_BYTES),
    })
}

fn finalize_native_dump(dump: NativeDump, secrets: &Secrets) -> Option<Crash> {
    let process = dump.process?;
    if is_ignored_helper_process(&process, "") {
        return None;
    }
    let reason = dump.reason.unwrap_or_else(|| "native crash".to_owned());
    // Prioritize app library frames (/data/app/) before system frames.
    let mut app_frames: Vec<String> = dump
        .frames
        .iter()
        .filter(|f| f.contains("/data/app/") || f.contains(&process))
        .take(MAX_FRAMES)
        .cloned()
        .collect();
    if app_frames.is_empty() {
        app_frames = dump.frames.into_iter().take(MAX_FRAMES).collect();
    }
    let mut joined = dump.lines.join("\n");
    secrets.known().hide(&mut joined);
    let report = truncate_utf8(&joined, MAX_REPORT_BYTES);
    let bundle = Some(process.split(':').next().unwrap_or(&process).to_owned());
    Some(Crash {
        process,
        bundle,
        reason,
        frames: app_frames,
        file: None,
        report,
    })
}

fn parse_native_cmdline(line: &str) -> Option<String> {
    // Format: `pid: 3471, tid: 3471, name: test.guest  >>> test.guest <<<`
    let (_, after) = line.split_once(">>>")?;
    let (name, _) = after.split_once("<<<")?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn parse_native_frame(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('#') {
        return None;
    }
    // e.g. `#03 pc 0000000000012340  /data/app/.../libfoo.so (bar+24)`
    let rest = trimmed.split_once("pc ")?.1;
    let frame = rest.split_once(' ').map_or(rest, |(_, tail)| tail.trim());
    (!frame.is_empty()).then(|| frame.to_owned())
}

/// Builds a safe ANR summary, discarding any raw `MotionEvent` coordinates,
/// touch points, or input details.
pub fn parse_safe_anr(message: &str) -> (Crash, LogLine) {
    let process = message
        .split_once("ANR in ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|s| {
            s.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != ':' && c != '_')
        })
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned();

    let safe_reason = safe_anr_category(message);
    let summary = format!("ANR in {process}: {safe_reason}");
    let bundle =
        (process != "unknown").then(|| process.split(':').next().unwrap_or(&process).to_owned());

    let crash = Crash {
        process: process.clone(),
        bundle: bundle.clone(),
        reason: format!("ANR: {safe_reason}"),
        frames: Vec::new(),
        file: None,
        report: summary.clone(),
    };
    let line = LogLine {
        level: LogLevel::Fault,
        process,
        subsystem: bundle.unwrap_or_default(),
        category: "ActivityManager".to_owned(),
        message: summary,
    };
    (crash, line)
}

fn safe_anr_category(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("input dispatching timed out") || lower.contains("motionevent") {
        "Input dispatching timed out"
    } else if lower.contains("broadcast of intent") {
        "Broadcast of Intent timed out"
    } else if lower.contains("executing service") {
        "Executing service timed out"
    } else if lower.contains("contentprovider") {
        "ContentProvider not responding"
    } else {
        "Application not responding"
    }
}

fn is_sensitive_input_log(tag: &str, message: &str) -> bool {
    matches!(
        tag,
        "InputDispatcher" | "WindowManager" | "ViewRootImpl" | "ActivityManager"
    ) && (message.contains("MotionEvent")
        || message.contains("PointerCoords")
        || message.contains("rawX=")
        || message.contains("rawY="))
}

fn is_ignored_helper_process(process: &str, message: &str) -> bool {
    process == "app_process"
        || process == "app_process64"
        || process.contains("uiautomator")
        || message.contains("GuestHelper")
}

fn scrub_crash(crash: &mut Crash, secrets: &Secrets) {
    let known = secrets.known();
    known.hide(&mut crash.process);
    if let Some(bundle) = &mut crash.bundle {
        known.hide(bundle);
    }
    known.hide(&mut crash.reason);
    known.hide(&mut crash.report);
    for frame in &mut crash.frames {
        known.hide(frame);
    }
}

fn scrub_log(line: &mut LogLine, secrets: &Secrets) {
    let known = secrets.known();
    known.hide(&mut line.process);
    known.hide(&mut line.subsystem);
    known.hide(&mut line.message);
    known.hide(&mut line.category);
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::android::logcat::{BUFFER_SYSTEM, PRIO_ERROR};
    use crate::secrets::Certainty;

    #[test]
    fn parses_java_fatal_exception_with_app_frames_and_scrubs_secrets() {
        let secrets = Secrets::default();
        secrets.learn("supersecret", Certainty::Sure);
        let msg = "\
FATAL EXCEPTION: main
Process: test.guest, PID: 3400
java.lang.IllegalStateException: bad token supersecret
\tat test.guest.Main.lambda$onCreate$0(Main.java:18)
\tat android.view.View.performClick(View.java:7659)
Caused by: java.lang.RuntimeException: boom supersecret
\tat test.guest.Auth.check(Auth.java:42)";

        let entry = RawLogEntry {
            pid: 3400,
            tid: 3400,
            sec: 0,
            nsec: 0,
            buffer_id: BUFFER_CRASH,
            uid: 10150,
            priority: PRIO_ERROR,
            tag: "AndroidRuntime".into(),
            message: msg.into(),
        };

        let mut asm = CrashAssembler::new();
        let res = asm.ingest(&entry, "test.guest".into(), "test.guest".into(), &secrets);
        let crash = res.crash.expect("java crash");
        assert_eq!(crash.process, "test.guest");
        assert_eq!(crash.bundle.as_deref(), Some("test.guest"));
        assert!(crash.reason.contains("RuntimeException: boom [redacted]"));
        assert!(!crash.reason.contains("supersecret"));
        assert!(!crash.report.contains("supersecret"));
        assert_eq!(crash.file, None);
        assert_eq!(
            crash.frames,
            vec![
                "test.guest.Main.lambda$onCreate$0(Main.java:18)",
                "test.guest.Auth.check(Auth.java:42)",
            ]
        );
    }

    #[test]
    fn parses_native_debug_backtrace_and_prioritizes_app_frames() {
        let secrets = Secrets::default();
        let lines = [
            "*** *** *** *** *** *** *** *** *** *** *** *** *** *** *** ***",
            "pid: 3471, tid: 3471, name: test.guest  >>> test.guest <<<",
            "signal 6 (SIGABRT), code -1 (SI_QUEUE), fault addr --------",
            "Abort message: 'JNI DETECTED ERROR'",
            "    #00 pc 0000000000089abc  /apex/com.android.runtime/lib64/bionic/libc.so (abort+164)",
            "    #03 pc 0000000000012340  /data/app/~~abc/test.guest-xyz/lib/arm64/libnative.so (crash_now+24)",
        ];
        let mut asm = CrashAssembler::new();
        for line in lines {
            let entry = RawLogEntry {
                pid: 3507,
                tid: 3507,
                sec: 0,
                nsec: 0,
                buffer_id: BUFFER_CRASH,
                uid: 10150,
                priority: PRIO_FATAL,
                tag: "DEBUG".into(),
                message: line.into(),
            };
            asm.ingest(&entry, "tombstoned".into(), String::new(), &secrets);
        }
        let crashes = asm.flush(&secrets);
        assert_eq!(crashes.len(), 1);
        assert_eq!(crashes[0].process, "test.guest");
        assert!(crashes[0].reason.contains("SIGABRT"));
        assert!(crashes[0].reason.contains("JNI DETECTED ERROR"));
        assert_eq!(
            crashes[0].frames,
            vec!["/data/app/~~abc/test.guest-xyz/lib/arm64/libnative.so (crash_now+24)"]
        );
        assert_eq!(crashes[0].file, None);
    }

    #[test]
    fn anr_summary_discards_motion_event_coordinates() {
        let secrets = Secrets::default();
        let entry = RawLogEntry {
            pid: 500,
            tid: 500,
            sec: 0,
            nsec: 0,
            buffer_id: BUFFER_SYSTEM,
            uid: 1000,
            priority: PRIO_ERROR,
            tag: "ActivityManager".into(),
            message: "ANR in test.guest (test.guest/.MainActivity)\nReason: Input dispatching timed out (MotionEvent { action=ACTION_DOWN, x[0]=542.5, y[0]=1823.25 })".into(),
        };
        let mut asm = CrashAssembler::new();
        let res = asm.ingest(&entry, "system_server".into(), String::new(), &secrets);
        let crash = res.crash.expect("anr crash");
        let log = res.log.expect("anr fault log");
        assert_eq!(crash.process, "test.guest");
        assert_eq!(crash.reason, "ANR: Input dispatching timed out");
        assert!(!crash.report.contains("542.5"));
        assert!(!crash.report.contains("1823.25"));
        assert!(!crash.report.contains("MotionEvent"));
        assert_eq!(log.level, LogLevel::Fault);
        assert!(!log.message.contains("542.5"));
    }

    #[test]
    fn scrubs_process_and_bundle_and_drops_activity_manager_motion_event() {
        let secrets = Secrets::default();
        secrets.learn("SecretToken123", Certainty::Sure);

        let entry = RawLogEntry {
            pid: 100,
            tid: 100,
            sec: 0,
            nsec: 0,
            buffer_id: BUFFER_CRASH,
            uid: 10150,
            priority: PRIO_ERROR,
            tag: "AndroidRuntime".into(),
            message: "FATAL EXCEPTION: main\nProcess: com.SecretToken123.app, PID: 1\njava.lang.RuntimeException: fail".into(),
        };
        let mut asm = CrashAssembler::new();
        let crash = asm
            .ingest(&entry, String::new(), String::new(), &secrets)
            .crash
            .expect("crash");
        assert!(!crash.process.contains("SecretToken123"));
        assert!(
            !crash
                .bundle
                .as_deref()
                .unwrap_or("")
                .contains("SecretToken123")
        );

        // Separate ActivityManager record with MotionEvent details must be dropped.
        let am_motion = RawLogEntry {
            pid: 500,
            tid: 500,
            sec: 0,
            nsec: 0,
            buffer_id: BUFFER_SYSTEM,
            uid: 1000,
            priority: PRIO_ERROR,
            tag: "ActivityManager".into(),
            message: "Reason: Input dispatching timed out (MotionEvent { rawX=123.0, rawY=456.0 })"
                .into(),
        };
        let res = asm.ingest(&am_motion, "system_server".into(), String::new(), &secrets);
        assert!(res.log.is_none());
        assert!(res.crash.is_none());

        // Parallel ANR log must scrub secret from process and subsystem too.
        let am_anr = RawLogEntry {
            pid: 500,
            tid: 500,
            sec: 0,
            nsec: 0,
            buffer_id: BUFFER_SYSTEM,
            uid: 1000,
            priority: PRIO_ERROR,
            tag: "ActivityManager".into(),
            message: "ANR in com.SecretToken123.app\nReason: Broadcast of Intent".into(),
        };
        let anr_res = asm.ingest(&am_anr, "system_server".into(), String::new(), &secrets);
        let anr_log = anr_res.log.expect("anr log");
        let anr_crash = anr_res.crash.expect("anr crash");
        assert!(!anr_log.process.contains("SecretToken123"));
        assert!(!anr_log.subsystem.contains("SecretToken123"));
        assert!(!anr_log.message.contains("SecretToken123"));
        assert!(!anr_crash.process.contains("SecretToken123"));

        // Single native F/DEBUG dump flushes after idle duration.
        let dbg_lines = [
            "*** *** *** *** *** *** *** *** *** *** *** *** *** *** *** ***",
            "pid: 99, tid: 99, name: app >>> com.example.app <<<",
            "signal 11 (SIGSEGV), code 1 (SEGV_MAPERR)",
        ];
        for line in dbg_lines {
            let e = RawLogEntry {
                pid: 200,
                tid: 200,
                sec: 0,
                nsec: 0,
                buffer_id: BUFFER_CRASH,
                uid: 10150,
                priority: PRIO_FATAL,
                tag: "DEBUG".into(),
                message: line.into(),
            };
            asm.ingest(&e, String::new(), String::new(), &secrets);
        }
        let flushed = asm.flush_idle(Duration::ZERO, &secrets);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].process, "com.example.app");
    }
}
