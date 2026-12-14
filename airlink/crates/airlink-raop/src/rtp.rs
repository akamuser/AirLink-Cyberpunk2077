//! RTP side of a RAOP session: audio, control (sync + resend) and timing ports.
//!
//! The audio thread decrypts each packet, puts it in a small jitter buffer keyed
//! by sequence number, asks the sender to resend gaps on the control port, and
//! hands decoded PCM to a [`PcmSink`] in order. Missing packets become silence
//! after [`GIVE_UP`].

use crate::alac::Alac;
use crate::crypto::PacketCipher;
use crate::log;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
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

pub trait PcmSink: Send {
    /// Interleaved s16 samples at the session's rate and channel count.
    fn pcm(&mut self, samples: &[i16]);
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
}

impl Stats {
    pub fn summary(&self) -> String {
        format!(
            "packets {} | resend asked {} got {} | lost {} | late/dup {} | decode errors {} | sync {} | timing {}",
            self.packets.load(Relaxed),
            self.resend_requested.load(Relaxed),
            self.resent_received.load(Relaxed),
            self.lost.load(Relaxed),
            self.late_or_dup.load(Relaxed),
            self.decode_errors.load(Relaxed),
            self.sync_packets.load(Relaxed),
            self.timing_replies.load(Relaxed),
        )
    }
}

enum Cmd {
    Flush { rtptime: Option<u32> },
    Stop,
}

pub struct RtpSession {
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

impl RtpSession {
    pub fn start(
        client_ip: IpAddr,
        client_control_port: u16,
        client_timing_port: u16,
        format: AudioFormat,
        sink: Box<dyn PcmSink>,
        label: String,
    ) -> io::Result<Self> {
        let client_ip = canonical(client_ip);
        let audio = bind_any(client_ip)?;
        let control = bind_any(client_ip)?;
        let timing = bind_any(client_ip)?;
        let audio_port = audio.local_addr()?.port();
        let control_port = control.local_addr()?.port();
        let timing_port = timing.local_addr()?.port();
        audio.set_read_timeout(Some(Duration::from_millis(5)))?;
        control.set_nonblocking(true)?;
        timing.set_read_timeout(Some(Duration::from_millis(250)))?;

        let stats = Arc::new(Stats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();

        let client_control = SocketAddr::new(client_ip, client_control_port);
        let client_timing = SocketAddr::new(client_ip, client_timing_port);

        let mut threads = Vec::new();
        {
            let stats = stats.clone();
            let label = label.clone();
            threads.push(std::thread::Builder::new().name(format!("rtp-audio {label}")).spawn(move || {
                AudioLoop {
                    audio,
                    control,
                    client_control,
                    client_ip,
                    format,
                    sink,
                    stats,
                    jitter: Jitter::default(),
                    resend_seq: 0,
                    label,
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
    client_ip: IpAddr,
    format: AudioFormat,
    sink: Box<dyn PcmSink>,
    stats: Arc<Stats>,
    jitter: Jitter,
    resend_seq: u16,
    label: String,
}

impl AudioLoop {
    fn run(mut self, rx: Receiver<Cmd>) {
        let mut buf = vec![0u8; 4096];
        let mut first_packet = true;
        loop {
            match rx.try_recv() {
                Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => break,
                Ok(Cmd::Flush { rtptime }) => {
                    log!("[{}] rtp: flush (rtptime {:?})", self.label, rtptime);
                    self.jitter.flush(rtptime);
                }
                Err(TryRecvError::Empty) => {}
            }

            match self.audio.recv_from(&mut buf) {
                Ok((n, from)) => {
                    if canonical(from.ip()) != self.client_ip {
                        // Only the announcing sender may feed this session.
                    } else {
                        if first_packet {
                            log!("[{}] rtp: first audio packet from {from}, {n} bytes, header {:02x?}", self.label, &buf[..n.min(12)]);
                            first_packet = false;
                        }
                        self.on_audio(&buf[..n], false);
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
                    Ok((n, from)) if canonical(from.ip()) == self.client_ip => {
                        let pkt = buf[..n].to_vec();
                        self.on_control(&pkt);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }

            self.drain();
        }
        self.sink.finish();
        log!("[{}] rtp: stopped. {}", self.label, self.stats.summary());
    }

    fn on_control(&mut self, pkt: &[u8]) {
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
                    self.on_audio(&pkt[4..], true);
                }
            }
            other => log!("[{}] rtp: control packet type 0x{other:02x}, {} bytes", self.label, pkt.len()),
        }
    }

    fn on_audio(&mut self, pkt: &[u8], resent: bool) {
        if pkt.len() < 12 || pkt[0] >> 6 != 2 {
            return;
        }
        let pt = pkt[1] & 0x7f;
        if pt != 0x60 {
            log!("[{}] rtp: unexpected payload type 0x{pt:02x} on audio (resent={resent})", self.label);
            return;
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
}
