//! The phone's remote control (DACP): while it plays to us, the sender takes small HTTP requests. Only the
//! phone test uses it (`airlink-rx --let-go-test`).
//!
//! An iPhone knows few of them (iOS 27, 2026-12-31): `pause` works; `device-prevent-playback`, with which Denon
//! and Sonos receivers say that they were switched to another input, is answered with 200 and ignored;
//! `device-busy` is a 400. Senders that do act on those (iTunes, OwnTone, Music Assistant) stop just as well when
//! the connection ends.

use crate::log;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How long a request may take: the game's process may end any moment.
const TIMEOUT: Duration = Duration::from_millis(250);

/// The remote control of one sender. Its port is looked up in the background, so that it is known when needed.
#[derive(Clone)]
pub struct Remote {
    peer: SocketAddr,
    /// The `Active-Remote` header: the sender accepts only requests that carry it.
    token: String,
    port: Arc<OnceLock<u16>>,
}

impl Remote {
    /// `dacp_id`, `token`: the sender's `DACP-ID` and `Active-Remote` headers.
    pub fn find(peer: SocketAddr, dacp_id: &str, token: &str) -> Option<Remote> {
        // Both go into a request or a name on the network as they are.
        let plain = |s: &str| !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric());
        if !plain(dacp_id) || !plain(token) {
            return None;
        }
        let r = Remote { peer, token: token.into(), port: Arc::default() };
        let (slot, id) = (r.port.clone(), dacp_id.to_string());
        let _ = std::thread::Builder::new().name("dacp-find".into()).spawn(move || {
            let t0 = Instant::now();
            // Wi-Fi loses such questions easily: asked more than once.
            let found = (0..5).find_map(|_| names(&id).iter().find_map(|n| resolve_port(n, Duration::from_secs(4))));
            log!("dacp: remote control of the sender: {} ({} ms)", found.map_or("not found".into(), |p| format!("port {p}")), t0.elapsed().as_millis());
            if let Some(p) = found {
                let _ = slot.set(p);
            }
        });
        Some(r)
    }

    /// A remote whose port is known.
    #[cfg(test)]
    fn at(peer: SocketAddr, token: &str, port: u16) -> Remote {
        Remote { peer, token: token.into(), port: Arc::new(OnceLock::from(port)) }
    }

    /// `pause`, `setproperty?...`: one request; true when the sender accepted it.
    pub fn command(&self, what: &str) -> bool {
        let t0 = Instant::now();
        let answer = self.answer(what);
        log!("dacp: {what}: {answer} ({} ms)", t0.elapsed().as_millis());
        answer.split(' ').nth(1).is_some_and(|c| answer.starts_with("HTTP/") && c.starts_with('2'))
    }

    /// The status line of the answer to one request, or why there is none.
    pub fn answer(&self, what: &str) -> String {
        match self.port.get() {
            Some(&port) => self.request(port, what).unwrap_or_else(|e| e),
            None => "port not known".into(),
        }
    }

    /// The status line of the answer.
    fn request(&self, port: u16, what: &str) -> Result<String, String> {
        let mut to = self.peer; // keeps the interface of a link-local address
        to.set_port(port);
        let mut c = TcpStream::connect_timeout(&to, TIMEOUT).map_err(|e| e.to_string())?;
        let _ = c.set_nodelay(true);
        let _ = c.set_read_timeout(Some(TIMEOUT));
        let _ = c.set_write_timeout(Some(TIMEOUT));
        let req = format!("GET /ctrl-int/1/{what} HTTP/1.1\r\nHost: {to}\r\nActive-Remote: {}\r\nConnection: close\r\n\r\n", self.token);
        c.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut buf = [0u8; 256];
        let mut n = 0;
        while n < buf.len() && !buf[..n].contains(&b'\n') {
            match c.read(&mut buf[n..]).map_err(|e| e.to_string())? {
                0 => break,
                k => n += k,
            }
        }
        let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").trim().to_string();
        if line.is_empty() { Err("no answer".into()) } else { Ok(line) }
    }
}

/// The service names to try: some senders leave out leading zeros in one of the two places.
fn names(dacp_id: &str) -> Vec<String> {
    let mut ids = vec![dacp_id.to_string()];
    let short = dacp_id.trim_start_matches('0');
    if short != dacp_id && !short.is_empty() {
        ids.push(short.into());
    }
    ids.iter().map(|i| format!("iTunes_Ctrl_{i}._dacp._tcp.local")).collect()
}

