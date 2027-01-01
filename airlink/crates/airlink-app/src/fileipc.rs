//! File IPC with the CET Lua mod (HANDOFF 5b part 2). CET's Lua has no pipes
//! or sockets, only `io.open` inside its mod folder, so the two sides talk
//! through a few files in `...\cyber_engine_tweaks\mods\AirLink\`:
//!
//! - `state.json` (AirLink -> Lua): [`proto::FileState`], written atomically
//!   (temp file + rename) about 10 times a second, but only when the content
//!   changed, or as a 1 s keep-alive ([`KEEPALIVE`]).
//! - `lines.json` (AirLink -> Lua): [`proto::FileLines`], only for lyrics without times and only when a
//!   line moved.
//! - `cmd.jsonl` (Lua -> AirLink): Lua appends one [`proto::FileCmd`] per
//!   line; [`CmdReader`] applies every line once, tolerates a partial last
//!   line and truncates the file when everything was consumed.
//! - `game.json` (Lua -> AirLink): [`proto::GameState`]; a missing or garbage
//!   file is ignored (the last good value stays). Kept for the audio part.
//!
//! No Windows API here, so everything is tested offline with a temp dir.

use crate::bridge::BridgeStatus;
use crate::gate::{self, Timing};
use crate::state::{SearchState, SearchView, Snapshot};
use airlink_proto::{self as proto, FileCmd, FileState, GameState};
use airlink_raop::log;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Poll and write interval. 10 ms: a tune / untune from the game reaches the audio gate at once (the
/// files are tiny; `state.json` is only rewritten on a change or the keep-alive).
pub const TICK: Duration = Duration::from_millis(10);
/// `state.json` is rewritten at least this often.
pub const KEEPALIVE: Duration = Duration::from_secs(1);
/// Longest accepted `cmd.jsonl` line; a longer one is dropped.
pub const MAX_CMD_LINE: usize = 64 * 1024;
/// Most bytes read from `cmd.jsonl` per poll.
const READ_CHUNK: u64 = 256 * 1024;
/// `game.json` is read every this many ticks (every 20 ms).
const GAME_EVERY: u32 = 2;
/// An unchanged `game.json` (same time and size) is still read again every this many polls (0.5 s), in
/// case two writes fell into the same file time stamp.
const GAME_REREAD: u32 = 25;
/// Position jump (ms) against the extrapolation that forces a write.
const POS_JUMP_MS: i64 = 1000;

/// The default Lua mod folder: `<exe dir>\..\cyber_engine_tweaks\mods\AirLink`, when it exists.
/// (AirLink.exe lives in `bin\x64\plugins\AirLink\`.)
pub fn default_lua_dir(exe: &Path) -> Option<PathBuf> {
    let d = exe.parent()?.parent()?.join("cyber_engine_tweaks").join("mods").join("AirLink");
    d.is_dir().then_some(d)
}

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ------------------------------------------------------------------ state.json

/// Writes `state.json` when needed.
pub struct StateWriter {
    file: KeptFile,
    /// Bytes in the file: a shorter state is filled up with spaces, so the file never shrinks under a reader.
    len: usize,
    last: Option<FileState>,
    last_pos: Option<(i64, bool, Instant)>,
    last_at: Option<Instant>,
    seq: u64,
    lines_path: PathBuf,
    /// The `rev` in `lines.json`.
    lines_rev: Option<u64>,
}

impl StateWriter {
    pub fn new(dir: &Path) -> Self {
        Self { file: KeptFile::new(dir.join(proto::FILE_STATE), true), len: 0, last: None, last_pos: None, last_at: None, seq: 0, lines_path: dir.join(proto::FILE_LINES), lines_rev: None }
    }

    /// Writes `st` if it differs from the last write (ignoring `t_ms`, `seq` and a normally advancing
    /// position), or when [`KEEPALIVE`] passed. Returns whether a write happened. A failed write
    /// (for example Lua holds the file open) is retried on the next call.
    pub fn tick(&mut self, mut st: FileState, now: Instant, t_ms: u64) -> std::io::Result<bool> {
        st.v = proto::FILE_VERSION;
        st.t_ms = 0;
        st.seq = 0;
        // Before the state that names it.
        if let Some(l) = st.lines.take().filter(|l| self.lines_rev != Some(l.rev)) {
            let json = serde_json::to_vec(&*l).map_err(std::io::Error::other)?;
            if std::fs::write(&self.lines_path, json).is_ok() {
                self.lines_rev = Some(l.rev);
            }
        }
        let pos = st.track.as_ref().and_then(|t| t.position_ms.map(|p| (p, t.playing)));
        let mut norm = st.clone();
        if let Some(t) = norm.track.as_mut() {
            t.position_ms = None;
        }
        // counts down every tick like the position: not a change by itself (the keep-alive refreshes it)
        norm.lyrics.next_in_ms = None;
        if let Some(p) = norm.lyrics.place.as_mut() {
            p.at_ms = None;
        }
        let last_norm = self.last.as_ref();
        let mut due = last_norm != Some(&norm) || self.last_at.is_none_or(|a| now.saturating_duration_since(a) >= KEEPALIVE);
        if !due {
            // Same content: a seek (position off the extrapolation) still goes out at once.
            due = match (pos, self.last_pos) {
                (Some((p, _)), Some((lp, lplaying, at))) => {
                    let expected = if lplaying { lp + now.saturating_duration_since(at).as_millis() as i64 } else { lp };
                    (p - expected).abs() > POS_JUMP_MS
                }
                (None, None) => false,
                _ => true,
            };
        }
        if !due {
            return Ok(false);
        }
        let mut out = st;
        out.t_ms = t_ms;
        out.seq = self.seq + 1;
        out.end = Some(out.seq);
        let json = serde_json::to_vec(&out).map_err(std::io::Error::other)?;
        self.put(json)?;
        self.seq += 1;
        self.last = Some(norm);
        self.last_pos = pos.map(|(p, pl)| (p, pl, now));
        self.last_at = Some(now);
        Ok(true)
    }

    /// Rewrites the file in place with one write call. The Lua mod keeps the file open as well, so its reads
    /// never wait for an open on the game's thread; `end` tells it when it read into the middle of a write.
    fn put(&mut self, mut bytes: Vec<u8>) -> std::io::Result<()> {
        let old = self.len;
        let r = self.file.get().and_then(|f| {
            let mut have = if old == 0 { f.metadata()?.len() as usize } else { old };
            if have > proto::MAX_LINE {
                f.set_len(0)?; // not a file of ours
                have = 0;
            }
            if bytes.len() < have {
                bytes.resize(have, b' ');
            }
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&bytes)
        });
        match r {
            Ok(()) => self.len = bytes.len(),
            Err(_) => {
                self.file.close();
                self.len = 0;
            }
        }
        r
    }

    /// Clean shutdown: blanks the file (the Lua side reads that as "AirLink not running") and removes it. The
    /// removal fails while Lua has it open.
    pub fn remove(&mut self) {
        if self.len > 0 {
            let _ = self.put(Vec::new());
        }
        self.file.close();
        self.len = 0;
        let _ = std::fs::remove_file(&self.file.path);
        let _ = std::fs::remove_file(&self.lines_path);
        self.lines_rev = None;
    }
}

