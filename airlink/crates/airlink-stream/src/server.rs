//! Server, clock thread and client handling.

use crate::gain::{GainRamp, db_to_linear};
use crate::http::{self, HttpError, Method};
use crate::local::LocalSource;
use crate::mp3::Mp3Stream;
use crate::pipeline::Pipeline;
use crate::{OUT_RATE, wav};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TICK_MS: u64 = 10;
const TICK_FRAMES: usize = (OUT_RATE as u64 * TICK_MS / 1000) as usize;

/// Server configuration. `Default` gives port 0 (auto), path `/airlink`, 300 ms target.
#[derive(Clone, Debug)]
pub struct StreamConfig {
    /// TCP port on 127.0.0.1; 0 picks a free one (see [`StreamHandle::port`]).
    pub port: u16,
    /// URL path, must start with `/`.
    pub path: String,
    /// Audio buffered before playing starts (and restarts after an underrun / flush).
    pub target_ms: u32,
    /// Buffer limit; the oldest audio is dropped beyond it.
    pub max_buffer_ms: u32,
    /// Maximum simultaneous stream clients (more get HTTP 503).
    pub max_clients: usize,
    /// Per-client queue; a client that falls this far behind is disconnected.
    pub client_queue_ms: u32,
    /// Socket write timeout for clients.
    pub write_timeout: Duration,
    /// Total time allowed to receive a request head.
    pub read_timeout: Duration,
    /// Optional `icy-name` response header.
    pub station_name: Option<String>,
    /// Value for both the RIFF and data size fields of the WAV header.
    pub endless_size: u32,
    /// Bitrate of the MP3 variant served at `<path>.mp3` (for example `/airlink.mp3`);
    /// one of 64, 96, 128, 160, 192, 224, 256, 320. 0 turns the MP3 endpoint off.
    pub mp3_kbps: u16,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            port: 0,
            path: "/airlink".into(),
            target_ms: 300,
            max_buffer_ms: 4000,
            max_clients: 4,
            client_queue_ms: 1000,
            write_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(5),
            station_name: None,
            endless_size: 0xFFFF_FFFF,
            mp3_kbps: 192,
        }
    }
}

/// Snapshot of server counters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamStats {
    /// Currently registered stream clients.
    pub clients: usize,
    /// Audio waiting in the jitter buffer.
    pub buffer_ms: f64,
    /// True while the buffer is being drained (false while (re)buffering).
    pub playing: bool,
    /// Times the buffer ran dry while playing (silence was sent).
    pub underruns: u64,
    /// Times the buffer exceeded its maximum.
    pub overruns: u64,
    /// Total audio dropped by overruns.
    pub dropped_ms: f64,
    /// Clients disconnected for being too slow.
    pub slow_clients_dropped: u64,
    /// Whether the station is active (audio is passed through, not silenced).
    pub active: bool,
    /// Clock-drift compensation currently applied to the resampler, in ppm (positive: the sender
    /// runs fast, so its audio is consumed faster; always within +-500, 0 while rebuffering).
    pub drift_ppm: f64,
}

struct ClientSlot {
    tx: SyncSender<Arc<Vec<u8>>>,
}

pub(crate) struct Shared {
    cfg: StreamConfig,
    port: u16,
    shutdown: AtomicBool,
    audio: Mutex<Pipeline>,
    pub(crate) gain_bits: AtomicU32,
    pub(crate) local: Mutex<Option<Arc<Mutex<Pipeline>>>>,
    clients: Mutex<Vec<ClientSlot>>,
    live_handlers: AtomicUsize,
    slow_dropped: AtomicU64,
}

/// Lock helper: a poisoned mutex only means another thread panicked; our data stays
/// consistent (plain counters/buffers), so keep going instead of panicking too.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Entry point: [`StreamServer::start`].
pub struct StreamServer;

struct Guard(Arc<Shared>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.shutdown.store(true, Ordering::SeqCst);
        // Wake the accept loop.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.0.port)),
            Duration::from_millis(500),
        );
    }
}

/// Cloneable, thread-safe control and audio-input handle. The server stops when the
/// last clone is dropped (or on [`StreamHandle::shutdown`]).
#[derive(Clone)]
pub struct StreamHandle {
    pub(crate) sh: Arc<Shared>,
    _guard: Arc<Guard>,
}

