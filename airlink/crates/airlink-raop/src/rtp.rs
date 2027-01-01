//! RTP side of a RAOP session: audio, control (sync + resend) and timing ports.
//!
//! The audio thread decrypts each packet, puts it in a small jitter buffer keyed
//! by sequence number, asks the sender to resend gaps on the control port, and
//! hands decoded PCM to a [`PcmSink`] in order. Missing packets become silence
//! after [`GIVE_UP`].
//!
//! IPv4 and IPv6 are equal here. A phone has several IPv6 addresses, so audio
//! may come from another one than the RTSP connection: [`Peers`] accepts those
//! that belong to the same device. Everything that arrives on our ports and is
//! not used is counted and logged, with the reason.

use crate::alac::Alac;
use crate::crypto::PacketCipher;
use crate::log;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a gap may stay open before it is filled with silence.
pub const GIVE_UP: Duration = Duration::from_millis(500);
/// A gap younger than this is treated as reordering, not loss.
const REORDER_GRACE: Duration = Duration::from_millis(15);
const RESEND_RETRY: Duration = Duration::from_millis(120);
const RESEND_TRIES: u8 = 3;
const MAX_PENDING: usize = 512;
/// Connected this long with sync packets but not one audio packet: say so.
const NO_AUDIO_AFTER: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(8) };
const NO_AUDIO_SYNCS: u64 = 3;
/// How often the packet counts go to the log.
const REPORT_EVERY: Duration = Duration::from_secs(10);
/// Other addresses looked up per session (each lookup may ask the network).
const MAX_OTHER_PEERS: usize = 16;
/// Ignored packets described one by one in the log; after that only counted.
const DESCRIBE_IGNORED: u64 = 8;

/// Does this address belong to the phone of the session? May block (it can ask the network), so it
/// is never called on the audio thread.
pub type SameDevice = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;

pub trait PcmSink: Send {
    /// Interleaved s16 samples at the session's rate and channel count.
    fn pcm(&mut self, samples: &[i16]);
    /// The phone is connected and sends sync packets, but no audio ever arrived (true), or it does now (false).
    fn no_audio(&mut self, _on: bool) {}
    fn finish(&mut self) {}
}

pub enum Decoder {
    Alac(Alac),
    /// PCM, big-endian 16-bit.
    L16,
}

pub struct AudioFormat {
    pub decoder: Decoder,
    pub frame_len: usize,
    pub channels: usize,
    pub cipher: Option<PacketCipher>,
}

#[derive(Default, Debug)]
pub struct Stats {
    pub packets: AtomicU64,
    pub resend_requested: AtomicU64,
    pub resent_received: AtomicU64,
    pub lost: AtomicU64,
    pub late_or_dup: AtomicU64,
    pub decode_errors: AtomicU64,
    pub sync_packets: AtomicU64,
    pub timing_replies: AtomicU64,
    /// Packets from an address that is not the phone's.
    pub ignored_other_sender: AtomicU64,
    /// Packets from the phone that are not RTP audio as we know it.
    pub ignored_bad: AtomicU64,
}

impl Stats {
    pub fn summary(&self) -> String {
        format!(
            "packets {} | resend asked {} got {} | lost {} | late/dup {} | decode errors {} | sync {} | timing {} | ignored: {} other sender, {} not audio",
            self.packets.load(Relaxed),
            self.resend_requested.load(Relaxed),
            self.resent_received.load(Relaxed),
            self.lost.load(Relaxed),
            self.late_or_dup.load(Relaxed),
            self.decode_errors.load(Relaxed),
            self.sync_packets.load(Relaxed),
            self.timing_replies.load(Relaxed),
            self.ignored_other_sender.load(Relaxed),
            self.ignored_bad.load(Relaxed),
        )
    }
}

enum Cmd {
    Flush { rtptime: Option<u32> },
    /// Result of a [`SameDevice`] lookup.
    Peer { ip: IpAddr, same: bool },
    Stop,
}

