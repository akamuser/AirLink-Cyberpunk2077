//! MP3 endpoint (`/airlink.mp3`): format, tone content, silence, reconnect, switches.

use airlink_stream::{StreamConfig, StreamHandle, StreamServer};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn start(cfg: StreamConfig) -> StreamHandle {
    StreamServer::start(StreamConfig { port: 0, ..cfg }).expect("start")
}

/// Real-time producer of a 440 Hz tone (amplitude 8000) at 48 kHz.
fn producer(h: StreamHandle, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let mut n = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let mut buf = Vec::with_capacity(960);
            for k in 0..480u64 {
                let t = (n * 480 + k) as f64 / 48000.0;
                let s = (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16;
                buf.push(s);
                buf.push(s);
            }
            h.push(&buf, 48000, 2);
            n += 1;
            let due = t0 + Duration::from_millis(n * 10);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    })
}

/// Connect to `path`, returns the stream (at the body) and the response head.
fn connect(port: u16, path: &str) -> (TcpStream, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nIcy-MetaData: 1\r\n\r\n").as_bytes()).unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    (s, String::from_utf8(head).unwrap())
}

fn read_for(s: &mut TcpStream, dur: Duration) -> Vec<u8> {
    let t0 = Instant::now();
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    while t0.elapsed() < dur {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    out
}

fn decode(bytes: &[u8]) -> (Vec<f32>, u32, usize) {
    let out = sori_mp3::decode_all(bytes, sori_mp3::DecoderOptions::default());
    let f = out.format.expect("decoder found no MP3 frames");
    (out.pcm, f.sample_rate, f.channels as usize)
}

/// RMS of one channel over `pcm[from..]` (frames).
fn rms(pcm: &[f32], ch: usize, from_frame: usize) -> f64 {
    let v: Vec<f64> = pcm.chunks_exact(ch).skip(from_frame).map(|f| f[0] as f64).collect();
    (v.iter().map(|x| x * x).sum::<f64>() / v.len().max(1) as f64).sqrt()
}

/// Goertzel magnitude (amplitude units) of `freq` over the left channel.
fn tone_amp(pcm: &[f32], ch: usize, rate: u32, freq: f64, from_frame: usize) -> f64 {
    let (mut c, mut s) = (0.0, 0.0);
    let mut n = 0.0f64;
    for (i, f) in pcm.chunks_exact(ch).skip(from_frame).enumerate() {
        let ph = 2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64;
        c += f[0] as f64 * ph.cos();
        s += f[0] as f64 * ph.sin();
        n += 1.0;
    }
    2.0 * (c * c + s * s).sqrt() / n.max(1.0)
}

#[test]
fn mp3_tone_decodes_with_right_format() {
    let h = start(StreamConfig { target_ms: 100, ..Default::default() });
    assert_eq!(h.mp3_url().unwrap(), format!("http://127.0.0.1:{}/airlink.mp3", h.port()));
    let stop = Arc::new(AtomicBool::new(false));
    let p = producer(h.clone(), stop.clone());
    std::thread::sleep(Duration::from_millis(300));
    let (mut c, head) = connect(h.port(), "/airlink.mp3");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains("Content-Type: audio/mpeg"), "{head}");
    assert!(!head.contains("Content-Length"), "{head}");
    let bytes = read_for(&mut c, Duration::from_millis(3000));
    // 192 kbps = 24000 B/s, real time.
    let rate = bytes.len() as f64 / 3.0;
    assert!((rate - 24000.0).abs() < 24000.0 * 0.06, "byte rate {rate}");
    let (pcm, sr, ch) = decode(&bytes);
    assert_eq!((sr, ch), (48000, 2));
    let skip = 4800; // encoder/decoder warm-up
    assert!(pcm.len() / ch > skip + 48000, "decoded {} frames", pcm.len() / ch);
    let expect = 8000.0 / 32768.0;
    let a = tone_amp(&pcm, ch, sr, 440.0, skip);
    assert!((a - expect).abs() < expect * 0.15, "440 Hz amplitude {a} vs {expect}");
    let off = tone_amp(&pcm, ch, sr, 1500.0, skip);
    assert!(off < expect * 0.05, "1.5 kHz leakage {off}");
    // The WAV endpoint still answers next to it.
    let (_w, whead) = connect(h.port(), "/airlink");
    assert!(whead.contains("Content-Type: audio/wav"), "{whead}");
    stop.store(true, Ordering::Relaxed);
    p.join().unwrap();
}

