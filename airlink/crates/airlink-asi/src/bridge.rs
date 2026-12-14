//! The pipe heartbeat: hello once per connection, ping every second, reconnect when it drops.

use crate::log;
use airlink_proto::{self as proto, ClientMsg};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Pipes::PeekNamedPipe;

const RETRY: Duration = Duration::from_millis(500);
const TICK: Duration = Duration::from_millis(100);

/// The pipe name; `AIRLINK_PIPE` overrides it (tests).
fn pipe_name() -> String {
    std::env::var("AIRLINK_PIPE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| proto::PIPE_NAME.to_string())
}

fn send(f: &mut File, m: &ClientMsg) -> std::io::Result<()> {
    let mut line = proto::to_line(m);
    line.push('\n');
    f.write_all(line.as_bytes())
}

/// Throws away what AirLink sent (pong, state, ...) so its queue for us never fills up.
/// Peeks first: a blocking read would stall our own writes on the same handle.
fn drain(f: &mut File) -> std::io::Result<()> {
    let h = HANDLE(f.as_raw_handle());
    let mut buf = [0u8; 4096];
    loop {
        let mut avail = 0u32;
        // SAFETY: valid pipe handle and out pointer.
        unsafe { PeekNamedPipe(h, None, 0, None, Some(&mut avail), None) }.map_err(std::io::Error::other)?;
        if avail == 0 {
            return Ok(());
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
}

/// One connection: returns when the pipe breaks.
fn session(mut f: File) {
    if let Err(e) = send(&mut f, &ClientMsg::Hello { ver: proto::VERSION, pid: Some(std::process::id()) }) {
        log::line(&format!("pipe: hello failed: {e}"));
        return;
    }
    let mut last_ping = Instant::now();
    if send(&mut f, &ClientMsg::Ping).is_err() {
        return;
    }
    loop {
        std::thread::sleep(TICK);
        if let Err(e) = drain(&mut f) {
            log::line(&format!("pipe: lost ({e})"));
            return;
        }
        if last_ping.elapsed() >= Duration::from_millis(proto::PING_EVERY_MS) {
            if let Err(e) = send(&mut f, &ClientMsg::Ping) {
                log::line(&format!("pipe: ping failed ({e})"));
                return;
            }
            last_ping = Instant::now();
        }
    }
}

/// Never returns.
pub fn run_forever() -> ! {
    let name = pipe_name();
    let mut was_connected = false;
    let mut told_waiting = false;
    loop {
        match OpenOptions::new().read(true).write(true).open(&name) {
            Ok(f) => {
                log::line(&format!("pipe: connected to {name}"));
                was_connected = true;
                told_waiting = false;
                session(f);
                log::line("pipe: reconnecting");
            }
            Err(e) => {
                if !told_waiting {
                    log::line(&format!("pipe: waiting for AirLink ({e}){}", if was_connected { " after a drop" } else { "" }));
                    told_waiting = true;
                }
            }
        }
        std::thread::sleep(RETRY);
    }
}
