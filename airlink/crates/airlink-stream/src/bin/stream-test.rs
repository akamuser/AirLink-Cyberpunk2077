//! Feeds the stream server in real time like AirPlay would (bursts of 352 frames at
//! 44.1 kHz with occasional jitter) from a test signal or a looped WAV file.
//!
//! Usage: stream-test [--port N] [--target-ms N] [--gain-db F] [--wav file.wav] [--seconds N]

use airlink_stream::{StreamConfig, StreamServer};
use std::time::{Duration, Instant};

const BURST: usize = 352;
const RATE: u32 = 44100;

fn usage() -> ! {
    eprintln!("usage: stream-test [--port N] [--target-ms N] [--gain-db F] [--wav file.wav] [--seconds N]");
    std::process::exit(2)
}

fn read_wav(path: &str) -> Result<Vec<i16>, String> {
    let d = std::fs::read(path).map_err(|e| e.to_string())?;
    if d.len() < 12 || &d[0..4] != b"RIFF" || &d[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let (mut pos, mut fmt_ok) = (12usize, false);
    while pos + 8 <= d.len() {
        let id = &d[pos..pos + 4];
        let size = u32::from_le_bytes([d[pos + 4], d[pos + 5], d[pos + 6], d[pos + 7]]) as usize;
        let body = pos + 8;
        let end = body.saturating_add(size).min(d.len());
        if id == b"fmt " && end - body >= 16 {
            let f = &d[body..end];
            let tag = u16::from_le_bytes([f[0], f[1]]);
            let ch = u16::from_le_bytes([f[2], f[3]]);
            let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
            let bits = u16::from_le_bytes([f[14], f[15]]);
            if tag != 1 || ch != 2 || rate != RATE || bits != 16 {
                return Err(format!("need 44100 Hz s16 stereo PCM, got tag {tag} ch {ch} rate {rate} bits {bits}"));
            }
            fmt_ok = true;
        } else if id == b"data" {
            if !fmt_ok {
                return Err("data before fmt".into());
            }
            return Ok(d[body..end].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect());
        }
        pos = body.saturating_add(size).saturating_add(size & 1);
    }
    Err("no data chunk".into())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut port, mut target_ms, mut gain, mut wav, mut seconds) = (7099u16, 300u32, 0.0f32, None, None::<f64>);
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).map(String::as_str);
        match (args[i].as_str(), v) {
            ("--port", Some(v)) => port = v.parse().unwrap_or_else(|_| usage()),
            ("--target-ms", Some(v)) => target_ms = v.parse().unwrap_or_else(|_| usage()),
            ("--gain-db", Some(v)) => gain = v.parse().unwrap_or_else(|_| usage()),
            ("--wav", Some(v)) => wav = Some(v.to_string()),
            ("--seconds", Some(v)) => seconds = Some(v.parse().unwrap_or_else(|_| usage())),
            _ => usage(),
        }
        i += 2;
    }
    let src: Option<Vec<i16>> = match wav.as_deref().map(read_wav) {
        Some(Ok(v)) if !v.is_empty() => Some(v),
        Some(Ok(_)) => {
            eprintln!("wav file has no audio");
            std::process::exit(1)
        }
        Some(Err(e)) => {
            eprintln!("wav: {e}");
            std::process::exit(1)
        }
        None => None,
    };
    let h = match StreamServer::start(StreamConfig { port, target_ms, ..Default::default() }) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("start failed: {e}");
            std::process::exit(1)
        }
    };
    h.set_gain_db(gain);
    println!("serving {}  (open in VLC: Media > Open Network Stream)", h.local_url());
    println!("target {target_ms} ms, gain {gain} dB, source: {}", wav.as_deref().unwrap_or("test signal (50 ms 1 kHz beep each second + quiet 220 Hz)"));

    let t0 = Instant::now();
    let (mut n, mut file_pos, mut last_stats) = (0u64, 0usize, Instant::now());
    let two_pi = 2.0 * std::f64::consts::PI;
    loop {
        if seconds.is_some_and(|s| t0.elapsed().as_secs_f64() >= s) {
            break;
        }
        let mut buf = Vec::with_capacity(BURST * 2);
        if let Some(s) = &src {
            for _ in 0..BURST * 2 {
                buf.push(s[file_pos]);
                file_pos = (file_pos + 1) % s.len();
            }
        } else {
            for k in 0..BURST as u64 {
                let idx = n * BURST as u64 + k;
                let in_sec = idx % RATE as u64;
                if in_sec == 0 {
                    println!("beep at {:.3} s", idx as f64 / RATE as f64);
                }
                let t = idx as f64 / RATE as f64;
                let quiet = 0.02 * (two_pi * 220.0 * t).sin();
                let beep = if in_sec < RATE as u64 / 20 { 0.7 * (two_pi * 1000.0 * t).sin() } else { 0.0 };
                let s = ((quiet + beep) * 32767.0) as i16;
                buf.push(s);
                buf.push(s);
            }
        }
        h.push(&buf, RATE, 2);
        n += 1;
        // Real-time schedule, with a 60 ms stall every ~97 bursts (then the next bursts arrive back-to-back).
        let mut due = t0 + Duration::from_secs_f64(n as f64 * BURST as f64 / RATE as f64);
        if n % 97 == 0 {
            due += Duration::from_millis(60);
        }
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if last_stats.elapsed() >= Duration::from_secs(5) {
            last_stats = Instant::now();
            let s = h.stats();
            println!(
                "stats: clients {} buffer {:.0} ms underruns {} overruns {} dropped {:.0} ms slow-dropped {} drift {:+.1} ppm",
                s.clients, s.buffer_ms, s.underruns, s.overruns, s.dropped_ms, s.slow_clients_dropped, s.drift_ppm
            );
        }
    }
    let s = h.stats();
    println!("done: {s:?}");
}
