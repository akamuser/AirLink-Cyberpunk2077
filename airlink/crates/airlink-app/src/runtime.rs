//! Process-level plumbing of the companion app (Windows): single instance,
//! the log file with rotation, and the one shutdown path every trigger uses.
//!
//! Shutdown triggers (whichever fires first wins, the rest are ignored):
//! the game process ends (`--game-pid` / `--follow-game`), the game bridge
//! is lost for good (`ipc.rs`), Quit in the tray, Ctrl+C, `--run-secs`.

use crate::lifetime;
use airlink_raop::log;
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

/// Clean shutdown budget; after this the process exits anyway.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(2);
/// How many daily logs are kept.
pub const LOGS_KEPT: usize = 5;
/// Mutex name: per logon session, so two users on one PC can both run it.
pub const MUTEX_NAME: &str = "Local\\AirLink-Companion-Single-Instance";

// ------------------------------------------------------------ single instance

/// Holds the named mutex for the life of the process.
pub struct SingleInstance {
    h: isize,
}

impl SingleInstance {
    /// `Ok(Some)` we are the first; `Ok(None)` another instance holds it.
    pub fn acquire(name: &str) -> io::Result<Option<SingleInstance>> {
        let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated name; the handle is closed in Drop.
        let hd = unsafe { CreateMutexW(None, false, PCWSTR(w.as_ptr())) }.map_err(io::Error::other)?;
        // SAFETY: reads the error of the call just made on this thread.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: we got a handle to the existing mutex; give it back.
            let _ = unsafe { CloseHandle(hd) };
            return Ok(None);
        }
        Ok(Some(SingleInstance { h: hd.0 as isize }))
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        let _ = unsafe { CloseHandle(HANDLE(self.h as *mut c_void)) };
    }
}

// -------------------------------------------------------------------- logging

/// `airlink-YYYYMMDD.log` for today (UTC, like the timestamps in the lines).
pub fn log_name_today() -> String {
    format!("airlink-{}.log", &airlink_raop::logx::compact_ts()[..8])
}

/// Deletes the oldest `airlink-*.log` files so that at most `keep` remain
/// (names sort by date). Returns the deleted paths.
pub fn rotate_logs(dir: &Path, keep: usize) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    n.starts_with("airlink-") && n.ends_with(".log")
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let excess = files.len().saturating_sub(keep);
    let mut gone = Vec::new();
    for p in files.into_iter().take(excess) {
        if std::fs::remove_file(&p).is_ok() {
            gone.push(p);
        }
    }
    gone
}

/// Opens today's log (append), keeps [`LOGS_KEPT`] files and routes `log!` there.
/// Panics are logged too. Returns the path.
pub fn init_logging(dir: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(log_name_today());
    let f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    airlink_raop::logx::set_log_file(f);
    // The new file counts: rotate to keep - 0 other than today's, i.e. total <= LOGS_KEPT.
    rotate_logs(dir, LOGS_KEPT);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log!("PANIC: {info}");
        prev(info);
    }));
    Ok(path)
}

// ----------------------------------------------------------------- exit gate

type CleanFn = Box<dyn FnOnce() + Send>;

/// One shutdown path. [`request`](Self::request) runs the clean shutdown once
/// and exits the process when it is done, or after [`SHUTDOWN_DEADLINE`]
/// whichever comes first.
pub struct ExitGate {
    fired: AtomicBool,
    clean: Mutex<Option<CleanFn>>,
    deadline: Duration,
    exit: Box<dyn Fn(bool) + Send + Sync>,
}

impl ExitGate {
    /// `clean`: withdraw mDNS, stop the stream and the engine. `exit(clean_finished)` ends the process.
    pub fn new(clean: CleanFn, deadline: Duration, exit: Box<dyn Fn(bool) + Send + Sync>) -> Arc<Self> {
        Arc::new(Self { fired: AtomicBool::new(false), clean: Mutex::new(Some(clean)), deadline, exit })
    }

    pub fn fired(&self) -> bool {
        self.fired.load(SeqCst)
    }

    /// First call wins. Never blocks the caller.
    pub fn request(self: &Arc<Self>, reason: &str) {
        if self.fired.swap(true, SeqCst) {
            return;
        }
        log!("shutdown: {reason}");
        let me = self.clone();
        let t0 = Instant::now();
        let spawned = std::thread::Builder::new().name("shutdown".into()).spawn(move || {
            let clean = me.clean.lock().unwrap_or_else(|e| e.into_inner()).take();
            let me2 = me.clone();
            lifetime::run_with_deadline(
                move || {
                    if let Some(c) = clean {
                        c();
                    }
                },
                me.deadline,
                move |ok| {
                    log!("shutdown: {} after {:.2} s", if ok { "clean" } else { "clean shutdown stalled, exiting anyway" }, t0.elapsed().as_secs_f32());
                    (me2.exit)(ok);
                },
            );
        });
        if spawned.is_err() {
            (self.exit)(false);
        }
    }
}

// ----------------------------------------------------------------- the game

/// Waits for the game to appear (`find` is polled every `poll`), then watches
/// it; the gate fires when it ends. With a `timeout` the gate also fires when
/// the game never shows up. Runs on its own thread.
pub fn follow_game(find: impl Fn() -> Option<u32> + Send + 'static, poll: Duration, timeout: Option<Duration>, gate: Arc<ExitGate>) {
    let _ = std::thread::Builder::new().name("follow-game".into()).spawn(move || {
        let t0 = Instant::now();
        let pid = loop {
            if gate.fired() {
                return;
            }
            if let Some(p) = find() {
                break p;
            }
            if timeout.is_some_and(|t| t0.elapsed() >= t) {
                gate.request("the game did not start within the follow timeout");
                return;
            }
            std::thread::sleep(poll);
        };
        log!("game found (pid {pid})");
        watch_game(pid, gate);
    });
}

