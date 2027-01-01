//! The companion app core (`AirLink.exe`, HANDOFF section 3): everything
//! except the window and the tray, so it can run headless and be tested.
//!
//! [`Companion::start`] builds settings, access control, the local stream, the
//! engine, the AirPlay receiver with its mDNS advertisement, the pipe server,
//! the snapshot publisher and the shutdown gate. The binary adds the window
//! and the tray (`shell.rs`).

use crate::airplay::{BridgeApprover, EngineEvents};
use crate::bridge::{BridgeStatus, BridgeTiming};
use crate::control::{AdvertParams, Controller};
use crate::engine::{self, EngineHandle, EngineOptions};
use crate::fileipc::{self, FileIpc};
use crate::folder::FolderPlayer;
use crate::firewall;
use crate::ipc::{Host, Ipc};
use crate::localaudio::{self, AutoPlayout};
use crate::publish::{Extras, Publisher};
use crate::runtime::{ExitGate, SHUTDOWN_DEADLINE};
use crate::settings::{self, Settings};
use crate::shell::{IconKind, ShellHost, ShellStatus};
use crate::state::{Cmd, Follow, PcControl, SourceKind};
use airlink_proto as proto;
use airlink_raop::access::{Access, AccessConfig, ApprovalAnswer, Entry, SystemLookup};
use airlink_raop::log;
use airlink_raop::mdns::Backend;
use airlink_raop::server::{self, Closer, Config, Server};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Options {
    /// Folder of settings.json, airlink-config.json, lyrics, rtsp, cover (default `%APPDATA%\AirLink`).
    pub data_dir: PathBuf,
    pub pipe_name: String,
    pub timing: BridgeTiming,
    pub exit_on_bridge_loss: bool,
    pub pc: bool,
    pub airplay: bool,
    pub loopback: bool,
    /// Play the AirPlay audio on this PC's output (the `local_audio` setting decides when). Tests turn it off.
    pub local_audio: bool,
    pub mdns: Backend,
    /// Overrides the settings file for this run (not saved).
    pub port: Option<u16>,
    pub stream_port: Option<u16>,
    /// The CET Lua mod folder for the file IPC (`state.json`, `cmd.jsonl`, `game.json`); `None` = off.
    pub lua_dir: Option<PathBuf>,
    /// Ends the process; called by the exit gate with "clean shutdown finished".
    pub exit: Box<dyn Fn(bool) + Send + Sync>,
    /// Brings the window up (tray / second start / pipe `show`).
    pub show_window: Arc<dyn Fn() + Send + Sync>,
}

impl Options {
    pub fn defaults(exit: Box<dyn Fn(bool) + Send + Sync>) -> Self {
        Self {
            data_dir: settings::data_dir(),
            pipe_name: proto::PIPE_NAME.to_string(),
            timing: BridgeTiming::default(),
            exit_on_bridge_loss: true,
            pc: true,
            airplay: true,
            loopback: false,
            local_audio: true,
            mdns: Backend::Auto,
            port: None,
            stream_port: None,
            lua_dir: None,
            exit,
            show_window: Arc::new(|| {}),
        }
    }
}

pub struct Companion {
    pub eng: Arc<EngineHandle>,
    pub ctl: Arc<Controller>,
    pub gate: Arc<ExitGate>,
    ipc: Arc<Mutex<Option<Arc<Ipc>>>>,
    pub publisher: Arc<Mutex<Publisher>>,
    pub first_run: bool,
    exe: String,
    receiver_bound: AtomicBool,
    firewall: Mutex<firewall::Status>,
    notice: Mutex<Option<(String, String)>>,
    show: Arc<dyn Fn() + Send + Sync>,
    stop: Arc<AtomicBool>,
    file_ipc: Mutex<Option<FileIpc>>,
    local_runner: Arc<Mutex<Option<localaudio::Runner>>>,
    /// What the AirPlay receiver needs; taken when it starts. It starts only while the music source is
    /// not "PC": with PC music nothing listens on the network, so Windows Firewall never asks.
    receiver: Mutex<Option<ReceiverCtx>>,
    /// The running receiver, with what it needs to start again.
    running: RunningSlot,
    /// See [`Companion::game_window`]; no receiver starts meanwhile.
    window_gone: AtomicBool,
    /// The music-folder source (plays only while the source is the folder and the radio is tuned).
    folder: FolderPlayer,
    /// The music source as last applied (the engine's snapshot follows a moment later).
    follow: Mutex<Follow>,
    /// The iPhone's event sink: knows when a connected phone sends no audio.
    phone: Arc<EngineEvents>,
    /// Audio and sync on one port (read by the receiver whenever a phone connects).
    shared_port: Arc<AtomicBool>,
}

type RunningSlot = Arc<Mutex<Option<(Closer, ReceiverCtx)>>>;

struct ReceiverCtx {
    port: u16,
    loopback: bool,
    mac: [u8; 6],
    dump_dir: PathBuf,
    events: Arc<EngineEvents>,
    access: Arc<Access>,
}

