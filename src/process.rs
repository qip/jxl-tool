//! Running cjxl/djxl with stdin/stdout pipes (no files), CPU priority, cancellation.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

use parking_lot::Mutex;

use crate::config::CpuPriority;

#[derive(Debug)]
pub struct ProcOutput {
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub success: bool,
    pub code: Option<i32>,
    /// Set when the process ended abnormally (crash, DLL loader error, signal): what happened.
    pub crashed: Option<String>,
}

impl ProcOutput {
    /// Why a run failed, for logs: the crash if there was one, else cjxl's own last message.
    pub fn failure(&self, tool: &str) -> String {
        if let Some(c) = &self.crashed {
            return format!("{tool} {c}");
        }
        match (self.stderr.lines().filter(|l| !l.trim().is_empty()).last(), self.code) {
            (Some(m), _) => format!("{tool} failed: {}", m.trim()),
            (None, Some(c)) if c != 0 => format!("{tool} failed (exit code {c}, no message)"),
            _ => format!("{tool} failed (no output)"),
        }
    }
}

/// Windows: put the tool itself in a job object that kills its members when the tool ends, however
/// it ends (closed, crashed, killed from Task Manager). Every process the tool starts afterwards
/// is created inside that job, so no cjxl/djxl/tar can outlive it, not even one started at the
/// very moment the tool is killed. Programs meant to outlive the tool are started with
/// [`spawn_detached`]. Called by [`ProcRegistry::new`]; nothing on other systems (see
/// [`ProcRegistry::run`] for Linux).
pub fn enter_job() {
    #[cfg(windows)]
    {
        win::JOB.get_or_init(win::JobObject::for_this_process);
    }
}

/// Start a program that should keep running after the tool exits (the GUI started by `enqueue`,
/// Explorer): outside the tool's job object.
pub fn spawn_detached(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    #[cfg(windows)]
    if win::JOB.get().and_then(|j| j.as_ref()).is_some_and(|j| j.contains_us) {
        use std::os::windows::process::CommandExt;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        match cmd.creation_flags(CREATE_BREAKAWAY_FROM_JOB).spawn() {
            // Access denied: a job the tool was started in doesn't allow leaving it.
            Err(e) if e.raw_os_error() == Some(5) => {
                cmd.creation_flags(0);
            }
            r => return r,
        }
    }
    cmd.spawn()
}

/// Called when a child process crashes: (job, message). The engine logs it.
pub type CrashHook = Box<dyn Fn(u64, String) + Send + Sync>;

/// Windows: no "Entry Point Not Found" / "has stopped working" dialogs for our child processes
/// (the error mode is inherited). A broken start then fails at once with a status code instead
/// of waiting for someone to click OK, and the crash shows up in the log.
pub fn quiet_error_dialogs() {
    #[cfg(windows)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            use windows_sys::Win32::System::Diagnostics::Debug::{
                GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
            };
            SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        });
    }
}

/// Describe an abnormal end (crash or loader failure), or None for a normal exit (any exit code).
fn abnormal_end(status: &std::process::ExitStatus) -> Option<String> {
    #[cfg(windows)]
    {
        let code = status.code()? as u32;
        // NTSTATUS errors (0xC…) and STATUS_BREAKPOINT; ordinary programs exit with small codes.
        if !(0xC000_0000..=0xCFFF_FFFF).contains(&code) && code != 0x8000_0003 {
            return None;
        }
        let what = match code {
            0xC000_0005 => "access violation",
            0xC000_0006 => "in-page error: the program file could not be read",
            0xC000_0017 | 0xC000_012D => "out of memory",
            0xC000_001D => "illegal instruction",
            0xC000_0094 => "integer division by zero",
            0xC000_00FD => "stack overflow",
            0xC000_0135 => "a DLL was not found",
            0xC000_0139 => "entry point not found in a DLL",
            0xC000_0142 => "DLL initialization failed",
            0xC000_013A => "interrupted",
            0xC000_0374 => "heap corruption",
            0xC000_0409 => "fail-fast / stack buffer overrun",
            0x8000_0003 => "breakpoint",
            _ => "",
        };
        Some(if what.is_empty() { format!("crashed (0x{code:08X})") } else { format!("crashed (0x{code:08X}: {what})") })
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let sig = status.signal()?;
        let name = match sig {
            4 => " (SIGILL)",
            6 => " (SIGABRT)",
            7 => " (SIGBUS)",
            8 => " (SIGFPE)",
            9 => " (SIGKILL, e.g. out of memory)",
            11 => " (SIGSEGV)",
            15 => " (SIGTERM)",
            _ => "",
        };
        Some(format!("crashed (signal {sig}{name})"))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("canceled")]
    Canceled,
    #[error("failed to start {0}: {1}")]
    Spawn(String, std::io::Error),
    #[error("i/o error talking to {0}: {1}")]
    Io(String, std::io::Error),
}

