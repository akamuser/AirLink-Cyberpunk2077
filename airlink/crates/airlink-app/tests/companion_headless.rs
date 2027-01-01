//! The companion core without a window or tray: real settings files in a temp
//! folder, real pipe (unique name), loopback AirPlay receiver, mDNS off, no PC
//! media watcher. Nothing is shown on screen and no firewall prompt can appear
//! (everything listens on loopback only).

use airlink_app::bridge::BridgeTiming;
use airlink_app::companion::{Companion, Options};
use airlink_app::pipe::{self, LineReader};
use airlink_proto::{self as proto, ClientMsg};
use airlink_raop::mdns::Backend;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn unique(tag: &str) -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{tag}-{}-{n}", std::process::id())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Rig {
    comp: Arc<Companion>,
    exited: Receiver<bool>,
    shown: Arc<AtomicUsize>,
    pipe: String,
    dir: std::path::PathBuf,
}

fn rig(tag: &str, ms: u64, seed_config: Option<&str>) -> Rig {
    let dir = std::env::temp_dir().join(unique(&format!("airlink-comp-{tag}")));
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(c) = seed_config {
        std::fs::write(dir.join("airlink-config.json"), c).unwrap();
    }
    let (tx, exited) = channel();
    let shown = Arc::new(AtomicUsize::new(0));
    let s2 = shown.clone();
    let pipe = format!(r"\\.\pipe\airlink-{}", unique(tag));
    let mut o = Options::defaults(Box::new(move |ok| {
        let _ = tx.send(ok);
    }));
    o.data_dir = dir.clone();
    o.pipe_name = pipe.clone();
    o.timing = BridgeTiming { silence: Duration::from_millis(ms), reconnect: Duration::from_millis(ms) };
    o.pc = false;
    o.local_audio = false; // tests never open the sound device
    o.lua_dir = Some(dir.join("lua"));
    o.loopback = true;
    o.mdns = Backend::Off;
    o.port = Some(free_port());
    o.stream_port = Some(0);
    o.show_window = Arc::new(move || {
        s2.fetch_add(1, SeqCst);
    });
    Rig { comp: Companion::start(o).expect("start"), exited, shown, pipe, dir }
}

fn wait(secs: u64, f: impl Fn() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    f()
}

fn read_lines(conn: &Arc<pipe::PipeConn>) -> Arc<Mutex<Vec<String>>> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let (c, l) = (conn.clone(), lines.clone());
    std::thread::spawn(move || {
        let mut lr = LineReader::default();
        let mut b = [0u8; 4096];
        while let Ok(n) = c.read(&mut b) {
            if n == 0 {
                break;
            }
            for line in lr.feed(&b[..n]).unwrap_or_default() {
                l.lock().unwrap().push(line);
            }
        }
    });
    lines
}

fn send(c: &Arc<pipe::PipeConn>, m: &ClientMsg) {
    c.write_line(&proto::to_line(m)).unwrap();
}

