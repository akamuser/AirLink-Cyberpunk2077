//! `AirLink.asi` (HANDOFF 5b part 1): loaded by CET's Ultimate ASI Loader
//! (`bin\x64\plugins\*.asi`, not recursive). It hooks nothing in the game, so
//! no game patch can break it.
//!
//! **AirLink runs inside the game process** ([`inproc`]): the whole companion
//! (AirPlay receiver, lyrics, sound output, file IPC with the Lua mod) starts on
//! its own threads, headless. There is no AirLink.exe process and no fallback to
//! one: it starts and ends with the game.
//!
//! On its own thread it then pings the in-process pipe server once a second
//! ([`bridge`]), so the bridge status stays "connected". Logs go to
//! `AirLink-asi.log` next to the DLL and to AirLink's daily log.
//!
//! When the game's window is gone ([`window`]) the phone's session ends and the receiver leaves
//! the phone's list, before the game process itself has ended.
//!
//! `DllMain` only spawns the thread; everything is wrapped in `catch_unwind`. It does nothing when
//! the process ends: our threads are gone by then and the loader lock is held, so no network call is
//! safe.

#![cfg(windows)]

mod bridge;
mod inproc;
mod log;
mod window;

use std::ffi::c_void;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use windows::Win32::Foundation::{HMODULE, MAX_PATH};
use windows::core::BOOL;
use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};

const DLL_PROCESS_ATTACH: u32 = 1;

static STARTED: AtomicBool = AtomicBool::new(false);

/// The folder of this DLL.
fn module_dir(hinst: HMODULE) -> Option<PathBuf> {
    let mut buf = vec![0u16; MAX_PATH as usize * 4];
    // SAFETY: the buffer is valid for `buf.len()` u16s.
    let n = unsafe { GetModuleFileNameW(Some(hinst), &mut buf) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    let p = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    p.parent().map(|d| d.to_path_buf())
}

fn run(dir: PathBuf) {
    log::init(&dir);
    log::line(&format!("AirLink.asi {} loaded, game pid {}", env!("CARGO_PKG_VERSION"), std::process::id()));
    match inproc::start(&dir) {
        // With an AirLink started by hand the heartbeat ties that one to the game.
        inproc::Outcome::Started | inproc::Outcome::OtherRunning => bridge::run_forever(),
        inproc::Outcome::Failed => log::line("AirLink did not start; see AirLink's log in %APPDATA%\\AirLink\\logs"),
    }
}

/// The loader calls this. Under the loader lock we only spawn a thread.
///
/// # Safety
/// Called by the Windows loader with a valid module handle.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(hinst: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    let _ = catch_unwind(|| {
        if reason == DLL_PROCESS_ATTACH {
            // SAFETY: plain call with our own module handle.
            let _ = unsafe { DisableThreadLibraryCalls(hinst) };
            // Ignore re-entry.
            if STARTED.swap(true, SeqCst) {
                return;
            }
            let Some(dir) = module_dir(hinst) else { return };
            let _ = std::thread::Builder::new().name("airlink-asi".into()).spawn(move || {
                let _ = catch_unwind(|| run(dir));
            });
        }
    });
    BOOL(1)
}
