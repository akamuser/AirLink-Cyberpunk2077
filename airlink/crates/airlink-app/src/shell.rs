//! The tray icon (Windows): `Shell_NotifyIconW` called directly, on its own
//! thread with its own message loop, so approvals still surface while the
//! egui window is hidden and not drawing.
//!
//! Why not the `tray-icon` crate: it cannot show balloon notifications (needed
//! for approval requests), and it pulls in `muda` and more; the `windows`
//! crate is already a dependency, so this costs about 300 lines and no extra
//! binary size.
//!
//! Menu: status line, Open window, Allow / Deny for the first pending approval
//! requests, Quit. Left click or double click opens the window. The icon is
//! added again when Explorer restarts (`TaskbarCreated`).

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Arc;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR};

pub const WINDOW_TITLE: &str = "AirLink";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IconKind {
    Off,
    Listening,
    Playing,
    Pending,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ShellStatus {
    /// Tooltip (cut to 127 characters).
    pub tooltip: String,
    /// First menu line.
    pub line: String,
    pub icon: IconKind,
}

/// What the tray needs from the app.
pub trait ShellHost: Send + Sync {
    fn status(&self) -> ShellStatus;
    /// Pending approval requests: (request id, text).
    fn pending(&self) -> Vec<(u64, String)>;
    fn answer(&self, req_id: u64, allow: bool);
    /// A one-time message to show as a balloon (firewall advice, errors).
    fn take_notice(&self) -> Option<(String, String)>;
    fn quit(&self);
}

const WM_TRAY: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const ID_OPEN: usize = 1;
const ID_QUIT: usize = 2;
const ID_ALLOW: usize = 100;
const ID_DENY: usize = 200;
const MAX_MENU_REQUESTS: usize = 4;

struct State {
    host: Arc<dyn ShellHost>,
    hwnd: HWND,
    last: Option<ShellStatus>,
    icons: [HICON; 4],
    seen: Vec<u64>,
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fill(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    let mut i = 0;
    for c in s.encode_utf16().take(n) {
        dst[i] = c;
        i += 1;
    }
    dst[i] = 0;
}

fn kind_index(k: IconKind) -> usize {
    match k {
        IconKind::Off => 0,
        IconKind::Listening => 1,
        IconKind::Playing => 2,
        IconKind::Pending => 3,
    }
}

/// 32x32 BGRA: a coloured disc with a light ring (no resource files needed).
fn icon_pixels(rgb: (u8, u8, u8)) -> Vec<u8> {
    const N: i32 = 32;
    let mut px = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x as f32 + 0.5 - 16.0, y as f32 + 0.5 - 16.0);
            let d = (dx * dx + dy * dy).sqrt();
            let (r, g, b, a) = if d <= 11.0 {
                (rgb.0, rgb.1, rgb.2, 255u8)
            } else if d <= 14.5 {
                (240, 240, 240, 255)
            } else {
                (0, 0, 0, 0)
            };
            let i = ((y * N + x) * 4) as usize;
            // Premultiplied BGRA.
            px[i] = b;
            px[i + 1] = g;
            px[i + 2] = r;
            px[i + 3] = a;
        }
    }
    px
}

fn make_icon(rgb: (u8, u8, u8)) -> HICON {
    let px = icon_pixels(rgb);
    let mask = vec![0u8; 32 * 4];
    // SAFETY: the bitmaps are created from our buffers and deleted after the icon copied them.
    unsafe {
        let color = CreateBitmap(32, 32, 1, 32, Some(px.as_ptr() as *const c_void));
        let monochrome = CreateBitmap(32, 32, 1, 1, Some(mask.as_ptr() as *const c_void));
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: monochrome, hbmColor: color };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(monochrome.0));
        icon
    }
}

fn nid(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() }
}

