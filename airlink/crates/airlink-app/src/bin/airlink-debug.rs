//! AirLink debug app (HANDOFF step 4): AirPlay receiver + PC media watcher +
//! lyrics + aligner, shown in a window (feature `gui`) or printed to the
//! console (`--headless`).
//!
//! airlink-debug [--headless] [--follow auto|airplay|pc] [--no-pc] [--no-airplay]
//!               [--lyrics-dir DIR] [--playout-ms N (default: settings.json, see airlink-latency)]
//!               [--name NAME] [--port 5000] [--mdns auto|windows|mdns-sd|off]
//!               [--mac AABBCCDDEEFF] [--model AirLink1,1] [--ip 192.168.1.10]
//!               [--loopback] [--config PATH] [--mode ask|allowlist|open]
//!               [--password PW] [--strategy hold|retry] [--hold-secs N]
//!               [--stream-port 7000 | --no-stream] [--stream-ms 150]
//!               [--run-secs N]
//!
//! Headless approvals: type Y, A, N or B (optionally followed by the request
//! number) and press Enter. In the window the prompt is shown there.
//! --run-secs N quits by itself after N seconds (smoke tests).

use airlink_app::airplay::{BridgeApprover, EngineEvents};
use airlink_app::engine::{self, EngineHandle, EngineOptions};
use airlink_app::gate::fmt_offset;
use airlink_app::state::{Cmd, Follow, Snapshot};
use airlink_raop::access::{Access, AccessConfig, Approver, SystemLookup};
use airlink_raop::console::ConsoleApprover;
use airlink_raop::log;
use airlink_app::control::{AdvertParams, Controller};
use airlink_raop::mdns::Backend;
use airlink_raop::server::{self, Config, Server};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

struct Args {
    headless: bool,
    follow: Follow,
    pc: bool,
    airplay: bool,
    lyrics_dir: Option<PathBuf>,
    playout_ms: i32,
    /// True when --playout-ms was given (then settings.json is not consulted).
    playout_set: bool,
    name: String,
    /// True when --name was given (then settings.json's receiver name is not used).
    name_set: bool,
    port: u16,
    mdns: Backend,
    mac: [u8; 6],
    model: String,
    ip: Option<std::net::Ipv4Addr>,
    loopback: bool,
    config: Option<PathBuf>,
    mode: Option<airlink_raop::access::Mode>,
    password: Option<String>,
    strategy: Option<airlink_raop::access::Strategy>,
    hold_secs: Option<u64>,
    stream_port: Option<u16>,
    stream_ms: u32,
    run_secs: Option<u64>,
}

fn usage() -> ! {
    eprintln!(
        "usage: airlink-debug [--headless] [--follow auto|airplay|pc] [--no-pc] [--no-airplay] [--lyrics-dir DIR] [--playout-ms N]\n\
         \x20      [--name NAME] [--port 5000] [--mdns auto|windows|mdns-sd|off] [--mac AABBCCDDEEFF] [--model AirLink1,1] [--ip 192.168.1.10] [--loopback]\n\
         \x20      [--config PATH] [--mode ask|allowlist|open] [--password PW] [--strategy hold|retry] [--hold-secs N]\n\
         \x20      [--stream-port 7000 | --no-stream] [--stream-ms 150] [--run-secs N]"
    );
    std::process::exit(2)
}

fn bad(e: String) -> ! {
    eprintln!("{e}");
    usage()
}