impl Companion {
    pub fn start(o: Options) -> Result<Arc<Companion>, String> {
        let t0 = Instant::now();
        let settings_path = o.data_dir.join("settings.json");
        let access_path = o.data_dir.join("airlink-config.json");

        // Settings, migrated once from the old files (nothing is deleted).
        let first_run = !settings_path.exists();
        let (mut st, warn) = Settings::load(&settings_path);
        if let Some(w) = warn {
            log!("settings: WARNING {w}");
        }
        let (mut cfg, warn) = AccessConfig::load(&access_path);
        if let Some(w) = warn {
            log!("access: WARNING {w}");
        }
        if st.migrate_from_access(&cfg) {
            log!("settings: first start with the new format, imported mode and password from {}", access_path.display());
            if let Err(e) = st.save(&settings_path) {
                log!("settings: cannot save {}: {e}", settings_path.display());
            }
        }
        // settings.json is the source of truth for mode and password.
        cfg.mode = st.mode;
        cfg.password = st.password.clone().filter(|p| !p.is_empty());
        log!("settings: {st:?} from {}", settings_path.display());

        let bridge = Arc::new(BridgeApprover::new());
        let access = Arc::new(Access::new(cfg, Some(access_path), bridge.clone(), Arc::new(SystemLookup)));

        let stream_port = o.stream_port.unwrap_or(st.stream_port);
        let stream = if o.airplay && stream_port != u16::MAX {
            let c = airlink_stream::StreamConfig { port: stream_port, target_ms: 150, station_name: Some(st.receiver_name.clone()), ..Default::default() };
            // The CET edition plays the audio itself and does not need the port: a busy port falls
            // back to a free one instead of losing the stream object the local output hangs on.
            match airlink_stream::StreamServer::start(c.clone()).or_else(|e| {
                log!("stream: port {stream_port} unavailable ({e}); using a free port");
                airlink_stream::StreamServer::start(airlink_stream::StreamConfig { port: 0, ..c })
            }) {
                Ok(h) => {
                    log!("stream: {} (buffer 150 ms)", h.local_url());
                    Some(h)
                }
                Err(e) => {
                    log!("stream: could not start ({e}); continuing without it");
                    None
                }
            }
        } else {
            None
        };

        let eng = Arc::new(
            engine::start(EngineOptions {
                lyrics_dir: Some(o.data_dir.join("lyrics")),
                playout_ms: st.playout_ms.unwrap_or(0),
                pc: o.pc,
                follow: st.follow,
                stream: stream.clone(),
                access: o.airplay.then(|| access.clone()),
                service: None,
            })
            .map_err(|e| format!("cannot start the engine: {e}"))?,
        );
        bridge.attach(eng.sender());
        if !st.lyrics_enabled {
            eng.cmd(Cmd::SetLyricsEnabled(false));
        }

        let params = AdvertParams { mac: server::default_mac(), model: "AirLink1,1".into(), ip: None, backend: o.mdns };
        let e2 = eng.clone();
        let ctl = Controller::new(access.clone(), st.receiver_name.clone(), params.clone(), Some(settings_path.clone()), Box::new(move |c| e2.cmd(c)));

        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "AirLink.exe".into());
        let stop = Arc::new(AtomicBool::new(false));
        let publisher = Arc::new(Mutex::new(Publisher::new()));

        // The one shutdown path.
        let (c2, e3) = (ctl.clone(), eng.clone());
        let ipc_slot: Arc<Mutex<Option<Arc<Ipc>>>> = Arc::new(Mutex::new(None));
        let local_slot: Arc<Mutex<Option<localaudio::Runner>>> = Arc::new(Mutex::new(None));
        let running = RunningSlot::default();
        let (i2, s2, l2, r2) = (ipc_slot.clone(), stop.clone(), local_slot.clone(), running.clone());
        let gate = ExitGate::new(
            Box::new(move || {
                s2.store(true, SeqCst);
                if let Some(l) = lock(&l2).take() {
                    l.stop(); // closes the sound device
                }
                close_receiver(&r2, &c2);
                if let Some(i) = lock(&i2).as_ref() {
                    i.stop();
                }
                e3.shutdown();
            }),
            SHUTDOWN_DEADLINE,
            o.exit,
        );

