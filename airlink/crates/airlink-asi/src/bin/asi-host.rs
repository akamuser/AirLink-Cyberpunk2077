//! Test host: loads the ASI with LoadLibraryW like the ASI loader would, then lives for N seconds
//! (default 600). Prints its pid to the file given as the 3rd argument.
//! `asi-host <dll> [secs] [pid-file]`
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::core::PCWSTR;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dll: Vec<u16> = a[1].encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated path.
    let h = unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) };
    if let Some(p) = a.get(3) {
        let _ = std::fs::write(p, format!("{} {}", std::process::id(), if h.is_ok() { "loaded" } else { "failed" }));
    }
    let secs: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(600);
    std::thread::sleep(std::time::Duration::from_secs(secs));
}
