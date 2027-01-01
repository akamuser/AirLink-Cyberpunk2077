//! Loopback test sender: plays a known tone into airlink-rx the way an AirPlay
//! 1 sender does (Apple-Challenge, RSA-OAEP key, AES-CBC, ALAC, RTP), drops and
//! reorders packets on purpose, serves resend requests, answers timing, and
//! writes the exact PCM it sent to a reference WAV for comparison.
//!
//! raop-testsend [--host 127.0.0.1] [--port 5000] [--seconds 3] [--mac AABBCCDDEEFF]
//!               [--expected expected.wav] [--password PW] [--name "Device Name"]
//!               [--expect-status N]
//!               [--wav song.wav --artist A --title T [--start-sec S] [--song-sec D] [--album X]]
//!
//! --wav streams a real 44.1 kHz stereo s16 WAV instead of the test tone, with
//! DMAP metadata (title, artist, album, duration, caps=1) and a `progress:`
//! line like an iPhone sends. --start-sec is the song position of the first
//! sample (a session that joins mid-song); --song-sec the full song length
//! (default: start + file length). The reference WAV is not written then.
//!
//! --password answers an RTSP Digest challenge (401) like iOS does.
//! --name sets the device name sent in SDP `i=`.
//! --expect-status N: the run is a success if the first refused request
//! (401, 403, ... or 0 for a closed connection) has status N; with N=200
//! (the default) everything must be accepted. Exit code 0 = as expected.

use airlink_raop::alac::encode_uncompressed_stereo;
use airlink_raop::digest;
use airlink_raop::crypto::{PacketCipher, RaopCrypto, b64_encode_nopad};
use airlink_raop::rtp::ntp_now;
use airlink_raop::rtsp::transport_param;
use airlink_raop::server;
use airlink_raop::wav::WavWriter;
use rsa::{Oaep, Pkcs1v15Sign};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FRAME: usize = 352;
const RATE: u32 = 44100;

fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("os rng");
    b
}

struct Rtsp {
    s: TcpStream,
    r: BufReader<TcpStream>,
    cseq: u32,
    /// (password, nonce) once a Digest challenge was answered.
    auth: Option<(String, String)>,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
}

impl Rtsp {
    fn send(&mut self, method: &str, uri: &str, headers: &[(&str, String)], body: &[u8]) -> Resp {
        self.cseq += 1;
        let mut req = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\n", self.cseq);
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some((pw, nonce)) = &self.auth {
            let resp = digest::compute_response("iTunes", digest::REALM, pw, nonce, method, uri);
            req.push_str(&format!(
                "Authorization: Digest username=\"iTunes\", realm=\"{}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{resp}\"\r\n",
                digest::REALM
            ));
        }
        req.push_str("DACP-ID: 1A2B3C4D5E6F7788\r\nActive-Remote: 1234567890\r\nUser-Agent: AirLinkTestSender/1.0\r\nClient-Instance: 1A2B3C4D5E6F7788\r\n");
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend_from_slice(body);
        if self.s.write_all(&bytes).is_err() {
            println!("  {method:<14} -> (connection closed)");
            return Resp { status: 0, headers: Vec::new(), body: Vec::new() };
        }

        let mut line = String::new();
        if !matches!(self.r.read_line(&mut line), Ok(n) if n > 0) {
            println!("  {method:<14} -> (connection closed)");
            return Resp { status: 0, headers: Vec::new(), body: Vec::new() };
        }
        let status: u16 = line.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
        let mut headers = Vec::new();
        loop {
            let mut l = String::new();
            if !matches!(self.r.read_line(&mut l), Ok(n) if n > 0) {
                return Resp { status: 0, headers: Vec::new(), body: Vec::new() };
            }
            let l = l.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let mut resp = Resp { status, headers, body: Vec::new() };
        let len: usize = resp.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
        resp.body.resize(len.min(1 << 20), 0);
        if self.r.read_exact(&mut resp.body).is_err() {
            resp.status = 0;
        }
        println!("  {method:<14} -> {status}");
        resp
    }
}

/// Anything but 200 ends the run: success if it is the status we expected.
fn check_status(status: u16, expect: u16) {
    if status == 200 {
        return;
    }
    if status == expect {
        println!("refused with {status}, as expected");
        std::process::exit(0);
    }
    println!("FAIL: got status {status}, expected {expect}");
    std::process::exit(1);
}

fn dmap_item(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = tag.to_vec();
    v.extend_from_slice(&(body.len() as u32).to_be_bytes());
    v.extend_from_slice(body);
    v
}

/// Minimal PCM WAV reader: 44.1 kHz, 2 channels, 16 bit.
fn read_wav(path: &std::path::Path) -> Result<Vec<i16>, String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut pos = 12;
    let mut fmt_ok = false;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let len = u32::from_le_bytes([b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= b.len() {
            let tag = u16::from_le_bytes([b[body], b[body + 1]]);
            let ch = u16::from_le_bytes([b[body + 2], b[body + 3]]);
            let rate = u32::from_le_bytes([b[body + 4], b[body + 5], b[body + 6], b[body + 7]]);
            let bits = u16::from_le_bytes([b[body + 14], b[body + 15]]);
            if tag != 1 || ch != 2 || rate != RATE || bits != 16 {
                return Err(format!("need 44100 Hz stereo s16 PCM, got tag {tag} {ch} ch {rate} Hz {bits} bit"));
            }
            fmt_ok = true;
        } else if id == b"data" {
            if !fmt_ok {
                return Err("data before fmt".into());
            }
            let end = if len == 0 || len == u32::MAX as usize { b.len() } else { (body + len).min(b.len()) };
            return Ok(b[body..end].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect());
        }
        pos = body + len + (len & 1);
    }
    Err("no data chunk".into())
}

fn main() {
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 5000;
    let mut seconds: f64 = 3.0;
    let mut mac = server::default_mac();
    let mut expected = PathBuf::from("expected.wav");
    let mut password: Option<String> = None;
    let mut name = "Test Sender".to_string();
    let mut expect_status: u16 = 200;
    let mut wav_path: Option<PathBuf> = None;
    let mut artist = "AirLink".to_string();
    let mut title = "Test Tone (Rémaster)".to_string();
    let mut album = "Loopback".to_string();
    let mut start_sec: f64 = 0.0;
    let mut song_sec: Option<f64> = None;
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().expect("missing value");
        match k.as_str() {
            "--host" => host = v,
            "--port" => port = v.parse().unwrap(),
            "--seconds" => seconds = v.parse().unwrap(),
            "--mac" => mac = server::parse_mac(&v).unwrap(),
            "--expected" => expected = PathBuf::from(v),
            "--password" => password = Some(v),
            "--name" => name = v,
            "--expect-status" => expect_status = v.parse().unwrap(),
            "--wav" => wav_path = Some(PathBuf::from(v)),
            "--artist" => artist = v,
            "--title" => title = v,
            "--album" => album = v,
            "--start-sec" => start_sec = v.parse().unwrap(),
            "--song-sec" => song_sec = Some(v.parse().unwrap()),
            _ => panic!("unknown arg {k}"),
        }
    }

