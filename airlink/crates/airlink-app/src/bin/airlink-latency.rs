//! airlink-latency: measures how long audio takes from AirLink's local stream to
//! the game, and saves it as the default `playout_ms`.
//!
//! Usage: airlink-latency [--exe Cyberpunk2077.exe] [--rounds 8] [--gap-secs 6]
//!                        [--stream-port 7000] [--stream-ms 150] [--connect-secs 180]
//!                        [--system] [--no-save] [--settings PATH]
//!
//! Close airlink-debug first: this tool serves the stream itself (same port, same
//! buffer settings) and sends silence plus a short quiet chirp every few seconds.
//! Start the game, sit in a car and tune to the AirLink station. The tool captures
//! the game's audio only (read-only per-process loopback), finds each chirp by
//! cross-correlation, and prints the median delay and spread.
//!
//! It lives in airlink-app because it needs the stream server (airlink-stream), the
//! per-process capture (airlink-media) and the settings file that airlink-debug reads.

use airlink_app::latency::{self, CaptureLog, Params, RATE};
use airlink_app::settings::{self, Settings};
use airlink_media::{AppCapture, CaptureTarget, pid_for_exe};
use airlink_stream::{StreamConfig, StreamServer};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Args {
    exe: String,
    rounds: u32,
    gap_secs: f64,
    port: u16,
    stream_ms: u32,
    connect_secs: u64,
    system: bool,
    save: bool,
    settings: Option<PathBuf>,
}

fn usage() -> ! {
    eprintln!(
        "usage: airlink-latency [--exe Cyberpunk2077.exe] [--rounds 8] [--gap-secs 6] [--stream-port 7000]\n\
         \x20      [--stream-ms 150] [--connect-secs 180] [--system] [--no-save] [--settings PATH]"
    );
    std::process::exit(2)
}

fn parse_args(argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        exe: "Cyberpunk2077.exe".into(),
        rounds: 8,
        gap_secs: latency::Params::default().gap_secs,
        port: 7000,
        stream_ms: 150,
        connect_secs: 180,
        system: false,
        save: true,
        settings: None,
    };
    let mut it = argv;
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{k} needs a value"));
        let num = |s: String| s.parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| format!("{k}: not a number: {s:?}"));
        match k.as_str() {
            "--exe" => a.exe = val()?,
            "--rounds" => a.rounds = num(val()?)?.clamp(3.0, 20.0) as u32,
            "--gap-secs" => a.gap_secs = num(val()?)?.clamp(2.0, 20.0),
            "--stream-port" => a.port = num(val()?)?.clamp(1.0, 65535.0) as u16,
            "--stream-ms" => a.stream_ms = num(val()?)?.clamp(40.0, 2000.0) as u32,
            "--connect-secs" => a.connect_secs = num(val()?)?.clamp(5.0, 300.0) as u64,
            "--system" => a.system = true,
            "--no-save" => a.save = false,
            "--settings" => a.settings = Some(PathBuf::from(val()?)),
            "-h" | "--help" => usage(),
            _ => return Err(format!("unknown option {k:?}")),
        }
    }
    Ok(a)
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("airlink-latency: {msg}");
    std::process::exit(1)
}

