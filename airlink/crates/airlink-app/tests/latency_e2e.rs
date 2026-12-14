//! End to end without the game: real stream server, real wall clock, a TCP client
//! standing in for the game. The measured delay must match the server's jitter buffer.

use airlink_app::latency::{self, CaptureLog, Params, RATE};
use airlink_stream::{StreamConfig, StreamServer};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[test]
fn measures_the_stream_buffer_delay() {
    let h = StreamServer::start(StreamConfig { port: 0, target_ms: 200, mp3_kbps: 0, ..Default::default() }).unwrap();
    let base = Instant::now();
    let log = Arc::new(Mutex::new(CaptureLog::new(base, RATE, 60)));
    let done = Arc::new(AtomicBool::new(false));
    let port = h.port();
    let (l2, d2) = (log.clone(), done.clone());
    let client = std::thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        s.write_all(format!("GET /airlink HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).unwrap();
        // Skip the HTTP head and the 44-byte WAV header.
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let mut hdr = [0u8; 44];
        s.read_exact(&mut hdr).unwrap();
        let mut buf = [0u8; 4096];
        let mut carry: Vec<u8> = Vec::new();
        while !d2.load(Ordering::Relaxed) {
            let n = match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => continue,
            };
            let now = Instant::now();
            carry.extend_from_slice(&buf[..n]);
            let whole = carry.len() / 4 * 4;
            let f: Vec<f32> = carry[..whole].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect();
            carry.drain(..whole);
            l2.lock().unwrap().on_packet(now, &f, 2);
        }
    });
    let params = Params { rounds: 3, gap_secs: 1.5, lead_secs: 1.0, tail_secs: 2.0, connect_timeout: Duration::from_secs(5) };
    let stop = AtomicBool::new(false);
    let pushes = latency::run_producer(&h, &params, &stop, &mut |_| {}).expect("producer");
    done.store(true, Ordering::Relaxed);
    client.join().unwrap();
    assert_eq!(pushes.len(), 3);
    let log = log.lock().unwrap();
    let rounds = latency::analyse(&log, &pushes, Duration::from_secs(3), 0.25);
    let delays: Vec<f64> = rounds.iter().filter_map(|r| r.delay_ms).collect();
    assert_eq!(delays.len(), 3, "{rounds:?}");
    let s = latency::summarize(&delays).unwrap();
    // 200 ms jitter buffer target; in steady state the fill sits one 10 ms block below it
    // (measured 188 ms), so the expected delay is about 190 ms.
    assert!(s.median_ms > 170.0 && s.median_ms < 230.0, "{s:?}");
    assert!(s.max_ms - s.min_ms < 30.0, "{s:?}");
}

#[test]
fn producer_gives_up_when_nobody_connects() {
    let h = StreamServer::start(StreamConfig { port: 0, mp3_kbps: 0, ..Default::default() }).unwrap();
    let params = Params { connect_timeout: Duration::from_millis(300), ..Default::default() };
    let r = latency::run_producer(&h, &params, &AtomicBool::new(false), &mut |_| {});
    assert!(r.unwrap_err().contains("nothing connected"));
    let stopped = AtomicBool::new(true);
    assert_eq!(latency::run_producer(&h, &params, &stopped, &mut |_| {}).unwrap_err(), "stopped");
}

#[test]
fn marker_survives_the_mp3_stream() {
    let h = StreamServer::start(StreamConfig { port: 0, target_ms: 150, ..Default::default() }).unwrap();
    let port = h.port();
    let done = Arc::new(AtomicBool::new(false));
    let d2 = done.clone();
    let client = std::thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        s.write_all(format!("GET /airlink.mp3 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).unwrap();
        let mut all = Vec::new();
        let mut buf = [0u8; 8192];
        while !d2.load(Ordering::Relaxed) {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => all.extend_from_slice(&buf[..n]),
                Err(_) => continue,
            }
        }
        all
    });
    let params = Params { rounds: 3, gap_secs: 1.5, lead_secs: 1.0, tail_secs: 1.5, connect_timeout: Duration::from_secs(5) };
    latency::run_producer(&h, &params, &AtomicBool::new(false), &mut |_| {}).expect("producer");
    done.store(true, Ordering::Relaxed);
    let bytes = client.join().unwrap();
    let head_end = bytes.windows(4).position(|w| w == b"\r\n\r\n").expect("http head") + 4;
    let dec = sori_mp3::decode_all(&bytes[head_end..], sori_mp3::DecoderOptions::default());
    let f = dec.format.expect("mp3 frames");
    assert_eq!((f.sample_rate, f.channels), (48_000, 2));
    let mut mono: Vec<f32> = dec.pcm.chunks_exact(2).map(|c| (c[0] + c[1]) / 2.0).collect();
    let tpl = latency::marker();
    // Find the strongest marker, blank it out, repeat: three of them must match well.
    for round in 0..3 {
        let d = latency::find_marker(&mono, &tpl, 0.25).unwrap_or_else(|| panic!("marker {round} not found after MP3 coding"));
        assert!(d.score > 0.6, "weak match after MP3 coding: {d:?}");
        let (a, b) = (d.pos as usize, (d.pos as usize + tpl.len()).min(mono.len()));
        mono[a..b].fill(0.0);
    }
}