        let me = Arc::new(Companion {
            eng: eng.clone(),
            ctl: ctl.clone(),
            gate: gate.clone(),
            ipc: ipc_slot.clone(),
            publisher: publisher.clone(),
            first_run,
            exe: exe.clone(),
            receiver_bound: AtomicBool::new(false),
            firewall: Mutex::new(firewall::Status::Unknown("not checked yet".into())),
            notice: Mutex::new(None),
            show: o.show_window.clone(),
            stop: stop.clone(),
            file_ipc: Mutex::new(None),
            local_runner: local_slot,
            receiver: Mutex::new(None),
            running,
            window_gone: AtomicBool::new(false),
            follow: Mutex::new(st.follow),
            phone: Arc::new(EngineEvents::new(eng.sender(), stream.clone())),
            shared_port: Arc::new(AtomicBool::new(st.shared_port)),
            folder: FolderPlayer::start(Arc::new(EngineEvents::new(eng.sender(), stream.clone()))),
        });
        me.folder.set_shuffle(st.shuffle);
        match st.music_folder.clone().filter(|p| !p.trim().is_empty()).map(PathBuf::from).or_else(crate::folder::default_dir) {
            Some(d) => me.folder.set_folder(d),
            None => log!("music folder: no folder set and no user Music folder"),
        }

        // AirPlay receiver (not fatal when it cannot start: the PC source still works).
        *lock(&me.firewall) = firewall::Status::Open("not checked (no network receiver)".into());
        if o.airplay {
            let dump_dir = o.data_dir.join("rtsp");
            *lock(&me.receiver) = Some(ReceiverCtx {
                port: o.port.unwrap_or(st.port),
                loopback: o.loopback,
                mac: params.mac,
                dump_dir,
                events: me.phone.clone(),
                access,
            });
            if st.follow.wants_receiver() {
                me.start_receiver();
            } else {
                log!("music source: {}; the AirPlay receiver starts when the source is switched to the iPhone", st.follow.as_str());
            }
        }
        me.apply_follow(st.follow);