fn parse_args(argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        headless: false,
        follow: Follow::Auto,
        pc: true,
        airplay: true,
        lyrics_dir: None,
        playout_ms: 0,
        playout_set: false,
        name: "Night City Radio".into(),
        name_set: false,
        port: 5000,
        mdns: Backend::Auto,
        mac: server::default_mac(),
        model: "AirLink1,1".into(),
        ip: None,
        loopback: false,
        config: None,
        mode: None,
        password: None,
        strategy: None,
        hold_secs: None,
        stream_port: Some(7000),
        stream_ms: 150,
        run_secs: None,
    };
    let mut it = argv;
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{k} needs a value"));
        let num = |s: String, what: &str| s.parse::<i64>().map_err(|_| format!("{what}: not a number: {s:?}"));
        match k.as_str() {
            "--headless" => a.headless = true,
            "--follow" => a.follow = val()?.parse()?,
            "--no-pc" => a.pc = false,
            "--no-airplay" => a.airplay = false,
            "--lyrics-dir" => a.lyrics_dir = Some(PathBuf::from(val()?)),
            "--playout-ms" => {
                a.playout_ms = num(val()?, &k)?.clamp(0, 10_000) as i32;
                a.playout_set = true;
            }
            "--name" => {
                a.name = val()?;
                a.name_set = true;
            }
            "--port" => a.port = num(val()?, &k)?.clamp(1, 65535) as u16,
            "--mdns" => a.mdns = val()?.parse()?,
            "--mac" => a.mac = server::parse_mac(&val()?)?,
            "--model" => a.model = val()?,
            "--ip" => a.ip = Some(val()?.parse().map_err(|_| "--ip: not an IPv4 address".to_string())?),
            "--loopback" => a.loopback = true,
            "--config" => a.config = Some(PathBuf::from(val()?)),
            "--mode" => a.mode = Some(val()?.parse()?),
            "--password" => a.password = Some(val()?),
            "--strategy" => a.strategy = Some(val()?.parse()?),
            "--hold-secs" => a.hold_secs = Some(num(val()?, &k)?.max(1) as u64),
            "--stream-port" => a.stream_port = Some(num(val()?, &k)?.clamp(0, 65535) as u16),
            "--no-stream" => a.stream_port = None,
            "--stream-ms" => a.stream_ms = num(val()?, &k)?.clamp(40, 2000) as u32,
            "--run-secs" => a.run_secs = Some(num(val()?, &k)?.max(1) as u64),
            "-h" | "--help" => usage(),
            _ => return Err(format!("unknown option {k:?}")),
        }
    }
    if !a.pc && !a.airplay {
        return Err("--no-pc and --no-airplay together leave nothing to watch".into());
    }
    Ok(a)
}

/// The receiver controller (live password / mode / name, mDNS advertisement).
static CTL: OnceLock<Arc<Controller>> = OnceLock::new();

fn withdraw_mdns() {
    if let Some(c) = CTL.get() {
        c.withdraw();
    }
}

