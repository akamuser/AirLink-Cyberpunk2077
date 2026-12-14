//! Standalone AirPlay 1 receiver (HANDOFF step 1): advertises over mDNS,
//! accepts senders, writes each session to a WAV file and dumps all RTSP
//! headers for the sender-identity question.
//!
//! airlink-rx [--name "Night City Radio"] [--port 5000] [--out airlink-out]
//!            [--mdns auto|windows|mdns-sd|off] [--mac AA:BB:CC:DD:EE:FF]
//!            [--model AirLink1,1] [--loopback]
//!            [--config PATH] [--mode ask|allowlist|open] [--password PW]
//!            [--strategy hold|retry] [--hold-secs N]
//!
//! --ip advertises only that IPv4 address (use it when the PC has VPN adapters).
//! --loopback listens on 127.0.0.1 only (for raop-testsend; no firewall prompt).
//!
//! Access control (HANDOFF 3.3). Settings live in a JSON file (--config,
//! default `airlink-config.json` next to the output dir); the flags below
//! override it and are saved back. `--password ""` removes the password.
//! In Ask mode the prompt appears on the console: answer Y (once), A (always),
//! N (deny) or B (block), optionally followed by the request number.
//! --auto-answer once|always|deny|block [--auto-delay-ms N] is TEST ONLY.

use airlink_raop::access::{Access, AccessConfig, ApprovalAnswer, Approver, FixedApprover, SystemLookup};
use airlink_raop::console::ConsoleApprover;
use airlink_raop::dmap::TrackMeta;
use airlink_raop::dump::Dump;
use airlink_raop::mdns::{self, Backend, ServiceSpec};
use airlink_raop::rtp::PcmSink;
use airlink_raop::server::{self, Config, Events, Server, SessionInfo};
use airlink_raop::wav::WavWriter;
use airlink_raop::{log, logx};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Args {
    name: String,
    port: u16,
    out: PathBuf,
    mdns: Backend,
    mac: [u8; 6],
    model: String,
    loopback: bool,
    /// Local HTTP stream port (127.0.0.1 only); None = off.
    stream_port: Option<u16>,
    /// Stream buffer before playout. Measured 2026-12-13: iPhone audio arrives
    /// in real time with ~0 lead, so this is the receiver's whole added delay.
    stream_ms: u32,
    ip: Option<std::net::Ipv4Addr>,
    config: Option<PathBuf>,
    mode: Option<airlink_raop::access::Mode>,
    password: Option<String>,
    strategy: Option<airlink_raop::access::Strategy>,
    hold_secs: Option<u64>,
    /// TEST ONLY.
    auto_answer: Option<ApprovalAnswer>,
    auto_delay: Duration,
}

