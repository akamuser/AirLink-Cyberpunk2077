//! RTSP server: one thread per connection, one RAOP session per connection.
//!
//! Access control (HANDOFF 3.3) sits in `Conn::gate`: the decision is made once
//! per TCP connection on its first request, before that request is answered.
//! Only one audio session plays at a time; an approved sender reaching SETUP
//! takes over from the running one.

use crate::access::{Access, Approval, ApprovalAnswer, Sender, Slot, Verdict};
use crate::alac::Alac;
use crate::crypto::{PacketCipher, RaopCrypto, b64_decode};
use crate::digest;
use crate::dacp::Remote;
use crate::dmap::{self, TrackMeta};
use crate::dump::{Dump, Identity};
use crate::log;
use crate::logx;
use crate::rdns;
use crate::rtp::{AudioFormat, Decoder, PcmSink, RtpSession, SameDevice};
use crate::rtsp::{self, Request, Response};
use crate::sdp::{self, Announce, Codec};
use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub struct Config {
    pub name: String,
    pub mac: [u8; 6],
    /// Ask phones to send the audio to the control port (read at every SETUP). A workaround for
    /// networks or security programs that let only that port through; off by default.
    pub shared_port: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub conn_id: u64,
    pub peer: SocketAddr,
    pub label: String,
    pub dacp_id: Option<String>,
    pub codec: String,
    pub rate: u32,
    pub channels: u16,
}

/// What the app does with a session. All methods except `open_sink` are optional.
pub trait Events: Send + Sync + 'static {
    fn open_sink(&self, s: &SessionInfo) -> Box<dyn PcmSink>;
    fn metadata(&self, _s: &SessionInfo, _m: &TrackMeta) {}
    fn artwork(&self, _s: &SessionInfo, _mime: &str, _data: &[u8]) {}
    /// RTP timestamps: start, current, end.
    fn progress(&self, _s: &SessionInfo, _start: u32, _cur: u32, _end: u32) {}
    /// AirPlay volume in dB: -30.0 ..= 0.0, or -144.0 for mute.
    fn volume(&self, _s: &SessionInfo, _db: f32) {}
    /// RTSP FLUSH (seek, or a new song start): the audio restarts at `rtptime`.
    fn flush(&self, _s: &SessionInfo, _rtptime: Option<u32>) {}
    fn session_end(&self, _s: &SessionInfo) {}
}

/// Deterministic, locally administered MAC derived from the host name, so the
/// receiver keeps the same identity across restarts.
pub fn default_mac() -> [u8; 6] {
    let host = crate::mdns::host_label();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in host.bytes().chain(*b"airlink") {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    let b = h.to_be_bytes();
    [(b[0] & 0xFC) | 0x02, b[1], b[2], b[3], b[4], b[5]]
}

pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return Err(format!("MAC needs 12 hex digits: {s:?}"));
    }
    let mut m = [0u8; 6];
    for i in 0..6 {
        m[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    Ok(m)
}

pub struct Server {
    listeners: Vec<TcpListener>,
    pub port: u16,
    ctx: Arc<Ctx>,
}

/// Handle on the playing session, for takeover.
struct Active {
    conn_id: u64,
    stream: TcpStream,
    rtp: SharedRtp,
    /// The phone's address, `DACP-ID` and `Active-Remote`; `None` when it did not send both.
    remote: Option<(SocketAddr, String, String)>,
}

/// An open connection, as seen from outside its thread.
struct Open {
    stream: TcpStream,
    /// Gone once the connection's thread has let go of its socket.
    alive: Weak<()>,
}

type SharedRtp = Arc<Mutex<Option<RtpSession>>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counts on when the receiver is started again: a connection of the closed one may still be ending,
/// and must not be taken for a new one with the same id.
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

struct Ctx {
    cfg: Config,
    crypto: RaopCrypto,
    dump: Dump,
    events: Arc<dyn Events>,
    access: Arc<Access>,
    /// The connection whose audio session is playing (id + a handle to shut it down).
    active: Mutex<Option<Active>>,
    /// Every open connection by id; `None` once closed: no connection is taken any more.
    conns: Mutex<Option<HashMap<u64, Open>>>,
    /// A [`Manner`].
    manner: AtomicU8,
}

/// How requests are answered. Anything but `Normal` is only for finding out what makes a phone let go of the
/// speaker (`airlink-rx --let-go-test`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Manner {
    Normal,
    /// New sessions are refused with 453, as a Denon receiver and shairport-sync do when they are taken.
    Refuse,
    /// Nothing is answered any more, like a speaker without power.
    Silent,
}