/// A small file next to the Lua mod that stays open. Opening costs far more than reading: CreateFile goes
/// through every filter driver, and after a change also through the virus scanner (12 ms and more). Nobody can
/// delete or replace the file meanwhile (no delete sharing), so the handle never points to an old one.
struct KeptFile {
    path: PathBuf,
    write: bool,
    f: Option<File>,
}

impl KeptFile {
    fn new(path: PathBuf, write: bool) -> Self {
        Self { path, write, f: None }
    }

    /// The open file; a writable one is created when it is missing.
    fn get(&mut self) -> std::io::Result<&mut File> {
        if self.f.is_none() {
            let mut o = std::fs::OpenOptions::new();
            o.read(true).write(self.write).create(self.write);
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0x1 | 0x2); // read | write
            self.f = Some(o.open(&self.path)?);
        }
        Ok(self.f.as_mut().expect("just opened"))
    }

    /// After an error: open it again next time.
    fn close(&mut self) {
        self.f = None;
    }
}

/// Snapshot -> `state.json` content (without the `t_ms`/`seq` stamps, `tick` adds them).
/// The access mode as the Lua mod and the protocol spell it (`ask` | `allowlist` | `open`); the
/// snapshot carries the Rust name (`Ask`, `AllowListOnly`, `Open`).
pub fn wire_mode(m: &str) -> String {
    match m.parse::<airlink_raop::access::Mode>() {
        Ok(airlink_raop::access::Mode::Ask) => "ask".into(),
        Ok(airlink_raop::access::Mode::AllowListOnly) => "allowlist".into(),
        Ok(airlink_raop::access::Mode::Open) => "open".into(),
        Err(_) => m.to_ascii_lowercase(),
    }
}

pub fn build_state(s: &Snapshot, now: Instant, receiver_name: &str, bridge: BridgeStatus, local_audio: &str) -> FileState {
    let track = s.track.as_ref().map(|t| proto::FileTrack {
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone(),
        source: t.source.clone(),
        playing: t.playing,
        position_ms: s.position_now(now),
        duration_ms: t.duration_ms,
    });
    let shown = s.lyric.shown;
    let (cur, next) = if shown { (s.lyric.cur.clone(), s.lyric.next.clone()) } else { (None, None) };
    let (cur_ms, next_ms, next_in_ms) = if shown {
        // next_in_ms counts from the snapshot; the file is stamped `now`, so take off the time since
        let age = now.saturating_duration_since(s.taken).as_millis() as i64;
        (s.lyric.cur_ms, s.lyric.next_ms, s.lyric.next_in_ms.map(|n| (n - age).max(0)))
    } else {
        (None, None, None)
    };
    let place = s.lyric.place.as_ref().filter(|_| shown);
    let since = if track.as_ref().is_some_and(|t| t.playing) { now.saturating_duration_since(s.taken).as_millis() as i64 } else { 0 };
    FileState {
        end: None, // the writer sets it
        lines: place.map(|p| p.lines.clone()),
        v: proto::FILE_VERSION,
        t_ms: 0,
        seq: 0,
        track,
        lyrics: proto::FileLyrics { cur, next, cur_ms, next_ms, next_in_ms, shown, status: s.lyric.status.clone(), can_resync: s.lyric.can_resync, picked: s.lyric.picked, estimated: shown && s.lyric.timing == Some(Timing::Estimated),
            place: place.map(|p| proto::FilePlace { id: p.id, rev: p.lines.rev, bars: p.bars.0.clone(), bar_ms: p.bars.1, song_ms: p.song_ms, at_ms: s.lyric.lrc_ms.map(|t| t + since) }),
        },
        search: s.search.as_deref().map(|x| file_search(x, s.lyric.id.as_deref(), s.track.as_ref().and_then(|t| u64::try_from(t.duration_ms?).ok()))),
        approvals: s
            .approvals
            .iter()
            .map(|a| proto::FileApproval { id: a.req_id, label: a.label.clone(), seconds_left: (a.deadline.saturating_duration_since(now).as_millis() as u32).div_ceil(1000) })
            .collect(),
        settings: proto::FileSettings {
            mode: wire_mode(&s.access.mode),
            receiver_name: receiver_name.to_string(),
            password_set: s.access.password,
            lyrics_enabled: s.lyrics_enabled,
            local_audio: local_audio.to_string(),
            follow: s.follow.as_str().into(),
            // the companion fills these in
            receiver: false,
            music_folder: String::new(),
            folder_note: String::new(),
            shuffle: false,
            boost_db: 0.0,
            auto_level: false,
            phone_no_audio: false,
            shared_port: false,
        },
        bridge: bridge.text(),
        bridge_status: match bridge {
            BridgeStatus::NotYet => "not_yet",
            BridgeStatus::Connected { .. } => "connected",
            BridgeStatus::Lost => "lost",
        }
        .into(),
    }
}

