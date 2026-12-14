//! Tying AirLink's life to the game's (HANDOFF 3.1), Windows only.
//!
//! - [`watch_pid`]: waits on a process (opened with `SYNCHRONIZE`) on its own
//!   thread and calls back once when it ends. Cancel it with
//!   [`ProcessWatch::cancel`] (or by dropping it).
//! - [`JobObject`]: a Windows Job Object with `KILL_ON_JOB_CLOSE`. The future
//!   bridge DLL puts `AirLink.exe` into one and keeps the handle for as long
//!   as the game lives; when the game dies, even by a hard crash, the OS
//!   closes the handle and kills AirLink. Reusable on its own.
//! - [`run_with_deadline`]: runs a clean-shutdown closure and exits the
//!   process anyway when it takes too long.

use std::ffi::c_void;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::*;
use windows::core::PCWSTR;

fn h(v: isize) -> HANDLE {
    HANDLE(v as *mut c_void)
}

fn v(h: HANDLE) -> isize {
    h.0 as isize
}

#[derive(Debug)]
pub enum WatchError {
    /// No such process (it is already gone).
    Gone,
    /// Opening failed for another reason (access denied, ...).
    Other(String),
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WatchError::Gone => write!(f, "process is not running"),
            WatchError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// A running watch. Dropping it cancels the wait.
pub struct ProcessWatch {
    cancel: isize,
    done: Arc<AtomicBool>,
}

impl ProcessWatch {
    /// Stops waiting; `on_exit` is not called afterwards (unless it already was).
    pub fn cancel(&self) {
        if !self.done.load(Ordering::SeqCst) {
            // SAFETY: `cancel` is an event handle owned by the watcher thread, which closes it only after `done` is set.
            let _ = unsafe { SetEvent(h(self.cancel)) };
        }
    }

    /// True once the watched process has ended and the callback ran.
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }
}

impl Drop for ProcessWatch {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Opens `pid` with SYNCHRONIZE and calls `on_exit` from a background thread
/// when it ends. Returns `Err(Gone)` when there is no such process.
pub fn watch_pid(pid: u32, on_exit: impl FnOnce() + Send + 'static) -> Result<ProcessWatch, WatchError> {
    // SAFETY: plain Win32 calls; the handles are closed by the thread below.
    let proc = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.map_err(|e| {
        if e.code().0 as u32 == 0x8007_0057 { WatchError::Gone } else { WatchError::Other(format!("OpenProcess({pid}): {e}")) }
    })?;
    // SAFETY: manual-reset event, unnamed.
    let cancel = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
        Ok(c) => c,
        Err(e) => {
            // SAFETY: we own `proc`.
            let _ = unsafe { CloseHandle(proc) };
            return Err(WatchError::Other(format!("CreateEvent: {e}")));
        }
    };
    let done = Arc::new(AtomicBool::new(false));
    let (ph, ch, d2) = (v(proc), v(cancel), done.clone());
    let spawned = std::thread::Builder::new().name(format!("watch-pid-{pid}")).spawn(move || {
        // SAFETY: both handles stay valid until closed below.
        let r = unsafe { WaitForMultipleObjects(&[h(ph), h(ch)], false, INFINITE) };
        let exited = r == WAIT_OBJECT_0;
        d2.store(true, Ordering::SeqCst);
        // SAFETY: we own both handles; nobody waits on them any more.
        unsafe {
            let _ = CloseHandle(h(ph));
            let _ = CloseHandle(h(ch));
        }
        if exited {
            on_exit();
        }
    });
    match spawned {
        Ok(_) => Ok(ProcessWatch { cancel: ch, done }),
        Err(e) => {
            // SAFETY: the thread never started, so we still own both.
            unsafe {
                let _ = CloseHandle(proc);
                let _ = CloseHandle(cancel);
            }
            Err(WatchError::Other(format!("cannot start the watch thread: {e}")))
        }
    }
}

/// A Job Object that kills every process in it when its last handle closes.
///
/// Bridge usage (from the game process, which keeps `JobObject` alive for its
/// own lifetime):
/// ```ignore
/// let job = JobObject::kill_on_close()?;
/// job.assign_pid(airlink_pid)?;   // keep `job` until the game exits
/// ```
pub struct JobObject {
    handle: isize,
}