/// Ends the server from another thread: see [`Closer::close`].
pub struct Closer {
    ctx: Arc<Ctx>,
    addrs: Vec<SocketAddr>,
}

/// How long the connections' threads get to let go of their sockets (normally about a millisecond).
const RESET_WAIT: Duration = Duration::from_millis(100);

impl Closer {
    /// Stops listening, then resets every connection and ends its audio. In this order, so that a phone that
    /// connects again at once is refused. Takes well under a second.
    pub fn close(&self) {
        let Some(conns) = lock(&self.ctx.conns).take() else { return };
        for a in &self.addrs {
            // Wakes the accept loop, which then drops its listener.
            let ip = if a.is_ipv4() { IpAddr::V4(Ipv4Addr::LOCALHOST) } else { IpAddr::V6(Ipv6Addr::LOCALHOST) };
            let _ = TcpStream::connect_timeout(&SocketAddr::new(ip, a.port()), Duration::from_millis(100));
        }
        self.end(conns);
    }

    /// Answers from now on in this manner.
    pub fn set_manner(&self, m: Manner) {
        self.ctx.manner.store(m as u8, Relaxed);
    }

    /// Resets every connection, but goes on listening.
    pub fn end_connections(&self) {
        let conns = lock(&self.ctx.conns).as_mut().map(std::mem::take);
        self.end(conns.unwrap_or_default());
    }

    /// Stops the audio of the playing session (its UDP ports close), its connection stays.
    pub fn end_audio(&self) {
        let rtp = lock(&self.ctx.active).as_ref().and_then(|a| lock(&a.rtp).take());
        drop(rtp);
    }

    /// Whether a phone has an audio session here.
    pub fn playing(&self) -> bool {
        lock(&self.ctx.active).is_some()
    }

    /// The remote control of the phone that is playing. Its port is looked up from now on.
    pub fn remote(&self) -> Option<Remote> {
        let (peer, id, token) = lock(&self.ctx.active).as_ref()?.remote.clone()?;
        Remote::find(peer, &id, &token)
    }