pub struct RtpSession {
    /// The port the phone is told to send audio to (the control port with `shared_port`).
    pub audio_port: u16,
    pub control_port: u16,
    pub timing_port: u16,
    pub stats: Arc<Stats>,
    cmd: Sender<Cmd>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

fn bind_any(like: IpAddr) -> io::Result<UdpSocket> {
    let ip = match like {
        IpAddr::V4(v4) if v4.is_loopback() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some() => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(v6) if v6.is_loopback() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    UdpSocket::bind(SocketAddr::new(ip, 0))
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// The peer's address with another port. Keeps the IPv6 scope: a link-local address (`fe80::...`) is
/// only reachable together with the network interface it belongs to.
fn with_port(peer: SocketAddr, port: u16) -> SocketAddr {
    match (canonical(peer.ip()), peer) {
        (IpAddr::V6(ip), SocketAddr::V6(p)) => SocketAddr::V6(SocketAddrV6::new(ip, port, 0, p.scope_id())),
        (ip, _) => SocketAddr::new(ip, port),
    }
}

// ------------------------------------------------------------ who may send

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PeerState {
    Checking,
    Same,
    Other,
}

/// The addresses that may feed a session: the one of the RTSP connection, and others of the same device.
struct Peers {
    main: IpAddr,
    same_device: SameDevice,
    others: HashMap<IpAddr, PeerState>,
    tx: Sender<Cmd>,
    label: String,
}

impl Peers {
    /// Whether a packet from `from` counts. An unknown address is looked up in the background; its
    /// packets are ignored until the answer is there.
    fn accept(&mut self, from: SocketAddr) -> bool {
        let ip = canonical(from.ip());
        if ip == self.main {
            return true;
        }
        if let Some(s) = self.others.get(&ip) {
            return *s == PeerState::Same;
        }
        if self.others.len() < MAX_OTHER_PEERS {
            self.others.insert(ip, PeerState::Checking);
            log!("[{}] rtp: packets from {from}, not the phone's connection address {}: checking whether it is the same device", self.label, self.main);
            let (same, tx) = (self.same_device.clone(), self.tx.clone());
            let _ = std::thread::Builder::new().name("rtp-peer".into()).spawn(move || {
                let _ = tx.send(Cmd::Peer { ip, same: same(from) });
            });
        }
        false
    }

    fn resolved(&mut self, ip: IpAddr, same: bool) {
        log!("[{}] rtp: {ip} is {}", self.label, if same { "the same device: accepted" } else { "not known to be the phone: ignored" });
        self.others.insert(ip, if same { PeerState::Same } else { PeerState::Other });
    }
}

impl RtpSession {
    /// `peer` is the phone's end of the RTSP connection. With `shared_port` the phone is told to send
    /// the audio to the control port as well (for networks where only that one gets through).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        peer: SocketAddr,
        client_control_port: u16,
        client_timing_port: u16,
        format: AudioFormat,
        sink: Box<dyn PcmSink>,
        label: String,
        same_device: SameDevice,
        shared_port: bool,
    ) -> io::Result<Self> {
        let client_ip = canonical(peer.ip());
        let audio = bind_any(client_ip)?;
        let control = bind_any(client_ip)?;
        let timing = bind_any(client_ip)?;
        let control_port = control.local_addr()?.port();
        let audio_port = if shared_port { control_port } else { audio.local_addr()?.port() };
        let timing_port = timing.local_addr()?.port();
        audio.set_read_timeout(Some(Duration::from_millis(5)))?;
        control.set_nonblocking(true)?;
        timing.set_read_timeout(Some(Duration::from_millis(250)))?;

        let stats = Arc::new(Stats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();

        let client_control = with_port(peer, client_control_port);
        let client_timing = with_port(peer, client_timing_port);
        let peers = Peers { main: client_ip, same_device, others: HashMap::new(), tx: tx.clone(), label: label.clone() };

        let mut threads = Vec::new();
        {
            let stats = stats.clone();
            let label = label.clone();
            threads.push(std::thread::Builder::new().name(format!("rtp-audio {label}")).spawn(move || {
                AudioLoop {
                    audio,
                    control,
                    client_control,
                    peers,
                    format,
                    sink,
                    stats,
                    jitter: Jitter::default(),
                    resend_seq: 0,
                    label,
                    first_audio: true,
                    described: 0,
                    no_audio: false,
                }
                .run(rx)
            })?);
        }
        {
            let stats = stats.clone();
            let stop = stop.clone();
            threads.push(
                std::thread::Builder::new()
                    .name(format!("rtp-timing {label}"))
                    .spawn(move || timing_loop(timing, client_timing, stats, stop, label))?,
            );
        }
        Ok(Self { audio_port, control_port, timing_port, stats, cmd: tx, stop, threads })
    }

    pub fn flush(&self, rtptime: Option<u32>) {
        let _ = self.cmd.send(Cmd::Flush { rtptime });
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Relaxed);
        let _ = self.cmd.send(Cmd::Stop);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for RtpSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------- jitter buffer

#[derive(Default)]
struct Jitter {
    next: Option<u16>,
    pending: HashMap<u16, (Instant, Vec<u8>)>,
    requested: HashMap<u16, (Instant, u8)>,
    /// After FLUSH: drop packets older than this RTP time until one passes.
    flush_ts: Option<u32>,
}

enum Out {
    Packet(Vec<u8>),
    Lost,
}

impl Jitter {
    fn flush(&mut self, rtptime: Option<u32>) {
        self.next = None;
        self.pending.clear();
        self.requested.clear();
        self.flush_ts = rtptime;
    }

    /// Returns false if the packet was late or a duplicate.
    fn insert(&mut self, seq: u16, ts: u32, payload: Vec<u8>, now: Instant) -> bool {
        if let Some(f) = self.flush_ts {
            if (ts.wrapping_sub(f) as i32) < 0 {
                return false;
            }
            self.flush_ts = None;
        }
        let next = *self.next.get_or_insert(seq);
        let d = seq.wrapping_sub(next) as i16;
        if d < 0 {
            return false;
        }
        if d > 2000 {
            log!("rtp: sequence jump {next} -> {seq}, resetting buffer");
            self.pending.clear();
            self.requested.clear();
            self.next = Some(seq);
        }
        self.requested.remove(&seq);
        self.pending.insert(seq, (now, payload)).is_none()
    }

    /// Emits in-order packets (or `Lost` for gaps given up on) and returns the
    /// gaps to request again, as (first seq, count).
    fn drain(&mut self, now: Instant, mut emit: impl FnMut(Out)) -> Vec<(u16, u16)> {
        let Some(mut next) = self.next else { return Vec::new() };
        loop {
            if let Some((_, p)) = self.pending.remove(&next) {
                emit(Out::Packet(p));
                next = next.wrapping_add(1);
                continue;
            }
            if self.pending.is_empty() {
                break;
            }
            let oldest = self.pending.values().map(|(t, _)| *t).min().unwrap();
            if now.duration_since(oldest) > GIVE_UP || self.pending.len() > MAX_PENDING {
                self.requested.remove(&next);
                emit(Out::Lost);
                next = next.wrapping_add(1);
                continue;
            }
            break;
        }
        self.next = Some(next);

        // Ask again for whatever is still missing in front of the newest packet.
        let span = self.pending.keys().map(|s| s.wrapping_sub(next)).max().unwrap_or(0);
        let mut runs: Vec<(u16, u16)> = Vec::new();
        for i in 0..span.min(256) {
            let s = next.wrapping_add(i);
            if self.pending.contains_key(&s) {
                continue;
            }
            // tries == 0: gap noticed, not asked yet (it may just be reordered).
            let (ask, tries) = match self.requested.get(&s) {
                None => {
                    self.requested.insert(s, (now, 0));
                    (false, 0)
                }
                Some((t, 0)) => (now.duration_since(*t) >= REORDER_GRACE, 0),
                Some((t, n)) => (*n < RESEND_TRIES && now.duration_since(*t) > RESEND_RETRY, *n),
            };
            if !ask {
                continue;
            }
            self.requested.insert(s, (now, tries + 1));
            match runs.last_mut() {
                Some((first, count)) if first.wrapping_add(*count) == s => *count += 1,
                _ => runs.push((s, 1)),
            }
        }
        runs
    }
}

// ---------------------------------------------------------------- audio thread

struct AudioLoop {
    audio: UdpSocket,
    control: UdpSocket,
    client_control: SocketAddr,
    peers: Peers,
    format: AudioFormat,
    sink: Box<dyn PcmSink>,
    stats: Arc<Stats>,
    jitter: Jitter,
    resend_seq: u16,
    label: String,
    first_audio: bool,
    /// Ignored packets described in the log so far.
    described: u64,
    no_audio: bool,
}

impl AudioLoop {
    fn run(mut self, rx: Receiver<Cmd>) {
        let mut buf = vec![0u8; 4096];
        let started = Instant::now();
        let mut report = Report::new(started);
        loop {
            match rx.try_recv() {
                Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => break,
                Ok(Cmd::Flush { rtptime }) => {
                    log!("[{}] rtp: flush (rtptime {:?})", self.label, rtptime);
                    self.jitter.flush(rtptime);
                }
                Ok(Cmd::Peer { ip, same }) => self.peers.resolved(ip, same),
                Err(TryRecvError::Empty) => {}
            }

            match self.audio.recv_from(&mut buf) {
                Ok((n, from)) => {
                    // Only the announcing sender may feed this session.
                    if self.peers.accept(from) {
                        self.on_audio(&buf[..n], false, from);
                    } else {
                        self.ignored_sender("audio", &buf[..n], from);
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {} // Windows ICMP noise
                Err(e) => {
                    log!("[{}] rtp: audio socket error: {e}", self.label);
                    std::thread::sleep(Duration::from_millis(20));
                }
            }

            loop {
                match self.control.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        if self.peers.accept(from) {
                            let pkt = buf[..n].to_vec();
                            self.on_control(&pkt, from);
                        } else {
                            self.ignored_sender("control", &buf[..n], from);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                    Err(_) => break,
                }
            }

            self.drain();
            self.watch_audio(started);
            report.tick(&self.stats, &self.label, Instant::now());
        }
        if self.no_audio {
            self.sink.no_audio(false);
        }
        self.sink.finish();
        log!("[{}] rtp: stopped. {}", self.label, self.stats.summary());
    }

    /// Tells the app when the phone is connected and in sync but its audio never arrives.
    fn watch_audio(&mut self, started: Instant) {
        let on = self.first_audio && started.elapsed() >= NO_AUDIO_AFTER && self.stats.sync_packets.load(Relaxed) >= NO_AUDIO_SYNCS;
        if on == self.no_audio {
            return;
        }
        self.no_audio = on;
        if on {
            log!(
                "[{}] rtp: NO AUDIO: the phone is connected and sends sync packets, but not one audio packet was usable so far ({})",
                self.label,
                self.stats.summary()
            );
        }
        self.sink.no_audio(on);
    }

    fn ignored_sender(&mut self, port: &str, pkt: &[u8], from: SocketAddr) {
        self.stats.ignored_other_sender.fetch_add(1, Relaxed);
        self.describe(&format!("{port} port: sender is not the phone"), pkt, from);
    }

    fn ignored_bad(&mut self, why: &str, pkt: &[u8], from: SocketAddr) {
        self.stats.ignored_bad.fetch_add(1, Relaxed);
        self.describe(why, pkt, from);
    }

    fn describe(&mut self, why: &str, pkt: &[u8], from: SocketAddr) {
        if self.described < DESCRIBE_IGNORED {
            self.described += 1;
            log!("[{}] rtp: ignored a packet from {from}: {why}; {} bytes, header {:02x?}", self.label, pkt.len(), &pkt[..pkt.len().min(12)]);
        }
    }

    fn on_control(&mut self, pkt: &[u8], from: SocketAddr) {
        if pkt.len() < 4 {
            return;
        }
        match pkt[1] & 0x7f {
            0x54 => {
                // Sync: rtp time now - latency, NTP time, rtp time now.
                let n = self.stats.sync_packets.fetch_add(1, Relaxed);
                if n == 0 && pkt.len() >= 20 {
                    let rtp_latency = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
                    let rtp_now = u32::from_be_bytes(pkt[16..20].try_into().unwrap());
                    log!(
                        "[{}] rtp: first sync packet, latency {} frames ({} ms)",
                        self.label,
                        rtp_now.wrapping_sub(rtp_latency),
                        rtp_now.wrapping_sub(rtp_latency) as u64 * 1000 / 44100
                    );
                }
            }
            0x56 => {
                // Resend reply: 4-byte header, then the original RTP packet.
                if pkt.len() > 4 + 12 {
                    self.stats.resent_received.fetch_add(1, Relaxed);
                    self.on_audio(&pkt[4..], true, from);
                }
            }
            // Audio on the control port: asked for with `shared_port`, welcome in any case.
            0x60 => self.on_audio(pkt, false, from),
            other => log!("[{}] rtp: control packet type 0x{other:02x}, {} bytes", self.label, pkt.len()),
        }
    }

    fn on_audio(&mut self, pkt: &[u8], resent: bool, from: SocketAddr) {
        if pkt.len() < 12 || pkt[0] >> 6 != 2 {
            return self.ignored_bad("too short or not RTP version 2", pkt, from);
        }
        let pt = pkt[1] & 0x7f;
        if pt != 0x60 {
            return self.ignored_bad(&format!("unexpected payload type 0x{pt:02x} (resent={resent})"), pkt, from);
        }
        if self.first_audio {
            self.first_audio = false;
            log!("[{}] rtp: first audio packet from {from}, {} bytes, header {:02x?}", self.label, pkt.len(), &pkt[..12]);
        }
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        let ts = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
        let mut payload = pkt[12..].to_vec();
        if let Some(c) = &self.format.cipher {
            let whole = payload.len() / 16 * 16;
            c.decrypt(&mut payload[..whole]);
        }
        self.stats.packets.fetch_add(1, Relaxed);
        if !self.jitter.insert(seq, ts, payload, Instant::now()) {
            self.stats.late_or_dup.fetch_add(1, Relaxed);
        }
    }

    fn drain(&mut self) {
        let mut out: Vec<Out> = Vec::new();
        let runs = self.jitter.drain(Instant::now(), |o| out.push(o));
        for o in out {
            match o {
                Out::Packet(p) => self.decode_and_sink(&p),
                Out::Lost => {
                    self.stats.lost.fetch_add(1, Relaxed);
                    let silence = vec![0i16; self.format.frame_len * self.format.channels];
                    self.sink.pcm(&silence);
                }
            }
        }
        for (first, count) in runs {
            self.resend_seq = self.resend_seq.wrapping_add(1);
            let mut req = [0x80u8, 0xD5, 0, 0, 0, 0, 0, 0];
            req[2..4].copy_from_slice(&self.resend_seq.to_be_bytes());
            req[4..6].copy_from_slice(&first.to_be_bytes());
            req[6..8].copy_from_slice(&count.to_be_bytes());
            let _ = self.control.send_to(&req, self.client_control);
            self.stats.resend_requested.fetch_add(count as u64, Relaxed);
        }
    }

    fn decode_and_sink(&mut self, payload: &[u8]) {
        match &mut self.format.decoder {
            Decoder::Alac(a) => match a.decode(payload) {
                Ok(s) => self.sink.pcm(s),
                Err(e) => {
                    if self.stats.decode_errors.fetch_add(1, Relaxed) < 5 {
                        log!("[{}] {e}", self.label);
                    }
                    let silence = vec![0i16; self.format.frame_len * self.format.channels];
                    self.sink.pcm(&silence);
                }
            },
            Decoder::L16 => {
                let s: Vec<i16> = payload.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]])).collect();
                self.sink.pcm(&s);
            }
        }
    }
}

/// Packet counts in the log: every [`REPORT_EVERY`] for the first minute, then only when something is
/// ignored or lost, or when the audio starts or stops.
struct Report {
    at: Instant,
    ticks: u32,
    had_audio: bool,
    last: [u64; 5],
}

impl Report {
    fn new(now: Instant) -> Self {
        Self { at: now, ticks: 0, had_audio: false, last: [0; 5] }
    }

    fn tick(&mut self, s: &Stats, label: &str, now: Instant) {
        if now.saturating_duration_since(self.at) < REPORT_EVERY {
            return;
        }
        self.at = now;
        self.ticks += 1;
        let total = [
            s.packets.load(Relaxed),
            s.sync_packets.load(Relaxed),
            s.timing_replies.load(Relaxed),
            s.lost.load(Relaxed),
            s.ignored_other_sender.load(Relaxed) + s.ignored_bad.load(Relaxed),
        ];
        let d: [u64; 5] = std::array::from_fn(|i| total[i] - self.last[i]);
        self.last = total;
        let has_audio = d[0] > 0;
        if self.ticks <= 6 || has_audio != self.had_audio || d[3] > 0 || d[4] > 0 {
            log!("[{label}] rtp: last 10 s: audio {} | sync {} | timing {} | lost {} | ignored {}", d[0], d[1], d[2], d[3], d[4]);
        }
        self.had_audio = has_audio;
    }
}

// ---------------------------------------------------------------- timing thread

pub fn ntp_now() -> u64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() + 2_208_988_800;
    let frac = ((d.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

fn timing_loop(sock: UdpSocket, client: SocketAddr, stats: Arc<Stats>, stop: Arc<AtomicBool>, label: String) {
    let mut buf = [0u8; 128];
    let mut last_req = Instant::now() - Duration::from_secs(10);
    let mut seq: u16 = 0;
    let mut logged = false;
    while !stop.load(Relaxed) {
        if last_req.elapsed() > Duration::from_secs(3) {
            seq = seq.wrapping_add(1);
            let mut req = [0u8; 32];
            req[0] = 0x80;
            req[1] = 0xD2;
            req[2..4].copy_from_slice(&seq.to_be_bytes());
            req[24..32].copy_from_slice(&ntp_now().to_be_bytes());
            let _ = sock.send_to(&req, client);
            last_req = Instant::now();
        }
        match sock.recv_from(&mut buf) {
            Ok((n, from)) if n >= 32 && canonical(from.ip()) == canonical(client.ip()) => {
                let recv = ntp_now();
                match buf[1] & 0x7f {
                    0x52 => {
                        // The sender asks us: answer with its send time as reference.
                        let mut resp = [0u8; 32];
                        resp[0] = 0x80;
                        resp[1] = 0xD3;
                        resp[2..4].copy_from_slice(&buf[2..4]);
                        resp[8..16].copy_from_slice(&buf[24..32]);
                        resp[16..24].copy_from_slice(&recv.to_be_bytes());
                        resp[24..32].copy_from_slice(&ntp_now().to_be_bytes());
                        let _ = sock.send_to(&resp, from);
                    }
                    0x53 => {
                        stats.timing_replies.fetch_add(1, Relaxed);
                        if !logged {
                            let t1 = u64::from_be_bytes(buf[8..16].try_into().unwrap());
                            let t2 = u64::from_be_bytes(buf[16..24].try_into().unwrap());
                            let t3 = u64::from_be_bytes(buf[24..32].try_into().unwrap());
                            let ms = |x: u64| (x >> 32) as f64 * 1000.0 + (x & 0xffff_ffff) as f64 * 1000.0 / 4_294_967_296.0;
                            // iOS answers in its own clock domain (not wall-clock NTP), so
                            // only the round trip is meaningful here.
                            let rtt = (ms(recv) - ms(t1)) - (ms(t3) - ms(t2));
                            log!("[{label}] timing: first reply, rtt {rtt:.1} ms");
                            logged = true;
                        }
                    }
                    other => log!("[{label}] timing: packet type 0x{other:02x}"),
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(j: &mut Jitter, now: Instant) -> (Vec<u8>, Vec<(u16, u16)>) {
        let mut got = Vec::new();
        let runs = j.drain(now, |o| match o {
            Out::Packet(p) => got.push(p[0]),
            Out::Lost => got.push(0xFF),
        });
        (got, runs)
    }

    #[test]
    fn reorders_and_requests_gaps() {
        let mut j = Jitter::default();
        let t0 = Instant::now();
        j.insert(65534, 0, vec![1], t0);
        j.insert(1, 0, vec![4], t0);
        let (got, runs) = collect(&mut j, t0);
        assert_eq!(got, vec![1]);
        assert!(runs.is_empty(), "no request inside the reorder grace");
        let (_, runs) = collect(&mut j, t0 + REORDER_GRACE);
        assert_eq!(runs, vec![(65535, 2)]);
        j.insert(0, 0, vec![3], t0);
        j.insert(65535, 0, vec![2], t0);
        let (got, _) = collect(&mut j, t0);
        assert_eq!(got, vec![2, 3, 4]);
    }

    #[test]
    fn gives_up_on_lost_packets() {
        let mut j = Jitter::default();
        let t0 = Instant::now();
        j.insert(10, 0, vec![1], t0);
        j.insert(12, 0, vec![3], t0);
        let (got, _) = collect(&mut j, t0);
        assert_eq!(got, vec![1]);
        let (got, _) = collect(&mut j, t0 + GIVE_UP + Duration::from_millis(1));
        assert_eq!(got, vec![0xFF, 3]);
        assert!(!j.insert(11, 0, vec![2], t0), "late packet must be dropped");
    }

    #[test]
    fn flush_drops_old_timestamps() {
        let mut j = Jitter::default();
        let t0 = Instant::now();
        j.flush(Some(1000));
        assert!(!j.insert(5, 999, vec![1], t0));
        assert!(j.insert(6, 1000, vec![2], t0));
        let (got, _) = collect(&mut j, t0);
        assert_eq!(got, vec![2]);
    }

    // ------------------------------------------------ whole sessions on loopback

    use std::sync::Mutex;

    #[derive(Default)]
    struct Heard {
        samples: Mutex<Vec<i16>>,
        no_audio: Mutex<Vec<bool>>,
    }
    struct TestSink(Arc<Heard>);
    impl PcmSink for TestSink {
        fn pcm(&mut self, s: &[i16]) {
            self.0.samples.lock().unwrap().extend_from_slice(s);
        }
        fn no_audio(&mut self, on: bool) {
            self.0.no_audio.lock().unwrap().push(on);
        }
    }

    fn session(control: &UdpSocket, same: bool, shared: bool) -> (RtpSession, Arc<Heard>) {
        let heard = Arc::new(Heard::default());
        let port = control.local_addr().unwrap().port();
        let format = AudioFormat { decoder: Decoder::L16, frame_len: 2, channels: 1, cipher: None };
        let peer = SocketAddr::new(control.local_addr().unwrap().ip(), 40_000);
        let s = RtpSession::start(peer, port, port, format, Box::new(TestSink(heard.clone())), "t".into(), Arc::new(move |_| same), shared).unwrap();
        (s, heard)
    }

    fn audio(seq: u16, v: i16) -> Vec<u8> {
        let mut p = vec![0x80, 0x60];
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&[0; 8]);
        p.extend_from_slice(&v.to_be_bytes());
        p
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !f() {
            assert!(t0.elapsed() < Duration::from_secs(5), "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ipv6_session_plays() {
        let Ok(phone) = UdpSocket::bind("[::1]:0") else {
            eprintln!("skipped: no IPv6 on this PC");
            return;
        };
        let (s, heard) = session(&phone, false, false);
        for i in 0..4 {
            phone.send_to(&audio(i, i as i16 + 1), ("::1", s.audio_port)).unwrap();
        }
        until("IPv6 audio", || heard.samples.lock().unwrap().len() == 4);
        assert_eq!(*heard.samples.lock().unwrap(), [1, 2, 3, 4]);
        s.stop();
    }

    #[test]
    fn another_address_plays_only_when_it_is_the_same_device() {
        for same in [true, false] {
            let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
            let other = UdpSocket::bind("127.0.0.2:0").unwrap();
            let (s, heard) = session(&phone, same, false);
            let to = ("127.0.0.1", s.audio_port);
            let mut seq = 0;
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(400) {
                other.send_to(&audio(seq, 7), to).unwrap();
                seq += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(s.stats.ignored_other_sender.load(Relaxed) > 0, "ignored until the lookup answered");
            assert_eq!(!heard.samples.lock().unwrap().is_empty(), same, "same device: {same}");
            s.stop();
        }
    }

    #[test]
    fn shared_port_takes_audio_and_sync_on_one_port() {
        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (s, heard) = session(&phone, false, true);
        assert_eq!(s.audio_port, s.control_port);
        phone.send_to(&[0x90, 0xD4, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], ("127.0.0.1", s.control_port)).unwrap();
        phone.send_to(&audio(9, 5), ("127.0.0.1", s.audio_port)).unwrap();
        until("audio on the control port", || *heard.samples.lock().unwrap() == [5]);
        assert_eq!(s.stats.sync_packets.load(Relaxed), 1);
        s.stop();
    }

    #[test]
    fn says_so_when_only_sync_arrives_and_takes_it_back_when_audio_comes() {
        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (s, heard) = session(&phone, false, false);
        for _ in 0..NO_AUDIO_SYNCS {
            phone.send_to(&[0x80, 0xD4, 0, 7], ("127.0.0.1", s.control_port)).unwrap();
        }
        until("the no-audio notice", || *heard.no_audio.lock().unwrap() == [true]);
        phone.send_to(&[1, 2, 3], ("127.0.0.1", s.audio_port)).unwrap(); // garbage is not audio
        until("garbage counted", || s.stats.ignored_bad.load(Relaxed) == 1);
        assert_eq!(*heard.no_audio.lock().unwrap(), [true]);
        phone.send_to(&audio(1, 1), ("127.0.0.1", s.audio_port)).unwrap();
        until("the notice goes away", || *heard.no_audio.lock().unwrap() == [true, false]);
        s.stop();
    }

    #[test]
    fn link_local_addresses_keep_their_interface() {
        let p: SocketAddr = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 5, 0, 15));
        assert_eq!(with_port(p, 9).to_string(), "[fe80::1%15]:9");
        assert_eq!(with_port("[::ffff:10.0.0.2]:5".parse().unwrap(), 9).to_string(), "10.0.0.2:9");
        assert_eq!(with_port("10.0.0.2:5".parse().unwrap(), 9).to_string(), "10.0.0.2:9");
    }
}