        // Pipe server.
        let host = Arc::new(CoreHost { me: Arc::downgrade(&me) });
        let g2 = gate.clone();
        let ipc = match Ipc::start(&o.pipe_name, host, o.timing, o.exit_on_bridge_loss, Arc::new(move || g2.request("the game bridge was lost"))) {
            Ok(i) => {
                log!("ipc: listening on {}", o.pipe_name);
                Some(Arc::new(i))
            }
            Err(e) => {
                log!("ipc: cannot create the pipe {}: {e}", o.pipe_name);
                None
            }
        };
        *lock(&ipc_slot) = ipc;
        spawn_pump(me.clone());
        if let Some(dir) = o.lua_dir.clone() {
            let (w1, w2) = (Arc::downgrade(&me), Arc::downgrade(&me));
            let source = Arc::new(move || match w1.upgrade() {
                Some(m) => {
                    let snap = m.eng.snapshot();
                    let mut st = fileipc::build_state(&snap, Instant::now(), &m.ctl.name(), m.bridge_status(), m.ctl.local().mode().as_str());
                    st.settings.receiver = m.receiver_running();
                    let f = m.folder.status();
                    st.settings.music_folder = f.dir;
                    st.settings.folder_note = f.note;
                    st.settings.shuffle = f.shuffle;
                    st.settings.boost_db = m.ctl.local().boost_db();
                    st.settings.auto_level = m.ctl.local().auto_level();
                    // A paused phone sends no audio either: only say so while it claims to play.
                    let phone_plays = *lock(&m.follow) == Follow::AirPlay && snap.track.as_ref().is_some_and(|t| t.playing);
                    st.settings.phone_no_audio = phone_plays && m.phone.no_audio();
                    st.settings.shared_port = m.shared_port.load(SeqCst);
                    st
                }
                None => Default::default(),
            });
            let on_cmd = Arc::new(move |c: proto::FileCmd| {
                if let Some(m) = w2.upgrade() {
                    apply_file_cmd(&m, c);
                }
            });
            match FileIpc::start(dir.clone(), source, on_cmd, stop.clone()) {
                Ok(f) => {
                    log!("file ipc: {}", dir.display());
                    *lock(&me.file_ipc) = Some(f);
                }
                Err(e) => log!("file ipc: cannot use {}: {e}", dir.display()),
            }
        }
        let auto = AutoPlayout::new(st.playout_ms.is_some());
        ctl.local().set_mode(st.local_audio);
        ctl.local().set_boost_db(st.boost_db);
        ctl.local().set_auto_level(st.auto_level);
        if o.local_audio {
            match stream {
                Some(stream) => {
                    let (w, e) = (Arc::downgrade(&me), eng.clone());
                    let d = localaudio::Deps {
                        shared: ctl.local().clone(),
                        stream,
                        game: Arc::new(move || w.upgrade().and_then(|m| m.game_fresh())),
                        set_playout: Arc::new(move |ms| e.cmd(Cmd::SetPlayoutMs(ms))),
                        auto: auto.clone(),
                    };
                    match localaudio::Runner::start(d) {
                        Ok(r) => *lock(&me.local_runner) = Some(r),
                        Err(e) => log!("local audio: cannot start: {e}"),
                    }
                }
                None => log!("local audio: no audio pipeline (the stream could not start); local audio is off"),
            }
        }
        spawn_settings_sync(me.clone(), st.follow, st.playout_ms.unwrap_or(0), auto);
        log!("companion started in {:.2} s", t0.elapsed().as_secs_f32());
        Ok(me)
    }

    /// Starts the AirPlay receiver and its mDNS advertisement, once (later calls do nothing).
    pub fn start_receiver(&self) {
        // Held until it runs, so that closing it cannot miss a receiver that is just starting.
        let mut running = lock(&self.running);
        if self.stop.load(SeqCst) || self.window_gone.load(SeqCst) {
            return;
        }
        let Some(rc) = lock(&self.receiver).take() else { return };
        let _ = std::fs::create_dir_all(&rc.dump_dir);
        let name = self.ctl.name();
        let (bound_port, closer) = match airlink_raop::dump::Dump::open(&rc.dump_dir) {
            Ok(dump) => match Server::bind(rc.port, rc.loopback, Config { name: name.clone(), mac: rc.mac, shared_port: self.shared_port.clone() }, dump, rc.events.clone(), rc.access.clone()) {
                Ok(srv) => {
                    let port = srv.port;
                    let closer = srv.closer();
                    self.receiver_bound.store(true, SeqCst);
                    self.ctl.start_advert(port);
                    log!("ready: pick {name:?} as the AirPlay speaker on the phone (port {port})");
                    let _ = std::thread::Builder::new().name("rtsp".into()).spawn(move || srv.serve());
                    (port, closer)
                }
                Err(e) => {
                    log!("AirPlay receiver could not start: {e}");
                    return;
                }
            },
            Err(e) => {
                log!("cannot open the RTSP dump in {}: {e}", rc.dump_dir.display());
                return;
            }
        };
        let loopback = rc.loopback;
        *running = Some((closer, rc));
        drop(running);
        // Firewall (read only), then say so once.
        if !loopback {
            let fw = firewall::check(&self.exe, bound_port);
            log!("firewall: {fw:?}");
            if let Some(a) = fw.advice(&self.exe, bound_port) {
                *lock(&self.notice) = Some(("AirLink: Windows Firewall".into(), a.chars().take(240).collect()));
            }
            *lock(&self.firewall) = fw;
        }
    }

    /// The game's window is gone (`false`): let the phone go now, the game process may live on for a
    /// while. It is there again (`true`, the game only made a new one): the receiver starts again.
    pub fn game_window(&self, there: bool) {
        self.window_gone.store(!there, SeqCst);
        if there {
            let f = *lock(&self.follow);
            self.apply_follow(f);
        } else if let Some(rc) = close_receiver(&self.running, &self.ctl) {
            self.receiver_bound.store(false, SeqCst);
            *lock(&self.receiver) = Some(rc);
        }
    }

    /// Puts the parts in step with the music source: the folder player runs only for `folder` (and plays
    /// while the radio is tuned); the AirPlay receiver starts for `airplay` / `auto`.
    pub fn apply_follow(&self, f: Follow) {
        *lock(&self.follow) = f;
        self.folder.set_active(f == Follow::Folder);
        if f == Follow::Folder {
            self.folder.set_playing(self.game_state().tuned);
        }
        if f.wants_receiver() {
            self.start_receiver();
        }
    }

    pub fn folder_status(&self) -> crate::folder::FolderStatus {
        self.folder.status()
    }

    /// Whether the AirPlay receiver is listening.
    pub fn receiver_running(&self) -> bool {
        self.receiver_bound.load(SeqCst)
    }

    pub fn ipc(&self) -> Option<Arc<Ipc>> {
        lock(&self.ipc).clone()
    }

    /// The last `game.json` from the Lua mod (in vehicle, tuned, volumes); default when the file IPC is off.
    pub fn game_state(&self) -> proto::GameState {
        lock(&self.file_ipc).as_ref().map(|f| f.game()).unwrap_or_default()
    }

    /// The game state when `game.json` was updated within [`localaudio::STALE_AFTER`]; `None` when the
    /// game has not been heard from (or the file IPC is off).
    pub fn game_fresh(&self) -> Option<proto::GameState> {
        lock(&self.file_ipc).as_ref().and_then(|f| f.game_fresh(localaudio::STALE_AFTER))
    }

    pub fn bridge_status(&self) -> BridgeStatus {
        self.ipc().map(|i| i.bridge_status()).unwrap_or(BridgeStatus::NotYet)
    }

    pub fn firewall(&self) -> firewall::Status {
        lock(&self.firewall).clone()
    }

    pub fn exe(&self) -> &str {
        &self.exe
    }

    /// Lines for the window's Access section: (text, is a warning).
    pub fn info_lines(&self) -> Vec<(String, bool)> {
        let mut v = vec![(self.bridge_status().text(), false)];
        let fw = self.firewall();
        match fw.advice(&self.exe, self.ctl.port()) {
            Some(a) => v.push((a, true)),
            None => {
                if let firewall::Status::Open(why) = &fw {
                    v.push((format!("Windows Firewall: ok ({why})"), false));
                }
            }
        }
        v
    }
}