    let wav_pcm: Option<Vec<i16>> = wav_path.as_ref().map(|p| match read_wav(p) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("--wav: {e}");
            std::process::exit(2);
        }
    });
    if let Some(p) = &wav_pcm {
        seconds = (p.len() / 2) as f64 / RATE as f64;
    }
    let song_len = song_sec.unwrap_or(start_sec + seconds);
    let crypto = RaopCrypto::new().unwrap();
    let pubkey = crypto.public_key();
    let s = TcpStream::connect((host.as_str(), port)).expect("connect");
    let receiver_ip = s.peer_addr().unwrap().ip();
    let mut rt = Rtsp { r: BufReader::new(s.try_clone().unwrap()), s, cseq: 0, auth: None };
    let uri = format!("rtsp://{receiver_ip}/1234567890");
    let mut failures = Vec::new();

    // 1. OPTIONS + Apple-Challenge
    let challenge = rand_bytes::<16>();
    let ch = [("Apple-Challenge", b64_encode_nopad(&challenge))];
    let mut r = rt.send("OPTIONS", "*", &ch, b"");
    if r.status == 401 {
        let nonce = r
            .header("WWW-Authenticate")
            .and_then(digest::parse_challenge_nonce)
            .unwrap_or_default();
        match &password {
            Some(pw) if !nonce.is_empty() => {
                println!("  speaker password required, answering Digest challenge");
                rt.auth = Some((pw.clone(), nonce));
                r = rt.send("OPTIONS", "*", &ch, b"");
            }
            _ => println!("  speaker password required and none given"),
        }
    }
    check_status(r.status, expect_status);
    match r.header("Apple-Response").map(airlink_raop::crypto::b64_decode) {
        Some(Ok(sig)) => {
            let msg = RaopCrypto::challenge_message(&challenge, receiver_ip, mac);
            match pubkey.verify(Pkcs1v15Sign::new_unprefixed(), &msg, &sig) {
                Ok(()) => println!("  Apple-Response verifies against the AirPort public key"),
                Err(e) => failures.push(format!("Apple-Response does not verify: {e}")),
            }
        }
        _ => failures.push("no Apple-Response".into()),
    }

    // 2. ANNOUNCE with an RSA-wrapped AES key
    let key = rand_bytes::<16>();
    let iv = rand_bytes::<16>();
    let wrapped = pubkey.encrypt(&mut getrandom::SysRng, Oaep::<sha1::Sha1>::new(), &key).unwrap();
    let sdp = format!(
        "v=0\r\no=AirLinkTest 1234567890 0 IN IP4 {receiver_ip}\r\ns=AirLinkTest\r\ni={name}\r\nc=IN IP4 {receiver_ip}\r\nt=0 0\r\n\
m=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n\
a=rsaaeskey:{}\r\na=aesiv:{}\r\na=min-latency:11025\r\n",
        b64_encode_nopad(&wrapped),
        b64_encode_nopad(&iv)
    );
    let r = rt.send("ANNOUNCE", &uri, &[("Content-Type", "application/sdp".into())], sdp.as_bytes());
    check_status(r.status, expect_status);

    // 3. SETUP
    let any = if receiver_ip.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let control = UdpSocket::bind(any).unwrap();
    let timing = UdpSocket::bind(any).unwrap();
    let transport = format!(
        "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={};timing_port={}",
        control.local_addr().unwrap().port(),
        timing.local_addr().unwrap().port()
    );
    let r = rt.send("SETUP", &uri, &[("Transport", transport)], b"");
    check_status(r.status, expect_status);
    let t = r.header("Transport").unwrap_or("").to_string();
    let server_port: u16 = transport_param(&t, "server_port").and_then(|v| v.parse().ok()).expect("server_port");
    let server_control: u16 = transport_param(&t, "control_port").and_then(|v| v.parse().ok()).expect("control_port");
    let audio_dst = SocketAddr::new(receiver_ip, server_port);
    let control_dst = SocketAddr::new(receiver_ip, server_control);

    // 4. RECORD
    let mut seq: u16 = 65_400; // wraps during the test
    let mut ts: u32 = u32::MAX - 100_000; // wraps too
    let r = rt.send("RECORD", &uri, &[("Range", "npt=0-".into()), ("RTP-Info", format!("seq={seq};rtptime={ts}"))], b"");
    check_status(r.status, expect_status);

    // 5. metadata, volume, artwork, progress
    rt.send("SET_PARAMETER", &uri, &[("Content-Type", "text/parameters".into())], b"volume: -11.123456\r\n");
    let mut meta = dmap_item(b"minm", title.as_bytes());
    meta.extend(dmap_item(b"asar", artist.as_bytes()));
    meta.extend(dmap_item(b"asal", album.as_bytes()));
    meta.extend(dmap_item(b"astm", &(((if wav_pcm.is_some() { song_len } else { seconds }) * 1000.0) as u32).to_be_bytes()));
    if wav_pcm.is_some() {
        meta.extend(dmap_item(b"caps", &[1]));
    }
    rt.send("SET_PARAMETER", &uri, &[("Content-Type", "application/x-dmap-tagged".into())], &dmap_item(b"mlit", &meta));
    rt.send("SET_PARAMETER", &uri, &[("Content-Type", "image/jpeg".into())], &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0xFF, 0xD9]);
    // progress: start / current / end RTP time. start = the RTP time of song
    // position 0, so the first sample sits at `start_sec` into the song.
    let p_start = ts.wrapping_sub((start_sec * RATE as f64) as u32);
    let p_end = p_start.wrapping_add((song_len * RATE as f64) as u32);
    let progress_msg = format!("progress: {p_start}/{ts}/{p_end}\r\n");
    rt.send("SET_PARAMETER", &uri, &[("Content-Type", "text/parameters".into())], progress_msg.as_bytes());

    // Control thread: answers resend requests. Timing thread: answers requests.
    let sent: Arc<Mutex<HashMap<u16, Vec<u8>>>> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let resends = Arc::new(AtomicU64::new(0));
    let timing_answers = Arc::new(AtomicU64::new(0));
    {
        let (sent, stop, resends) = (sent.clone(), stop.clone(), resends.clone());
        let control = control.try_clone().unwrap();
        control.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            while !stop.load(Relaxed) {
                if let Ok((n, from)) = control.recv_from(&mut b) {
                    if n >= 8 && b[1] == 0xD5 {
                        let first = u16::from_be_bytes([b[4], b[5]]);
                        let count = u16::from_be_bytes([b[6], b[7]]);
                        for i in 0..count {
                            let s = first.wrapping_add(i);
                            if let Some(p) = sent.lock().unwrap().get(&s) {
                                let mut out = vec![0x80, 0xD6, 0, 1];
                                out.extend_from_slice(p);
                                let _ = control.send_to(&out, from);
                                resends.fetch_add(1, Relaxed);
                            }
                        }
                    }
                }
            }
        });
    }
    {
        let (stop, answers) = (stop.clone(), timing_answers.clone());
        timing.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            while !stop.load(Relaxed) {
                if let Ok((n, from)) = timing.recv_from(&mut b) {
                    if n >= 32 && b[1] == 0xD2 {
                        let mut r = [0u8; 32];
                        r[0] = 0x80;
                        r[1] = 0xD3;
                        r[2..4].copy_from_slice(&b[2..4]);
                        r[8..16].copy_from_slice(&b[24..32]);
                        r[16..24].copy_from_slice(&ntp_now().to_be_bytes());
                        r[24..32].copy_from_slice(&ntp_now().to_be_bytes());
                        let _ = timing.send_to(&r, from);
                        answers.fetch_add(1, Relaxed);
                    }
                }
            }
        });
    }

    // 6. Audio: 440 Hz left, 660 Hz right. Every 50th packet is held back
    //    (only sent on resend request); every 37th pair is swapped.
    let audio = UdpSocket::bind(any).unwrap();
    let cipher = PacketCipher::new(key, iv);
    let mut reference = if wav_pcm.is_none() { Some(WavWriter::create(&expected, RATE, 2).expect("expected.wav")) } else { None };
    let packets = (seconds * RATE as f64 / FRAME as f64).ceil() as usize;
    let ssrc = u32::from_be_bytes(rand_bytes::<4>());
    let start = Instant::now();
    let mut held: Option<Vec<u8>> = None;
    let mut withheld = 0;
    let mut n_frame: u64 = 0;
    for i in 0..packets {
        let mut pcm = Vec::with_capacity(FRAME * 2);
        for _ in 0..FRAME {
            if let Some(w) = &wav_pcm {
                let k = n_frame as usize * 2;
                pcm.push(w.get(k).copied().unwrap_or(0));
                pcm.push(w.get(k + 1).copied().unwrap_or(0));
            } else {
                let t = n_frame as f64 / RATE as f64;
                pcm.push(((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 9000.0) as i16);
                pcm.push(((2.0 * std::f64::consts::PI * 660.0 * t).sin() * 9000.0) as i16);
            }
            n_frame += 1;
        }
        if let Some(r) = &mut reference {
            r.write(&pcm).unwrap();
        }
        let mut payload = encode_uncompressed_stereo(&pcm, FRAME);
        let whole = payload.len() / 16 * 16;
        cipher.encrypt(&mut payload[..whole]);
        let mut pkt = vec![0x80, if i == 0 { 0xE0 } else { 0x60 }];
        pkt.extend_from_slice(&seq.to_be_bytes());
        pkt.extend_from_slice(&ts.to_be_bytes());
        pkt.extend_from_slice(&ssrc.to_be_bytes());
        pkt.extend_from_slice(&payload);
        sent.lock().unwrap().insert(seq, pkt.clone());

        let tail = i + 3 >= packets; // a real sender keeps going; the test must not end on a gap
        if i % 50 == 25 && !tail {
            withheld += 1; // only reachable through a resend request
        } else if i % 37 == 10 && !tail {
            held = Some(pkt); // send after the next one: reordering
        } else {
            audio.send_to(&pkt, audio_dst).unwrap();
            if let Some(h) = held.take() {
                audio.send_to(&h, audio_dst).unwrap();
            }
        }
        if i % 125 == 0 {
            // sync packet once a second
            let mut sync = vec![if i == 0 { 0x90 } else { 0x80 }, 0xD4, 0, 7];
            sync.extend_from_slice(&ts.wrapping_sub(11025).to_be_bytes());
            sync.extend_from_slice(&ntp_now().to_be_bytes());
            sync.extend_from_slice(&ts.to_be_bytes());
            let _ = control.send_to(&sync, control_dst);
        }
        seq = seq.wrapping_add(1);
        ts = ts.wrapping_add(FRAME as u32);
        // Real-time pacing.
        let due = start + Duration::from_secs_f64((i + 1) as f64 * FRAME as f64 / RATE as f64);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
    if let Some(h) = held.take() {
        audio.send_to(&h, audio_dst).unwrap();
    }
    if let Some(r) = reference {
        r.finish().unwrap();
    }
    std::thread::sleep(Duration::from_millis(800)); // let resends finish

    // 7. FLUSH, TEARDOWN
    rt.send("FLUSH", &uri, &[("RTP-Info", format!("seq={seq};rtptime={ts}"))], b"");
    rt.send("TEARDOWN", &uri, &[], b"");
    stop.store(true, Relaxed);

    println!(
        "sent {packets} packets ({withheld} withheld for resend), served {} resends, answered {} timing requests",
        resends.load(Relaxed),
        timing_answers.load(Relaxed)
    );
    if wav_pcm.is_none() {
        println!("reference PCM: {}", expected.display());
    }
    if expect_status != 200 {
        println!("FAIL: everything was accepted, expected {expect_status}");
        std::process::exit(1);
    }
    if failures.is_empty() {
        println!("handshake checks: OK");
    } else {
        for f in &failures {
            println!("FAIL: {f}");
        }
        std::process::exit(1);
    }
}