fn file_search(s: &SearchView, in_use: Option<&str>, song_ms: Option<u64>) -> proto::FileSearch {
    proto::FileSearch {
        id: s.id,
        state: match s.state {
            SearchState::Busy => "busy",
            SearchState::Done => "done",
            SearchState::Failed => "failed",
        }
        .into(),
        hits: s
            .hits
            .iter()
            .map(|h| proto::FileHit {
                id: h.id.clone(),
                title: h.title.clone(),
                artist: h.artist.clone(),
                album: h.album.clone(),
                duration_ms: h.duration_ms,
                timed: h.synced,
                estimated: !h.synced && h.text && gate::length_fits(song_ms, h.duration_ms),
                in_use: in_use == Some(h.id.as_str()),
            })
            .collect(),
    }
}

// ------------------------------------------------------------------- cmd.jsonl

/// Reads the commands Lua appended to `cmd.jsonl`.
pub struct CmdReader {
    file: KeptFile,
    /// Start of the first byte not consumed yet (a partial last line stays unconsumed).
    offset: u64,
    /// Inside a line longer than [`MAX_CMD_LINE`]: drop bytes up to the next newline.
    skipping: bool,
}

impl CmdReader {
    pub fn new(dir: &Path) -> Self {
        Self { file: KeptFile::new(dir.join(proto::FILE_CMD), true), offset: 0, skipping: false }
    }

    /// New complete commands since the last call. Bad, unknown and oversized lines are logged and skipped.
    pub fn poll(&mut self) -> Vec<FileCmd> {
        let Ok(len) = self.file.get().and_then(|f| f.metadata()).map(|m| m.len()) else {
            self.file.close();
            return Vec::new();
        };
        if len < self.offset {
            // Somebody emptied the file behind our back.
            self.offset = 0;
            self.skipping = false;
        }
        if len == self.offset {
            if len > 0 && !self.skipping {
                self.truncate(len);
            }
            return Vec::new();
        }
        let want = (len - self.offset).min(READ_CHUNK) as usize;
        let mut buf = vec![0u8; want];
        let at = self.offset;
        if self.file.get().and_then(|f| f.seek(SeekFrom::Start(at)).and_then(|_| f.read_exact(&mut buf))).is_err() {
            self.file.close();
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let rest = &buf[pos..];
            match rest.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    if self.skipping {
                        self.skipping = false;
                    } else if i > MAX_CMD_LINE {
                        log!("fileipc: dropped a cmd.jsonl line of {i} bytes (limit {MAX_CMD_LINE})");
                    } else {
                        let line = String::from_utf8_lossy(&rest[..i]);
                        let line = line.trim();
                        if !line.is_empty() {
                            match proto::parse_file_cmd(line) {
                                Ok(c) => out.push(c),
                                Err(e) => log!("fileipc: bad cmd.jsonl line ({e})"),
                            }
                        }
                    }
                    pos += i + 1;
                }
                None => {
                    // Partial last line: wait for the rest, unless it is already too long
                    // (or we are already dropping this line).
                    if self.skipping {
                        pos = buf.len();
                    } else if rest.len() > MAX_CMD_LINE {
                        log!("fileipc: dropping an over-long cmd.jsonl line (limit {MAX_CMD_LINE})");
                        self.skipping = true;
                        pos = buf.len();
                    }
                    break;
                }
            }
        }
        self.offset += pos as u64;
        if self.offset == len && !self.skipping {
            self.truncate(len);
        }
        out
    }

    /// Empties the file when it still has exactly `len` bytes (nothing was appended since we read it).
    fn truncate(&mut self, len: u64) {
        let Ok(f) = self.file.get() else { return };
        if f.metadata().is_ok_and(|m| m.len() == len) && f.set_len(0).is_ok() {
            self.offset = 0;
        }
    }
}

// ------------------------------------------------------------------- game.json

/// Reads `game.json`; garbage or a missing file keeps the last good value.
///
/// Freshness: the Lua mod rewrites the file at least every 2 s, so a good read of a file whose
/// modification time changed since the last good read counts as an *update* ([`GameReader::updated`]).
/// A file that just sits there (the game quit or the mod stopped) is not an update, so the audio part
/// can tell "the game is talking" from "an old file is lying around".
pub struct GameReader {
    file: KeptFile,
    last: GameState,
    mtime: Option<SystemTime>,
    /// Size of the file at the last good read.
    len: u64,
    /// Polls since then that skipped the read.
    skipped: u32,
    updated: bool,
}

