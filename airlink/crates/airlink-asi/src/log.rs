//! `AirLink-asi.log` next to the DLL. Best effort; never fails the caller.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
const MAX_BYTES: u64 = 256 * 1024;

pub fn init(dir: &Path) {
    let p = dir.join("AirLink-asi.log");
    // Start over when it grew large (it is a debugging aid only).
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::remove_file(&p);
    }
    *PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
}

pub fn line(msg: &str) {
    let Some(p) = PATH.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}
