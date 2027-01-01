//! Test host: loads the ASI with LoadLibraryW like the ASI loader would, then lives for N seconds
//! (default 600). Prints its pid to the file given as the 3rd argument.
//! `asi-host <dll> [secs] [pid-file]`
//!
//! It plays the game's part by commands on stdin: `open` and `close` a window (never shown),
//! `exit` like a normal end of a game, `terminate` like a process that ends itself hard.
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dll: Vec<u16> = a[1].encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated path.
    let h = unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) };
    if let Some(p) = a.get(3) {
        let _ = std::fs::write(p, format!("{} {}", std::process::id(), if h.is_ok() { "loaded" } else { "failed" }));
    }
    let secs: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(600);
    let end = Instant::now() + Duration::from_secs(secs);

    let (tx, commands) = channel();
    std::thread::spawn(move || std::io::stdin().lines().map_while(Result::ok).try_for_each(|l| tx.send(l)));
    let mut window = None;
    while Instant::now() < end {
        // SAFETY: plain window calls, all on this thread; without WS_VISIBLE nothing is ever shown.
        unsafe {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
            match commands.recv_timeout(Duration::from_millis(10)).as_deref() {
                Ok("open") => window = CreateWindowExW(WINDOW_EX_STYLE(0), w!("Static"), w!("AirLink test"), WS_POPUP, 0, 0, 10, 10, None, None, None, None).ok(),
                Ok("close") => drop(window.take().map(|w| DestroyWindow(w))),
                Ok("exit") => std::process::exit(0),
                Ok("terminate") => drop(TerminateProcess(GetCurrentProcess(), 1)),
                Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(10)),
                _ => {}
            }
        }
    }
}