fn main() {
    let args = parse_args(std::env::args().skip(1)).unwrap_or_else(|e| {
        eprintln!("airlink-latency: {e}");
        usage()
    });

    let stream = StreamServer::start(StreamConfig {
        port: args.port,
        target_ms: args.stream_ms,
        station_name: Some("AirLink latency test".into()),
        ..Default::default()
    })
    .unwrap_or_else(|e| fail(format!("cannot serve the stream on port {}: {e}\n  Is airlink-debug still running? Close it first.", args.port)));
    println!("stream: {} (buffer {} ms)", stream.local_url(), args.stream_ms);
    println!("measures delays up to {:.1} s (raise --gap-secs if the game is slower)", args.gap_secs - 0.25);
    if let Some(u) = stream.mp3_url() {
        println!("stream: {u}  <- the station uses this one");
    }

    let stop = Arc::new(AtomicBool::new(false));
    {
        let s = stop.clone();
        let _ = ctrlc::set_handler(move || s.store(true, Ordering::SeqCst));
    }

    // Wait for the game process.
    let target = if args.system {
        println!("capturing: everything the default output plays (--system)");
        CaptureTarget::SystemDefault
    } else {
        let t0 = Instant::now();
        let mut told = false;
        let pid = loop {
            if let Some(p) = pid_for_exe(&args.exe) {
                break p;
            }
            if stop.load(Ordering::SeqCst) {
                fail("stopped");
            }
            if t0.elapsed() > Duration::from_secs(args.connect_secs) {
                fail(format!("{} is not running (waited {} s). Start the game first.", args.exe, args.connect_secs));
            }
            if !told {
                println!("waiting for {} to start ...", args.exe);
                told = true;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        println!("capturing: {} (pid {pid}), game audio only", args.exe);
        CaptureTarget::Pid(pid)
    };

    let base = Instant::now();
    // Capture starts once the game process exists. Worst case: 300 s waiting for a player + 20 rounds x 20 s + lead and tail = ~710 s, under the 960 s cap (184 MB of mono f32 at the cap; a normal run is under 3 MB).
    let log = Arc::new(Mutex::new(CaptureLog::new(base, RATE, 16 * 60)));
    let log2 = log.clone();
    let capture = AppCapture::start(target, move |pcm, rate, ch| {
        if rate == RATE {
            if let Ok(mut l) = log2.lock() {
                l.on_packet(Instant::now(), pcm, ch);
            }
        }
    })
    .unwrap_or_else(|e| fail(format!("cannot capture audio: {e}")));

    let params = Params {
        rounds: args.rounds,
        gap_secs: args.gap_secs,
        connect_timeout: Duration::from_secs(args.connect_secs),
        ..Default::default()
    };
    let pushes = latency::run_producer(&stream, &params, &stop, &mut |m| println!("{m}")).unwrap_or_else(|e| fail(e));
    drop(capture);

    let log = log.lock().unwrap_or_else(|e| e.into_inner());
    let loud = log.samples().iter().fold(0.0f32, |a, b| a.max(b.abs()));
    println!("captured {:.1} s of audio, loudest sample {:.3}", log.frames() as f64 / RATE as f64, loud);
    // Each round searches up to the next marker: delays up to about gap - 0.25 s are measurable.
    let rounds = latency::analyse(&log, &pushes, Duration::from_secs_f64(args.gap_secs), 0.25);
    println!("\nround  delay_ms  match");
    for (i, r) in rounds.iter().enumerate() {
        match r.delay_ms {
            Some(d) => println!("{:>5}  {:>8.1}  {:.2}", i + 1, d, r.score),
            None => println!("{:>5}  {:>8}  not heard", i + 1, "-"),
        }
    }
    let delays: Vec<f64> = rounds.iter().filter_map(|r| r.delay_ms).collect();
    let need = (args.rounds as usize).div_ceil(2).max(3);
    let Some(s) = latency::summarize(&delays).filter(|s| s.count >= need) else {
        fail(format!(
            "heard only {} of {} markers (need {need}). Is the AirLink station tuned in the car, and the radio loud enough? Nothing was saved.",
            delays.len(),
            args.rounds
        ));
    };
    println!(
        "\nresult: median {:.0} ms, range {:.0} to {:.0} ms (spread {:.0} ms, typical deviation {:.0} ms), {} of {} markers",
        s.median_ms, s.min_ms, s.max_ms, s.max_ms - s.min_ms, s.mad_ms, s.count, args.rounds
    );
    if s.max_ms - s.min_ms > 50.0 {
        println!("warning: the readings vary by more than 50 ms; run it again, ideally with nothing else loud in the game.");
    }
    let playout = (s.median_ms.round() as i64).clamp(0, settings::MAX_PLAYOUT_MS as i64) as i32;
    if !args.save {
        println!("not saved (--no-save). playout_ms would be {playout}.");
        return;
    }
    let path = args.settings.unwrap_or_else(settings::default_path);
    // Read-modify-write: the companion's other keys (name, password, ...) must survive.
    let (mut st, warn) = Settings::load(&path);
    if let Some(w) = warn {
        eprintln!("airlink-latency: warning: {w}");
    }
    st.playout_ms = Some(playout);
    match st.save(&path) {
        Ok(()) => println!("saved playout_ms = {playout} to {} (airlink-debug uses it unless you pass --playout-ms)", path.display()),
        Err(e) => fail(format!("cannot save {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Result<Args, String> {
        parse_args(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn defaults_and_clamps() {
        let a = p(&[]).unwrap();
        assert_eq!((a.rounds, a.port, a.stream_ms, a.save), (8, 7000, 150, true));
        let a = p(&["--rounds", "999", "--gap-secs", "0", "--stream-ms", "5", "--no-save", "--exe", "x.exe"]).unwrap();
        assert_eq!((a.rounds, a.gap_secs, a.stream_ms, a.save, a.exe.as_str()), (20, 2.0, 40, false, "x.exe"));
        assert!(p(&["--rounds"]).is_err());
        assert!(p(&["--rounds", "abc"]).is_err());
        assert!(p(&["--rounds", "NaN"]).is_err());
        assert!(p(&["--wat"]).is_err());
    }
}
