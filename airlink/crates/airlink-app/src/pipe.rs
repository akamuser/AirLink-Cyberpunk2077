//! Named pipe plumbing (Windows): overlapped I/O so a blocked read never
//! blocks a write on the same handle and every wait can be interrupted.
//!
//! - Server: [`serve`] creates the pipe locked to the current user
//!   (`D:P(A;;GA;;;<user SID>)`, remote clients rejected, first-instance flag
//!   so another process cannot squat the name) and hands every connection to a
//!   handler thread. [`PipeServer::stop`] ends the accept loop and makes every
//!   connection's reads return.
//! - Client: [`connect`], used by `airlink-pipe-test` and by a second start of
//!   `AirLink.exe` that asks the first one to show its window.
//! - [`LineReader`] splits the byte stream into lines with a hard length cap.

use airlink_proto::MAX_LINE;
use std::ffi::c_void;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::*;
use windows::core::{PCWSTR, PWSTR};

/// Most clients served at once (the bridge, a debug client, a second start).
pub const MAX_CLIENTS: usize = 8;
const SLICE_MS: u32 = 100;
/// A write that cannot finish in this long means the peer stopped reading.
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

fn h(v: isize) -> HANDLE {
    HANDLE(v as *mut c_void)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The Win32 error code inside an `HRESULT`, or 0.
fn code(e: &windows::core::Error) -> u32 {
    let c = e.code().0 as u32;
    if c & 0xFFFF_0000 == 0x8007_0000 { c & 0xFFFF } else { 0 }
}

const ERROR_IO_PENDING_: u32 = 997;
const ERROR_PIPE_CONNECTED_: u32 = 535;
const ERROR_PIPE_BUSY_: u32 = 231;
const ERROR_FILE_NOT_FOUND_: u32 = 2;
const ERROR_ACCESS_DENIED_: u32 = 5;
const ERROR_OPERATION_ABORTED_: u32 = 995;

fn is_gone(c: u32) -> bool {
    // broken pipe, no data, pipe not connected, invalid handle
    matches!(c, 109 | 232 | 233 | 6)
}

fn to_io(e: windows::core::Error) -> io::Error {
    let c = code(&e);
    if is_gone(c) { io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()) } else { io::Error::other(e) }
}

struct Event(HANDLE);

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: unnamed manual-reset event.
        unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map(Event).map_err(io::Error::other)
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// One connected pipe end (either side). Reads and writes may run on different threads.
pub struct PipeConn {
    h: isize,
    own_close: AtomicBool,
    server_stop: Arc<AtomicBool>,
    server_side: bool,
    slots: Option<Arc<AtomicUsize>>,
}

impl PipeConn {
    /// Asks pending and future reads on this connection to return.
    pub fn close(&self) {
        self.own_close.store(true, SeqCst);
    }

    fn closed(&self) -> bool {
        self.own_close.load(SeqCst) || self.server_stop.load(SeqCst)
    }

    fn overlapped(&self, start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>, deadline: Option<Instant>) -> io::Result<usize> {
        if self.closed() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "closed"));
        }
        let ev = Event::new()?;
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        let hnd = h(self.h);
        let mut n = 0u32;
        match start(&mut ov) {
            Ok(()) => {}
            Err(e) if code(&e) == ERROR_IO_PENDING_ => loop {
                // SAFETY: `ev` is a valid event handle.
                if unsafe { WaitForSingleObject(ev.0, SLICE_MS) } == WAIT_OBJECT_0 {
                    break;
                }
                let timed_out = deadline.is_some_and(|d| Instant::now() >= d);
                if self.closed() || timed_out {
                    // SAFETY: cancel our own operation, then wait until the kernel is done with `ov`.
                    unsafe {
                        let _ = CancelIoEx(hnd, Some(&ov));
                        let _ = GetOverlappedResult(hnd, &ov, &mut n, true);
                    }
                    let kind = if timed_out { io::ErrorKind::TimedOut } else { io::ErrorKind::Interrupted };
                    return Err(io::Error::new(kind, "pipe operation interrupted"));
                }
            },
            Err(e) => return Err(to_io(e)),
        }
        // SAFETY: the operation has completed.
        match unsafe { GetOverlappedResult(hnd, &ov, &mut n, false) } {
            Ok(()) => Ok(n as usize),
            Err(e) if code(&e) == ERROR_OPERATION_ABORTED_ => Err(io::Error::new(io::ErrorKind::Interrupted, "aborted")),
            Err(e) => Err(to_io(e)),
        }
    }

    /// `Ok(0)` means the other side closed. `Err(Interrupted)` after [`close`](Self::close) or server stop.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let hnd = h(self.h);
        let r = self.overlapped(
            // SAFETY: `buf` outlives the call (we wait for completion or cancel before returning).
            |ov| unsafe { ReadFile(hnd, Some(&mut *buf), None, Some(ov)) },
            None,
        );
        match r {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            r => r,
        }
    }

    /// Writes everything or fails (a peer that stopped reading times out after 3 s).
    pub fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        let hnd = h(self.h);
        let deadline = Instant::now() + WRITE_TIMEOUT;
        while !data.is_empty() {
            let chunk = data;
            // SAFETY: `chunk` outlives the call.
            let n = self.overlapped(|ov| unsafe { WriteFile(hnd, Some(chunk), None, Some(ov)) }, Some(deadline))?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "pipe wrote 0 bytes"));
            }
            data = &data[n..];
        }
        Ok(())
    }

    pub fn write_line(&self, line: &str) -> io::Result<()> {
        let mut b = Vec::with_capacity(line.len() + 1);
        b.extend_from_slice(line.as_bytes());
        b.push(b'\n');
        self.write_all(&b)
    }
}