fn main() {
    let mut args = parse_args(std::env::args().skip(1)).unwrap_or_else(|e| bad(e));
    log!("airlink-debug {} starting ({})", env!("CARGO_PKG_VERSION"), if args.headless { "headless" } else { "window" });

    // Default playout delay: what airlink-latency measured (settings.json), unless --playout-ms is given.
    if !args.playout_set {
        let sp = airlink_app::settings::default_path();
        let (st, warn) = airlink_app::settings::Settings::load(&sp);
        if let Some(w) = warn {
            log!("settings: WARNING {w}");
        }
        if let Some(v) = st.playout_ms {
            args.playout_ms = v;
            log!("settings: playout_ms = {v} from {}", sp.display());
        }
    }

    // Access config lives next to the lyrics folder (%APPDATA%\AirLink).
    let data_dir = airlink_lyrics::store::default_dir().parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let cfg_path = args.config.clone().unwrap_or_else(|| data_dir.join("airlink-config.json"));
    let (mut cfg, warn) = AccessConfig::load(&cfg_path);
    if let Some(w) = warn {
        log!("access: WARNING {w}");
    }
    let mut changed = false;
    if let Some(s) = args.strategy {
        changed |= cfg.approval_strategy != s;
        cfg.approval_strategy = s;
    }
    if let Some(h) = args.hold_secs {
        cfg.hold_timeout = Duration::from_secs(h.clamp(1, 120));
        changed = true;
    }
    if changed {
        if let Err(e) = cfg.save(&cfg_path) {
            log!("access: cannot save {}: {e}", cfg_path.display());
        }
    }

    // settings.json is the source of truth for mode, password and receiver name,
    // shared with AirLink.exe. --mode / --password / --name win and are saved there.
    let settings_path = airlink_app::settings::default_path();
    let (mut st, warn) = airlink_app::settings::Settings::load(&settings_path);
    if let Some(w) = warn {
        log!("settings: WARNING {w}");
    }
    let mut st_changed = st.migrate_from_access(&cfg);
    if let Some(m) = args.mode {
        st_changed |= st.mode != m;
        st.mode = m;
    }
    if let Some(p) = &args.password {
        st.password = Some(p.clone()).filter(|p| !p.is_empty());
        st_changed = true;
    }
    if args.name_set {
        st_changed |= st.receiver_name != args.name;
        st.receiver_name = args.name.clone();
    } else if !st.receiver_name.trim().is_empty() {
        args.name = st.receiver_name.clone();
    }
    if st_changed {
        st.normalize();
        if let Err(e) = st.save(&settings_path) {
            log!("settings: cannot save {}: {e}", settings_path.display());
        }
    }
    cfg.mode = st.mode;
    cfg.password = st.password.clone().filter(|p| !p.is_empty());

    // Approvals: the console in headless mode, the window otherwise.
    let bridge = Arc::new(BridgeApprover::new());
    let approver: Arc<dyn Approver> = if args.headless { Arc::new(ConsoleApprover::start()) } else { bridge.clone() };
    let access = Arc::new(Access::new(cfg, Some(cfg_path), approver, Arc::new(SystemLookup)));

    let stream = if args.airplay {
        args.stream_port.and_then(|port| {
            let c = airlink_stream::StreamConfig { port, target_ms: args.stream_ms, station_name: Some(args.name.clone()), ..Default::default() };
            match airlink_stream::StreamServer::start(c) {
                Ok(h) => {
                    log!("stream: {} (buffer {} ms)", h.local_url(), args.stream_ms);
                    Some(h)
                }
                Err(e) => {
                    log!("stream: could not start ({e}); continuing without it");
                    None
                }
            }
        })
    } else {
        None
    };

    let eng = match engine::start(EngineOptions {
        lyrics_dir: args.lyrics_dir.clone(),
        playout_ms: args.playout_ms,
        pc: args.pc,
        follow: args.follow,
        stream: stream.clone(),
        access: args.airplay.then(|| access.clone()),
        service: None,
    }) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            eprintln!("cannot start the engine: {e}");
            std::process::exit(1);
        }
    };
    bridge.attach(eng.sender());
    let params = AdvertParams { mac: args.mac, model: args.model.clone(), ip: args.ip, backend: args.mdns };
    let e2 = eng.clone();
    let ctl = Controller::new(access.clone(), args.name.clone(), params, Some(settings_path.clone()), Box::new(move |c| e2.cmd(c)));
    let _ = CTL.set(ctl.clone());

    if args.airplay {
        let events = Arc::new(EngineEvents::new(eng.sender(), stream));
        // The receiver writes its RTSP header dump next to the config.
        let dump_dir = data_dir.join("rtsp");
        let _ = std::fs::create_dir_all(&dump_dir);
        let dump = match airlink_raop::dump::Dump::open(&dump_dir) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("cannot open the RTSP dump in {}: {e}", dump_dir.display());
                std::process::exit(1);
            }
        };
        match Server::bind(args.port, args.loopback, Config { name: args.name.clone(), mac: args.mac, shared_port: Default::default() }, dump, events, access) {
            Ok(srv) => {
                ctl.start_advert(srv.port);
                log!("ready: pick {:?} as the AirPlay speaker on the phone", args.name);
                let _ = std::thread::Builder::new().name("rtsp".into()).spawn(move || srv.serve());
            }
            Err(e) => {
                // Not fatal: the PC source still works.
                log!("AirPlay receiver could not start: {e}");
            }
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    {
        let (stop, eng) = (stop.clone(), eng.clone());
        let headless = args.headless;
        let _ = ctrlc::set_handler(move || {
            log!("Ctrl+C: shutting down");
            stop.store(true, SeqCst);
            eng.cmd(Cmd::Quit);
            withdraw_mdns();
            if !headless {
                // The window thread may be stuck inside the GUI loop.
                std::process::exit(0);
            }
        });
    }
    if let Some(s) = args.run_secs {
        let stop = stop.clone();
        let _ = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(s));
            log!("--run-secs elapsed");
            stop.store(true, SeqCst);
        });
    }

    let code = if args.headless {
        headless(&eng, &stop);
        0
    } else {
        run_window(eng.clone(), CTL.get().cloned())
    };
    eng.shutdown();
    withdraw_mdns();
    std::process::exit(code);
}

#[cfg(feature = "gui")]
fn run_window(eng: Arc<EngineHandle>, ctl: Option<Arc<Controller>>) -> i32 {
    let opts = airlink_app::ui::WindowOpts { controller: ctl, ..Default::default() };
    match airlink_app::ui::run_with(eng, opts) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("window: {e}");
            1
        }
    }
}

#[cfg(not(feature = "gui"))]
fn run_window(_eng: Arc<EngineHandle>, _ctl: Option<Arc<Controller>>) -> i32 {
    eprintln!("this build has no window (feature `gui`); use --headless");
    2
}