/// `--game-pid`: exits with that process. An unknown pid counts as "already gone".
pub fn watch_game(pid: u32, gate: Arc<ExitGate>) {
    let g = gate.clone();
    match lifetime::watch_pid(pid, move || g.request("the game process ended")) {
        Ok(w) => {
            log!("watching the game (pid {pid})");
            // The watch lives as long as the process: leak the cancel handle on purpose.
            std::mem::forget(w);
        }
        Err(lifetime::WatchError::Gone) => gate.request(&format!("game pid {pid} is not running")),
        Err(e) => log!("cannot watch the game (pid {pid}): {e}; relying on the bridge and the job object"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::channel;

    fn sleeper(secs: u32) -> std::process::Child {
        Command::new("ping.exe")
            .args(["-n", &(secs + 1).to_string(), "127.0.0.1"])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn gate(clean_ms: u64, deadline_ms: u64) -> (Arc<ExitGate>, std::sync::mpsc::Receiver<bool>, Arc<AtomicUsize>) {
        let (tx, rx) = channel();
        let ran = Arc::new(AtomicUsize::new(0));
        let r2 = ran.clone();
        let g = ExitGate::new(
            Box::new(move || {
                r2.fetch_add(1, SeqCst);
                std::thread::sleep(Duration::from_millis(clean_ms));
            }),
            Duration::from_millis(deadline_ms),
            Box::new(move |ok| {
                let _ = tx.send(ok);
            }),
        );
        (g, rx, ran)
    }

    #[test]
    fn single_instance_second_acquire_is_refused() {
        let name = format!("Local\\AirLink-test-{}", std::process::id());
        let a = SingleInstance::acquire(&name).unwrap();
        assert!(a.is_some());
        assert!(SingleInstance::acquire(&name).unwrap().is_none());
        drop(a);
        assert!(SingleInstance::acquire(&name).unwrap().is_some(), "released with the first owner");
    }

    #[test]
    fn rotation_keeps_the_newest_five() {
        let dir = std::env::temp_dir().join(format!("airlink-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for d in 1..=8 {
            std::fs::write(dir.join(format!("airlink-2026120{d}.log")), "x").unwrap();
        }
        std::fs::write(dir.join("other.txt"), "keep").unwrap();
        let gone = rotate_logs(&dir, 5);
        assert_eq!(gone.len(), 3);
        assert!(!dir.join("airlink-20261201.log").exists() && dir.join("airlink-20261204.log").exists() && dir.join("airlink-20261208.log").exists());
        assert!(dir.join("other.txt").exists());
        assert!(rotate_logs(&dir, 5).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(log_name_today().starts_with("airlink-20") && log_name_today().ends_with(".log"));
    }

    #[test]
    fn the_gate_runs_the_clean_path_once_and_exits_clean() {
        let (g, rx, ran) = gate(50, 2000);
        g.request("test");
        g.request("again");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), true);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "exit must be called once");
        assert_eq!(ran.load(SeqCst), 1);
    }

    #[test]
    fn a_stalled_clean_shutdown_still_exits_at_the_deadline() {
        let (g, rx, _ran) = gate(10_000, 300);
        let t0 = Instant::now();
        g.request("test");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), false);
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(250) && took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn game_pid_exit_triggers_the_shutdown() {
        let mut c = sleeper(2);
        let (g, rx, ran) = gate(10, 2000);
        let t0 = Instant::now();
        watch_game(c.id(), g.clone());
        assert!(rx.recv_timeout(Duration::from_secs(20)).unwrap());
        assert!(t0.elapsed() >= Duration::from_millis(800), "the child lives about 2 s");
        assert_eq!(ran.load(SeqCst), 1);
        let _ = c.wait();
    }

    #[test]
    fn follow_game_waits_for_the_game_then_follows_it() {
        let (g, rx, _ran) = gate(10, 2000);
        let mut c = sleeper(1);
        let pid = c.id();
        let t0 = Instant::now();
        // The "game" shows up after 400 ms.
        follow_game(move || (t0.elapsed() >= Duration::from_millis(400)).then_some(pid), Duration::from_millis(50), None, g);
        assert!(rx.try_recv().is_err());
        assert!(rx.recv_timeout(Duration::from_secs(20)).unwrap());
        assert!(t0.elapsed() >= Duration::from_millis(400));
        let _ = c.wait();
    }

    #[test]
    fn follow_game_gives_up_after_the_timeout_and_never_by_default() {
        let (g, rx, _ran) = gate(10, 2000);
        follow_game(|| None, Duration::from_millis(20), Some(Duration::from_millis(200)), g);
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        // No timeout: still waiting after a while.
        let (g2, rx2, _r2) = gate(10, 2000);
        follow_game(|| None, Duration::from_millis(20), None, g2.clone());
        assert!(rx2.recv_timeout(Duration::from_millis(500)).is_err());
        assert!(!g2.fired());
    }

    #[test]
    fn a_dead_game_pid_shuts_down_at_once() {
        let (g, rx, _ran) = gate(10, 2000);
        watch_game(u32::MAX - 3, g);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