impl JobObject {
    pub fn kill_on_close() -> io::Result<Self> {
        // SAFETY: standard job object creation; the handle is closed in Drop.
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(io::Error::other)?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` is a valid, correctly sized structure.
        let r = unsafe {
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32)
        };
        if let Err(e) = r {
            // SAFETY: we own `job`.
            let _ = unsafe { CloseHandle(job) };
            return Err(io::Error::other(e));
        }
        Ok(Self { handle: v(job) })
    }

    /// Puts the process into the job. Fails if it is already in a job that does not allow nesting.
    pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
        // SAFETY: opens, uses and closes a process handle.
        unsafe {
            let p = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid).map_err(io::Error::other)?;
            let r = AssignProcessToJobObject(h(self.handle), p);
            let _ = CloseHandle(p);
            r.map_err(io::Error::other)
        }
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        // SAFETY: we own the handle; closing it is what triggers KILL_ON_JOB_CLOSE.
        let _ = unsafe { CloseHandle(h(self.handle)) };
    }
}

/// Runs `clean` on a thread and waits at most `deadline`; then `exit(code)`
/// runs either way. Returns only if `exit` returns (tests pass a no-op).
pub fn run_with_deadline(clean: impl FnOnce() + Send + 'static, deadline: Duration, exit: impl FnOnce(bool)) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let _ = std::thread::Builder::new().name("clean-shutdown".into()).spawn(move || {
        clean();
        let _ = tx.send(());
    });
    let clean_done = rx.recv_timeout(deadline).is_ok();
    exit(clean_done);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::channel;
    use std::time::Instant;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// A hidden child that lives about `secs` seconds (`ping -n N` waits N-1 seconds).
    fn sleeper(secs: u32) -> Child {
        Command::new("ping.exe")
            .args(["-n", &(secs + 1).to_string(), "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping")
    }

    #[test]
    fn watch_fires_when_the_child_exits() {
        let mut c = sleeper(1);
        let (tx, rx) = channel();
        let t0 = Instant::now();
        let w = watch_pid(c.id(), move || {
            let _ = tx.send(());
        })
        .expect("watch");
        rx.recv_timeout(Duration::from_secs(20)).expect("callback");
        assert!(t0.elapsed() >= Duration::from_millis(500), "fired before the child could end");
        assert!(w.finished());
        let _ = c.wait();
    }

    #[test]
    fn cancel_stops_the_watch_without_a_callback() {
        let mut c = sleeper(3);
        let (tx, rx) = channel();
        let w = watch_pid(c.id(), move || {
            let _ = tx.send(());
        })
        .expect("watch");
        w.cancel();
        assert!(rx.recv_timeout(Duration::from_millis(800)).is_err());
        let _ = c.kill();
        let _ = c.wait();
    }

    #[test]
    fn watching_an_already_exited_process_fires_at_once() {
        let mut c = sleeper(1);
        let _ = c.kill();
        let _ = c.wait();
        // `c` keeps the process object alive, so the open succeeds and is signalled already.
        let (tx, rx) = channel();
        let _w = watch_pid(c.id(), move || {
            let _ = tx.send(());
        })
        .expect("watch");
        rx.recv_timeout(Duration::from_secs(5)).expect("callback");
    }

    #[test]
    fn watching_a_pid_that_does_not_exist_is_reported() {
        // Pids are multiples of 4; u32::MAX - 3 is never in use.
        assert!(matches!(watch_pid(u32::MAX - 3, || {}), Err(WatchError::Gone) | Err(WatchError::Other(_))));
    }

    #[test]
    fn job_object_kills_the_child_when_the_handle_closes() {
        let mut c = sleeper(30);
        let job = JobObject::kill_on_close().expect("job");
        job.assign_pid(c.id()).expect("assign");
        let (tx, rx) = channel();
        let _w = watch_pid(c.id(), move || {
            let _ = tx.send(());
        })
        .expect("watch");
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "child must still run");
        drop(job);
        rx.recv_timeout(Duration::from_secs(10)).expect("closing the job must kill the child");
        let _ = c.wait();
    }

    #[test]
    fn deadline_helper_reports_stalls() {
        let mut got = None;
        run_with_deadline(|| std::thread::sleep(Duration::from_millis(30)), Duration::from_secs(5), |ok| got = Some(ok));
        assert_eq!(got, Some(true));
        run_with_deadline(|| std::thread::sleep(Duration::from_secs(3)), Duration::from_millis(100), |ok| got = Some(ok));
        assert_eq!(got, Some(false));
    }
}