    /// Ends connections with a reset: after an orderly end (FIN) our side stayed half open for as long as the
    /// process lived. An iPhone keeps the speaker selected after either (iOS 27, 2026-12-31).
    fn end(&self, mut conns: HashMap<u64, Open>) {
        let n = conns.len();
        let rtp = lock(&self.ctx.active).take().and_then(|a| lock(&a.rtp).take());
        // Neither the resets nor the caller wait for the audio threads (0.25 s).
        std::thread::spawn(move || drop(rtp));
        for c in conns.values() {
            let _ = socket2::SockRef::from(&c.stream).set_linger(Some(Duration::ZERO));
            stop_reading(&c.stream);
        }
        // The reset goes out when the last handle on the socket is closed: ours, after the thread's.
        let t0 = Instant::now();
        loop {
            conns.retain(|_, c| c.alive.strong_count() > 0);
            if conns.is_empty() || t0.elapsed() > RESET_WAIT {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for c in conns.values() {
            // Its thread is busy, for example asking the user about this phone: at least an orderly end now.
            let _ = c.stream.shutdown(Shutdown::Both);
        }
        log!("rtsp: closed, {n} connection(s) ended, {} of them by a reset ({} ms)", n - conns.len(), t0.elapsed().as_millis());
    }
}

/// Ends the wait of the thread that reads from this connection, and every later read. Nothing is sent.
fn stop_reading(s: &TcpStream) {
    let _ = s.shutdown(Shutdown::Read);
    // On Windows that does not wake a read that is already waiting.
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Foundation::HANDLE;
        // SAFETY: the socket is open as long as `s` is borrowed.
        let _ = unsafe { windows::Win32::System::IO::CancelIoEx(HANDLE(s.as_raw_socket() as *mut _), None) };
    }
}

impl Server {
    /// Binds the RTSP port, trying `port`, `port+1`, ... (macOS's own AirPlay
    /// Receiver and others like 5000). Listens on IPv4 and IPv6 (IPv4 alone when the PC has no IPv6).
    /// With `loopback_only`, listens on 127.0.0.1 and ::1 only (tests; no firewall prompt).
    pub fn bind(port: u16, loopback_only: bool, cfg: Config, dump: Dump, events: Arc<dyn Events>, access: Arc<Access>) -> Result<Self, String> {
        let crypto = RaopCrypto::new()?;
        crate::crypto::selftest(&crypto).map_err(|e| format!("crypto self-test failed: {e}"))?;
        log!("crypto self-test ok");
        let mut last_err = None;
        for p in port..port.saturating_add(20) {
            let v4_ip = if loopback_only { "127.0.0.1" } else { "0.0.0.0" };
            match TcpListener::bind((v4_ip, p)) {
                Ok(v4) => {
                    if p != port {
                        log!("rtsp: port {port} busy, using {p}");
                    }
                    let mut listeners = vec![v4];
                    let v6_ip = if loopback_only { Ipv6Addr::LOCALHOST } else { Ipv6Addr::UNSPECIFIED };
                    match TcpListener::bind(SocketAddr::new(IpAddr::V6(v6_ip), p)) {
                        Ok(v6) => listeners.push(v6),
                        Err(e) => log!("rtsp: no IPv6 listener on {p}: {e}"),
                    }
                    let ctx = Arc::new(Ctx { cfg, crypto, dump, events, access, active: Mutex::new(None), conns: Mutex::new(Some(HashMap::new())), manner: AtomicU8::new(Manner::Normal as u8) });
                    return Ok(Self { listeners, port: p, ctx });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(format!("no free RTSP port from {port}: {:?}", last_err))
    }

    pub fn closer(&self) -> Closer {
        Closer { ctx: self.ctx.clone(), addrs: self.listeners.iter().filter_map(|l| l.local_addr().ok()).collect() }
    }

    /// Accepts connections until [`Closer::close`].
    pub fn serve(self) {
        let mut handles = Vec::new();
        for l in self.listeners {
            let ctx = self.ctx.clone();
            log!("rtsp: listening on {}", l.local_addr().map(|a| a.to_string()).unwrap_or_default());
            handles.push(std::thread::spawn(move || {
                for stream in l.incoming() {
                    match stream {
                        Ok(s) => {
                            let ctx = ctx.clone();
                            if lock(&ctx.conns).is_none() {
                                break; // closed
                            }
                            let id = NEXT_CONN.fetch_add(1, Relaxed);
                            let _ = std::thread::Builder::new()
                                .name(format!("rtsp#{id}"))
                                .spawn(move || Conn::new(ctx, s, id).run());
                        }
                        Err(e) => log!("rtsp: accept error: {e}"),
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    }
}

struct Conn {
    ctx: Arc<Ctx>,
    stream: TcpStream,
    id: u64,
    peer: SocketAddr,
    local: SocketAddr,
    identity: Identity,
    host_name: Arc<Slot>,
    peer_mac: Arc<Slot>,
    announce: Option<Announce>,
    /// Passed the access gate (decided once per connection).
    admitted: bool,
    lookups_awaited: bool,
    nonce: Option<String>,
    bad_passwords: u32,
    aes: Option<([u8; 16], [u8; 16])>,
    rtp: SharedRtp,
    info: Option<SessionInfo>,
    /// Last, so that it goes after `stream`: see [`Open`].
    alive: Arc<()>,
}

impl Conn {
    fn new(ctx: Arc<Ctx>, stream: TcpStream, id: u64) -> Self {
        let peer = stream.peer_addr().unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
        let local = stream.local_addr().unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
        let identity = Identity {
            conn_id: id,
            started: logx::timestamp(),
            peer: peer.to_string(),
            local: local.to_string(),
            ..Default::default()
        };
        Self {
            ctx,
            stream,
            id,
            peer,
            local,
            identity,
            host_name: Arc::default(),
            peer_mac: Arc::default(),
            announce: None,
            admitted: false,
            lookups_awaited: false,
            nonce: None,
            bad_passwords: 0,
            aes: None,
            rtp: Arc::default(),
            info: None,
            alive: Arc::default(),
        }
    }

    fn run(mut self) {
        match lock(&self.ctx.conns).as_mut() {
            Some(open) => {
                if let Ok(stream) = self.stream.try_clone() {
                    open.insert(self.id, Open { stream, alive: Arc::downgrade(&self.alive) });
                }
            }
            None => return, // closed since it was accepted
        }
        log!("rtsp#{}: connection from {} (local {})", self.id, self.peer, self.local);
        self.ctx.dump.note(self.id, &format!("connection from {} to {}", self.peer, self.local));
        {
            let slot = self.host_name.clone();
            let peer = self.peer;
            let ip = peer.ip();
            let id = self.id;
            let mac_slot = self.peer_mac.clone();
            let lookup = self.ctx.access.lookup().clone();
            std::thread::spawn(move || {
                let mac = lookup.mac(peer);
                log!(
                    "rtsp#{id}: peer MAC for {ip}: {}{}",
                    mac.as_deref().unwrap_or("(unknown)"),
                    if mac.as_deref().is_some_and(rdns::is_private_mac) { " (private Wi-Fi address)" } else { "" }
                );
                mac_slot.set(mac);
                let name = lookup.host(peer);
                log!("rtsp#{id}: reverse mDNS for {ip}: {}", name.as_deref().unwrap_or("(no answer)"));
                slot.set(name);
            });
        }
        let _ = self.stream.set_nodelay(true);
        let _ = self.stream.set_read_timeout(Some(Duration::from_secs(600)));
        let Ok(read_half) = self.stream.try_clone() else {
            log!("rtsp#{}: cannot clone the socket", self.id);
            return;
        };
        let mut reader = BufReader::new(read_half);
        loop {
            let req = match rtsp::read_request(&mut reader) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    log!("rtsp#{}: peer closed", self.id);
                    break;
                }
                Err(e) => {
                    log!("rtsp#{}: read error: {e}", self.id);
                    break;
                }
            };
            self.ctx.dump.request(self.id, &req);
            self.identity.observe(&req);
            if self.manner(Manner::Silent) {
                continue;
            }
            let (resp, close) = if req.method == "ANNOUNCE" && self.manner(Manner::Refuse) {
                log!("rtsp#{}: ANNOUNCE refused with 453", self.id);
                (Response::new(453, "Not Enough Bandwidth"), false)
            } else {
                self.gate(&req).unwrap_or_else(|| self.handle(&req))
            };
            let resp = self.finish_response(&req, resp);
            self.ctx.dump.response(self.id, &resp);
            if let Err(e) = self.stream.write_all(&resp.to_bytes()) {
                log!("rtsp#{}: write error: {e}", self.id);
                break;
            }
            if close {
                break;
            }
        }
        self.end_session();
        self.identity.ended = logx::timestamp();
        self.identity.host_name = self.host_name.get();
        self.identity.peer_mac = self.peer_mac.get();
        self.ctx.dump.identity(&self.identity);
        log!("rtsp#{}: closed. sender: {}", self.id, self.identity.label());
    }

    fn manner(&self, m: Manner) -> bool {
        self.ctx.manner.load(Relaxed) == m as u8
    }

    fn finish_response(&self, req: &Request, mut resp: Response) -> Response {
        let mut head = vec![("CSeq".to_string(), req.header("CSeq").unwrap_or("0").to_string())];
        if let Some(ch) = req.header("Apple-Challenge") {
            match self.ctx.crypto.challenge_response(ch, self.local.ip(), self.ctx.cfg.mac) {
                Ok(r) => head.push(("Apple-Response".into(), r)),
                Err(e) => log!("rtsp#{}: Apple-Challenge failed: {e}", self.id),
            }
        }
        head.push(("Server".into(), "AirTunes/105.1".into()));
        head.push(("Audio-Jack-Status".into(), "connected; type=analog".into()));
        head.append(&mut resp.headers);
        resp.headers = head;
        resp
    }

    fn handle(&mut self, req: &Request) -> (Response, bool) {
        match req.method.as_str() {
            "OPTIONS" => (
                Response::ok().header(
                    "Public",
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER",
                ),
                false,
            ),
            "ANNOUNCE" => {
                let r = self.announce(req);
                let close = r.status == 403;
                (r, close)
            }
            "SETUP" => (self.setup(req), false),
            "RECORD" => {
                log!("rtsp#{}: RECORD {}", self.id, req.header("RTP-Info").unwrap_or(""));
                // Snapshot now: the handshake is complete, and the app may be
                // killed (Ctrl+C) before the connection closes.
                let mut snap = self.identity.clone();
                snap.host_name = self.host_name.get();
                snap.peer_mac = self.peer_mac.get();
                snap.ended = String::new();
                self.ctx.dump.identity(&snap);
                (Response::ok().header("Audio-Latency", "11025"), false)
            }
            "FLUSH" => {
                let (seq, ts) = req.header("RTP-Info").map(rtsp::rtp_info).unwrap_or((None, None));
                log!("rtsp#{}: FLUSH seq {:?} rtptime {:?}", self.id, seq, ts);
                if let Some(r) = lock(&self.rtp).as_ref() {
                    r.flush(ts);
                }
                if let Some(info) = self.info.clone() {
                    self.ctx.events.flush(&info, ts);
                }
                (Response::ok(), false)
            }
            "SET_PARAMETER" => (self.set_parameter(req), false),
            "GET_PARAMETER" => {
                let body = String::from_utf8_lossy(&req.body);
                if body.trim().eq_ignore_ascii_case("volume") {
                    (Response::ok().body("text/parameters", b"volume: 0.000000\r\n".to_vec()), false)
                } else {
                    (Response::ok(), false)
                }
            }
            "TEARDOWN" => {
                log!("rtsp#{}: TEARDOWN", self.id);
                self.end_session();
                (Response::ok().header("Connection", "close"), true)
            }
            "POST" if req.uri == "/feedback" => (Response::ok(), false),
            other => {
                log!("rtsp#{}: unsupported {other} {} -> 501", self.id, req.uri);
                (Response::new(501, "Not Implemented"), false)
            }
        }
    }

    fn announce(&mut self, req: &Request) -> Response {
        let sdp_text = String::from_utf8_lossy(&req.body).into_owned();
        let a = Announce::parse(&sdp_text);
        self.identity.sdp_origin = a.origin.clone();
        self.identity.sdp_session = a.session_name.clone();
        self.identity.sdp_info = a.info.clone();
        // The device name only arrives here: re-check name-pattern blocks.
        if let Some(why) = self.ctx.access.is_blocked(&self.sender()) {
            log!("rtsp#{}: ANNOUNCE from blocked sender ({why}) -> 403", self.id);
            self.ctx.access.note(&self.sender(), &format!("blocked at ANNOUNCE by {why}"));
            return Response::new(403, "Forbidden");
        }
        log!(
            "rtsp#{}: ANNOUNCE codec {:?} encrypted {} min-latency {:?} | DACP-ID {:?} | UA {:?}",
            self.id,
            a.codec,
            a.rsaaeskey.is_some(),
            a.min_latency,
            req.header("DACP-ID"),
            req.header("User-Agent")
        );
        match &a.codec {
            Some(Codec::Alac { .. }) | Some(Codec::L16 { .. }) => {}
            other => {
                log!("rtsp#{}: unsupported codec {other:?}", self.id);
                return Response::new(415, "Unsupported Media Type");
            }
        }
        self.aes = None;
        if let Some(k) = &a.rsaaeskey {
            let key = match self.ctx.crypto.decrypt_aes_key(k) {
                Ok(k) => k,
                Err(e) => {
                    log!("rtsp#{}: rsaaeskey: {e}", self.id);
                    return Response::new(400, "Bad Request");
                }
            };
            let iv: [u8; 16] = match a.aesiv.as_deref().map(b64_decode) {
                Some(Ok(v)) if v.len() == 16 => v.try_into().unwrap(),
                _ => {
                    log!("rtsp#{}: missing or bad aesiv", self.id);
                    return Response::new(400, "Bad Request");
                }
            };
            self.aes = Some((key, iv));
        }
        self.announce = Some(a);
        Response::ok()
    }

    fn setup(&mut self, req: &Request) -> Response {
        let Some(a) = self.announce.clone() else {
            log!("rtsp#{}: SETUP before ANNOUNCE", self.id);
            return Response::new(455, "Method Not Valid In This State");
        };
        let transport = req.header("Transport").unwrap_or("");
        let cport: u16 = rtsp::transport_param(transport, "control_port").and_then(|v| v.parse().ok()).unwrap_or(0);
        let tport: u16 = rtsp::transport_param(transport, "timing_port").and_then(|v| v.parse().ok()).unwrap_or(0);
        let codec = a.codec.clone().unwrap();
        let (frame_len, rate) = sdp::frame_params(&codec);
        let (decoder, channels, codec_name) = match &codec {
            Codec::Alac { fmtp } => match Alac::new(fmtp) {
                Ok(d) => (Decoder::Alac(d), fmtp.get(6).copied().unwrap_or(2) as usize, "ALAC".to_string()),
                Err(e) => {
                    log!("rtsp#{}: {e}", self.id);
                    return Response::new(415, "Unsupported Media Type");
                }
            },
            Codec::L16 { channels, .. } => (Decoder::L16, *channels as usize, "L16".to_string()),
            Codec::Other(_) => return Response::new(415, "Unsupported Media Type"),
        };
        let old = lock(&self.rtp).take();
        if let Some(old) = old {
            old.stop();
        }
        self.take_over();
        self.identity.host_name = self.host_name.get();
        let info = SessionInfo {
            conn_id: self.id,
            peer: self.peer,
            label: self.identity.label(),
            dacp_id: self.identity.dacp_id().map(str::to_string),
            codec: codec_name,
            rate,
            channels: channels as u16,
        };
        let sink = self.ctx.events.open_sink(&info);
        let format = AudioFormat {
            decoder,
            frame_len,
            channels,
            cipher: self.aes.map(|(k, iv)| PacketCipher::new(k, iv)),
        };
        // Another address is the same phone when the network says it has the same MAC.
        let (lookup, mac) = (self.ctx.access.lookup().clone(), self.peer_mac.clone());
        let same_device: SameDevice = Arc::new(move |other| {
            let phone = mac.get();
            phone.is_some() && lookup.mac(other) == phone
        });
        let shared = self.ctx.cfg.shared_port.load(Relaxed);
        log!("rtsp#{}: SETUP asked for {transport:?}{}", self.id, if shared { " (answering with one port for audio and control)" } else { "" });
        match RtpSession::start(self.peer, cport, tport, format, sink, format!("#{}", self.id), same_device, shared) {
            Ok(r) => {
                log!(
                    "rtsp#{}: SETUP {} {} Hz {} ch | ours audio {} control {} timing {} | sender control {cport} timing {tport}",
                    self.id, info.codec, rate, channels, r.audio_port, r.control_port, r.timing_port
                );
                let t = format!(
                    "RTP/AVP/UDP;unicast;mode=record;server_port={};control_port={};timing_port={}",
                    r.audio_port, r.control_port, r.timing_port
                );
                *lock(&self.rtp) = Some(r);
                self.info = Some(info);
                self.register_active();
                Response::ok().header("Transport", t).header("Session", "1")
            }
            Err(e) => {
                log!("rtsp#{}: RTP setup failed: {e}", self.id);
                Response::new(500, "Internal Server Error")
            }
        }
    }

    fn set_parameter(&mut self, req: &Request) -> Response {
        let ct = req.header("Content-Type").unwrap_or("").to_ascii_lowercase();
        let info = self.info.clone().unwrap_or_else(|| SessionInfo {
            conn_id: self.id,
            peer: self.peer,
            label: self.identity.label(),
            dacp_id: self.identity.dacp_id().map(str::to_string),
            codec: String::new(),
            rate: 44100,
            channels: 2,
        });
        if ct.starts_with("text/parameters") {
            let body = String::from_utf8_lossy(&req.body);
            for line in body.lines() {
                if let Some(v) = line.strip_prefix("volume:") {
                    if let Ok(db) = v.trim().parse::<f32>() {
                        log!("rtsp#{}: volume {db:.2} dB", self.id);
                        self.ctx.events.volume(&info, db);
                    }
                } else if let Some(v) = line.strip_prefix("progress:") {
                    let n: Vec<u32> = v.trim().split('/').filter_map(|x| x.parse().ok()).collect();
                    if n.len() == 3 {
                        let rate = info.rate.max(1) as f64;
                        log!(
                            "rtsp#{}: progress {:.1}s / {:.1}s",
                            self.id,
                            n[1].wrapping_sub(n[0]) as f64 / rate,
                            n[2].wrapping_sub(n[0]) as f64 / rate
                        );
                        self.ctx.events.progress(&info, n[0], n[1], n[2]);
                    }
                } else if !line.trim().is_empty() {
                    log!("rtsp#{}: parameter {line:?}", self.id);
                }
            }
        } else if ct.starts_with("application/x-dmap-tagged") {
            let m = dmap::parse(&req.body);
            log!("rtsp#{}: metadata {}", self.id, dmap::describe(&req.body));
            self.ctx.events.metadata(&info, &m);
        } else if ct.starts_with("image/") {
            log!("rtsp#{}: artwork {ct}, {} bytes", self.id, req.body.len());
            self.ctx.events.artwork(&info, &ct, &req.body);
        } else {
            log!("rtsp#{}: SET_PARAMETER with {ct:?}, {} bytes", self.id, req.body.len());
        }
        Response::ok()
    }

    // ------------------------------------------------------------ access gate

    fn sender(&self) -> Sender {
        Sender {
            ip: self.peer.ip(),
            mac: self.peer_mac.get(),
            host: self.host_name.get(),
            name: self.identity.sdp_info.clone().filter(|n| !n.trim().is_empty()),
            dacp_id: self.identity.dacp_id().map(str::to_string),
        }
    }

    /// MAC and host name are looked up in the background. The MAC is the
    /// allow/block key, so the first request waits for it: instant from the
    /// ARP cache, up to ~2 s when Windows has to ask a dozing phone (seen
    /// 2026-12-13). iOS waits at least 12 s for an answer, so this is safe.
    /// The host name (reverse mDNS) gets 500 ms more for the prompt label.
    fn await_lookups(&mut self) {
        if self.lookups_awaited {
            return;
        }
        self.lookups_awaited = true;
        let t0 = Instant::now();
        let mac = self.peer_mac.wait_until(t0 + Duration::from_millis(2500));
        let host = self.host_name.wait_until(Instant::now() + Duration::from_millis(500));
        let ms = t0.elapsed().as_millis();
        if mac && host {
            log!("rtsp#{}: gate: MAC and host known after {ms} ms", self.id);
        } else {
            log!("rtsp#{}: gate: after {ms} ms MAC known: {mac}, host known: {host}; deciding with what we have", self.id);
        }
    }

    /// Runs before every request. `None` = let `handle` answer it; `Some` =
    /// refuse with that response (and close if the flag is set).
    fn gate(&mut self, req: &Request) -> Option<(Response, bool)> {
        self.await_lookups();
        let forbidden = || Some((Response::new(403, "Forbidden"), true));
        let access = self.ctx.access.clone();
        let s = self.sender();
        if !self.admitted {
            if let Some(why) = access.is_blocked(&s) {
                log!("rtsp#{}: gate: {} blocked by {why} -> 403", self.id, s.label());
                access.note(&s, &format!("blocked by {why}"));
                return forbidden();
            }
        }
        if let Some(password) = access.password() {
            if let Some(refusal) = self.check_password(req, &password, &s) {
                return Some(refusal);
            }
        }
        if self.admitted {
            return None;
        }
        match access.decide(&s) {
            Verdict::Allow(how) => {
                log!("rtsp#{}: gate: {} admitted ({how})", self.id, s.label());
                self.admitted = true;
                None
            }
            Verdict::Blocked(why) => {
                log!("rtsp#{}: gate: {} blocked by {why} -> 403", self.id, s.label());
                forbidden()
            }
            Verdict::Closed => {
                log!("rtsp#{}: gate: {} not on the allow list (allow-list-only) -> 403", self.id, s.label());
                forbidden()
            }
            Verdict::Ask => self.ask_user(s),
        }
    }

    /// Speaker password (RTSP Digest, realm "raop"), required on every request
    /// like shairport-sync does. A request without credentials gets the 401
    /// challenge and is not counted as a failure; wrong credentials are, and
    /// the third one counts as a denial and closes the connection.
    fn check_password(&mut self, req: &Request, password: &str, s: &Sender) -> Option<(Response, bool)> {
        let nonce = match &self.nonce {
            Some(n) => n.clone(),
            None => match digest::new_nonce() {
                Some(n) => {
                    self.nonce = Some(n.clone());
                    n
                }
                None => {
                    log!("rtsp#{}: no random nonce available -> 500", self.id);
                    return Some((Response::new(500, "Internal Server Error"), true));
                }
            },
        };
        let challenge = || Response::new(401, "Unauthorized").header("WWW-Authenticate", digest::challenge_header(&nonce));
        match req.header("Authorization") {
            None => {
                log!("rtsp#{}: gate: {} {} without credentials -> 401", self.id, req.method, req.uri);
                Some((challenge(), false))
            }
            Some(h) if digest::verify(h, password, &nonce, &req.method, &req.uri) => None,
            Some(_) => {
                self.bad_passwords += 1;
                log!("rtsp#{}: gate: wrong speaker password from {} (attempt {})", self.id, s.label(), self.bad_passwords);
                self.ctx.access.note_bad_password(s);
                if self.bad_passwords >= 3 {
                    Some((Response::new(403, "Forbidden"), true))
                } else {
                    Some((challenge(), false))
                }
            }
        }
    }

    /// Is the sender's TCP connection still open? (peek, non-blocking)
    fn peer_still_connected(&self) -> bool {
        let _ = self.stream.set_nonblocking(true);
        let mut b = [0u8; 1];
        let r = self.stream.peek(&mut b);
        let _ = self.stream.set_nonblocking(false);
        match r {
            Ok(0) => false,
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
        }
    }

    fn ask_user(&mut self, s: Sender) -> Option<(Response, bool)> {
        let access = self.ctx.access.clone();
        let cfg = access.config();
        let forbidden = || Some((Response::new(403, "Forbidden"), true));
        match cfg.approval_strategy {
            crate::access::Strategy::Hold => {
                let t0 = Instant::now();
                log!("rtsp#{}: approval: holding the first request for up to {:.0} s", self.id, cfg.hold_timeout.as_secs_f32());
                let outcome = access.request_approval(&s, cfg.hold_timeout);
                // HANDOFF open question 2: does iOS wait, or give up and close?
                log!(
                    "rtsp#{}: approval: held {:.1} s, sender still connected: {}",
                    self.id,
                    t0.elapsed().as_secs_f32(),
                    if self.peer_still_connected() { "yes" } else { "no" }
                );
                match outcome {
                    Approval::Answer(ApprovalAnswer::Once | ApprovalAnswer::Always) => {
                        self.admitted = true;
                        None
                    }
                    Approval::Answer(a) => {
                        log!("rtsp#{}: gate: {} -> 403 ({a:?})", self.id, s.label());
                        forbidden()
                    }
                    Approval::RateLimited => {
                        log!("rtsp#{}: gate: {} -> 403 (prompt already shown in the last 30 s)", self.id, s.label());
                        forbidden()
                    }
                }
            }
            crate::access::Strategy::RejectThenRetry => {
                // Answer 403 now; the prompt runs on its own thread. If the
                // user allows, the sender's next connection passes (60 s window).
                let timeout = cfg.hold_timeout.max(Duration::from_secs(30));
                let id = self.id;
                let _ = std::thread::Builder::new().name(format!("approval#{id}")).spawn(move || {
                    let r = access.request_approval(&s, timeout);
                    log!("rtsp#{id}: approval (retry strategy) finished: {r:?}");
                });
                log!("rtsp#{}: gate: unknown sender -> 403 now, prompt running, retry window opens on allow", self.id);
                forbidden()
            }
        }
    }

    /// Only one session plays at a time: shut down the running one's
    /// connection (its thread then ends the session normally).
    fn take_over(&self) {
        let old = {
            let mut a = self.ctx.active.lock().unwrap_or_else(|e| e.into_inner());
            match a.take() {
                Some(x) if x.conn_id != self.id => Some(x),
                other => {
                    *a = other;
                    None
                }
            }
        };
        if let Some(old) = old {
            log!("rtsp#{}: session takeover: ending session of rtsp#{}", self.id, old.conn_id);
            // Stop the audio now (the old connection thread may be blocked in
            // a read that a shutdown does not wake on Windows), then drop the
            // connection; its thread ends the session normally.
            let rtp = lock(&old.rtp).take();
            if let Some(r) = rtp {
                r.stop();
            }
            let _ = old.stream.shutdown(Shutdown::Both);
        }
    }

    fn register_active(&self) {
        let ids = (self.identity.dacp_id(), self.identity.first("Active-Remote"));
        let remote = match ids {
            (Some(id), Some(token)) => Some((self.peer, id.to_string(), token.to_string())),
            _ => None,
        };
        if let Ok(c) = self.stream.try_clone() {
            *self.ctx.active.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Active { conn_id: self.id, stream: c, rtp: self.rtp.clone(), remote });
        }
    }

    fn end_session(&mut self) {
        {
            let mut a = self.ctx.active.lock().unwrap_or_else(|e| e.into_inner());
            if a.as_ref().is_some_and(|x| x.conn_id == self.id) {
                *a = None;
            }
        }
        let r = lock(&self.rtp).take();
        if let Some(r) = r {
            r.stop();
        }
        if let Some(info) = self.info.take() {
            self.ctx.events.session_end(&info);
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.end_session();
        if let Some(open) = lock(&self.ctx.conns).as_mut() {
            open.remove(&self.id);
        }
    }
}