#[test]
fn migration_ipc_commands_and_bridge_loss_shutdown() {
    let r = rig(
        "full",
        400,
        Some(r#"{"mode":"open","password":"legacy","allow":[{"label":"Old phone","mac":"AA-BB-CC-DD-EE-01","name_pattern":null,"added":""}]}"#),
    );
    // Migration: mode and password come from the old access config, the list stays.
    let st: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(r.dir.join("settings.json")).unwrap()).unwrap();
    assert_eq!((st["mode"].as_str(), st["password"].as_str(), st["version"].as_u64()), (Some("open"), Some("legacy"), Some(1)));
    assert_eq!(r.comp.ctl.access().password().as_deref(), Some("legacy"));
    assert_eq!(r.comp.ctl.access().config().allow.len(), 1);
    assert!(r.comp.first_run);

    let c = pipe::connect(&r.pipe, Duration::from_secs(3)).unwrap();
    let lines = read_lines(&c);
    send(&c, &ClientMsg::Hello { ver: 1, pid: Some(777) });
    send(&c, &ClientMsg::Ping);
    assert!(wait(3, || lines.lock().unwrap().iter().any(|l| l == r#"{"t":"pong"}"#)), "{:?}", lines.lock().unwrap());
    assert!(lines.lock().unwrap().iter().any(|l| l.contains("\"t\":\"hello\"") && l.contains("\"name\":\"Night City Radio\"")), "hello with the receiver name");
    assert_eq!(r.comp.bridge_status().text(), "Game bridge: connected (game pid 777)");

    // Live password change over the pipe: settings.json has it, the access config file does not.
    send(&c, &ClientMsg::Set { key: "password".into(), value: serde_json::json!("fresh pw") });
    assert!(wait(3, || r.comp.ctl.access().password().as_deref() == Some("fresh pw")));
    assert!(std::fs::read_to_string(r.dir.join("settings.json")).unwrap().contains("fresh pw"));
    send(&c, &ClientMsg::Set { key: "mode".into(), value: serde_json::json!("allowlist") });
    assert!(wait(3, || r.comp.ctl.view().mode == airlink_raop::access::Mode::AllowListOnly));
    assert!(!std::fs::read_to_string(r.dir.join("airlink-config.json")).unwrap().contains("fresh pw"), "password stays out of the access config");
    send(&c, &ClientMsg::ListEdit { list: "block".into(), op: proto::ListOp::Add, entry: proto::ListEntry { label: "Bad".into(), mac: Some("11:22:33:44:55:66".into()), name_pattern: None } });
    assert!(wait(3, || r.comp.ctl.access().config().block.len() == 1));
    send(&c, &ClientMsg::Show);
    assert!(wait(3, || r.shown.load(SeqCst) == 1));
    send(&c, &ClientMsg::Set { key: "nonsense".into(), value: serde_json::json!(1) });
    assert!(wait(3, || lines.lock().unwrap().iter().any(|l| l.contains("unknown setting"))));

    // The bridge goes away and does not come back: shutdown within grace + the 2 s budget.
    let t0 = Instant::now();
    c.close();
    drop(c);
    let ok = r.exited.recv_timeout(Duration::from_secs(8)).expect("the app must shut down");
    let took = t0.elapsed();
    assert!(ok, "clean shutdown");
    assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(4), "{took:?}");
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn local_audio_setting_by_pipe_and_by_lua_command_and_game_freshness() {
    let r = rig("local", 3000, None);
    let lua = r.dir.join("lua");
    // Default is auto and is shown to Lua.
    assert_eq!(r.comp.ctl.view().local_audio, proto::LocalAudio::Auto);
    assert!(wait(3, || std::fs::read_to_string(lua.join("state.json")).is_ok_and(|t| t.contains("\"local_audio\":\"auto\""))));
    // By the pipe.
    let c = pipe::connect(&r.pipe, Duration::from_secs(3)).unwrap();
    let lines = read_lines(&c);
    send(&c, &ClientMsg::Hello { ver: 1, pid: Some(1) });
    send(&c, &ClientMsg::Set { key: "local_audio".into(), value: serde_json::json!("always") });
    assert!(wait(3, || r.comp.ctl.view().local_audio == proto::LocalAudio::Always));
    assert!(wait(3, || std::fs::read_to_string(r.dir.join("settings.json")).unwrap().contains("\"local_audio\": \"always\"")));
    send(&c, &ClientMsg::Set { key: "local_audio".into(), value: serde_json::json!("loud") });
    assert!(wait(3, || lines.lock().unwrap().iter().any(|l| l.contains("unknown local_audio"))));
    assert_eq!(r.comp.ctl.view().local_audio, proto::LocalAudio::Always, "a bad value changes nothing");
    // By cmd.jsonl from the Lua mod.
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(lua.join("cmd.jsonl")).unwrap();
    std::io::Write::write_all(&mut f, b"{\"t\":\"set_local_audio\",\"mode\":\"never\"}\n{\"t\":\"set_local_audio\",\"mode\":\"sideways\"}\n").unwrap();
    drop(f);
    assert!(wait(3, || r.comp.ctl.view().local_audio == proto::LocalAudio::Never));
    assert!(wait(3, || std::fs::read_to_string(r.dir.join("settings.json")).unwrap().contains("\"local_audio\": \"never\"")));
    assert!(wait(3, || std::fs::read_to_string(lua.join("state.json")).is_ok_and(|t| t.contains("\"local_audio\":\"never\""))));
    // game.json: nothing seen yet, then a fresh write is seen, and a tuned command refreshes it too.
    assert!(r.comp.game_fresh().is_none());
    std::fs::write(lua.join("game.json"), r#"{"in_vehicle":true,"tuned":false,"radio_volume":40,"master_volume":50}"#).unwrap();
    assert!(wait(3, || r.comp.game_fresh().is_some_and(|g| g.in_vehicle && !g.tuned && g.radio_volume == 40.0)));
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(lua.join("cmd.jsonl")).unwrap();
    std::io::Write::write_all(&mut f, b"{\"t\":\"tuned\",\"on\":true}\n").unwrap();
    drop(f);
    assert!(wait(3, || r.comp.game_fresh().is_some_and(|g| g.tuned)));
    r.comp.gate.request("cleanup");
    let _ = r.exited.recv_timeout(Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn quit_request_shuts_down_cleanly_within_two_seconds() {
    let r = rig("quit", 3000, None);
    let t0 = Instant::now();
    r.comp.gate.request("test quit");
    let ok = r.exited.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(ok && t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    // A second request changes nothing.
    r.comp.gate.request("again");
    assert!(r.exited.recv_timeout(Duration::from_millis(300)).is_err());
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn quitting_ends_the_phones_connection_and_the_receiver_stays_off() {
    use std::io::{Read, Write};
    let r = rig("phone", 3000, Some(r#"{"mode":"open"}"#));
    r.comp.start_receiver();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], r.comp.ctl.port()));
    let mut phone = std::net::TcpStream::connect(addr).unwrap();
    phone.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // An answer first: a connection that was not taken yet may end in either way.
    phone.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n").unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        let mut b = [0; 256];
        let n = phone.read(&mut b).unwrap();
        assert!(n > 0, "closed too early");
        answer.extend_from_slice(&b[..n]);
    }
    r.comp.gate.request("test quit");
    assert_eq!(phone.read(&mut [0; 8]).unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    assert!(r.exited.recv_timeout(Duration::from_secs(5)).unwrap());
    r.comp.game_window(true);
    r.comp.start_receiver();
    assert!(std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn a_bridge_that_never_connected_never_closes_the_app() {
    let r = rig("never", 200, None);
    assert!(r.exited.recv_timeout(Duration::from_millis(1200)).is_err());
    assert_eq!(r.comp.bridge_status().text(), "Game bridge: not connected yet");
    r.comp.gate.request("cleanup");
    let _ = r.exited.recv_timeout(Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&r.dir);
}

/// A fresh install uses PC music: nothing listens on the network (no Windows Firewall prompt). Picking
/// the iPhone in the CET menu (`set_follow`) starts the AirPlay receiver and is saved.
#[test]
fn pc_source_by_default_and_the_receiver_starts_when_the_iphone_is_picked() {
    let r = rig("source", 5_000, None);
    let lua = r.dir.join("lua");
    let state = || std::fs::read_to_string(lua.join("state.json")).unwrap_or_default();
    assert!(wait(10, || state().contains("\"follow\":\"pc\"")), "fresh settings: PC source: {}", state());
    assert!(!r.comp.receiver_running(), "no receiver with PC music");
    assert!(state().contains("\"receiver\":false"), "{}", state());
    std::fs::create_dir_all(&lua).unwrap();
    std::fs::write(lua.join("cmd.jsonl"), b"{\"t\":\"set_follow\",\"follow\":\"airplay\"}\n").unwrap();
    assert!(wait(10, || r.comp.receiver_running()), "the receiver did not start after picking the iPhone");
    assert!(wait(10, || state().contains("\"follow\":\"airplay\"") && state().contains("\"receiver\":true")), "{}", state());
    let settings = || std::fs::read_to_string(r.dir.join("settings.json")).unwrap_or_default();
    assert!(wait(10, || settings().contains("\"airplay\"")), "the source is saved: {}", settings());
    r.comp.gate.request("test end");
    let _ = r.exited.recv_timeout(Duration::from_secs(5));
}

/// A 16-bit stereo WAV of `ms` milliseconds of a quiet tone.
fn tone_wav(path: &std::path::Path, ms: u32) {
    let rate = 44_100u32;
    let frames = rate * ms / 1000;
    let mut data = Vec::new();
    for i in 0..frames {
        let v = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 3000.0) as i16;
        data.extend_from_slice(&v.to_le_bytes());
        data.extend_from_slice(&v.to_le_bytes());
    }
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    for v in [16u32.to_le_bytes(), [1, 0, 2, 0], rate.to_le_bytes(), (rate * 4).to_le_bytes(), [4, 0, 16, 0]] {
        b.extend_from_slice(&v);
    }
    b.extend_from_slice(b"data");
    b.extend_from_slice(&(data.len() as u32).to_le_bytes());
    b.extend_from_slice(&data);
    std::fs::write(path, b).unwrap();
}

/// The music-folder source from the CET menu: pick a folder and the source, tune in, and the song is
/// "now playing" in state.json (title from the file name); radio off pauses it. No receiver starts.
#[test]
fn music_folder_source_plays_while_tuned() {
    let r = rig("folder", 5_000, None);
    let music = r.dir.join("music");
    std::fs::create_dir_all(&music).unwrap();
    tone_wav(&music.join("Night Artist - Folder Song.wav"), 20_000);
    let lua = r.dir.join("lua");
    std::fs::create_dir_all(&lua).unwrap();
    let state = || std::fs::read_to_string(lua.join("state.json")).unwrap_or_default();
    let cmd = |line: &str| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(lua.join("cmd.jsonl")).unwrap();
        writeln!(f, "{line}").unwrap();
    };
    let path = music.display().to_string().replace('\\', "\\\\");
    cmd(&format!(r#"{{"t":"set_music_folder","path":"{path}"}}"#));
    cmd(r#"{"t":"set_follow","follow":"folder"}"#);
    assert!(wait(10, || state().contains("\"folder_note\":\"1 song\"") && state().contains("\"follow\":\"folder\"")), "{}", state());
    assert!(!state().contains("Folder Song"), "nothing plays before the radio is on");
    cmd(r#"{"t":"tuned","on":true}"#);
    assert!(wait(10, || state().contains("Folder Song") && state().contains("Night Artist") && state().contains("\"playing\":true")), "{}", state());
    cmd(r#"{"t":"tuned","on":false}"#);
    assert!(wait(10, || state().contains("\"playing\":false")), "radio off pauses the folder: {}", state());
    assert!(!r.comp.receiver_running(), "the folder source needs no network receiver");
    let settings = || std::fs::read_to_string(r.dir.join("settings.json")).unwrap_or_default();
    assert!(wait(10, || settings().contains("\"follow\": \"folder\"") && settings().contains("music")), "source and folder are saved: {}", settings());
    r.comp.gate.request("test end");
    let _ = r.exited.recv_timeout(Duration::from_secs(5));
}