struct Running {
    pid: u32,
    job: u64,
}

/// Tracks running child processes so they can be killed or re-prioritized.
pub struct ProcRegistry {
    running: Mutex<HashMap<u64, Running>>,
    next: AtomicU64,
    priority: AtomicU8,
    crash_hook: parking_lot::RwLock<Option<CrashHook>>,
}

impl Default for ProcRegistry {
    fn default() -> Self {
        Self::new(CpuPriority::Below)
    }
}

fn prio_to_u8(p: CpuPriority) -> u8 {
    match p {
        CpuPriority::Idle => 0,
        CpuPriority::Below => 1,
        CpuPriority::Normal => 2,
    }
}

fn u8_to_prio(v: u8) -> CpuPriority {
    match v {
        0 => CpuPriority::Idle,
        2 => CpuPriority::Normal,
        _ => CpuPriority::Below,
    }
}

impl ProcRegistry {
    pub fn new(priority: CpuPriority) -> Self {
        quiet_error_dialogs();
        enter_job();
        ProcRegistry {
            running: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            priority: AtomicU8::new(prio_to_u8(priority)),
            crash_hook: parking_lot::RwLock::new(None),
        }
    }

    pub fn set_crash_hook(&self, f: CrashHook) {
        *self.crash_hook.write() = Some(f);
    }

    pub fn priority(&self) -> CpuPriority {
        u8_to_prio(self.priority.load(Ordering::Relaxed))
    }

    /// Change the priority for new and already running processes.
    pub fn set_priority(&self, p: CpuPriority) {
        self.priority.store(prio_to_u8(p), Ordering::Relaxed);
        let pids: Vec<u32> = self.running.lock().values().map(|r| r.pid).collect();
        for pid in pids {
            set_process_priority(pid, p);
        }
    }

    pub fn running_count(&self) -> usize {
        self.running.lock().len()
    }

    /// Kill every process started for `job`.
    pub fn kill_job(&self, job: u64) {
        let pids: Vec<u32> = self.running.lock().values().filter(|r| r.job == job).map(|r| r.pid).collect();
        for pid in pids {
            kill_pid(pid);
        }
    }

    pub fn kill_all(&self) {
        let pids: Vec<u32> = self.running.lock().values().map(|r| r.pid).collect();
        for pid in pids {
            kill_pid(pid);
        }
    }

    /// Run `exe args...`, feeding `input` to stdin and collecting stdout in memory. A crash
    /// (including a DLL loader error) is reported through the crash hook and retried once, since
    /// those are often transient; `label` names the file for that message.
    pub fn run(&self, exe: &Path, args: &[String], input: &[u8], job: u64, cancel: &AtomicBool, label: &str) -> Result<ProcOutput, ProcError> {
        let out = self.run_once(exe, args, input, job, cancel)?;
        let Some(crash) = out.crashed.clone() else { return Ok(out) };
        let name = exe.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        self.report_crash(job, format!("{label}: {name} {crash}; trying once more"));
        let mut again = self.run_once(exe, args, input, job, cancel)?;
        match &mut again.crashed {
            Some(c) => *c = format!("{c}, also on the second try"),
            None if again.success => self.report_crash(job, format!("{label}: second try of {name} succeeded")),
            None => {}
        }
        Ok(again)
    }