impl Drop for PipeConn {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            if self.server_side {
                let _ = DisconnectNamedPipe(h(self.h));
            }
            let _ = CloseHandle(h(self.h));
        }
        if let Some(s) = &self.slots {
            s.fetch_sub(1, SeqCst);
        }
    }
}

/// Splits a byte stream into `\n` lines; a line longer than [`MAX_LINE`] is an error.
#[derive(Default)]
pub struct LineReader {
    buf: Vec<u8>,
}

impl LineReader {
    /// Feeds bytes and returns the complete lines (without newline, `\r` trimmed, lossy UTF-8).
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                let mut l = std::mem::take(&mut self.buf);
                if l.last() == Some(&b'\r') {
                    l.pop();
                }
                if !l.is_empty() {
                    out.push(String::from_utf8_lossy(&l).into_owned());
                }
            } else {
                if self.buf.len() >= MAX_LINE {
                    self.buf.clear();
                    return Err(format!("line longer than {MAX_LINE} bytes"));
                }
                self.buf.push(b);
            }
        }
        Ok(out)
    }
}

// ----------------------------------------------------------------- security

/// The current user's SID as a string (`S-1-5-21-...`).
pub fn current_user_sid() -> io::Result<String> {
    // SAFETY: standard token query; buffers are sized by the first call.
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).map_err(io::Error::other)?;
        let mut need = 0u32;
        let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut need);
        let mut buf = vec![0u8; need.max(64) as usize];
        let r = GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr() as *mut c_void), buf.len() as u32, &mut need);
        let _ = CloseHandle(tok);
        r.map_err(io::Error::other)?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut s).map_err(io::Error::other)?;
        let out = s.to_string().map_err(io::Error::other);
        let _ = LocalFree(Some(HLOCAL(s.0 as *mut c_void)));
        out
    }
}

/// Only the current user, nobody else (not even Administrators).
pub fn user_only_sddl() -> io::Result<String> {
    Ok(format!("D:P(A;;GA;;;{})", current_user_sid()?))
}

struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: an immutable, self-contained security descriptor block; only read.
unsafe impl Send for Descriptor {}

impl Descriptor {
    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let w = wide(sddl);
        let mut d = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `w` is NUL-terminated; the descriptor is freed in Drop.
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(w.as_ptr()), 1, &mut d, None) }.map_err(io::Error::other)?;
        Ok(Self(d))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion call with LocalAlloc.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

// ------------------------------------------------------------------- server

pub struct PipeServer {
    stop: Arc<AtomicBool>,
}

impl PipeServer {
    pub fn stop(&self) {
        self.stop.store(true, SeqCst);
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn create_instance(name: &[u16], sa: &SECURITY_ATTRIBUTES, first: bool) -> io::Result<isize> {
    let mut open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `name` is NUL-terminated and `sa` points to a live descriptor.
    let hd = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            open,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(sa),
        )
    };
    if hd.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    Ok(hd.0 as isize)
}