fn usage() -> ! {
    eprintln!(
        "usage: airlink-rx [--name NAME] [--port 5000] [--out DIR] [--mdns auto|windows|mdns-sd|off] [--mac AABBCCDDEEFF] [--model AirLink1,1] [--loopback] [--ip 192.168.1.10] [--config PATH] [--mode ask|allowlist|open] [--password PW] [--strategy hold|retry] [--hold-secs N] [--stream-port 7000 | --no-stream] [--stream-ms 150]"
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut a = Args {
        name: "Night City Radio".into(),
        port: 5000,
        out: PathBuf::from("airlink-out"),
        mdns: Backend::Auto,
        mac: server::default_mac(),
        model: "AirLink1,1".into(),
        loopback: false,
        stream_port: Some(7000),
        stream_ms: 150,
        ip: None,
        config: None,
        mode: None,
        password: None,
        strategy: None,
        hold_secs: None,
        auto_answer: None,
        auto_delay: Duration::ZERO,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| usage());
        match k.as_str() {
            "--name" => a.name = val(),
            "--port" => a.port = val().parse().unwrap_or_else(|_| usage()),
            "--out" => a.out = PathBuf::from(val()),
            "--mdns" => a.mdns = val().parse().unwrap_or_else(|e: String| {
                eprintln!("{e}");
                usage()
            }),
            "--mac" => a.mac = server::parse_mac(&val()).unwrap_or_else(|e| {
                eprintln!("{e}");
                usage()
            }),
            "--model" => a.model = val(),
            "--loopback" => a.loopback = true,
            "--stream-port" => a.stream_port = Some(val().parse().unwrap_or_else(|_| usage())),
            "--no-stream" => a.stream_port = None,
            "--stream-ms" => a.stream_ms = val().parse().unwrap_or_else(|_| usage()),
            "--ip" => a.ip = Some(val().parse().unwrap_or_else(|_| usage())),
            "--config" => a.config = Some(PathBuf::from(val())),
            "--mode" => a.mode = Some(val().parse().unwrap_or_else(|e: String| {
                eprintln!("{e}");
                usage()
            })),
            "--password" => a.password = Some(val()),
            "--strategy" => a.strategy = Some(val().parse().unwrap_or_else(|e: String| {
                eprintln!("{e}");
                usage()
            })),
            "--hold-secs" => a.hold_secs = Some(val().parse().unwrap_or_else(|_| usage())),
            "--auto-answer" => {
                a.auto_answer = Some(match val().as_str() {
                    "once" => ApprovalAnswer::Once,
                    "always" => ApprovalAnswer::Always,
                    "deny" => ApprovalAnswer::Deny,
                    "block" => ApprovalAnswer::Block,
                    _ => usage(),
                })
            }
            "--auto-delay-ms" => a.auto_delay = Duration::from_millis(val().parse().unwrap_or_else(|_| usage())),
            "-h" | "--help" => usage(),
            _ => usage(),
        }
    }
    a
}

fn safe_name(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(40)
        .collect();
    s.trim_matches('_').to_string()
}

// ----------------------------------------------------------------- WAV sink

struct WavSink {
    stream: Option<airlink_stream::StreamHandle>,
    wav: Option<WavWriter>,
    path: PathBuf,
    rate: u32,
    channels: u16,
    peak: i16,
    last_report: Instant,
    tag: String,
}

impl PcmSink for WavSink {
    fn pcm(&mut self, samples: &[i16]) {
        if let Some(st) = &self.stream {
            st.push(samples, self.rate, self.channels);
        }
        if let Some(w) = &mut self.wav {
            if let Err(e) = w.write(samples) {
                log!("[{}] WAV write failed: {e}", self.tag);
                self.wav = None;
                return;
            }
            self.peak = samples.iter().fold(self.peak, |p, &s| p.max(s.saturating_abs()));
            if self.last_report.elapsed().as_secs() >= 5 {
                let dbfs = if self.peak == 0 { f64::NEG_INFINITY } else { 20.0 * (self.peak as f64 / 32768.0).log10() };
                let st = self.stream.as_ref().map(|s| {
                    let x = s.stats();
                    format!(" | stream: {} client(s), buffer {:.0} ms, underruns {}, drift {:+.0} ppm", x.clients, x.buffer_ms, x.underruns, x.drift_ppm)
                });
                log!(
                    "[{}] audio: {:.1} s written, peak {:.1} dBFS (last 5 s){}",
                    self.tag,
                    w.seconds(self.rate, self.channels),
                    dbfs,
                    st.unwrap_or_default()
                );
                self.peak = 0;
                self.last_report = Instant::now();
            }
        }
    }

    fn finish(&mut self) {
        if let Some(w) = self.wav.take() {
            match w.finish() {
                Ok(bytes) => {
                    let secs = bytes as f64 / (self.rate as f64 * self.channels as f64 * 2.0);
                    log!("[{}] WAV done: {} ({secs:.1} s)", self.tag, self.path.display());
                }
                Err(e) => log!("[{}] WAV finish failed: {e}", self.tag),
            }
        }
    }
}

// ----------------------------------------------------------------- events

struct App {
    out: PathBuf,
    /// Local HTTP stream (step 3); every session's audio is also pushed here.
    stream: Option<airlink_stream::StreamHandle>,
    /// conn id -> file stem, for metadata and artwork next to the WAV.
    stems: Mutex<std::collections::HashMap<u64, String>>,
    art_count: Mutex<u32>,
}