    fn report_crash(&self, job: u64, msg: String) {
        if let Some(h) = self.crash_hook.read().as_ref() {
            h(job, msg);
        }
    }

    fn run_once(&self, exe: &Path, args: &[String], input: &[u8], job: u64, cancel: &AtomicBool) -> Result<ProcOutput, ProcError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(ProcError::Canceled);
        }
        let name = exe.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let mut cmd = Command::new(exe);
        cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let prio = self.priority();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000 | win::priority_class(prio));
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let nice = unix_nice(prio);
            #[cfg(target_os = "linux")]
            let parent = std::process::id() as libc::pid_t;
            // SAFETY: only async-signal-safe calls, no memory of the parent touched.
            unsafe {
                cmd.pre_exec(move || {
                    libc::setpriority(libc::PRIO_PROCESS, 0, nice);
                    #[cfg(target_os = "linux")]
                    die_with_parent(parent);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().map_err(|e| ProcError::Spawn(name.clone(), e))?;
        // Fallback when the tool couldn't join its own job: add the child (a kill of the tool
        // right now would still leave it running).
        #[cfg(windows)]
        if let Some(j) = win::JOB.get().and_then(|j| j.as_ref()).filter(|j| !j.contains_us) {
            use std::os::windows::io::AsRawHandle;
            j.assign(child.as_raw_handle());
        }
        let token = self.next.fetch_add(1, Ordering::Relaxed);
        self.running.lock().insert(token, Running { pid: child.id(), job });
        // A cancel that raced with the spawn.
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
        }

        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().expect("stdout piped");
        let mut stderr = child.stderr.take().expect("stderr piped");
        let result = std::thread::scope(|s| {
            s.spawn(move || {
                if let Some(mut w) = stdin {
                    // A broken pipe just means the process exited early; its status tells why.
                    let _ = w.write_all(input);
                }
            });
            let err_t = s.spawn(move || {
                let mut b = Vec::new();
                let _ = stderr.read_to_end(&mut b);
                b
            });
            let mut out = Vec::new();
            let r = stdout.read_to_end(&mut out);
            let err = err_t.join().unwrap_or_default();
            (r, out, err)
        });
        let status = child.wait();
        self.running.lock().remove(&token);
        let (r, out, err) = result;
        if cancel.load(Ordering::Relaxed) {
            return Err(ProcError::Canceled);
        }
        r.map_err(|e| ProcError::Io(name.clone(), e))?;
        let status = status.map_err(|e| ProcError::Io(name.clone(), e))?;
        Ok(ProcOutput {
            stdout: out,
            stderr: String::from_utf8_lossy(&err).trim().to_string(),
            success: status.success(),
            code: status.code(),
            crashed: abnormal_end(&status),
        })
    }
}

impl Drop for ProcRegistry {
    fn drop(&mut self) {
        self.kill_all();
    }
}

/// Linux, in a child before exec: get SIGKILL when the thread that started it ends, which it does
/// at the latest when the tool ends, however it ends. Every caller waits for its child on the
/// thread that started it, so this never cuts a child short while the tool runs.
#[cfg(target_os = "linux")]
pub(crate) unsafe fn die_with_parent(parent: libc::pid_t) {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
        // The tool died before prctl took effect: the child was already handed to init.
        if libc::getppid() != parent {
            libc::_exit(1);
        }
    }
}

#[cfg(unix)]
fn unix_nice(p: CpuPriority) -> i32 {
    match p {
        CpuPriority::Idle => 19,
        CpuPriority::Below => 10,
        CpuPriority::Normal => 0,
    }
}

#[cfg(unix)]
fn set_process_priority(pid: u32, p: CpuPriority) {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, unix_nice(p));
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn set_process_priority(pid: u32, p: CpuPriority) {
    win::set_priority(pid, p);
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    win::kill(pid);
}