impl GameReader {
    pub fn new(dir: &Path) -> Self {
        Self { file: KeptFile::new(dir.join(proto::FILE_GAME), false), last: GameState::default(), mtime: None, len: 0, skipped: 0, updated: false }
    }

    /// Reads the file; returns the last good state. See [`GameReader::updated`].
    pub fn poll(&mut self) -> GameState {
        self.updated = false;
        if let Ok(meta) = self.file.get().and_then(|f| f.metadata()) {
            // Nothing new since the last good read: the read would only cost time (50 times a second).
            let m = meta.modified().ok();
            if m.is_some() && m == self.mtime && meta.len() == self.len && self.skipped + 1 < GAME_REREAD {
                self.skipped += 1;
                return self.last;
            }
            if meta.len() <= proto::MAX_LINE as u64 {
                let mut txt = String::new();
                if self.file.get().and_then(|f| f.seek(SeekFrom::Start(0)).and_then(|_| f.read_to_string(&mut txt))).is_ok() {
                    if let Ok(g) = serde_json::from_str::<GameState>(&txt) {
                        if [g.radio_volume, g.master_volume].iter().all(|v| v.is_finite()) {
                            self.last = GameState { radio_volume: g.radio_volume.clamp(0.0, 100.0), master_volume: g.master_volume.clamp(0.0, 100.0), ..g };
                            self.updated = m.is_none() || m != self.mtime;
                            self.mtime = m;
                            self.len = meta.len();
                            self.skipped = 0;
                        }
                    }
                }
            }
        }
        self.last
    }

    /// True when the last [`GameReader::poll`] read a good file that was written since the one before.
    pub fn updated(&self) -> bool {
        self.updated
    }
}

/// The game state and when it was last updated (a good, newly written `game.json`, or a `tuned` command).
#[derive(Clone, Copy, Debug, Default)]
pub struct GameSlot {
    pub state: GameState,
    pub seen: Option<Instant>,
}

impl GameSlot {
    /// The state when it is younger than `window`; `None` when never seen or stale.
    pub fn fresh(&self, now: Instant, window: Duration) -> Option<GameState> {
        let seen = self.seen?;
        (now.saturating_duration_since(seen) <= window).then_some(self.state)
    }
}

// ------------------------------------------------------------------- the loop

/// All three file jobs, steppable without threads (tests) or run by [`FileIpc::start`].
pub struct FileIpcCore {
    pub state: StateWriter,
    pub cmds: CmdReader,
    pub game: GameReader,
    ticks: u32,
}

impl FileIpcCore {
    pub fn new(dir: &Path) -> Self {
        Self { state: StateWriter::new(dir), cmds: CmdReader::new(dir), game: GameReader::new(dir), ticks: 0 }
    }

    /// One 100 ms cycle: commands first (so their effect shows in the next state), then
    /// `game.json`, then `state.json`.
    pub fn step(&mut self, now: Instant, t_ms: u64, source: &dyn Fn() -> FileState, on_cmd: &dyn Fn(FileCmd), on_game: &dyn Fn(GameState, bool)) {
        for c in self.cmds.poll() {
            on_cmd(c);
        }
        if self.ticks.is_multiple_of(GAME_EVERY) {
            let g = self.game.poll();
            on_game(g, self.game.updated());
        }
        self.ticks = self.ticks.wrapping_add(1);
        if let Err(e) = self.state.tick(source(), now, t_ms) {
            // Not fatal: Lua may hold the file for a moment. Logged rarely by the caller's pattern.
            if self.ticks % 100 == 1 {
                log!("fileipc: cannot write state.json: {e}");
            }
        }
    }
}

/// The running file IPC (one thread).
pub struct FileIpc {
    pub dir: PathBuf,
    game: Arc<Mutex<GameSlot>>,
    stop: Arc<AtomicBool>,
}

impl FileIpc {
    /// `source` builds the current state, `on_cmd` applies a Lua command. Stops when `stop` is set.
    pub fn start(dir: PathBuf, source: Arc<dyn Fn() -> FileState + Send + Sync>, on_cmd: Arc<dyn Fn(FileCmd) + Send + Sync>, stop: Arc<AtomicBool>) -> std::io::Result<FileIpc> {
        std::fs::create_dir_all(&dir)?;
        let game = Arc::new(Mutex::new(GameSlot::default()));
        let (g2, s2, d2) = (game.clone(), stop.clone(), dir.clone());
        std::thread::Builder::new().name("file-ipc".into()).spawn(move || {
            let mut core = FileIpcCore::new(&d2);
            // Only a newly written file replaces the state: a `tuned` command that arrived later is not
            // overwritten by the old file content (newest wins).
            let on_game = move |g: GameState, updated: bool| {
                if updated {
                    *g2.lock().unwrap_or_else(|e| e.into_inner()) = GameSlot { state: g, seen: Some(Instant::now()) };
                }
            };
            while !s2.load(SeqCst) {
                core.step(Instant::now(), unix_ms(), &*source, &*on_cmd, &on_game);
                std::thread::sleep(TICK);
            }
            core.state.remove();
        })?;
        Ok(FileIpc { dir, game, stop })
    }

