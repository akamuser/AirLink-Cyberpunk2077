//! Test tool for airlink-media.
//!
//!   media-watch [--seconds N]                       live sessions + now playing
//!   media-watch --capture <pid|name|system> --seconds N --out file.wav
//!   media-watch --emit-tone SECS [--freq HZ] [--db DBFS]   (very quiet sine on default device)
//!   media-watch --render-test [--db DBFS]   plays a 1 s, 1 kHz sine (default -50 dBFS) through the AirLink
//!                                           renderer. AUDIBLE (barely): run it by ear, never from automation.
//!   media-watch --render-probe              opens the renderer with silence for 0.3 s (no sound) and prints stats
//!   media-watch --selftest                          tone child + process-loopback + system loopback

use airlink_media::*;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn arg_val(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let seconds: Option<f32> = arg_val(&args, "--seconds").and_then(|s| s.parse().ok());
    let code = if let Some(s) = arg_val(&args, "--emit-tone") {
        let secs: f32 = s.parse().unwrap_or(2.0);
        let freq: f32 = arg_val(&args, "--freq").and_then(|s| s.parse().ok()).unwrap_or(1000.0);
        let db: f32 = arg_val(&args, "--db").and_then(|s| s.parse().ok()).unwrap_or(-50.0);
        match emit_tone(freq, db, secs) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("emit-tone failed: {e}");
                2
            }
        }
    } else if args.iter().any(|a| a == "--render-test") {
        render_test(arg_val(&args, "--db").and_then(|s| s.parse().ok()).unwrap_or(-50.0))
    } else if args.iter().any(|a| a == "--render-probe") {
        match probe_default_device(300) {
            Ok(s) => {
                println!("{s:?}");
                0
            }
            Err(e) => {
                eprintln!("render probe failed: {e}");
                2
            }
        }
    } else if args.iter().any(|a| a == "--selftest") {
        selftest()
    } else if let Some(t) = arg_val(&args, "--capture") {
        capture_cmd(&t, seconds.unwrap_or(5.0), arg_val(&args, "--out"))
    } else {
        watch(seconds)
    };
    std::process::exit(code);
}

/// 1 s of a 1 kHz sine through the real renderer (the code the app uses), 100 ms fades at both ends.
fn render_test(dbfs: f32) -> i32 {
    let amp = 10f32.powf(dbfs.min(-20.0) / 20.0); // never louder than -20 dBFS
    let mut n: u64 = 0;
    let r = match Renderer::start(move |out| {
        for f in out.chunks_exact_mut(2) {
            let t = n as f32 / RENDER_RATE as f32;
            let env = (t / 0.1).min(1.0).min(((1.0 - t) / 0.1).max(0.0));
            let v = if t < 1.0 { amp * env * (std::f32::consts::TAU * 1000.0 * t).sin() } else { 0.0 };
            f[0] = v;
            f[1] = v;
            n += 1;
        }
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start the renderer: {e}");
            return 2;
        }
    };
    if !r.wait_open(Duration::from_secs(5)) {
        eprintln!("no output device opened: {:?}", r.stats().last_error);
        return 2;
    }
    println!("playing a 1 s tone at {dbfs} dBFS; {:?}", r.stats());
    std::thread::sleep(Duration::from_millis(1600));
    println!("{:?}", r.stats());
    0
}

