//! Loads the real DLL with LoadLibraryW in a separate host process (like CET's ASI loader would).
//! Headless: every process is started with CREATE_NO_WINDOW.

use airlink_app::pipe::{self, LineReader};
use airlink_proto::{self as proto, ClientMsg};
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
        .stdin(Stdio::null())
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
