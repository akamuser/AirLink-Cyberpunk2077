//! Notices that the player quit the game: its window is gone. That is the last sign while our threads
//! still run: at the end of the process Windows stops them before any DLL hears of it, and CET's
//! `onShutdown` comes later still. Watched with cheap calls; nothing in the game is hooked.
//!
//! The game may also make its window anew (display mode, a splash window at the start), so this only
//! reports what it sees, and AirLink starts its receiver again when a window comes back.
//! Minimizing does not count: a minimized window is still "visible" to Windows.

use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible};
use windows::core::BOOL;

const POLL: Duration = Duration::from_millis(50);
/// Longer than replacing a window takes, but short: the process may end soon after its window.
const GONE_AFTER: Duration = Duration::from_millis(200);

/// Calls `on_change(false)` when this process has lost its window and `on_change(true)` when it has one
/// again. `test_class`: watch the invisible windows of this class instead.
pub fn watch(test_class: Option<&'static str>, on_change: impl Fn(bool) + Send + 'static) {
    let _ = std::thread::Builder::new().name("airlink-window".into()).spawn(move || {
        let mut last = HWND::default();
        let mut presence = Presence::default();
        loop {
            std::thread::sleep(POLL);
            if !is_game_window(last, test_class) {
                last = find(test_class);
            }
            if let Some(there) = presence.step(!last.is_invalid(), Instant::now()) {
                on_change(there);
            }
        }
    });
}

#[derive(Default)]
struct Presence {
    /// When the window was last there; `None` until the first one shows up.
    seen: Option<Instant>,
    gone: bool,
}

impl Presence {
    /// Some(there) when that changed.
    fn step(&mut self, there: bool, now: Instant) -> Option<bool> {
        if there {
            self.seen = Some(now);
            return std::mem::take(&mut self.gone).then_some(true);
        }
        if self.gone || now.duration_since(self.seen?) < GONE_AFTER {
            return None;
        }
        self.gone = true;
        Some(false)
    }
}

fn is_game_window(w: HWND, test_class: Option<&str>) -> bool {
    let mut pid = 0;
    let mut buf = [0u16; 64];
    // SAFETY: these calls accept a window that no longer exists; the out pointers are valid.
    let (n, visible) = unsafe {
        GetWindowThreadProcessId(w, Some(&mut pid));
        if pid != std::process::id() {
            return false;
        }
        (GetClassNameW(w, &mut buf), IsWindowVisible(w).as_bool())
    };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    match test_class {
        Some(t) => class == t,
        // A mod loader's console window carries our process id too, and it stays to the very end.
        None => visible && class != "ConsoleWindowClass",
    }
}

/// The first game window, or a null handle.
fn find(test_class: Option<&'static str>) -> HWND {
    struct Search {
        test_class: Option<&'static str>,
        found: HWND,
    }
    unsafe extern "system" fn each(w: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: `lp` points to the Search below, alive during EnumWindows.
        let s = unsafe { &mut *(lp.0 as *mut Search) };
        if is_game_window(w, s.test_class) {
            s.found = w;
        }
        s.found.is_invalid().into()
    }
    let mut s = Search { test_class, found: HWND::default() };
    // SAFETY: the callback runs only during this call. Stopping early reports an error; nothing to handle.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut s as *mut Search as isize)) };
    s.found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_window_is_reported_once_and_a_replaced_one_not_at_all() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut p = Presence::default();
        assert_eq!(p.step(false, at(5_000)), None, "no window yet: the game is still starting");
        assert_eq!(p.step(true, at(5_100)), None);
        assert_eq!(p.step(false, at(5_250)), None);
        assert_eq!(p.step(true, at(5_300)), None, "replaced");
        assert_eq!(p.step(false, at(5_450)), None);
        assert_eq!(p.step(false, at(5_500)), Some(false));
        assert_eq!(p.step(false, at(60_000)), None, "only once");
        assert_eq!(p.step(true, at(60_100)), Some(true));
        assert_eq!(p.step(true, at(60_200)), None);
        assert_eq!(p.step(false, at(60_700)), Some(false), "and again");
    }
}