// ------------------------------------------------------------ headless output

/// What the printer last showed, to print only changes.
#[derive(Default)]
struct Printed {
    track: String,
    line: Option<String>,
    status: String,
    offset: Option<i64>,
    detail: String,
    notice: Option<String>,
    capture: String,
}

fn headless(eng: &EngineHandle, stop: &AtomicBool) {
    println!("airlink-debug (headless): Ctrl+C to quit. Approvals: type Y, A, N or B and press Enter.");
    let mut p = Printed::default();
    let mut last_pos = Instant::now() - Duration::from_secs(60);
    while !stop.load(SeqCst) {
        let s = eng.snapshot();
        print_changes(&s, &mut p, &mut last_pos);
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn mmss(ms: i64) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

fn print_changes(s: &Snapshot, p: &mut Printed, last_pos: &mut Instant) {
    let track = match &s.track {
        Some(t) => format!("{} - {} [{}] ({})", t.artist, t.title, t.album, t.source),
        None => String::new(),
    };
    if track != p.track {
        p.track = track.clone();
        if track.is_empty() {
            println!("[track] nothing playing");
        } else {
            let dur = s.track.as_ref().and_then(|t| t.duration_ms).map(mmss).unwrap_or_else(|| "?".into());
            println!("[track] {track} duration {dur}");
        }
        p.line = None;
    }
    if s.capture != p.capture {
        p.capture = s.capture.clone();
        if !p.capture.is_empty() {
            println!("[capture] {}", p.capture);
        }
    }
    if s.lyric.detail != p.detail {
        p.detail = s.lyric.detail.clone();
        if !p.detail.is_empty() {
            println!("[lyrics] using {}", p.detail);
        }
    }
    if s.lyric.status != p.status {
        p.status = s.lyric.status.clone();
        println!("[status] {}", p.status);
    }
    let off = s.lyric.offset_ms;
    let moved = match (off, p.offset) {
        (Some(a), Some(b)) => (a - b).abs() >= 100,
        (a, b) => a.is_some() != b.is_some(),
    };
    if moved {
        p.offset = off;
        if let Some(o) = off {
            println!("[align] offset {} confidence {:.2} tempo {:.3} ({:?})", fmt_offset(o), s.lyric.confidence, s.lyric.tempo, s.lyric.align);
        }
    }
    let line = if s.lyric.shown { s.lyric.cur.clone() } else { None };
    if line != p.line {
        p.line = line.clone();
        if let Some(l) = line {
            let pos = s.position_now(Instant::now()).map(mmss).unwrap_or_default();
            println!("[lyric {pos}] {l}");
        }
    }
    if s.notice != p.notice {
        p.notice = s.notice.clone();
        if let Some(n) = &p.notice {
            println!("[note] {n}");
        }
    }
    for a in &s.approvals {
        // Printed once per request by the console approver itself.
        let _ = a;
    }
    if last_pos.elapsed() >= Duration::from_secs(30) {
        *last_pos = Instant::now();
        if let Some(t) = &s.track {
            println!(
                "[alive] {} playing={} pos {} {} {}",
                t.source,
                t.playing,
                s.position_now(Instant::now()).map(mmss).unwrap_or_else(|| "?".into()),
                s.stream,
                if s.lyric.shown { "lyrics shown" } else { "lyrics hidden" }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Result<Args, String> {
        parse_args(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn options() {
        let a = p(&["--headless", "--follow", "pc", "--no-airplay", "--playout-ms", "250", "--lyrics-dir", "x"]).unwrap();
        assert!(a.headless && !a.airplay && a.pc);
        assert_eq!(a.follow, Follow::Pc);
        assert_eq!(a.playout_ms, 250);
        assert!(a.playout_set && !p(&[]).unwrap().playout_set);
        assert_eq!(a.lyrics_dir, Some(PathBuf::from("x")));
        assert!(p(&["--no-pc", "--no-airplay"]).is_err());
        assert!(p(&["--follow", "tv"]).is_err());
        assert!(p(&["--port"]).is_err());
        assert!(p(&["--bogus"]).is_err());
        assert_eq!(p(&["--playout-ms", "99999"]).unwrap().playout_ms, 10_000);
        assert_eq!(p(&["--no-stream"]).unwrap().stream_port, None);
    }
}