/// Ends the phone's session, then tells the network that the receiver is gone.
fn close_receiver(running: &RunningSlot, ctl: &Controller) -> Option<ReceiverCtx> {
    let (closer, rc) = lock(running).take()?;
    // At the same time: the process may end soon.
    std::thread::scope(|s| {
        s.spawn(|| ctl.withdraw());
        closer.close();
    });
    Some(rc)
}

// ----------------------------------------------------------------- the pump

/// Snapshot -> pipe messages, 10 times a second, plus the cover file.
fn spawn_pump(me: Arc<Companion>) {
    let _ = std::thread::Builder::new().name("publish".into()).spawn(move || {
        let mut covers = CoverFiles::new(me.eng_data_dir());
        let mut last_cover = 0u64;
        let mut cover_path: Option<String> = None;
        while !me.stop.load(SeqCst) {
            let snap = me.eng.snapshot();
            let cover = snap.track.as_ref().and_then(|t| t.cover.as_ref());
            match cover {
                Some(c) if c.version != last_cover => {
                    last_cover = c.version;
                    cover_path = covers.write(c.version, &c.bytes);
                }
                None => {
                    last_cover = 0;
                    cover_path = None;
                }
                _ => {}
            }
            let cfg = me.ctl.access().config();
            let to_entry = |e: &Entry| proto::ListEntry { label: e.label.clone(), mac: e.mac.clone(), name_pattern: e.name_pattern.clone() };
            let x = Extras {
                receiver_bound: me.receiver_bound.load(SeqCst),
                port: me.ctl.port(),
                name: me.ctl.name(),
                firewall_ok: me.firewall().ok(),
                cover_path: cover_path.clone(),
                allow: cfg.allow.iter().map(to_entry).collect(),
                block: cfg.block.iter().map(to_entry).collect(),
            };
            let msgs = lock(&me.publisher).step(&snap, &x, Instant::now());
            if let Some(i) = me.ipc() {
                for m in &msgs {
                    i.hub.broadcast(m);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

/// Keeps `follow` and `playout_ms` in settings.json in step with what the window changes.
fn spawn_settings_sync(me: Arc<Companion>, mut follow: Follow, mut playout: i32, auto: Arc<AutoPlayout>) {
    let _ = std::thread::Builder::new().name("settings-sync".into()).spawn(move || {
        while !me.stop.load(SeqCst) {
            std::thread::sleep(Duration::from_secs(1));
            let s = me.eng.snapshot();
            if s.follow != follow {
                follow = s.follow;
                me.ctl.update_settings(|st| st.follow = follow);
            }
            me.apply_follow(follow); // idempotent
            if s.playout_ms != playout {
                playout = s.playout_ms;
                // A value AirLink chose from the render latency is not the user's setting: do not save it.
                if !auto.observe_engine_value(playout) {
                    me.ctl.update_settings(|st| st.playout_ms = Some(playout));
                }
            }
        }
    });
}

impl Companion {
    fn eng_data_dir(&self) -> PathBuf {
        // The settings file's folder.
        self.ctl.settings_dir().unwrap_or_else(settings::data_dir)
    }
}

/// Writes the current cover to `<data>\cover\cover-<n>.jpg|png` (the game loads it by path)
/// and keeps only the latest two files.
pub struct CoverFiles {
    dir: PathBuf,
    written: Vec<PathBuf>,
}

impl CoverFiles {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { dir: data_dir.join("cover"), written: Vec::new() }
    }

    pub fn write(&mut self, version: u64, bytes: &[u8]) -> Option<String> {
        let ext = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) { "png" } else { "jpg" };
        if std::fs::create_dir_all(&self.dir).is_err() {
            return None;
        }
        let p = self.dir.join(format!("cover-{version}.{ext}"));
        if airlink_lyrics::store::atomic_write(&p, bytes).is_err() {
            return None;
        }
        self.written.push(p.clone());
        while self.written.len() > 2 {
            let old = self.written.remove(0);
            let _ = std::fs::remove_file(old);
        }
        Some(p.display().to_string())
    }
}

// --------------------------------------------------------------- IPC commands

struct CoreHost {
    me: std::sync::Weak<Companion>,
}

impl Host for CoreHost {
    fn answer(&self, req_id: u64, a: proto::Answer) {
        let Some(me) = self.me.upgrade() else { return };
        let answer = match a {
            proto::Answer::Once => ApprovalAnswer::Once,
            proto::Answer::Always => ApprovalAnswer::Always,
            proto::Answer::Deny => ApprovalAnswer::Deny,
            proto::Answer::Block => ApprovalAnswer::Block,
        };
        me.eng.cmd(Cmd::Answer { req_id, answer });
    }

    fn pc_control(&self, what: proto::Do) {
        let Some(me) = self.me.upgrade() else { return };
        me.eng.cmd(Cmd::PcControl(match what {
            proto::Do::Play => PcControl::Play,
            proto::Do::Pause => PcControl::Pause,
            proto::Do::Next => PcControl::Next,
            proto::Do::Prev => PcControl::Prev,
        }));
    }

    fn set(&self, key: &str, value: &serde_json::Value) -> Result<(), String> {
        let me = self.me.upgrade().ok_or("shutting down")?;
        // Only the key is logged: values may be secrets.
        log!("ipc: set {key}");
        apply_set(&me.ctl, &me.eng, key, value)
    }

    fn list_edit(&self, list: &str, op: proto::ListOp, entry: &proto::ListEntry) -> Result<(), String> {
        let me = self.me.upgrade().ok_or("shutting down")?;
        let r = me.ctl.access().edit_config(|c| apply_list_edit(c, list, op, entry, &airlink_raop::logx::timestamp()));
        log!("ipc: list.edit {list} {op:?}: {}", if r.is_ok() { "ok" } else { "refused" });
        r
    }

    fn show_window(&self) {
        if let Some(me) = self.me.upgrade() {
            (me.show)();
        }
    }

    fn catch_up(&self) -> Vec<proto::ServerMsg> {
        self.me.upgrade().map(|m| lock(&m.publisher).sticky()).unwrap_or_default()
    }
}

/// One command from the Lua mod's `cmd.jsonl`.
fn apply_file_cmd(me: &Arc<Companion>, c: proto::FileCmd) {
    use proto::FileCmd as F;
    // Never log values (the password).
    match &c {
        proto::FileCmd::Tuned { on } => log!("file ipc: command tuned {}", if *on { "ON" } else { "off" }),
        _ => log!("file ipc: command {}", proto::to_line(&c).split(',').next().unwrap_or("").trim_start_matches('{')),
    }
    // Player controls go to the music folder when it is the source, else to the PC app.
    let folder_ctl = *lock(&me.follow) == Follow::Folder;
    let r = match c {
        F::Answer { id, answer } => {
            let a = match answer {
                proto::Answer::Once => ApprovalAnswer::Once,
                proto::Answer::Always => ApprovalAnswer::Always,
                proto::Answer::Deny => ApprovalAnswer::Deny,
                proto::Answer::Block => ApprovalAnswer::Block,
            };
            me.eng.cmd(Cmd::Answer { req_id: id, answer: a });
            Ok(())
        }
        F::Resync => {
            me.eng.cmd(Cmd::Resync);
            Ok(())
        }
        F::WrongLyrics => {
            me.eng.cmd(Cmd::WrongLyrics);
            Ok(())
        }
        F::SearchLyrics { text } => {
            me.eng.cmd(Cmd::Search(text));
            Ok(())
        }
        F::PickLyrics { search, id } => {
            me.eng.cmd(Cmd::PickResult { search, id });
            Ok(())
        }
        F::AutoLyrics => {
            me.eng.cmd(Cmd::AutoLyrics);
            Ok(())
        }
        F::PlaceLine { place, line, ms } => {
            me.eng.cmd(Cmd::PlaceLine { place, line, ms });
            Ok(())
        }
        F::PlaceClear { place } => {
            me.eng.cmd(Cmd::PlaceClear { place });
            Ok(())
        }
        F::SetMode { mode } => apply_set(&me.ctl, &me.eng, "mode", &serde_json::Value::String(mode)),
        F::SetPassword { password } => apply_set(&me.ctl, &me.eng, "password", &password.map_or(serde_json::Value::Null, serde_json::Value::String)),
        F::SetLocalAudio { mode } => mode.parse().map(|m| me.ctl.set_local_audio(m)),
        F::SetFollow { follow } => {
            let r = apply_set(&me.ctl, &me.eng, "follow", &serde_json::Value::String(follow.clone()));
            if let (Ok(()), Ok(f)) = (&r, follow.parse::<Follow>()) {
                me.apply_follow(f);
            }
            r
        }
        F::SetMusicFolder { path } => {
            let path = path.trim().trim_matches('"').to_string();
            let dir = if path.is_empty() { crate::folder::default_dir() } else { Some(PathBuf::from(&path)) };
            me.ctl.update_settings(|st| st.music_folder = (!path.is_empty()).then(|| path.clone()));
            match dir {
                Some(d) => {
                    me.folder.set_folder(d);
                    Ok(())
                }
                None => Err("no folder given and no user Music folder".into()),
            }
        }
        F::SetBoost { db } => {
            me.ctl.local().set_boost_db(db);
            let db = me.ctl.local().boost_db();
            me.ctl.update_settings(|st| st.boost_db = db);
            Ok(())
        }
        F::SetAutoLevel { on } => {
            me.ctl.local().set_auto_level(on);
            me.ctl.update_settings(|st| st.auto_level = on);
            Ok(())
        }
        F::SetSharedPort { on } => {
            log!("receiver: one port for audio and sync: {}; takes effect when the phone connects again", if on { "on" } else { "off" });
            me.shared_port.store(on, SeqCst);
            me.ctl.update_settings(|st| st.shared_port = on);
            Ok(())
        }
        F::SetShuffle { on } => {
            me.ctl.update_settings(|st| st.shuffle = on);
            me.folder.set_shuffle(on);
            Ok(())
        }
        F::SetName { name } => apply_set(&me.ctl, &me.eng, "receiverName", &serde_json::Value::String(name)),
        F::Tuned { on } => {
            if let Some(f) = lock(&me.file_ipc).as_ref() {
                f.set_tuned(on);
            }
            // PC music plays from the player's own app: the radio switch plays and pauses that app.
            // The music folder plays while tuned, like a radio station.
            match *lock(&me.follow) {
                Follow::Pc => {
                    let _ = ctl_pc(me, if on { PcControl::Play } else { PcControl::Pause });
                }
                Follow::Folder => me.folder.set_playing(on),
                _ => {}
            }
            Ok(())
        }
        F::Pause if folder_ctl => Ok(me.folder.set_playing(false)),
        F::Play if folder_ctl => Ok(me.folder.set_playing(true)),
        F::Next if folder_ctl => Ok(me.folder.next()),
        F::Prev if folder_ctl => Ok(me.folder.prev()),
        F::Pause => ctl_pc(me, PcControl::Pause),
        F::Play => ctl_pc(me, PcControl::Play),
        F::Next => ctl_pc(me, PcControl::Next),
        F::Prev => ctl_pc(me, PcControl::Prev),
    };
    if let Err(e) = r {
        log!("file ipc: command refused: {e}");
    }
}

fn ctl_pc(me: &Arc<Companion>, what: PcControl) -> Result<(), String> {
    me.eng.cmd(Cmd::PcControl(what));
    Ok(())
}

/// `set` messages: receiverName, mode, password, lyrics, follow, local_audio.
pub fn apply_set(ctl: &Arc<Controller>, eng: &EngineHandle, key: &str, value: &serde_json::Value) -> Result<(), String> {
    let text = || value.as_str().ok_or_else(|| format!("{key}: expected a string"));
    match key {
        "receiverName" => ctl.set_name(text()?),
        "mode" => ctl.set_mode(text()?.parse()?),
        "password" => {
            let pw = if value.is_null() { None } else { Some(text()?.to_string()) };
            ctl.set_password(pw);
        }
        "local_audio" => ctl.set_local_audio(text()?.parse()?),
        "lyrics" => ctl.set_lyrics(value.as_bool().ok_or("lyrics: expected true or false")?),
        "follow" => eng.cmd(Cmd::SetFollow(text()?.parse()?)),
        _ => return Err(format!("unknown setting {key:?}")),
    }
    Ok(())
}

/// `list.edit` on the access config. Entries need a MAC or (block list only) a name pattern.
pub fn apply_list_edit(cfg: &mut AccessConfig, list: &str, op: proto::ListOp, e: &proto::ListEntry, now: &str) -> Result<(), String> {
    let mac = match &e.mac {
        Some(m) => Some(airlink_raop::access::normalize_mac(m).ok_or("not a MAC address")?),
        None => None,
    };
    let pattern = e.name_pattern.clone().filter(|p| !p.trim().is_empty());
    if mac.is_none() && pattern.is_none() {
        return Err("an entry needs a MAC address or a name pattern".into());
    }
    let is_block = match list {
        "allow" => false,
        "block" => true,
        _ => return Err(format!("unknown list {list:?} (allow|block)")),
    };
    if pattern.is_some() && !is_block {
        return Err("name patterns only work on the block list".into());
    }
    let entry = Entry { label: e.label.chars().filter(|c| !c.is_control()).take(80).collect(), mac, name_pattern: pattern, added: now.to_string() };
    let same = |x: &Entry| if entry.mac.is_some() { x.mac == entry.mac } else { x.name_pattern == entry.name_pattern };
    let (this, other) = if is_block { (&mut cfg.block, &mut cfg.allow) } else { (&mut cfg.allow, &mut cfg.block) };
    const MAX_ENTRIES: usize = 500;
    match op {
        proto::ListOp::Add => {
            if !this.iter().any(same) {
                if this.len() >= MAX_ENTRIES {
                    return Err("the list is full".into());
                }
                this.push(entry);
            }
        }
        proto::ListOp::Remove => this.retain(|x| !same(x)),
        proto::ListOp::Move => {
            let Some(i) = this.iter().position(same) else { return Err("no such entry".into()) };
            let mut moved = this.remove(i);
            if is_block {
                // block -> allow: only MAC entries can be allowed
                if moved.mac.is_none() {
                    this.insert(i, moved);
                    return Err("only entries with a MAC address can be allowed".into());
                }
                moved.name_pattern = None;
            }
            if !other.iter().any(|x| x.mac == moved.mac && x.name_pattern == moved.name_pattern) {
                other.push(moved);
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------------- tray

/// The tray's view of the app.
pub struct TrayHost(pub Arc<Companion>);

impl ShellHost for TrayHost {
    fn status(&self) -> ShellStatus {
        let c = &self.0;
        let s = c.eng.snapshot();
        let (what, icon) = if !s.approvals.is_empty() {
            (format!("waiting for approval ({})", s.approvals.len()), IconKind::Pending)
        } else if let Some(t) = &s.track {
            let src = match s.source {
                Some(SourceKind::Pc) => "PC",
                _ => "AirPlay",
            };
            (format!("{} {}", if t.playing { "playing" } else { "paused" }, src), if t.playing { IconKind::Playing } else { IconKind::Listening })
        } else if c.receiver_bound.load(SeqCst) {
            ("listening".to_string(), IconKind::Listening)
        } else {
            ("off".to_string(), IconKind::Off)
        };
        let fw = if c.firewall().ok() { "" } else { " | Firewall may block phones" };
        let line = format!("AirLink: {what}");
        let tooltip = format!("{line}{fw} | {}", c.bridge_status().text());
        ShellStatus { tooltip, line, icon }
    }

    fn pending(&self) -> Vec<(u64, String)> {
        self.0.eng.snapshot().approvals.iter().map(|a| (a.req_id, format!("{} ({})", a.label, a.ip))).collect()
    }

    fn answer(&self, req_id: u64, allow: bool) {
        self.0.eng.cmd(Cmd::Answer { req_id, answer: if allow { ApprovalAnswer::Once } else { ApprovalAnswer::Deny } });
    }

    fn take_notice(&self) -> Option<(String, String)> {
        lock(&self.0.notice).take()
    }

    fn quit(&self) {
        self.0.gate.request("Quit from the tray");
    }
}

/// Path helper for tests and the binary.
pub fn is_inside(dir: &Path, p: &Path) -> bool {
    p.starts_with(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::ListOp;

    fn entry(label: &str, mac: Option<&str>, pat: Option<&str>) -> proto::ListEntry {
        proto::ListEntry { label: label.into(), mac: mac.map(str::to_string), name_pattern: pat.map(str::to_string) }
    }

    #[test]
    fn list_edit_add_remove_move_and_validation() {
        let mut c = AccessConfig::default();
        let mac = "da:a1:19:0c:55:7e";
        apply_list_edit(&mut c, "allow", ListOp::Add, &entry("Phone", Some(mac), None), "t").unwrap();
        apply_list_edit(&mut c, "allow", ListOp::Add, &entry("Phone again", Some("DA-A1-19-0C-55-7E"), None), "t").unwrap();
        assert_eq!(c.allow.len(), 1, "same MAC is not added twice");
        assert_eq!(c.allow[0].mac.as_deref(), Some("DA-A1-19-0C-55-7E"));
        apply_list_edit(&mut c, "allow", ListOp::Move, &entry("", Some(mac), None), "t").unwrap();
        assert_eq!(c.allow.len(), 0, "a move from allow goes to block");
        assert_eq!(c.block.len(), 1);
        apply_list_edit(&mut c, "block", ListOp::Add, &entry("Loud", None, Some("*Karaoke*")), "t").unwrap();
        assert!(apply_list_edit(&mut c, "block", ListOp::Move, &entry("", None, Some("*Karaoke*")), "t").is_err(), "a name pattern cannot be allowed");
        assert_eq!(c.block.len(), 2);
        apply_list_edit(&mut c, "block", ListOp::Remove, &entry("", None, Some("*Karaoke*")), "t").unwrap();
        apply_list_edit(&mut c, "block", ListOp::Move, &entry("", Some(mac), None), "t").unwrap();
        assert_eq!((c.allow.len(), c.block.len()), (1, 0));
        for bad in [entry("x", None, None), entry("x", Some("nope"), None)] {
            assert!(apply_list_edit(&mut c, "allow", ListOp::Add, &bad, "t").is_err());
        }
        assert!(apply_list_edit(&mut c, "allow", ListOp::Add, &entry("x", None, Some("*a*")), "t").is_err(), "no patterns on the allow list");
        assert!(apply_list_edit(&mut c, "maybe", ListOp::Add, &entry("x", Some(mac), None), "t").is_err());
    }

    #[test]
    fn cover_files_keep_two_and_name_the_format() {
        let dir = std::env::temp_dir().join(format!("airlink-cover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut c = CoverFiles::new(dir.clone());
        let a = c.write(1, &[0xFF, 0xD8, 1]).unwrap();
        let b = c.write(2, &[0x89, b'P', b'N', b'G']).unwrap();
        let d = c.write(3, &[0xFF, 0xD8, 3]).unwrap();
        assert!(a.ends_with("cover-1.jpg") && b.ends_with("cover-2.png") && d.ends_with("cover-3.jpg"));
        assert!(!Path::new(&a).exists() && Path::new(&b).exists() && Path::new(&d).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