impl StreamServer {
    /// Bind 127.0.0.1 and start the accept and clock threads.
    pub fn start(cfg: StreamConfig) -> Result<StreamHandle, String> {
        let mut cfg = cfg;
        if !cfg.path.starts_with('/') || cfg.path.bytes().any(|b| b < 0x21 || b == 0x7f || b == b'?' || b == b'#') {
            return Err(format!("invalid path {:?}", cfg.path));
        }
        cfg.max_clients = cfg.max_clients.clamp(1, 64);
        cfg.max_buffer_ms = cfg.max_buffer_ms.clamp(100, 60_000);
        cfg.target_ms = cfg.target_ms.min(cfg.max_buffer_ms / 2);
        cfg.client_queue_ms = cfg.client_queue_ms.clamp(100, 30_000);
        if cfg.mp3_kbps != 0 && !crate::mp3::BITRATES.contains(&cfg.mp3_kbps) {
            return Err(format!("unsupported mp3_kbps {} (use 0 or one of {:?})", cfg.mp3_kbps, crate::mp3::BITRATES));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, cfg.port)).map_err(|e| format!("bind 127.0.0.1:{}: {e}", cfg.port))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let ms = |m: u32| (OUT_RATE as usize * m as usize) / 1000;
        let sh = Arc::new(Shared {
            audio: Mutex::new(Pipeline::new(ms(cfg.target_ms), ms(cfg.max_buffer_ms))),
            cfg,
            port,
            shutdown: AtomicBool::new(false),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            local: Mutex::new(None),
            clients: Mutex::new(Vec::new()),
            live_handlers: AtomicUsize::new(0),
            slow_dropped: AtomicU64::new(0),
        });
        let s = sh.clone();
        std::thread::Builder::new().name("airlink-clock".into()).spawn(move || clock_loop(&s)).map_err(|e| e.to_string())?;
        let s = sh.clone();
        std::thread::Builder::new().name("airlink-accept".into()).spawn(move || accept_loop(&s, listener)).map_err(|e| e.to_string())?;
        Ok(StreamHandle { _guard: Arc::new(Guard(sh.clone())), sh })
    }
}

impl StreamHandle {
    /// Feed interleaved s16 PCM. `rate` is typically 44100 (or 48000), `channels` 1 or 2.
    /// Unsupported rates/channel counts are ignored. Ignored while inactive.
    pub fn push(&self, samples: &[i16], rate: u32, channels: u16) {
        lock(&self.sh.audio).push(samples, rate, channels);
        if let Some(l) = lock(&self.sh.local).clone() {
            lock(&l).push(samples, rate, channels);
        }
    }

    /// Attach the local output (sound card): a second pipeline that gets the same pushes, flushes and
    /// active flag, with its own jitter buffer of `target_ms` (max four times that, at least 400 ms) and
    /// drift controller, pulled with [`LocalSource::pull`]. Replaces an earlier local output.
    pub fn open_local(&self, target_ms: u32) -> LocalSource {
        let ms = |m: u32| (OUT_RATE as usize * m as usize) / 1000;
        let target = target_ms.clamp(10, 2000);
        let mut p = Pipeline::new(ms(target), ms((target * 4).max(400)));
        p.active = lock(&self.sh.audio).active;
        let pipe = Arc::new(Mutex::new(p));
        *lock(&self.sh.local) = Some(pipe.clone());
        LocalSource::new(pipe, self.sh.clone(), target)
    }

    /// Set the volume in dB (AirPlay: -30..0, -144 = mute). Applied with a 20 ms ramp.
    /// Takes effect on audio as it leaves the buffer, not when it was pushed.
    pub fn set_gain_db(&self, db: f32) {
        self.sh.gain_bits.store(db_to_linear(db).to_bits(), Ordering::Relaxed);
    }

    /// When inactive, silence is sent and pushed audio is discarded.
    pub fn set_active(&self, active: bool) {
        lock(&self.sh.audio).set_active(active);
        if let Some(l) = lock(&self.sh.local).clone() {
            lock(&l).set_active(active);
        }
    }

    /// Drop all buffered audio and wait for `target_ms` again (AirPlay FLUSH / seek).
    /// Also resets the clock-drift controller.
    pub fn flush(&self) {
        lock(&self.sh.audio).flush();
        if let Some(l) = lock(&self.sh.local).clone() {
            lock(&l).flush();
        }
    }

    /// Counters snapshot.
    pub fn stats(&self) -> StreamStats {
        let clients = lock(&self.sh.clients).len();
        let a = lock(&self.sh.audio);
        let f = |frames: u64| frames as f64 * 1000.0 / OUT_RATE as f64;
        StreamStats {
            clients,
            buffer_ms: f(a.jitter.frames() as u64),
            playing: a.jitter.playing(),
            underruns: a.jitter.underruns,
            overruns: a.jitter.overruns,
            dropped_ms: f(a.jitter.dropped_frames),
            slow_clients_dropped: self.sh.slow_dropped.load(Ordering::Relaxed),
            active: a.active,
            drift_ppm: a.drift.ppm(),
        }
    }

    /// `http://127.0.0.1:<port><path>` (the endless WAV)
    pub fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.sh.port, self.sh.cfg.path)
    }

    /// `http://127.0.0.1:<port><path>.mp3`, or `None` when MP3 is turned off.
    pub fn mp3_url(&self) -> Option<String> {
        (self.sh.cfg.mp3_kbps != 0).then(|| format!("http://127.0.0.1:{}{}.mp3", self.sh.port, self.sh.cfg.path))
    }

    /// Actual TCP port.
    pub fn port(&self) -> u16 {
        self.sh.port
    }

    /// Stop the server threads (also happens when the last handle is dropped).
    pub fn shutdown(&self) {
        self._guard.0.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.sh.port)), Duration::from_millis(500));
    }
}

