//! Process enumeration (Toolhelp32) and the session -> PID heuristic.

use crate::types::*;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

/// Snapshot of running processes (bounded to 16384 entries).
pub fn list_processes() -> Vec<ProcEntry> {
    let mut out = Vec::new();
    // SAFETY: plain snapshot call; the handle is closed below.
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: `e.dwSize` is set; `snap` is a valid snapshot handle.
    let mut ok = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while ok && out.len() < 16_384 {
        let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
        let exe = String::from_utf16_lossy(&e.szExeFile[..len]).to_ascii_lowercase();
        out.push(ProcEntry { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe });
        // SAFETY: same invariants as above.
        ok = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    // SAFETY: we own the snapshot handle.
    let _ = unsafe { CloseHandle(snap) };
    out
}

/// Heuristic: map the session's AUMID to candidate exe names
/// ([`exe_candidates_for_aumid`]) and take the tree-root process with the
/// most descendants ([`pick_root_pid`]). Capturing that PID with
/// `INCLUDE_TARGET_PROCESS_TREE` then also covers the browser's audio
/// utility process. All tabs of that browser are captured, not just the
/// one playing. Packaged (Store) apps whose process name is not derivable
/// from the AUMID may return `None`.
pub fn pid_for_session(s: &SessionInfo) -> Option<u32> {
    pick_root_pid(&exe_candidates_for_aumid(&s.id), &list_processes())
}

/// Same for a plain exe name ("spotify.exe").
pub fn pid_for_exe(exe: &str) -> Option<u32> {
    pick_root_pid(&[exe.to_ascii_lowercase()], &list_processes())
}