fn watch(seconds: Option<f32>) -> i32 {
    let w = match MediaWatcher::start() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot start media watcher: {e}");
            return 1;
        }
    };
    let t0 = Instant::now();
    let end = seconds.map(|s| t0 + Duration::from_secs_f32(s));
    let mut last_line = String::new();
    let mut last_sessions = String::new();
    println!("media-watch: Ctrl+C to stop{}", seconds.map(|s| format!(" (auto-exit after {s} s)")).unwrap_or_default());
    loop {
        while let Ok(ev) = w.events().try_recv() {
            println!("[{:7.2}s] event {:?}", t0.elapsed().as_secs_f32(), ev);
        }
        let list = w.sessions();
        let desc: String = list
            .iter()
            .map(|s| format!("  {:<28} {:<14} {:?}{}", s.id, s.label, s.status, if s.is_current { "  (current)" } else { "" }))
            .collect::<Vec<_>>()
            .join("\n");
        if desc != last_sessions {
            if list.is_empty() {
                println!("sessions: none");
            } else {
                println!("sessions ({}):\n{desc}", list.len());
            }
            last_sessions = desc;
        }
        if let Some(np) = w.now_playing(&Selection::Auto) {
            let line = format!(
                "{} | {} - {} [{}] | {} / {} | {}{}",
                np.session_id,
                np.artist,
                np.title,
                np.album,
                fmt_ms(np.position_ms),
                fmt_ms(np.duration_ms),
                if np.playing { "playing" } else { "not playing" },
                np.thumbnail.as_ref().map(|t| format!(" | cover {} B", t.len())).unwrap_or_default()
            );
            // print on change of anything but the position, plus every second
            if line != last_line {
                println!("[{:7.2}s] {line}", t0.elapsed().as_secs_f32());
                last_line = line;
            }
        }
        if end.is_some_and(|e| Instant::now() >= e) {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    0
}

fn fmt_ms(v: Option<u64>) -> String {
    match v {
        Some(ms) => format!("{}:{:02}.{:01}", ms / 60000, (ms / 1000) % 60, (ms / 100) % 10),
        None => "--".into(),
    }
}

fn resolve_target(t: &str) -> Result<CaptureTarget, String> {
    match parse_target_arg(t) {
        TargetArg::System => Ok(CaptureTarget::SystemDefault),
        TargetArg::Pid(p) => Ok(CaptureTarget::Pid(p)),
        TargetArg::Exe(e) => pid_for_exe(&e).map(CaptureTarget::Pid).ok_or_else(|| format!("no running process named {e}")),
    }
}

struct Rec {
    samples: Vec<f32>,
    rate: u32,
    channels: u16,
    packets: u64,
    cap: usize,
}

fn start_rec(target: CaptureTarget, max_secs: f32) -> Result<(AppCapture, Arc<Mutex<Rec>>), String> {
    let rec = Arc::new(Mutex::new(Rec {
        samples: Vec::new(),
        rate: 0,
        channels: 0,
        packets: 0,
        cap: (max_secs.min(600.0) * 48_000.0 * 2.0) as usize + 96_000,
    }));
    let r2 = rec.clone();
    let cap = AppCapture::start(target, move |data, rate, ch| {
        let mut r = r2.lock().unwrap_or_else(|e| e.into_inner());
        r.rate = rate;
        r.channels = ch;
        r.packets += 1;
        let room = r.cap.saturating_sub(r.samples.len());
        let n = data.len().min(room);
        r.samples.extend_from_slice(&data[..n]);
    })?;
    Ok((cap, rec))
}

fn capture_cmd(t: &str, secs: f32, out: Option<String>) -> i32 {
    let target = match resolve_target(t) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    println!("capturing {target:?} for {secs} s ...");
    let (cap, rec) = match start_rec(target, secs) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("capture failed: {e}");
            return 1;
        }
    };
    std::thread::sleep(Duration::from_secs_f32(secs));
    drop(cap);
    let r = rec.lock().unwrap_or_else(|e| e.into_inner());
    report(&r);
    if let Some(p) = out {
        match write_wav(&p, &r.samples, r.rate.max(1), r.channels.max(1)) {
            Ok(()) => println!("wrote {p}"),
            Err(e) => {
                eprintln!("wav: {e}");
                return 1;
            }
        }
    }
    0
}

fn peak_rms(s: &[f32]) -> (f32, f32) {
    if s.is_empty() {
        return (0.0, 0.0);
    }
    let peak = s.iter().fold(0f32, |m, v| m.max(v.abs()));
    let rms = (s.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>() / s.len() as f64).sqrt() as f32;
    (peak, rms)
}

fn db(v: f32) -> f32 {
    20.0 * v.max(1e-9).log10()
}

fn mono(r: &Rec) -> Vec<f32> {
    let ch = r.channels.max(1) as usize;
    r.samples.chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect()
}