fn clock_loop(sh: &Shared) {
    let tick = Duration::from_millis(TICK_MS);
    let mut next = Instant::now() + tick;
    let mut ramp = GainRamp::new(f32::from_bits(sh.gain_bits.load(Ordering::Relaxed)));
    let mut pcm: Vec<i16> = Vec::with_capacity(TICK_FRAMES * 2);
    while !sh.shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > Duration::from_millis(200) {
            next = now; // we were stalled: do not burst to catch up
        }
        next += tick;
        pcm.clear();
        {
            let mut a = lock(&sh.audio);
            a.pull(TICK_FRAMES, &mut pcm);
        }
        ramp.set_target(f32::from_bits(sh.gain_bits.load(Ordering::Relaxed)));
        ramp.process(&mut pcm);
        let mut clients = lock(&sh.clients);
        if clients.is_empty() {
            continue;
        }
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for s in &pcm {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let chunk = Arc::new(bytes);
        clients.retain(|c| match c.tx.try_send(chunk.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                sh.slow_dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        });
    }
    lock(&sh.clients).clear();
}

struct HandlerGuard<'a>(&'a AtomicUsize);
impl Drop for HandlerGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(sh: &Arc<Shared>, listener: TcpListener) {
    for conn in listener.incoming() {
        if sh.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = conn else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        // Bound the number of live threads: streaming clients + a few request readers.
        if sh.live_handlers.fetch_add(1, Ordering::SeqCst) >= sh.cfg.max_clients + 8 {
            sh.live_handlers.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let s = sh.clone();
        let spawned = std::thread::Builder::new().name("airlink-conn".into()).spawn(move || {
            let _g = HandlerGuard(&s.live_handlers);
            handle_conn(&s, stream);
        });
        if spawned.is_err() {
            sh.live_handlers.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Reader enforcing one overall deadline across many reads (slowloris protection).
struct DeadlineReader {
    s: TcpStream,
    deadline: Instant,
}
impl Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.s.set_read_timeout(Some(left))?;
        self.s.read(buf)
    }
}

fn handle_conn(sh: &Shared, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(sh.cfg.write_timeout));
    let Ok(clone) = stream.try_clone() else { return };
    let mut reader = DeadlineReader { s: clone, deadline: Instant::now() + sh.cfg.read_timeout };
    let mut stream = stream;
    let head = match http::read_head(&mut reader, http::MAX_HEAD) {
        Ok(h) => h,
        Err(HttpError::Io) => return,
        Err(e) => return reply_error(&mut stream, &e),
    };
    let mp3_path = format!("{}.mp3", sh.cfg.path);
    let (method, mp3) = match http::parse_request(&head, &sh.cfg.path, sh.port) {
        Ok(m) => (m, false),
        Err(HttpError::NotFound) if sh.cfg.mp3_kbps != 0 => match http::parse_request(&head, &mp3_path, sh.port) {
            Ok(m) => (m, true),
            Err(e) => return reply_error(&mut stream, &e),
        },
        Err(e) => return reply_error(&mut stream, &e),
    };
    let content_type = if mp3 { "audio/mpeg" } else { "audio/wav" };
    let ok = http::ok_head(sh.cfg.station_name.as_deref(), content_type);
    if method == Method::Head {
        let _ = stream.write_all(&ok);
        return;
    }
    let cap = (sh.cfg.client_queue_ms as u64 / TICK_MS).max(2) as usize;
    let (tx, rx) = sync_channel::<Arc<Vec<u8>>>(cap);
    {
        let mut clients = lock(&sh.clients);
        if clients.len() >= sh.cfg.max_clients {
            drop(clients);
            let _ = stream.write_all(&http::error_response(503, "Service Unavailable"));
            return;
        }
        clients.push(ClientSlot { tx });
    }
    let mut first = ok;
    let mut encoder = if mp3 {
        match Mp3Stream::new(OUT_RATE, sh.cfg.mp3_kbps) {
            Ok(e) => Some(e),
            Err(_) => return, // cannot happen: config validated at start
        }
    } else {
        first.extend_from_slice(&wav::endless_header(sh.cfg.endless_size, OUT_RATE, 2));
        None
    };
    if stream.write_all(&first).is_err() {
        return;
    }
    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(chunk) => {
                let res = match encoder.as_mut() {
                    None => stream.write_all(&chunk),
                    Some(enc) => match enc.encode(&chunk) {
                        Ok(out) if out.is_empty() => Ok(()),
                        Ok(out) => stream.write_all(out),
                        Err(_) => return,
                    },
                };
                if res.is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if sh.shutdown.load(Ordering::Relaxed) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn reply_error(stream: &mut TcpStream, e: &HttpError) {
    let (code, reason) = e.status();
    let _ = stream.write_all(&http::error_response(code, reason));
}