impl App {
    fn stem(&self, s: &SessionInfo) -> String {
        self.stems
            .lock()
            .unwrap()
            .entry(s.conn_id)
            .or_insert_with(|| format!("{}_c{}_{}", logx::compact_ts(), s.conn_id, safe_name(&s.label)))
            .clone()
    }

    fn append_info(&self, s: &SessionInfo, line: &str) {
        use std::io::Write;
        let p = self.out.join(format!("{}.txt", self.stem(s)));
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{} {line}", logx::timestamp());
        }
    }
}

impl Events for App {
    fn open_sink(&self, s: &SessionInfo) -> Box<dyn PcmSink> {
        let stem = self.stem(s);
        let path = self.out.join(format!("{stem}.wav"));
        let wav = match WavWriter::create(&path, s.rate, s.channels) {
            Ok(w) => Some(w),
            Err(e) => {
                log!("cannot create {}: {e}", path.display());
                None
            }
        };
        log!("session #{}: {} from {} ({} {} Hz) -> {}", s.conn_id, s.label, s.peer, s.codec, s.rate, path.display());
        self.append_info(s, &format!("session start: {} from {} dacp {:?} codec {}", s.label, s.peer, s.dacp_id, s.codec));
        if let Some(st) = &self.stream {
            st.flush(); // a new session starts clean
        }
        Box::new(WavSink {
            stream: self.stream.clone(),
            wav,
            path,
            rate: s.rate,
            channels: s.channels,
            peak: 0,
            last_report: Instant::now(),
            tag: format!("#{}", s.conn_id),
        })
    }

    fn metadata(&self, s: &SessionInfo, m: &TrackMeta) {
        log!(
            "{}: {} - {} [{}] {}",
            if m.is_paused() { "paused" } else { "now playing" },
            m.artist.as_deref().unwrap_or("?"),
            m.title.as_deref().unwrap_or("?"),
            m.album.as_deref().unwrap_or("?"),
            m.duration_ms.map(|d| format!("({}:{:02})", d / 60000, d / 1000 % 60)).unwrap_or_default()
        );
        self.append_info(s, &format!("metadata: {m:?}"));
    }

    fn artwork(&self, s: &SessionInfo, mime: &str, data: &[u8]) {
        if data.is_empty() || mime.contains("none") {
            return;
        }
        let ext = if mime.contains("png") { "png" } else { "jpg" };
        let n = {
            let mut c = self.art_count.lock().unwrap();
            *c += 1;
            *c
        };
        let p = self.out.join(format!("{}_cover{n}.{ext}", self.stem(s)));
        match fs::write(&p, data) {
            Ok(()) => log!("artwork saved: {}", p.display()),
            Err(e) => log!("artwork save failed: {e}"),
        }
    }

    fn progress(&self, s: &SessionInfo, start: u32, cur: u32, end: u32) {
        self.append_info(s, &format!("progress: {start}/{cur}/{end}"));
    }

    fn volume(&self, s: &SessionInfo, db: f32) {
        self.append_info(s, &format!("volume: {db} dB"));
        if let Some(st) = &self.stream {
            st.set_gain_db(db);
        }
    }

    fn session_end(&self, s: &SessionInfo) {
        self.append_info(s, "session end");
        if let Some(st) = &self.stream {
            st.flush();
        }
        log!("session #{} ended", s.conn_id);
    }
}

static ADVERT: Mutex<Option<mdns::Advert>> = Mutex::new(None);