/// Creates the pipe (failing if the name is taken by someone else) and starts
/// accepting. `handler` runs on its own thread per connection.
pub fn serve(name: &str, handler: Arc<dyn Fn(Arc<PipeConn>) + Send + Sync>) -> io::Result<PipeServer> {
    let sddl = user_only_sddl()?;
    let desc = Descriptor::from_sddl(&sddl)?;
    let wname = wide(name);
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: desc.0.0, bInheritHandle: false.into() };
    let first = create_instance(&wname, &sa, true).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED_ as i32) {
            io::Error::new(io::ErrorKind::AddrInUse, format!("the pipe {name} already exists (another AirLink, or another program)"))
        } else {
            e
        }
    })?;
    let stop = Arc::new(AtomicBool::new(false));
    let (stop2, slots) = (stop.clone(), Arc::new(AtomicUsize::new(0)));
    let spawned = std::thread::Builder::new().name("pipe-accept".into()).spawn(move || {
        // `desc` and `sa` must outlive every create_instance call below.
        let desc = desc;
        let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: desc.0.0, bInheritHandle: false.into() };
        let mut next = Some(first);
        while !stop2.load(SeqCst) {
            let inst = match next.take() {
                Some(i) => i,
                None => match create_instance(&wname, &sa, false) {
                    Ok(i) => i,
                    Err(e) => {
                        airlink_raop::log!("pipe: cannot create an instance: {e}");
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                },
            };
            match accept(inst, &stop2) {
                Ok(true) => {
                    if slots.load(SeqCst) >= MAX_CLIENTS {
                        airlink_raop::log!("pipe: too many clients, refusing one");
                        // SAFETY: we own the instance.
                        unsafe {
                            let _ = DisconnectNamedPipe(h(inst));
                            let _ = CloseHandle(h(inst));
                        }
                        continue;
                    }
                    slots.fetch_add(1, SeqCst);
                    let conn = Arc::new(PipeConn { h: inst, own_close: AtomicBool::new(false), server_stop: stop2.clone(), server_side: true, slots: Some(slots.clone()) });
                    let hd = handler.clone();
                    let c2 = conn.clone();
                    if std::thread::Builder::new().name("pipe-client".into()).spawn(move || hd(c2)).is_err() {
                        airlink_raop::log!("pipe: cannot start a client thread");
                    }
                }
                Ok(false) => {} // stopped; instance closed by accept
                Err(e) => {
                    airlink_raop::log!("pipe: accept failed: {e}");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    });
    if let Err(e) = spawned {
        return Err(io::Error::other(format!("cannot start the pipe thread: {e}")));
    }
    Ok(PipeServer { stop })
}

/// Waits for a client on `inst`. `Ok(true)` connected, `Ok(false)` stopped (instance closed).
fn accept(inst: isize, stop: &AtomicBool) -> io::Result<bool> {
    let close = || {
        // SAFETY: we own the instance until it is handed to a PipeConn.
        let _ = unsafe { CloseHandle(h(inst)) };
    };
    let ev = Event::new()?;
    let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
    // SAFETY: `ov` stays alive until the operation completed or was cancelled below.
    match unsafe { ConnectNamedPipe(h(inst), Some(&mut ov)) } {
        Ok(()) => Ok(true),
        Err(e) if code(&e) == ERROR_PIPE_CONNECTED_ => Ok(true),
        Err(e) if code(&e) == ERROR_IO_PENDING_ => loop {
            // SAFETY: valid event.
            if unsafe { WaitForSingleObject(ev.0, SLICE_MS) } == WAIT_OBJECT_0 {
                return Ok(true);
            }
            if stop.load(SeqCst) {
                let mut n = 0u32;
                // SAFETY: cancel and wait so the kernel stops using `ov`.
                unsafe {
                    let _ = CancelIoEx(h(inst), Some(&ov));
                    let _ = GetOverlappedResult(h(inst), &ov, &mut n, true);
                }
                close();
                return Ok(false);
            }
        },
        // A client that connected and left again before we looked: nothing to serve.
        Err(e) if code(&e) == 232 => {
            // SAFETY: we still own the instance.
            let _ = unsafe { DisconnectNamedPipe(h(inst)) };
            close();
            Ok(false)
        }
        Err(e) => {
            close();
            Err(to_io(e))
        }
    }
}

// ------------------------------------------------------------------- client

/// Connects to the pipe, retrying while it is missing or busy, up to `timeout`.
pub fn connect(name: &str, timeout: Duration) -> io::Result<Arc<PipeConn>> {
    let wname = wide(name);
    let t0 = Instant::now();
    loop {
        // SAFETY: NUL-terminated name.
        let r = unsafe {
            CreateFileW(PCWSTR(wname.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_MODE(0), None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None)
        };
        match r {
            Ok(hd) => {
                return Ok(Arc::new(PipeConn { h: hd.0 as isize, own_close: AtomicBool::new(false), server_stop: Arc::new(AtomicBool::new(false)), server_side: false, slots: None }));
            }
            Err(e) => {
                let c = code(&e);
                if t0.elapsed() >= timeout || !(c == ERROR_FILE_NOT_FOUND_ || c == ERROR_PIPE_BUSY_) {
                    return Err(io::Error::new(
                        if c == ERROR_FILE_NOT_FOUND_ { io::ErrorKind::NotFound } else { io::ErrorKind::Other },
                        format!("cannot open {name}: {e}"),
                    ));
                }
                if c == ERROR_PIPE_BUSY_ {
                    // SAFETY: NUL-terminated name.
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(wname.as_ptr()), 200) };
                } else {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique(tag: &str) -> String {
        format!(r"\\.\pipe\airlink-test-{tag}-{}-{}", std::process::id(), Instant::now().elapsed().as_nanos() ^ rand_bits())
    }

    fn rand_bits() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    }

    #[test]
    fn the_descriptor_names_only_the_current_user() {
        let s = user_only_sddl().unwrap();
        assert!(s.starts_with("D:P(A;;GA;;;S-1-"), "{s}");
        assert_eq!(s.matches('(').count(), 1, "exactly one ACE");
    }

    #[test]
    fn echo_round_trip_and_stop() {
        let name = unique("echo");
        let srv = serve(
            &name,
            Arc::new(|c: Arc<PipeConn>| {
                let mut lr = LineReader::default();
                let mut b = [0u8; 256];
                while let Ok(n) = c.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    for l in lr.feed(&b[..n]).unwrap_or_default() {
                        let _ = c.write_line(&format!("echo:{l}"));
                    }
                }
            }),
        )
        .unwrap();
        let c = connect(&name, Duration::from_secs(3)).unwrap();
        c.write_line("hello").unwrap();
        let mut b = [0u8; 256];
        let n = c.read(&mut b).unwrap();
        assert_eq!(&b[..n], b"echo:hello\n");
        // Reads and writes at the same time on one handle must not block each other.
        let c2 = c.clone();
        let reader = std::thread::spawn(move || {
            let mut b = [0u8; 64];
            c2.read(&mut b).map(|n| b[..n].to_vec())
        });
        std::thread::sleep(Duration::from_millis(150));
        c.write_line("second").unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), b"echo:second\n");
        srv.stop();
        std::thread::sleep(Duration::from_millis(400));
        assert!(connect(&name, Duration::from_millis(300)).is_err(), "no new connections after stop");
    }

    #[test]
    fn a_second_server_on_the_same_name_is_refused() {
        let name = unique("dup");
        let _a = serve(&name, Arc::new(|_c| {})).unwrap();
        let e = serve(&name, Arc::new(|_c| {})).err().expect("must fail");
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
    }

    #[test]
    fn client_close_is_seen_as_eof() {
        let name = unique("eof");
        let (tx, rx) = std::sync::mpsc::channel();
        let _srv = serve(
            &name,
            Arc::new(move |c: Arc<PipeConn>| {
                let _ = c.write_line("ready");
                let mut b = [0u8; 16];
                let r = c.read(&mut b);
                let _ = tx.send(r.map(|n| n).map_err(|e| e.kind()));
            }),
        )
        .unwrap();
        let c = connect(&name, Duration::from_secs(3)).unwrap();
        let mut b = [0u8; 16];
        let n = c.read(&mut b).unwrap();
        assert_eq!(&b[..n], b"ready\n");
        drop(c);
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), Ok(0));
    }

    #[test]
    fn line_reader_splits_trims_and_caps() {
        let mut r = LineReader::default();
        assert_eq!(r.feed(b"a\r\nb").unwrap(), vec!["a".to_string()]);
        assert_eq!(r.feed(b"c\n\n").unwrap(), vec!["bc".to_string()]);
        let big = vec![b'x'; MAX_LINE + 10];
        assert!(r.feed(&big).is_err());
    }

    #[test]
    fn connecting_to_a_missing_pipe_fails_after_the_timeout() {
        let t0 = Instant::now();
        let e = connect(&unique("missing"), Duration::from_millis(300)).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(t0.elapsed() >= Duration::from_millis(250));
    }
}
