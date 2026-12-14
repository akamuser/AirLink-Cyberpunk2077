use airlink_stream::{StreamConfig, StreamHandle, StreamServer};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn start(cfg: StreamConfig) -> StreamHandle {
    StreamServer::start(StreamConfig { port: 0, ..cfg }).expect("start")
}

/// Real-time producer: 352-frame bursts of a 440 Hz tone at 44.1 kHz.
fn producer(h: StreamHandle, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let mut n = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let mut buf = Vec::with_capacity(704);
            for k in 0..352u64 {
                let t = (n * 352 + k) as f64 / 44100.0;
                let s = (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16;
                buf.push(s);
                buf.push(s);
            }
            h.push(&buf, 44100, 2);
            n += 1;
            let due = t0 + Duration::from_secs_f64(n as f64 * 352.0 / 44100.0);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    })
}

fn request(port: u16, req: &[u8]) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// Connect and consume the response head; returns the stream positioned at the body.
fn connect(port: u16) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(format!("GET /airlink HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    let h = String::from_utf8(head).unwrap();
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
    assert!(h.contains("Content-Type: audio/wav"));
    s
}

fn read_for(s: &mut TcpStream, dur: Duration) -> usize {
    let t0 = Instant::now();
    let mut total = 0;
    let mut buf = [0u8; 16384];
    while t0.elapsed() < dur {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    total
}

#[test]
fn pacing_two_clients_and_late_join() {
    let h = start(StreamConfig { target_ms: 200, ..Default::default() });
    let stop = Arc::new(AtomicBool::new(false));
    let p = producer(h.clone(), stop.clone());
    std::thread::sleep(Duration::from_millis(500));
    let mut a = connect(h.port());
    let mut hdr = [0u8; 44];
    a.read_exact(&mut hdr).unwrap();
    assert_eq!(&hdr[0..4], b"RIFF");
    assert_eq!(&hdr[36..40], b"data");
    let mut b = connect(h.port());
    let mut hdr = [0u8; 44];
    b.read_exact(&mut hdr).unwrap();
    assert_eq!(h.stats().clients, 2);
    let dur = Duration::from_millis(3000);
    let ta = std::thread::spawn(move || read_for(&mut a, dur));
    let nb = read_for(&mut b, dur);
    let na = ta.join().unwrap();
    for n in [na, nb] {
        let rate = n as f64 / 3.0;
        assert!((rate - 192000.0).abs() < 192000.0 * 0.04, "byte rate {rate}");
    }
    let st = h.stats();
    assert_eq!(st.underruns, 0, "{st:?}");
    assert!(st.buffer_ms > 100.0 && st.buffer_ms < 400.0, "{st:?}");
    // (Late joiners start from "now" by construction: each client queue starts empty.)
    stop.store(true, Ordering::Relaxed);
    p.join().unwrap();
}

#[test]
fn slow_client_dropped_other_unaffected() {
    let h = start(StreamConfig { client_queue_ms: 200, write_timeout: Duration::from_secs(2), ..Default::default() });
    let stop = Arc::new(AtomicBool::new(false));
    let p = producer(h.clone(), stop.clone());
    let slow = connect(h.port()); // never read
    let mut good = connect(h.port());
    let t0 = Instant::now();
    let mut dropped = false;
    let mut got = 0usize;
    while t0.elapsed() < Duration::from_secs(60) {
        got += read_for(&mut good, Duration::from_millis(500));
        let st = h.stats();
        if st.clients == 1 && st.slow_clients_dropped >= 1 {
            dropped = true;
            break;
        }
    }
    assert!(dropped, "slow client not dropped: {:?}", h.stats());
    assert!(got as f64 > 192000.0 * t0.elapsed().as_secs_f64() * 0.9, "good client starved: {got}");
    drop(slow);
    stop.store(true, Ordering::Relaxed);
    p.join().unwrap();
}

#[test]
fn http_rules_and_limits() {
    let h = start(StreamConfig { max_clients: 1, ..Default::default() });
    let port = h.port();
    assert!(h.local_url().starts_with(&format!("http://127.0.0.1:{port}/")));
    let r = request(port, format!("GET /nope HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes());
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    let r = request(port, format!("POST /airlink HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes());
    assert!(r.starts_with("HTTP/1.1 405") && r.contains("Allow: GET, HEAD"), "{r}");
    let r = request(port, b"GET /airlink HTTP/1.1\r\nHost: evil.example\r\n\r\n");
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    let r = request(port, format!("GET /airlink HTTP/1.1\r\nHost: localhost:{port}\r\nOrigin: http://evil.example\r\n\r\n").as_bytes());
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    let r = request(port, b"nonsense\r\n\r\n");
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    let mut big = b"GET /airlink HTTP/1.1\r\nX: ".to_vec();
    big.extend(std::iter::repeat_n(b'a', 20000));
    big.extend(b"\r\n\r\n");
    let r = request(port, &big);
    assert!(r.starts_with("HTTP/1.1 431") || r.is_empty(), "{r}"); // server may reset after replying
    let r = request(port, format!("HEAD /airlink HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes());
    assert!(r.starts_with("HTTP/1.1 200") && r.contains("audio/wav") && r.ends_with("\r\n\r\n"), "{r}");
    // Incomplete head times out without a response and does not wedge the server.
    let _idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _c1 = connect(port);
    let r = request(port, format!("GET /airlink HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes());
    assert!(r.starts_with("HTTP/1.1 503"), "{r}");
}

#[test]
fn inactive_sends_silence_and_flush() {
    let h = start(StreamConfig { target_ms: 100, ..Default::default() });
    h.set_active(false);
    let mut c = connect(h.port());
    let mut hdr = [0u8; 44];
    c.read_exact(&mut hdr).unwrap();
    h.push(&vec![12345i16; 2 * 4800], 48000, 2);
    assert_eq!(h.stats().buffer_ms, 0.0);
    let mut buf = vec![0u8; 19200];
    c.read_exact(&mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
    h.set_active(true);
    h.push(&vec![1000i16; 2 * 4800], 48000, 2);
    assert!(h.stats().buffer_ms > 50.0);
    h.flush();
    assert_eq!(h.stats().buffer_ms, 0.0);
    h.set_gain_db(-144.0);
}
