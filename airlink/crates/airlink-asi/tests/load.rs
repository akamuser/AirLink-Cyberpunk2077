//! Loads the real DLL with LoadLibraryW in a separate host process (like CET's ASI loader would).
//! Headless: every process is started with CREATE_NO_WINDOW.

use airlink_app::pipe::{self, LineReader};
use airlink_proto::{self as proto, ClientMsg};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};



const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn temp(tag: &str) -> PathBuf {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let d = std::env::temp_dir().join(format!("airlink-asi-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The built cdylib sits next to the helper bins. `cargo test` does not build a cdylib for the
/// test itself, so build it here (a no-op when it is fresh).
fn dll_source() -> PathBuf {
    static BUILD: std::sync::Once = std::sync::Once::new();
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = Command::new(cargo)
            .args(["build", "-j", "4", "-p", "airlink-asi", "--lib"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .expect("run cargo build");
        assert!(st.success(), "cargo build -p airlink-asi --lib failed");
    });
    let host = PathBuf::from(env!("CARGO_BIN_EXE_asi-host"));
    host.with_file_name("airlink_asi.dll")
}

fn wait_for(secs: u64, f: impl Fn() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    f()
}

fn start_host_env(dir: &Path, pipe: &str, envs: &[(&str, String)]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_asi-host"))
        .arg(dir.join("AirLink.asi"))
        .arg("600")
        .arg(dir.join("host.txt"))
        .env("AIRLINK_PIPE", pipe)
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn asi-host")
}

fn unique_pipe(tag: &str) -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!(r"\\.\pipe\airlink-asi-test-{tag}-{}-{n}", std::process::id())
}

struct Server {
    _srv: pipe::PipeServer,
    msgs: Arc<Mutex<Vec<ClientMsg>>>,
    conns: Arc<AtomicUsize>,
}

/// A pipe server like AirLink's: answers pings, records everything; drops the FIRST connection
/// after it saw a ping, to exercise the reconnect.
fn serve(name: &str, drop_first: bool) -> Server {
    let msgs = Arc::new(Mutex::new(Vec::new()));
    let conns = Arc::new(AtomicUsize::new(0));
    let (m2, c2) = (msgs.clone(), conns.clone());
    let srv = pipe::serve(
        name,
        Arc::new(move |conn| {
            let nth = c2.fetch_add(1, SeqCst) + 1;
            let mut lr = LineReader::default();
            let mut buf = [0u8; 1024];
            while let Ok(n) = conn.read(&mut buf) {
                if n == 0 {
                    break;
                }
                for l in lr.feed(&buf[..n]).unwrap_or_default() {
                    let Ok(m) = proto::parse_client(&l) else { continue };
                    if m == ClientMsg::Ping {
                        let _ = conn.write_line(&proto::to_line(&proto::ServerMsg::Pong));
                    }
                    let is_ping = m == ClientMsg::Ping;
                    m2.lock().unwrap().push(m);
                    if drop_first && nth == 1 && is_ping {
                        return; // closes the connection
                    }
                }
            }
        }),
    )
    .expect("serve");
    Server { _srv: srv, msgs, conns }
}

/// AirLink runs inside the host process: no second process, the file IPC writes state.json into the
/// CET mod folder next to the DLL, and the DLL's heartbeat reaches the in-process pipe server.
#[test]
fn airlink_runs_inside_the_host_process() {
    let dir = temp("inproc");
    std::fs::copy(dll_source(), dir.join("AirLink.asi")).unwrap();
    let lua = dir.join("cyber_engine_tweaks").join("mods").join("AirLink");
    std::fs::create_dir_all(&lua).unwrap();
    let data = dir.join("data");
    let name = unique_pipe("inproc");
    let instance = format!("Local\\AirLink-asi-test-{}", std::process::id());
    let mut host = start_host_env(
        &dir,
        &name,
        &[("AIRLINK_INPROC_TEST", "1".into()), ("AIRLINK_DATA_DIR", data.display().to_string()), ("AIRLINK_INSTANCE", instance)],
    );
    let host_pid = host.id();

    // state.json comes from inside the host.
    let state = lua.join("state.json");
    assert!(wait_for(30, || state.exists()), "no state.json from the in-process AirLink");
    let log = dir.join("AirLink-asi.log");
    assert!(wait_for(10, || std::fs::read_to_string(&log).is_ok_and(|l| l.contains("pipe: connected"))), "the heartbeat did not reach the in-process pipe");
    let txt = std::fs::read_to_string(&log).unwrap();
    assert!(txt.contains("AirLink started inside the game"), "{txt}");
    assert!(!txt.contains("AirLink.exe"), "nothing about a separate AirLink.exe: {txt}");
    // The companion's own log went to the data dir and names the host pid.
    let companion_log = || -> String {
        std::fs::read_dir(data.join("logs")).map(|rd| rd.filter_map(|e| e.ok()).map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).collect()).unwrap_or_default()
    };
    let all = companion_log();
    assert!(all.contains(&format!("inside the game (pid {host_pid})")), "{all}");
    // A command from the Lua mod reaches the in-process AirLink.
    std::fs::write(lua.join("cmd.jsonl"), b"{\"t\":\"tuned\",\"on\":true}\n").unwrap();
    assert!(wait_for(10, || companion_log().to_lowercase().contains("command tuned on")), "the Lua command was not read: {}", companion_log());
    assert!(host.try_wait().unwrap().is_none(), "the host must keep running");
    host.kill().unwrap();
    let _ = host.wait();
}

/// An AirLink started by hand holds the single-instance mutex: nothing starts inside the host, and the
/// heartbeat goes to that AirLink's pipe (here a test server) so it stays tied to the game.
#[test]
fn another_running_airlink_is_used_instead() {
    let dir = temp("other");
    std::fs::copy(dll_source(), dir.join("AirLink.asi")).unwrap();
    let lua = dir.join("cyber_engine_tweaks").join("mods").join("AirLink");
    std::fs::create_dir_all(&lua).unwrap();
    let instance = format!("Local\\AirLink-asi-test-other-{}", std::process::id());
    let _held = airlink_app::runtime::SingleInstance::acquire(&instance).unwrap().expect("test mutex");
    let name = unique_pipe("other");
    let server = serve(&name, true);
    let mut host = start_host_env(
        &dir,
        &name,
        &[("AIRLINK_INPROC_TEST", "1".into()), ("AIRLINK_DATA_DIR", dir.join("data").display().to_string()), ("AIRLINK_INSTANCE", instance)],
    );
    let host_pid = host.id();
    assert!(wait_for(15, || server.msgs.lock().unwrap().iter().any(|m| matches!(m, ClientMsg::Hello { pid: Some(p), .. } if *p == host_pid))), "no hello");
    assert!(wait_for(10, || server.conns.load(SeqCst) >= 2), "no reconnect after the pipe dropped");
    assert!(wait_for(10, || server.msgs.lock().unwrap().iter().filter(|m| **m == ClientMsg::Ping).count() >= 3), "too few pings");
    let txt = std::fs::read_to_string(dir.join("AirLink-asi.log")).unwrap();
    assert!(txt.contains("another AirLink is already running"), "{txt}");
    assert!(!lua.join("state.json").exists(), "no second AirLink may start");
    assert!(host.try_wait().unwrap().is_none(), "the host must keep running");
    host.kill().unwrap();
    let _ = host.wait();
}

/// A host with a window and the AirPlay receiver on (loopback, not advertised), and a phone with an open
/// audio session on it.
struct Game {
    host: Child,
    phone: TcpStream,
    port: u16,
    data: PathBuf,
}

impl Game {
    fn start(tag: &str) -> Game {
        let dir = temp(tag);
        std::fs::copy(dll_source(), dir.join("AirLink.asi")).unwrap();
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(data.join("settings.json"), format!(r#"{{"version":1,"follow":"airplay","mode":"open","port":{port},"stream_port":65535}}"#)).unwrap();
        let mut host = start_host_env(
            &dir,
            &unique_pipe(tag),
            &[
                ("AIRLINK_INPROC_TEST", "receiver".into()),
                ("AIRLINK_DATA_DIR", data.display().to_string()),
                ("AIRLINK_INSTANCE", format!("Local\\AirLink-asi-test-{tag}-{}", std::process::id())),
            ],
        );
        writeln!(host.stdin.as_mut().unwrap(), "open").unwrap();
        let phone = play(port);
        std::thread::sleep(Duration::from_millis(300)); // the window has been seen
        Game { host, phone, port, data }
    }

    fn tell(&mut self, what: &str) {
        writeln!(self.host.stdin.as_mut().unwrap(), "{what}").unwrap();
    }

    fn log(&self) -> String {
        std::fs::read_dir(self.data.join("logs")).unwrap().map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap()).collect()
    }

    /// Waits until the phone notices the end of its connection; how it ended, and when.
    fn phone_dropped(&mut self) -> (std::io::Result<usize>, Duration) {
        let t0 = Instant::now();
        self.phone.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        (self.phone.read(&mut [0; 16]), t0.elapsed())
    }

    fn refuses(&self) -> bool {
        TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_millis(300)).is_err()
    }

    fn exits_within(&mut self, d: Duration) -> bool {
        let t0 = Instant::now();
        while self.host.try_wait().unwrap().is_none() {
            if t0.elapsed() > d {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("the process ended after {:?}", t0.elapsed());
        true
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        let _ = self.host.kill();
        let _ = self.host.wait();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(self.data.parent().unwrap());
        }
    }
}

/// Connects like a phone and starts an audio session (uncompressed, not encrypted).
fn play(port: u16) -> TcpStream {
    assert!(wait_for(30, || TcpStream::connect(("127.0.0.1", port)).is_ok()), "no receiver");
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let sdp = "v=0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 L16/44100/2\r\n";
    for (head, body) in [("ANNOUNCE rtsp://x/1 RTSP/1.0\r\nContent-Type: application/sdp", sdp), ("SETUP rtsp://x/1 RTSP/1.0\r\nTransport: RTP/AVP/UDP;unicast;mode=record;control_port=9;timing_port=9", "")] {
        write!(s, "{head}\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut b = [0u8; 1024];
        let n = s.read(&mut b).unwrap();
        assert!(b[..n].starts_with(b"RTSP/1.0 200"), "{}", String::from_utf8_lossy(&b[..n]));
    }
    s
}

/// The game's window is gone but its process still runs: the phone is let go and cannot come back.
#[test]
fn the_phone_is_let_go_when_the_games_window_is_gone() {
    let mut g = Game::start("quit");
    g.tell("close");
    let (end, took) = g.phone_dropped();
    println!("window gone: the phone saw {end:?} after {took:?}");
    assert_eq!(end.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    assert!(took < Duration::from_millis(700), "{took:?}");
    assert!(g.refuses());
    assert!(wait_for(2, || g.log().contains("mdns: goodbye")), "{}", g.log());
    assert!(g.host.try_wait().unwrap().is_none(), "the end of the game is the game's business");
    g.tell("exit");
    assert!(g.exits_within(Duration::from_secs(1)), "AirLink must not hold up the exit");
}

/// The game made its window anew: a quick swap goes unnoticed, after a longer one the receiver is back.
#[test]
fn a_new_window_brings_the_receiver_back() {
    let mut g = Game::start("swap");
    g.tell("close");
    g.tell("open");
    std::thread::sleep(Duration::from_millis(600));
    assert!(!g.log().contains("window is gone"), "{}", g.log());
    g.tell("close");
    assert_eq!(g.phone_dropped().0.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    assert!(wait_for(2, || g.log().contains("mdns: goodbye")));
    g.tell("open");
    g.phone = play(g.port);
    // And the next time it works again.
    g.tell("close");
    assert_eq!(g.phone_dropped().0.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    assert!(g.refuses());
}

/// The process ends without any sign before it: Windows closes the phone's connection.
#[test]
fn a_process_that_just_ends_still_drops_the_phone() {
    for how in ["exit", "terminate", "kill"] {
        let mut g = Game::start(how);
        if how == "kill" {
            g.host.kill().unwrap();
        } else {
            g.tell(how);
        }
        let (end, took) = g.phone_dropped();
        println!("{how}: the phone saw {end:?} after {took:?}");
        assert!(took < Duration::from_secs(1), "{how}: {took:?}");
        assert!(g.exits_within(Duration::from_secs(1)), "{how}");
        assert!(g.refuses());
    }
}