#[cfg(windows)]
mod win {
    use super::CpuPriority;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, OpenProcess,
        PROCESS_SET_INFORMATION, PROCESS_TERMINATE, SetPriorityClass, TerminateProcess,
    };

    /// The tool's job object, once [`super::enter_job`] ran (None if it couldn't be created).
    /// Never closed: the handle goes when the process does, and the job kills its members then.
    pub static JOB: std::sync::OnceLock<Option<JobObject>> = std::sync::OnceLock::new();

    pub fn priority_class(p: CpuPriority) -> u32 {
        match p {
            CpuPriority::Idle => IDLE_PRIORITY_CLASS,
            CpuPriority::Below => BELOW_NORMAL_PRIORITY_CLASS,
            CpuPriority::Normal => NORMAL_PRIORITY_CLASS,
        }
    }

    pub fn set_priority(pid: u32, p: CpuPriority) {
        unsafe {
            let h = OpenProcess(PROCESS_SET_INFORMATION, 0, pid);
            if !h.is_null() {
                SetPriorityClass(h, priority_class(p));
                CloseHandle(h);
            }
        }
    }

    pub fn kill(pid: u32) {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }

    /// Job object with KILL_ON_JOB_CLOSE: its processes die with us even if we crash.
    /// BREAKAWAY_OK lets [`super::spawn_detached`] start programs outside it.
    pub struct JobObject {
        h: HANDLE,
        /// The tool itself is in the job, so its children are from their first instant.
        pub contains_us: bool,
    }
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub fn for_this_process() -> Option<JobObject> {
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return None;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let set = SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 {
                    CloseHandle(h);
                    return None;
                }
                // Fails only on very old Windows, where a process in a job (e.g. started by some
                // launchers) can't join another; children are then added one by one.
                let contains_us = AssignProcessToJobObject(h, GetCurrentProcess()) != 0;
                Some(JobObject { h, contains_us })
            }
        }

        pub fn assign(&self, process: std::os::windows::io::RawHandle) {
            unsafe {
                AssignProcessToJobObject(self.h, process as HANDLE);
            }
        }

        #[cfg(test)]
        pub fn handle(&self) -> HANDLE {
            self.h
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    fn in_our_job(child: &std::process::Child) -> bool {
        let job = win::JOB.get().and_then(|j| j.as_ref()).expect("job created");
        let mut r = 0;
        unsafe { IsProcessInJob(child.as_raw_handle() as _, job.handle(), &mut r) };
        r != 0
    }

    /// A child is in the kill-on-close job from its first instant (nothing assigns it after the
    /// spawn), and a detached one is outside it.
    #[test]
    fn children_are_born_in_the_job() {
        enter_job();
        assert!(win::JOB.get().unwrap().as_ref().unwrap().contains_us, "the tool joined its job");
        let waiting = || {
            let mut c = Command::new("cmd");
            c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
            c
        };
        let mut plain = waiting().spawn().unwrap();
        let mut detached = spawn_detached(&mut waiting()).unwrap();
        let (p, d) = (in_our_job(&plain), in_our_job(&detached));
        let _ = plain.kill();
        let _ = detached.kill();
        let _ = (plain.wait(), detached.wait());
        assert!(p, "a plain child is in the job");
        assert!(!d, "a detached child is outside the job");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use std::os::unix::process::CommandExt;

    /// A child gets SIGKILL once the thread that started it is gone (as when the tool is killed).
    #[test]
    fn children_die_with_their_starter() {
        let parent = std::process::id() as libc::pid_t;
        let pid = std::thread::spawn(move || {
            let mut c = std::process::Command::new("sleep");
            c.arg("30");
            unsafe {
                c.pre_exec(move || {
                    super::die_with_parent(parent);
                    Ok(())
                });
            }
            c.spawn().unwrap().id() as libc::pid_t
        })
        .join()
        .unwrap();
        let mut status = 0;
        let dead = (0..100).any(|_| {
            let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            r == pid || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                false
            }
        });
        assert!(dead, "child still running");
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL);
    }
}