#[test]
fn mp3_silence_when_not_playing() {
    let h = start(StreamConfig { target_ms: 100, ..Default::default() });
    // Nothing pushed yet (buffering) and then inactive: both must be digital silence.
    let (mut c, _) = connect(h.port(), "/airlink.mp3");
    let bytes = read_for(&mut c, Duration::from_millis(1500));
    let (pcm, _, ch) = decode(&bytes);
    assert!(pcm.len() / ch > 24000, "decoded {} frames", pcm.len() / ch);
    assert!(rms(&pcm, ch, 0) < 0.001, "rms {}", rms(&pcm, ch, 0));
    h.set_active(false);
    h.push(&vec![20000i16; 9600], 48000, 2);
    let bytes = read_for(&mut c, Duration::from_millis(1000));
    let (pcm, _, ch) = decode(&bytes);
    assert!(rms(&pcm, ch, 0) < 0.001);
}

#[test]
fn mp3_client_reconnects_mid_song_and_gets_clean_stream() {
    let h = start(StreamConfig { target_ms: 100, ..Default::default() });
    let stop = Arc::new(AtomicBool::new(false));
    let p = producer(h.clone(), stop.clone());
    std::thread::sleep(Duration::from_millis(300));
    let (mut c, _) = connect(h.port(), "/airlink.mp3");
    assert!(!read_for(&mut c, Duration::from_millis(700)).is_empty());
    drop(c); // player gave up (car radio switched away)
    let t0 = Instant::now();
    while h.stats().clients != 0 && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(h.stats().clients, 0, "dropped client must be released");
    let (mut c2, head) = connect(h.port(), "/airlink.mp3");
    assert!(head.starts_with("HTTP/1.1 200"));
    let bytes = read_for(&mut c2, Duration::from_millis(2000));
    // A fresh connection starts at the first MP3 frame (sync word), not mid-frame.
    assert!(bytes.len() > 1000 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0, "start {:02x?}", &bytes[..4.min(bytes.len())]);
    let (pcm, sr, ch) = decode(&bytes);
    let a = tone_amp(&pcm, ch, sr, 440.0, 4800);
    assert!(a > 0.15, "tone after reconnect {a}");
    stop.store(true, Ordering::Relaxed);
    p.join().unwrap();
}

#[test]
fn mp3_switches_and_bitrates() {
    // Off: 404, WAV unaffected.
    let h = start(StreamConfig { mp3_kbps: 0, ..Default::default() });
    assert!(h.mp3_url().is_none());
    let mut s = TcpStream::connect(("127.0.0.1", h.port())).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(format!("GET /airlink.mp3 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", h.port()).as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    assert!(out.starts_with("HTTP/1.1 404"), "{out}");
    // Invalid bitrate is refused at start.
    assert!(StreamServer::start(StreamConfig { mp3_kbps: 100, ..Default::default() }).is_err());
    // A different bitrate changes the byte rate.
    let h = start(StreamConfig { mp3_kbps: 320, ..Default::default() });
    let (mut c, _) = connect(h.port(), "/airlink.mp3");
    let b = read_for(&mut c, Duration::from_millis(2000));
    let rate = b.len() as f64 / 2.0;
    assert!((rate - 40000.0).abs() < 40000.0 * 0.08, "byte rate {rate}");
}