    /// The last `game.json` (for the audio part): in vehicle, tuned, volumes.
    pub fn game(&self) -> GameState {
        self.game.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    /// The game state if it was updated within `window` (`None`: never seen, or stale).
    pub fn game_fresh(&self, window: Duration) -> Option<GameState> {
        self.game.lock().unwrap_or_else(|e| e.into_inner()).fresh(Instant::now(), window)
    }

    /// Applies `tuned` from a Lua command (it is also in `game.json`; the newest one wins). The command
    /// proves the Lua mod is alive, so it also refreshes the freshness stamp.
    pub fn set_tuned(&self, on: bool) {
        let mut g = self.game.lock().unwrap_or_else(|e| e.into_inner());
        g.state.tuned = on;
        g.seen = Some(Instant::now());
    }

    pub fn stop(&self) {
        self.stop.store(true, SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_json_is_written_before_the_state_that_names_it_and_only_when_it_changed() {
        let dir = std::env::temp_dir().join(format!("airlink-lines-{}-{}", std::process::id(), unix_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut snap = Snapshot::new();
        snap.lyric.shown = true;
        snap.lyric.timing = Some(Timing::Estimated);
        snap.lyric.lrc_ms = Some(5_000);
        let view = |rev| crate::state::PlaceView {
            id: 1,
            song_ms: 60_000,
            lines: Arc::new(proto::FileLines { rev, lines: vec![proto::FileLine { ms: 7, text: "a".into(), mark: true, placed: false }], end: rev }),
            bars: Arc::new(("-0f".into(), 500)),
        };
        let state = |s: &Snapshot| build_state(s, s.taken + Duration::from_secs(3), "N", BridgeStatus::NotYet, "auto");
        let file = || std::fs::read(dir.join(proto::FILE_LINES)).ok().map(|b| serde_json::from_slice::<proto::FileLines>(&b).unwrap());
        let mut w = StateWriter::new(&dir);
        let t0 = Instant::now();
        assert!(w.tick(state(&snap), t0, 1).unwrap() && file().is_none(), "lyrics with times have none");
        snap.lyric.place = Some(view(5));
        let st = state(&snap);
        assert_eq!(st.lyrics.place.as_ref().unwrap().at_ms, Some(5_000), "nothing plays, so the place stands still");
        assert!(w.tick(st.clone(), t0, 2).unwrap());
        assert_eq!(file().unwrap(), *view(5).lines);
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(proto::FILE_STATE)).unwrap()).unwrap();
        assert_eq!((&json["lyrics"]["place"]["rev"], &json["lyrics"]["place"]["bars"], &json["lines"]), (&5.into(), &"-0f".into(), &serde_json::Value::Null));
        // The place moves on: no reason to write.
        std::fs::remove_file(dir.join(proto::FILE_LINES)).unwrap();
        let mut later = st;
        later.lyrics.place.as_mut().unwrap().at_ms = Some(5_400);
        assert!(!w.tick(later, t0, 3).unwrap() && file().is_none());
        snap.lyric.place = Some(view(6));
        assert!(w.tick(state(&snap), t0, 4).unwrap() && file().unwrap().rev == 6);
        // Hidden lyrics cannot be placed.
        snap.lyric.shown = false;
        assert!(state(&snap).lyrics.place.is_none());
        w.remove();
        assert!(file().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The Lua side: one handle, opened once, read again and again while AirLink rewrites the file.
    #[test]
    fn a_reader_that_keeps_state_json_open_sees_every_state_whole() {
        let dir = std::env::temp_dir().join(format!("airlink-kept-{}-{}", std::process::id(), unix_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(proto::FILE_STATE);
        std::fs::write(&path, "x".repeat(5000)).unwrap(); // left over from a crash
        let mut w = StateWriter::new(&dir);
        let t0 = Instant::now();
        let state = |i: u64| FileState { bridge: "b".repeat((i as usize * 977) % 3000), bridge_status: i.to_string(), ..Default::default() };
        assert!(w.tick(state(0), t0, 0).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, p2) = (stop.clone(), path.clone());
        let reader = std::thread::spawn(move || {
            let mut f = File::open(p2).unwrap();
            let (mut good, mut torn, mut last) = (0u32, 0u32, 0u64);
            while !s2.load(SeqCst) {
                let mut buf = vec![0u8; 65536];
                f.seek(SeekFrom::Start(0)).unwrap();
                let n = f.read(&mut buf).unwrap();
                match serde_json::from_slice::<FileState>(&buf[..n]) {
                    Ok(s) if s.end == Some(s.seq) => {
                        assert_eq!(s.bridge.len(), (s.bridge_status.parse::<usize>().unwrap() * 977) % 3000);
                        assert!(s.seq >= last, "never an older state again");
                        last = s.seq;
                        good += 1;
                    }
                    _ => torn += 1,
                }
            }
            (good, torn, last)
        });
        for i in 1..3000u64 {
            assert!(w.tick(state(i), t0, i).unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
        stop.store(true, SeqCst);
        let (good, torn, last) = reader.join().unwrap();
        assert_eq!(last, 3000, "the last state arrived");
        assert!(good > 100 && torn <= good / 10, "good {good} torn {torn}");
        // Lua's own handle forbids the removal: the blank file says "not running".
        let mut o = std::fs::OpenOptions::new();
        o.read(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0x1 | 0x2);
        let mut lua = o.open(&path).unwrap();
        w.remove();
        let mut txt = String::new();
        lua.read_to_string(&mut txt).unwrap();
        assert!(txt.trim().is_empty());
        drop(lua);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unchanged_game_file_is_not_read_again_but_a_missed_write_is_found() {
        let dir = std::env::temp_dir().join(format!("airlink-game-skip-{}-{}", std::process::id(), unix_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(proto::FILE_GAME);
        // Same size and the same time stamp every time.
        let t = SystemTime::now() - Duration::from_secs(5);
        let write = |vol: u32| {
            std::fs::write(&path, format!(r#"{{"tuned":true,"radio_volume":{vol}}}"#)).unwrap();
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
        };
        let mut r = GameReader::new(&dir);
        write(10);
        assert_eq!(r.poll().radio_volume, 10.0);
        assert!(r.updated());
        write(20);
        assert_eq!(r.poll().radio_volume, 10.0, "same time and size: not read");
        assert!(!r.updated());
        for _ in 0..GAME_REREAD {
            r.poll();
        }
        assert_eq!(r.poll().radio_volume, 20.0, "found by the regular re-read");
        // A new time stamp is read at once.
        std::fs::write(&path, r#"{"tuned":false,"radio_volume":30}"#).unwrap();
        assert_eq!(r.poll().radio_volume, 30.0);
        assert!(r.updated());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn access_mode_goes_out_in_the_spelling_the_lua_menu_compares() {
        assert_eq!(wire_mode("Ask"), "ask");
        assert_eq!(wire_mode("AllowListOnly"), "allowlist");
        assert_eq!(wire_mode("Open"), "open");
        assert_eq!(wire_mode("allowlist"), "allowlist");
        let mut snap = Snapshot::new();
        snap.access.mode = "AllowListOnly".into();
        let st = build_state(&snap, Instant::now(), "N", BridgeStatus::NotYet, "auto");
        assert_eq!(st.settings.mode, "allowlist");
    }

    #[test]
    fn a_search_goes_out_small_and_only_when_there_is_one() {
        let mut snap = Snapshot::new();
        let state = |s: &Snapshot| serde_json::to_string(&build_state(s, Instant::now(), "N", BridgeStatus::NotYet, "auto")).unwrap();
        let without = state(&snap);
        assert!(!without.contains("\"search\"") && without.contains("\"picked\":false"), "{without}");
        let hit = |n: usize| SearchHit { id: format!("lrclib:{n}"), title: "a \"b\" \\ \u{7c73}".into(), artist: "x".into(), album: "y".into(), duration_ms: Some(200_000), synced: n == 1, text: true };
        snap.search = Some(Arc::new(SearchView { id: 5, state: SearchState::Done, hits: (1..=2).map(hit).collect() }));
        snap.lyric.id = Some("lrclib:1".into());
        snap.lyric.picked = true;
        let got: FileState = serde_json::from_str(&state(&snap)).unwrap();
        assert!(got.lyrics.picked);
        let s = got.search.unwrap();
        assert_eq!((s.id, s.state.as_str(), s.hits.len()), (5, "done", 2));
        assert_eq!((s.hits[0].title.as_str(), s.hits[0].timed, s.hits[0].in_use), ("a \"b\" \\ \u{7c73}", true, true));
        assert!(!s.hits[1].timed && !s.hits[1].in_use);
        assert!(s.hits.iter().all(|h| !h.estimated), "the song's length is not known");
        // Text without times can be picked when its length fits, judged with the length known now.
        let track = |ms| crate::state::TrackView { title: "T".into(), artist: "A".into(), album: String::new(), source: String::new(), duration_ms: ms, position_ms: None, playing: true, cover: None };
        for (ms, want) in [(Some(202_999), true), (Some(203_000), false), (Some(197_001), true), (Some(-1), false), (None, false)] {
            snap.track = Some(track(ms));
            let hits = serde_json::from_str::<FileState>(&state(&snap)).unwrap().search.unwrap().hits;
            assert_eq!((hits[0].estimated, hits[1].estimated), (false, want), "{ms:?}");
        }
        // Without the new fields (an older AirLink).
        let h: proto::FileHit = serde_json::from_str(r#"{"id":"x","title":"","artist":"","album":"","timed":false,"in_use":false}"#).unwrap();
        assert!(!h.estimated);
        // A state.json from before the search still parses.
        let old = r#"{"v":1,"t_ms":1,"seq":1,"track":null,"lyrics":{"cur":null,"next":null,"shown":false,"status":"","can_resync":false},"approvals":[],"settings":{"mode":"ask","receiver_name":"N","password_set":false,"lyrics_enabled":true},"bridge":"","bridge_status":""}"#;
        let old: FileState = serde_json::from_str(old).unwrap();
        assert!(old.search.is_none() && !old.lyrics.picked && !old.lyrics.estimated);
    }
    use crate::state::SearchHit;
    use std::cell::RefCell;
    use std::fs::OpenOptions;

    fn tmp(tag: &str) -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let d = std::env::temp_dir().join(format!("airlink-fileipc-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn append(dir: &Path, bytes: &[u8]) {
        let mut f = OpenOptions::new().create(true).append(true).open(dir.join(proto::FILE_CMD)).unwrap();
        f.write_all(bytes).unwrap();
    }

    fn st(title: &str, pos: i64, playing: bool) -> FileState {
        FileState {
            track: Some(proto::FileTrack { title: title.into(), playing, position_ms: Some(pos), ..Default::default() }),
            settings: proto::FileSettings { mode: "ask".into(), receiver_name: "N".into(), password_set: true, lyrics_enabled: true, local_audio: "auto".into(), follow: "auto".into(), ..Default::default() },
            ..Default::default()
        }
    }

    #[test]
    fn state_is_written_atomically_and_only_on_change_or_keepalive() {
        let dir = tmp("state");
        let mut w = StateWriter::new(&dir);
        let t0 = Instant::now();
        assert!(w.tick(st("A", 0, true), t0, 1000).unwrap());
        let read = |d: &Path| serde_json::from_str::<FileState>(&std::fs::read_to_string(d.join(proto::FILE_STATE)).unwrap()).unwrap();
        let a = read(&dir);
        assert_eq!((a.seq, a.t_ms, a.v), (1, 1000, 1));
        assert_eq!(a.track.unwrap().title, "A");
        // No temp file is left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Same content, position advancing normally: nothing.
        assert!(!w.tick(st("A", 300, true), t0 + Duration::from_millis(300), 1300).unwrap());
        assert!(!w.tick(st("A", 800, true), t0 + Duration::from_millis(800), 1800).unwrap());
        // Keep-alive after 1 s.
        assert!(w.tick(st("A", 1000, true), t0 + Duration::from_millis(1000), 2000).unwrap());
        assert_eq!(read(&dir).seq, 2);
        // A seek goes out at once.
        assert!(w.tick(st("A", 60_000, true), t0 + Duration::from_millis(1100), 2100).unwrap());
        // New title.
        assert!(w.tick(st("B", 60_200, true), t0 + Duration::from_millis(1200), 2200).unwrap());
        assert_eq!(read(&dir).track.unwrap().title, "B");
        // Paused: position frozen, no write; pausing itself is a change.
        assert!(w.tick(st("B", 60_300, false), t0 + Duration::from_millis(1300), 2300).unwrap());
        assert!(!w.tick(st("B", 60_300, false), t0 + Duration::from_millis(1500), 2500).unwrap());
        // The next-line countdown changes every tick: not a change by itself; a new line (cur_ms) is.
        let lyr = |cur_ms: i64, next_in: i64| {
            let mut s = st("B", 60_300, false);
            s.lyrics = proto::FileLyrics { cur: Some("x".into()), cur_ms: Some(cur_ms), next_ms: Some(cur_ms + 4000), next_in_ms: Some(next_in), shown: true, ..Default::default() };
            s
        };
        assert!(w.tick(lyr(10_000, 3000), t0 + Duration::from_millis(1600), 2600).unwrap());
        assert!(!w.tick(lyr(10_000, 2900), t0 + Duration::from_millis(1700), 2700).unwrap());
        assert_eq!(read(&dir).lyrics.next_in_ms, Some(3000));
        assert!(w.tick(lyr(14_000, 4000), t0 + Duration::from_millis(1800), 2800).unwrap());
        w.remove();
        assert!(!dir.join(proto::FILE_STATE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_never_contains_the_password() {
        let json = serde_json::to_string(&st("A", 0, true)).unwrap();
        assert!(json.contains("\"password_set\":true") && !json.contains("\"password\""));
    }

    #[test]
    fn commands_apply_once_partial_line_and_truncation() {
        let dir = tmp("cmd");
        let mut r = CmdReader::new(&dir);
        assert!(r.poll().is_empty(), "no file yet");
        append(&dir, b"{\"t\":\"resync\"}\n{\"t\":\"answer\",\"id\":7,\"answer\":\"deny\"}\n{\"t\":\"pa");
        let got = r.poll();
        assert_eq!(got, vec![FileCmd::Resync, FileCmd::Answer { id: 7, answer: proto::Answer::Deny }]);
        assert!(r.poll().is_empty(), "applied once");
        assert!(std::fs::metadata(dir.join(proto::FILE_CMD)).unwrap().len() > 0, "the partial line is kept, not truncated");
        append(&dir, b"use\"}\ngarbage\n{\"t\":\"nope\"}\n\n{\"t\":\"tuned\",\"on\":true}\r\n");
        assert_eq!(r.poll(), vec![FileCmd::Pause, FileCmd::Tuned { on: true }]);
        // Everything consumed: truncated (this poll or the next).
        r.poll();
        assert_eq!(std::fs::metadata(dir.join(proto::FILE_CMD)).unwrap().len(), 0);
        append(&dir, b"{\"t\":\"next\"}\n");
        assert_eq!(r.poll(), vec![FileCmd::Next]);
        // The file emptied by somebody else.
        std::fs::write(dir.join(proto::FILE_CMD), b"").unwrap();
        assert!(r.poll().is_empty());
        append(&dir, b"{\"t\":\"prev\"}\n");
        assert_eq!(r.poll(), vec![FileCmd::Prev]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_huge_line_is_dropped_and_the_next_one_still_works() {
        let dir = tmp("huge");
        let mut r = CmdReader::new(&dir);
        // Complete huge line.
        let mut big = br#"{"t":"set_name","name":""#.to_vec();
        big.extend(std::iter::repeat_n(b'x', 70 * 1024));
        big.extend_from_slice(b"\"}\n{\"t\":\"play\"}\n");
        append(&dir, &big);
        assert_eq!(r.poll(), vec![FileCmd::Play]);
        // Huge line arriving in pieces without a newline.
        append(&dir, br#"{"t":"set_name","name":""#);
        append(&dir, &vec![b'y'; 80 * 1024]);
        assert!(r.poll().is_empty());
        append(&dir, &vec![b'y'; 10 * 1024]);
        assert!(r.poll().is_empty());
        append(&dir, b"\"}\n{\"t\":\"pause\"}\n");
        assert_eq!(r.poll(), vec![FileCmd::Pause]);
        // Just under the limit is fine.
        let name = "n".repeat(MAX_CMD_LINE - 40);
        append(&dir, format!("{{\"t\":\"set_name\",\"name\":\"{name}\"}}\n").as_bytes());
        assert!(matches!(r.poll().as_slice(), [FileCmd::SetName { .. }]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_garbage_game_json_is_ignored() {
        let dir = tmp("game");
        let mut g = GameReader::new(&dir);
        assert_eq!(g.poll(), GameState::default());
        std::fs::write(dir.join(proto::FILE_GAME), r#"{"in_vehicle":true,"tuned":true,"radio_volume":70,"master_volume":150}"#).unwrap();
        let a = g.poll();
        assert!(a.in_vehicle && a.tuned && !a.pocket && a.radio_volume == 70.0 && a.master_volume == 100.0, "{a:?}");
        for junk in [&b"\xff\xfe garbage"[..], b"{\"in_vehicle\":", b"[1,2]", b"", b"{\"radio_volume\":\"loud\"}"] {
            std::fs::write(dir.join(proto::FILE_GAME), junk).unwrap();
            assert_eq!(g.poll(), a, "garbage keeps the last good value");
        }
        // AirLink keeps it open: nobody can take it away, so the handle never points to a deleted file.
        assert!(std::fs::remove_file(dir.join(proto::FILE_GAME)).is_err());
        assert_eq!(g.poll(), a);
        std::fs::write(dir.join(proto::FILE_GAME), vec![b' '; 70 * 1024]).unwrap();
        assert_eq!(g.poll(), a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_json_with_the_pocket_flag() {
        let dir = tmp("gamepocket");
        let mut g = GameReader::new(&dir);
        std::fs::write(dir.join(proto::FILE_GAME), r#"{"in_vehicle":false,"tuned":true,"pocket":true,"radio_volume":35,"master_volume":90}"#).unwrap();
        let a = g.poll();
        assert!(!a.in_vehicle && a.tuned && a.pocket && a.radio_volume == 35.0 && a.master_volume == 90.0, "{a:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_json_updates_are_told_apart_from_a_file_that_just_sits_there() {
        let dir = tmp("gameupd");
        let mut g = GameReader::new(&dir);
        g.poll();
        assert!(!g.updated(), "no file");
        let p = dir.join(proto::FILE_GAME);
        std::fs::write(&p, r#"{"in_vehicle":true}"#).unwrap();
        g.poll();
        assert!(g.updated(), "first good read");
        g.poll();
        assert!(!g.updated(), "same file, not an update");
        // A rewrite moves the modification time (set it explicitly: file clocks can be coarse).
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(2)).unwrap();
        drop(f);
        g.poll();
        assert!(g.updated(), "rewritten");
        std::fs::write(&p, b"garbage").unwrap();
        g.poll();
        assert!(!g.updated(), "garbage is not an update");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_core_loop_writes_state_and_hands_out_commands_and_game() {
        let dir = tmp("core");
        let mut core = FileIpcCore::new(&dir);
        append(&dir, b"{\"t\":\"wrong_lyrics\"}\n");
        std::fs::write(dir.join(proto::FILE_GAME), r#"{"in_vehicle":true}"#).unwrap();
        let cmds = RefCell::new(Vec::new());
        let game = RefCell::new(None);
        let t0 = Instant::now();
        core.step(t0, 5, &|| st("A", 0, false), &|c| cmds.borrow_mut().push(c), &|g, _| *game.borrow_mut() = Some(g));
        assert_eq!(*cmds.borrow(), vec![FileCmd::WrongLyrics]);
        assert!(game.borrow().unwrap().in_vehicle);
        assert!(dir.join(proto::FILE_STATE).exists());
        core.step(t0 + TICK, 105, &|| st("A", 0, false), &|c| cmds.borrow_mut().push(c), &|_, _| {});
        assert_eq!(cmds.borrow().len(), 1, "applied once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_threaded_loop_runs_and_cleans_up() {
        let dir = tmp("thread");
        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let stop = Arc::new(AtomicBool::new(false));
        std::fs::write(dir.join(proto::FILE_GAME), r#"{"tuned":true,"radio_volume":40}"#).unwrap();
        let ipc = FileIpc::start(dir.clone(), Arc::new(|| st("T", 0, false)), Arc::new(move |c| g2.lock().unwrap().push(c)), stop.clone()).unwrap();
        append(&dir, b"{\"t\":\"resync\"}\n");
        let t0 = Instant::now();
        while (got.lock().unwrap().is_empty() || !ipc.game().tuned) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*got.lock().unwrap(), vec![FileCmd::Resync]);
        assert_eq!(ipc.game().radio_volume, 40.0);
        assert!(dir.join(proto::FILE_STATE).exists());
        ipc.stop();
        let t0 = Instant::now();
        while dir.join(proto::FILE_STATE).exists() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!dir.join(proto::FILE_STATE).exists(), "state.json removed on stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_dir_needs_to_exist() {
        let root = tmp("def");
        let exe = root.join("plugins").join("AirLink").join("AirLink.exe");
        assert!(default_lua_dir(&exe).is_none());
        let m = root.join("plugins").join("cyber_engine_tweaks").join("mods").join("AirLink");
        std::fs::create_dir_all(&m).unwrap();
        assert_eq!(default_lua_dir(&exe), Some(m));
        let _ = std::fs::remove_dir_all(&root);
    }
}