/// Goertzel scan, 20 Hz steps; returns the strongest frequency.
fn dominant_hz(m: &[f32], rate: u32) -> Option<f32> {
    if m.len() < 4800 {
        return None;
    }
    let n = m.len().min(rate as usize); // at most 1 s from the loudest-looking middle
    let start = (m.len() - n) / 2;
    let seg = &m[start..start + n];
    let mut best = (0f64, 0f32);
    let mut f = 100.0f32;
    while f < 8000.0 {
        let w = 2.0 * std::f64::consts::PI * f as f64 / rate as f64;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0f64, 0f64);
        for x in seg {
            let s0 = *x as f64 + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let p = s1 * s1 + s2 * s2 - coeff * s1 * s2;
        if p > best.0 {
            best = (p, f);
        }
        f += 10.0;
    }
    (best.0 > 0.0).then_some(best.1)
}

fn report(r: &Rec) {
    let (peak, rms) = peak_rms(&r.samples);
    let frames = r.samples.len() / r.channels.max(1) as usize;
    println!(
        "captured {} frames ({:.2} s) in {} packets, {} Hz {} ch: peak {:.5} ({:.1} dBFS), rms {:.5} ({:.1} dBFS), dominant {}",
        frames,
        frames as f32 / r.rate.max(1) as f32,
        r.packets,
        r.rate,
        r.channels,
        peak,
        db(peak),
        rms,
        db(rms),
        dominant_hz(&mono(r), r.rate.max(1)).map(|f| format!("~{f:.0} Hz")).unwrap_or_else(|| "n/a".into())
    );
}

fn write_wav(path: &str, s: &[f32], rate: u32, ch: u16) -> std::io::Result<()> {
    use std::io::Write;
    let data_len = (s.len() * 4) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&3u16.to_le_bytes())?; // IEEE float
    f.write_all(&ch.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * ch as u32 * 4).to_le_bytes())?;
    f.write_all(&(ch * 4).to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for v in s {
        f.write_all(&v.to_le_bytes())?;
    }
    f.flush()
}

fn selftest() -> i32 {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("current_exe: {e}");
            return 1;
        }
    };
    let freq = 1000.0f32;
    let level = -50.0f32;
    let mut child = match std::process::Command::new(exe)
        .args(["--emit-tone", "4.5", "--freq", "1000", "--db", "-50"])
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("spawn child: {e}");
            return 1;
        }
    };
    let pid = child.id();
    println!("selftest: child pid {pid} renders {freq} Hz at {level} dBFS for 4.5 s");
    std::thread::sleep(Duration::from_millis(1000));
    let a = start_rec(CaptureTarget::Pid(pid), 3.0);
    let b = start_rec(CaptureTarget::SystemDefault, 3.0);
    // an unrelated process tree must NOT contain the tone (Brave/Chrome/Edge if running)
    let other = ["brave.exe", "chrome.exe", "msedge.exe", "firefox.exe", "spotify.exe"]
        .iter()
        .find_map(|n| pid_for_exe(n).map(|p| (n, p)));
    let c = match other {
        Some((_, p)) => start_rec(CaptureTarget::Pid(p), 3.0),
        None => Err("no unrelated app running, skipped".into()),
    };
    std::thread::sleep(Duration::from_millis(2000));
    let mut ok = true;
    for (name, r) in [("child pid loopback", a), ("system loopback", b), ("unrelated app pid (expect no 1 kHz tone)", c)] {
        match r {
            Ok((cap, rec)) => {
                drop(cap);
                let g = rec.lock().unwrap_or_else(|e| e.into_inner());
                print!("{name}: ");
                report(&g);
                if name.starts_with("unrelated") {
                    let f = dominant_hz(&mono(&g), g.rate.max(1));
                    let (peak, _) = peak_rms(&g.samples);
                    ok &= peak < 0.0002 || f.is_none_or(|f| (f - freq).abs() > 30.0);
                }
                if name.starts_with("child") {
                    let (peak, _) = peak_rms(&g.samples);
                    let f = dominant_hz(&mono(&g), g.rate.max(1));
                    ok &= (db(peak) - level).abs() < 3.0 && f.is_some_and(|f| (f - freq).abs() < 30.0);
                }
            }
            Err(e) => {
                println!("{name}: FAILED to start: {e}");
                ok &= !name.starts_with("child");
            }
        }
    }
    let _ = child.wait();
    println!("selftest {}", if ok { "PASSED" } else { "FAILED" });
    if ok { 0 } else { 3 }
}