#[cfg(not(windows))]
fn resolve_port(_name: &str, _timeout: Duration) -> Option<u16> {
    None
}

/// Asks Windows' own mDNS service (no firewall rule needed).
#[cfg(windows)]
fn resolve_port(name: &str, timeout: Duration) -> Option<u16> {
    use std::sync::mpsc::{Sender, channel};
    use windows::Win32::NetworkManagement::Dns::*;
    use windows::core::PWSTR;

    const DNS_REQUEST_PENDING: i32 = 9506;

    unsafe extern "system" fn done(status: u32, ctx: *const core::ffi::c_void, inst: *const DNS_SERVICE_INSTANCE) {
        // SAFETY: `ctx` is the leaked Sender below; `inst` is ours to read and free when not null.
        unsafe {
            let port = (status == 0 && !inst.is_null()).then(|| (*inst).wPort);
            let _ = (*(ctx as *const Sender<Option<u16>>)).send(port);
            if !inst.is_null() {
                DnsServiceFreeInstance(inst);
            }
        }
    }

    let mut wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let (tx, rx) = channel::<Option<u16>>();
    // Leaked on purpose (a few bytes per session): a late callback may still use it.
    let ctx = Box::into_raw(Box::new(tx));
    let req = DNS_SERVICE_RESOLVE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0 as u32,
        InterfaceIndex: 0,
        QueryName: PWSTR(wide.as_mut_ptr()),
        pResolveCompletionCallback: Some(done),
        pQueryContext: ctx as *mut _,
    };
    let mut cancel = DNS_SERVICE_CANCEL::default();
    // SAFETY: `req`, `wide` and `cancel` live until the callback came or the request was cancelled.
    unsafe {
        if DnsServiceResolve(&req, &mut cancel) != DNS_REQUEST_PENDING {
            return None;
        }
        match rx.recv_timeout(timeout) {
            Ok(port) => port.filter(|&p| p != 0),
            Err(_) => {
                let _ = DnsServiceResolveCancel(&cancel);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A phone that answers `answers.len()` requests; returns what it was asked.
    fn phone(answers: Vec<&'static str>) -> (SocketAddr, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            answers
                .into_iter()
                .map(|a| {
                    let (mut c, _) = l.accept().unwrap();
                    let mut got = Vec::new();
                    let mut b = [0u8; 64];
                    while !got.ends_with(b"\r\n\r\n") {
                        let n = c.read(&mut b).unwrap();
                        got.extend_from_slice(&b[..n]);
                    }
                    c.write_all(a.as_bytes()).unwrap();
                    String::from_utf8(got).unwrap()
                })
                .collect()
        });
        (at, t)
    }

    #[test]
    fn a_command_carries_the_token() {
        let (at, t) = phone(vec!["HTTP/1.1 204 No Content\r\n\r\n"]);
        assert!(Remote::at(SocketAddr::new(at.ip(), 9), "4711", at.port()).command("setspeakers?speaker-id=0"));
        let got = t.join().unwrap();
        assert!(got[0].starts_with("GET /ctrl-int/1/setspeakers?speaker-id=0 HTTP/1.1\r\n"), "{}", got[0]);
        assert!(got[0].contains("\r\nActive-Remote: 4711\r\n"));
    }

    #[test]
    fn a_refusal_or_a_silent_phone_is_reported_and_does_not_hang() {
        let (at, t) = phone(vec!["HTTP/1.1 403 Forbidden\r\n\r\n", ""]);
        let r = Remote::at(at, "1", at.port());
        assert!(!r.command("pause") && !r.command("pause"));
        t.join().unwrap();
        // It takes the connection and never answers.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let t0 = Instant::now();
        assert!(!Remote::at(at, "1", at.port()).command("pause"));
        assert!(t0.elapsed() < TIMEOUT * 3, "{:?}", t0.elapsed());
    }

    #[test]
    fn names_and_odd_headers() {
        assert_eq!(names("63D0FCE0587C5DE3"), ["iTunes_Ctrl_63D0FCE0587C5DE3._dacp._tcp.local"]);
        assert_eq!(names("00AB"), ["iTunes_Ctrl_00AB._dacp._tcp.local", "iTunes_Ctrl_AB._dacp._tcp.local"]);
        let at: SocketAddr = "127.0.0.1:9".parse().unwrap();
        for (id, token) in [("", "1"), ("AB", ""), ("A.B", "1"), ("AB", "1\r\nX: y")] {
            assert!(Remote::find(at, id, token).is_none(), "{id:?} {token:?}");
        }
    }
}
