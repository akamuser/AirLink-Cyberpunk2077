//! Closing the server the way AirLink does when the game quits (loopback only).

use airlink_raop::access::{Access, AccessConfig, ApprovalAnswer, FixedApprover, Mode, PeerLookup};
use airlink_raop::dump::Dump;
use airlink_raop::rtp::PcmSink;
use airlink_raop::rtsp::transport_param;
use airlink_raop::server::{Config, Events, Server, SessionInfo};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct NoLookup;
impl PeerLookup for NoLookup {
    fn mac(&self, _: SocketAddr) -> Option<String> {
        None
    }
    fn host(&self, _: SocketAddr) -> Option<String> {
        None
    }
}

struct Silent;
impl PcmSink for Silent {
    fn pcm(&mut self, _: &[i16]) {}
}

struct Ended(Mutex<Sender<()>>);
impl Events for Ended {
    fn open_sink(&self, _: &SessionInfo) -> Box<dyn PcmSink> {
        Box::new(Silent)
    }
    fn session_end(&self, _: &SessionInfo) {
        let _ = self.0.lock().unwrap().send(());
    }
}

/// One request; returns the Transport header of the 200 answer.
fn ask(c: &mut TcpStream, head: &str, body: &str) -> String {
    write!(c, "{head}\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut transport = String::new();
    for (i, l) in BufReader::with_capacity(1, c).lines().map(|l| l.unwrap()).enumerate() {
        assert!(i > 0 || l.contains(" 200 "), "{head}: {l}");
        if l.is_empty() {
            break;
        }
        if let Some(t) = l.strip_prefix("Transport: ") {
            transport = t.into();
        }
    }
    transport
}

#[test]
fn close_ends_every_connection_and_refuses_new_ones() {
    let dir = std::env::temp_dir().join(format!("airlink-close-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (tx, ended) = channel();
    let access = Access::new(
        AccessConfig { mode: Mode::Open, ..Default::default() },
        None,
        Arc::new(FixedApprover { answer: ApprovalAnswer::Once, delay: Duration::ZERO }),
        Arc::new(NoLookup),
    );
    let cfg = Config { name: "Test".into(), mac: [2; 6], shared_port: Default::default() };
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let srv = Server::bind(free, true, cfg, Dump::open(&dir).unwrap(), Arc::new(Ended(Mutex::new(tx))), Arc::new(access)).unwrap();
    let (port, closer) = (srv.port, srv.closer());
    let serving = std::thread::spawn(move || srv.serve());

    // A playing phone, one that only connected (over IPv6), and one that left before.
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut phone = TcpStream::connect(v4).unwrap();
    ask(&mut phone, "ANNOUNCE rtsp://x/1 RTSP/1.0\r\nContent-Type: application/sdp", "v=0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 L16/44100/2\r\n");
    let t = ask(&mut phone, "SETUP rtsp://x/1 RTSP/1.0\r\nTransport: RTP/AVP/UDP;unicast;mode=record;control_port=9;timing_port=9", "");
    let audio_port: u16 = transport_param(&t, "server_port").unwrap().parse().unwrap();
    let mut idle = TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).unwrap();
    ask(&mut idle, "OPTIONS * RTSP/1.0", "");
    let mut left = TcpStream::connect(v4).unwrap();
    ask(&mut left, "OPTIONS * RTSP/1.0", "");
    left.shutdown(std::net::Shutdown::Write).unwrap();
    left.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(left.read(&mut [0; 8]).unwrap(), 0, "a phone that hangs up is let go while the server runs");
    assert!(ended.try_recv().is_err());

    let t0 = Instant::now();
    let watch = std::thread::spawn(move || {
        phone.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let r = phone.read(&mut [0; 8]);
        (r.unwrap_err().kind(), t0.elapsed(), phone)
    });
    closer.close();
    let closed = t0.elapsed();
    let (end, seen, phone) = watch.join().unwrap();
    println!("the phone saw the end after {seen:?}, close() took {closed:?}");
    assert_eq!(end, ErrorKind::ConnectionReset, "a reset, not an orderly end (FIN)");
    assert!(seen < Duration::from_millis(200) && closed < Duration::from_millis(200), "{seen:?} {closed:?}");
    idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(idle.read(&mut [0; 8]).unwrap_err().kind(), ErrorKind::ConnectionReset);
    serving.join().unwrap(); // both listeners are gone
    for a in [v4, SocketAddr::from((Ipv6Addr::LOCALHOST, port))] {
        assert!(TcpStream::connect_timeout(&a, Duration::from_millis(500)).is_err(), "{a} must refuse");
    }
    UdpSocket::bind((Ipv4Addr::LOCALHOST, audio_port)).expect("the audio port is free again");
    drop(phone);
    ended.recv_timeout(Duration::from_secs(3)).expect("the app hears that the session ended");
    closer.close(); // a second time does nothing
    let _ = std::fs::remove_dir_all(&dir);
}