fn main() {
    let args = parse_args();
    if let Err(e) = fs::create_dir_all(&args.out) {
        eprintln!("cannot create {}: {e}", args.out.display());
        std::process::exit(1);
    }
    let out = std::path::absolute(&args.out).unwrap_or(args.out.clone());
    if let Ok(f) = fs::OpenOptions::new().create(true).append(true).open(out.join("airlink-rx.log")) {
        logx::set_log_file(f);
    }
    let mac_hex: String = args.mac.iter().map(|b| format!("{b:02X}")).collect();
    log!("airlink-rx {} starting: name {:?}, mac {mac_hex}, output {}", env!("CARGO_PKG_VERSION"), args.name, out.display());

    let dump = match Dump::open(&out) {
        Ok(d) => d,
        Err(e) => {
            log!("cannot open dump files: {e}");
            std::process::exit(1);
        }
    };
    let cfg_path = args.config.clone().unwrap_or_else(|| out.with_file_name("airlink-config.json"));
    let (mut cfg, warn) = AccessConfig::load(&cfg_path);
    if let Some(w) = warn {
        log!("access: WARNING {w}");
    }
    let mut changed = false;
    if let Some(m) = args.mode {
        changed |= cfg.mode != m;
        cfg.mode = m;
    }
    if let Some(st) = args.strategy {
        changed |= cfg.approval_strategy != st;
        cfg.approval_strategy = st;
    }
    if let Some(h) = args.hold_secs {
        cfg.hold_timeout = Duration::from_secs(h.clamp(1, 120));
        changed = true;
    }
    if let Some(p) = &args.password {
        cfg.password = Some(p.clone()).filter(|p| !p.is_empty());
        changed = true;
    }
    if changed {
        if let Err(e) = cfg.save(&cfg_path) {
            log!("access: cannot save {}: {e}", cfg_path.display());
        }
    }
    log!(
        "access: mode {:?}, strategy {:?}, hold {} s, speaker password {}, {} allowed, {} blocked, config {}",
        cfg.mode,
        cfg.approval_strategy,
        cfg.hold_timeout.as_secs(),
        if cfg.password.is_some() { "SET" } else { "none" },
        cfg.allow.len(),
        cfg.block.len(),
        cfg_path.display()
    );
    let has_password = cfg.password.is_some();
    let approver: Arc<dyn Approver> = match args.auto_answer {
        Some(answer) => {
            log!("access: TEST ONLY auto-answer {answer:?} after {} ms", args.auto_delay.as_millis());
            Arc::new(FixedApprover { answer, delay: args.auto_delay })
        }
        None => Arc::new(ConsoleApprover::start()),
    };
    let access = Arc::new(Access::new(cfg, Some(cfg_path), approver, Arc::new(SystemLookup)));
    let stream = args.stream_port.and_then(|port| {
        let cfg = airlink_stream::StreamConfig {
            port,
            target_ms: args.stream_ms.clamp(40, 2000),
            station_name: Some(args.name.clone()),
            ..Default::default()
        };
        match airlink_stream::StreamServer::start(cfg) {
            Ok(h) => {
                log!("stream: {} (48 kHz WAV, localhost only, buffer {} ms)", h.local_url(), args.stream_ms.clamp(40, 2000));
                Some(h)
            }
            Err(e) => {
                log!("stream: could not start ({e}); continuing without it");
                None
            }
        }
    });
    let app = Arc::new(App { out: out.clone(), stream, stems: Default::default(), art_count: Mutex::new(0) });
    let srv = match Server::bind(args.port, args.loopback, Config { name: args.name.clone(), mac: args.mac }, dump, app, access) {
        Ok(s) => s,
        Err(e) => {
            log!("startup failed: {e}");
            std::process::exit(1);
        }
    };

    let mut spec = ServiceSpec::raop(&args.name, args.mac, srv.port, &args.model, has_password);
    spec.ip = args.ip;
    match mdns::advertise(&spec, args.mdns) {
        Ok(a) => {
            log!("mdns backend: {}", a.backend_name());
            *ADVERT.lock().unwrap() = Some(a);
        }
        Err(e) => log!("mdns: advertising failed: {e}. Phones will not see the receiver."),
    }

    let _ = ctrlc::set_handler(|| {
        log!("Ctrl+C: withdrawing mDNS and exiting");
        if let Some(mut a) = ADVERT.lock().unwrap().take() {
            a.withdraw();
        }
        std::process::exit(0);
    });

    log!("ready: pick {:?} as the AirPlay speaker on the phone. Ctrl+C to quit.", args.name);
    srv.serve();
}