fn add_or_update(st: &mut State, status: &ShellStatus, add: bool) {
    let mut d = nid(st.hwnd);
    d.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = st.icons[kind_index(status.icon)];
    fill(&mut d.szTip, &status.tooltip);
    // SAFETY: `d` is fully initialised.
    unsafe {
        let _ = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &d);
    }
}

fn balloon(hwnd: HWND, title: &str, text: &str) {
    let mut d = nid(hwnd);
    d.uFlags = NIF_INFO;
    d.dwInfoFlags = NIIF_INFO;
    fill(&mut d.szInfoTitle, title);
    fill(&mut d.szInfo, text);
    // SAFETY: `d` is fully initialised.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

/// Finds this process's AirLink window.
fn find_main_window() -> Option<HWND> {
    struct Ctx {
        pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: `lp` is the pointer to the Ctx below, alive during EnumWindows.
        let ctx = unsafe { &mut *(lp.0 as *mut Ctx) };
        let mut pid = 0u32;
        // SAFETY: plain queries on a window handle given by the OS.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == ctx.pid {
            let mut t = [0u16; 64];
            // SAFETY: as above.
            let n = unsafe { GetWindowTextW(hwnd, &mut t) };
            if n > 0 && String::from_utf16_lossy(&t[..n as usize]) == WINDOW_TITLE {
                ctx.found = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    // SAFETY: GetCurrentProcessId is always valid.
    let mut ctx = Ctx { pid: unsafe { GetCurrentProcessId() }, found: None };
    // SAFETY: `ctx` outlives the call.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.found
}

/// Brings the AirLink window up (from the tray thread or anywhere else). False when it does not exist yet.
pub fn show_main_window() -> bool {
    let Some(h) = find_main_window() else { return false };
    // SAFETY: handle from EnumWindows; these calls tolerate a window that just closed.
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        } else {
            let _ = ShowWindow(h, SW_SHOW);
        }
        let _ = SetForegroundWindow(h);
    }
    true
}

fn menu_text(s: &str) -> Vec<u16> {
    wide(&s.chars().take(80).collect::<String>())
}

fn show_menu(st: &State) {
    let status = st.host.status();
    let pending = st.host.pending();
    // SAFETY: standard popup-menu sequence on the tray window; the menu is destroyed at the end.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let t = menu_text(&status.line);
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(t.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let t = wide("Open window");
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, PCWSTR(t.as_ptr()));
        for (i, (_, text)) in pending.iter().take(MAX_MENU_REQUESTS).enumerate() {
            let a = menu_text(&format!("Allow: {text}"));
            let d = menu_text(&format!("Deny: {text}"));
            let _ = AppendMenuW(menu, MF_STRING, ID_ALLOW + i, PCWSTR(a.as_ptr()));
            let _ = AppendMenuW(menu, MF_STRING, ID_DENY + i, PCWSTR(d.as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let t = wide("Quit AirLink");
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, PCWSTR(t.as_ptr()));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(st.hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, st.hwnd, None).0 as usize;
        let _ = PostMessageW(Some(st.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd {
            0 => {}
            ID_OPEN => {
                show_main_window();
            }
            ID_QUIT => st.host.quit(),
            c if (ID_ALLOW..ID_ALLOW + MAX_MENU_REQUESTS).contains(&c) => {
                if let Some((id, _)) = pending.get(c - ID_ALLOW) {
                    st.host.answer(*id, true);
                }
            }
            c if (ID_DENY..ID_DENY + MAX_MENU_REQUESTS).contains(&c) => {
                if let Some((id, _)) = pending.get(c - ID_DENY) {
                    st.host.answer(*id, false);
                }
            }
            _ => {}
        }
    }
}

fn tick(st: &mut State) {
    let status = st.host.status();
    let pending = st.host.pending();
    // A request we have not announced yet: balloon and bring the window up.
    for (id, text) in &pending {
        if !st.seen.contains(id) {
            st.seen.push(*id);
            balloon(st.hwnd, "AirLink: a device wants to play", &format!("{text}. Open AirLink or use the tray menu to allow or deny."));
            show_main_window();
        }
    }
    st.seen.retain(|id| pending.iter().any(|(p, _)| p == id));
    if let Some((title, text)) = st.host.take_notice() {
        balloon(st.hwnd, &title, &text);
    }
    if st.last.as_ref() != Some(&status) {
        add_or_update(st, &status, false);
        st.last = Some(status);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let ev = (lp.0 as u32) & 0xFFFF;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                STATE.with(|s| {
                    if let Ok(g) = s.try_borrow() {
                        if let Some(st) = g.as_ref() {
                            show_menu(st);
                        }
                    }
                });
            } else if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                show_main_window();
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_ID => {
            STATE.with(|s| {
                // The popup menu runs its own message loop with the state borrowed: skip a tick then.
                if let Ok(mut g) = s.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        tick(st);
                    }
                }
            });
            LRESULT(0)
        }
        WM_DESTROY => {
            STATE.with(|s| {
                if let Some(st) = s.borrow().as_ref() {
                    let d = nid(st.hwnd);
                    // SAFETY: removes our icon.
                    unsafe {
                        let _ = Shell_NotifyIconW(NIM_DELETE, &d);
                    }
                }
            });
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m => {
            let again = STATE.with(|s| s.try_borrow().ok().is_some_and(|g| g.as_ref().is_some_and(|st| st.taskbar_created != 0 && m == st.taskbar_created)));
            if again {
                // Explorer restarted: the icon is gone, add it again.
                STATE.with(|s| {
                    if let Ok(mut g) = s.try_borrow_mut() {
                        if let Some(st) = g.as_mut() {
                            if let Some(last) = st.last.clone() {
                                add_or_update(st, &last, true);
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

/// Starts the tray on its own thread. The thread lives until the process ends.
pub fn start(host: Arc<dyn ShellHost>) -> std::io::Result<()> {
    std::thread::Builder::new().name("tray".into()).spawn(move || run(host)).map(|_| ())
}

fn run(host: Arc<dyn ShellHost>) {
    // SAFETY: the usual hidden-window-plus-message-loop sequence, all on this thread.
    unsafe {
        let Ok(hinst) = GetModuleHandleW(PCWSTR::null()) else { return };
        let class = wide("AirLinkTrayWindow");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        RegisterClassW(&wc);
        let title = wide("AirLink tray");
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst.into()), None) else {
            airlink_raop::log!("tray: cannot create the window");
            return;
        };
        let icons = [
            make_icon((120, 120, 120)),
            make_icon((70, 140, 230)),
            make_icon((80, 200, 110)),
            make_icon((240, 170, 40)),
        ];
        let tb = wide("TaskbarCreated");
        let created = RegisterWindowMessageW(PCWSTR(tb.as_ptr()));
        let mut st = State { host, hwnd, last: None, icons, seen: Vec::new(), taskbar_created: created };
        let first = st.host.status();
        add_or_update(&mut st, &first, true);
        st.last = Some(first);
        STATE.with(|s| *s.borrow_mut() = Some(st));
        SetTimer(Some(hwnd), TIMER_ID, 500, None);
        airlink_raop::log!("tray: icon added");
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_pixels_are_a_disc_with_transparent_corners() {
        let px = icon_pixels((10, 20, 30));
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(px[3], 0, "corner is transparent");
        let c = ((16 * 32 + 16) * 4) as usize;
        assert_eq!((px[c], px[c + 1], px[c + 2], px[c + 3]), (30, 20, 10, 255), "centre is the colour, BGRA");
    }

    #[test]
    fn fill_truncates_and_terminates() {
        let mut b = [1u16; 8];
        fill(&mut b, "abcdefghijkl");
        assert_eq!(b[7], 0);
        assert_eq!(String::from_utf16_lossy(&b[..7]), "abcdefg");
    }
}
