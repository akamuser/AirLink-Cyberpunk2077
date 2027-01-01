//! The engine thread: owns the sources, the lyric lookup, the aligner and the
//! display gate, and publishes a [`Snapshot`] about 20 times a second.
//!
//! Nothing here blocks for long: lookups, searches, capture start and player
//! commands run on their own short-lived threads and report back through the
//! same bounded message queue as the audio.

use crate::airtrack::AirTracker;
use crate::clock::SongClock;
use crate::gate::{self, AlignKind, Gate, GateInput, HideWhy, StatusKind, Timing, TrustInput};
use crate::state::*;
use airlink_align::soundmap::SoundMap;
use airlink_align::{AlignOptions, Aligner, State};
use airlink_lyrics::{Candidate, CandidateId, LookupResult, Lyrics, LyricsConfig, LyricsService, Status, TrackQuery};
use airlink_media::{AppCapture, CaptureTarget, MediaWatcher, NowPlaying, Selection};
use airlink_raop::access::{Access, ApprovalAnswer, ApprovalRequest};
use airlink_raop::dmap::TrackMeta;
use airlink_raop::log;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const QUEUE: usize = 4096;
const TICK: Duration = Duration::from_millis(50);
const PC_POLL: Duration = Duration::from_millis(100);
const ANALYZE_EVERY: Duration = Duration::from_millis(250);
const GRAPH_MAX: usize = 2400;
/// Audio kept for the aligner while the lookup runs.
const PENDING_SECONDS: usize = 20;
const LOOKUP_DEBOUNCE_AIRPLAY: Duration = Duration::from_millis(500);
const LOOKUP_DEBOUNCE_PC: Duration = Duration::from_millis(250);
const RESCORE_AT_MS: f64 = 45_000.0;
const TRUSTED_CONFIRM_AFTER: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
const NOTICE_SHOW: Duration = Duration::from_secs(8);
/// A source that vanishes for less than this is treated as still there
/// (Windows now-playing data has short gaps between tracks).
pub const SOURCE_HOLD: Duration = Duration::from_secs(2);
/// Audio chunks allowed in the queue at once. The rest of the queue is
/// reserved for commands, metadata and approvals, which must not be dropped.
const AUDIO_QUEUE_MAX: usize = 1500;
/// After this much audio without a confident aligner, log it (HANDOFF 3.6).
const LOW_CONF_AT_MS: f64 = 60_000.0;
/// Largest cover image the engine passes on.
const COVER_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Newly heard steps (0.5 s each) of the sound map before it is stored again.
const MAP_SAVE_STEPS: usize = 40;
/// Bars of the sound map on show.
const MAP_BARS: usize = 480;
/// In a long verse, every so many lines one is marked as a good one to place.
const MARK_EVERY: usize = 8;

static AUDIO_QUEUED: AtomicUsize = AtomicUsize::new(0);

/// Queue a chunk of audio unless audio already fills its share of the queue.
pub fn send_audio(tx: &SyncSender<Msg>, c: Chunk) {
    if AUDIO_QUEUED.load(Ordering::Relaxed) >= AUDIO_QUEUE_MAX {
        return;
    }
    AUDIO_QUEUED.fetch_add(1, Ordering::Relaxed);
    if tx.try_send(Msg::Audio(c)).is_err() {
        AUDIO_QUEUED.fetch_sub(1, Ordering::Relaxed);
    }
}

fn audio_taken() {
    let _ = AUDIO_QUEUED.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(1)));
}

/// True when a vanished source should still be treated as present.
pub fn hold_gap(has_prev: bool, has_new: bool, since: &mut Option<Instant>, now: Instant) -> bool {
    if has_new || !has_prev {
        *since = None;
        return false;
    }
    let s = *since.get_or_insert(now);
    now.saturating_duration_since(s) < SOURCE_HOLD
}

// ------------------------------------------------------------------ messages

pub enum ApMsg {
    SessionStart { conn_id: u64, label: String, rate: u32 },
    Metadata(TrackMeta),
    Artwork(Option<Arc<Vec<u8>>>),
    Progress { start: u32, cur: u32, end: u32 },
    Flush,
    SessionEnd { conn_id: u64 },
}

pub struct Chunk {
    pub src: SourceKind,
    pub rate: u32,
    pub channels: u16,
    pub data: Vec<i16>,
}

pub enum Msg {
    Ap(ApMsg),
    Audio(Chunk),
    Cmd(Cmd),
    Lookup { tgen: u64, result: Result<Box<LookupResult>, String> },
    Search { id: u64, result: Result<Vec<Candidate>, String> },
    Capture { session: String, result: Result<(AppCapture, String), String> },
    Approval { req: ApprovalRequest, reply: SyncSender<ApprovalAnswer> },
    Notice(String),
}

// ------------------------------------------------------------------- handle

pub struct EngineOptions {
    pub lyrics_dir: Option<PathBuf>,
    pub playout_ms: i32,
    /// Start the PC media watcher.
    pub pc: bool,
    pub follow: Follow,
    pub stream: Option<airlink_stream::StreamHandle>,
    pub access: Option<Arc<Access>>,
    /// Test hook: a ready-made lyrics service.
    pub service: Option<Arc<LyricsService>>,
}

type Repaint = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

pub struct EngineHandle {
    tx: SyncSender<Msg>,
    shared: Arc<Mutex<Arc<Snapshot>>>,
    repaint: Repaint,
    quit: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl EngineHandle {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        lock(&self.shared).clone()
    }

    pub fn sender(&self) -> SyncSender<Msg> {
        self.tx.clone()
    }

    pub fn cmd(&self, c: Cmd) {
        if matches!(c, Cmd::Quit) {
            self.quit.store(true, Ordering::SeqCst);
        }
        if self.tx.try_send(Msg::Cmd(c)).is_err() {
            log!("engine: command dropped (queue full or engine stopped)");
        }
    }

    /// Called from the engine thread after every published snapshot.
    pub fn set_repaint(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *lock(&self.repaint) = Some(f);
    }

    /// Stop the engine and wait for it.
    pub fn shutdown(&self) {
        // The flag cannot be lost to a full queue.
        self.quit.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(Msg::Cmd(Cmd::Quit));
        let j = lock(&self.join).take();
        if let Some(j) = j {
            let _ = j.join();
        }
    }
}

pub fn start(opts: EngineOptions) -> Result<EngineHandle, String> {
    let (tx, rx) = sync_channel::<Msg>(QUEUE);
    let shared = Arc::new(Mutex::new(Arc::new(Snapshot::new())));
    let repaint: Repaint = Arc::default();
    let svc = match opts.service.clone() {
        Some(s) => s,
        None => Arc::new(LyricsService::new(LyricsConfig {
            dir: opts.lyrics_dir.clone(),
            ..LyricsConfig::default()
        })),
    };
    let watcher = if opts.pc {
        match MediaWatcher::start() {
            Ok(w) => Some(Arc::new(Mutex::new(w))),
            Err(e) => {
                log!("pc media watcher unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    let quit = Arc::new(AtomicBool::new(false));
    let now = Instant::now();
    let long_ago = |d: Duration| now.checked_sub(d).unwrap_or(now);
    let mut eng = Engine {
        tx: tx.clone(),
        rx,
        shared: shared.clone(),
        repaint: repaint.clone(),
        svc,
        watcher,
        access: opts.access.clone(),
        stream: opts.stream.clone(),
        follow: opts.follow,
        pc_sel: None,
        ap: ApState { session: None, tracker: AirTracker::new(now, 44100), cover: None, cover_version: 0 },
        pc: PcState {
            np: None,
            clock: SongClock::new(now),
            ident: None,
            sessions: Vec::new(),
            last_poll: long_ago(PC_POLL),
            last_sessions: long_ago(Duration::from_secs(5)),
            gap_since: None,
            last_sound: None,
            silence_paused: false,
        },
        cap: Cap::Idle,
        cap_note: String::new(),
        cap_unwanted_since: None,
        source: None,
        track: None,
        next_gen: 1,
        manual_ms: 0,
        playout_ms: opts.playout_ms.clamp(0, 10_000),
        lyrics_enabled: true,
        graph: VecDeque::new(),
        graph_arc: Arc::default(),
        graph_dirty: false,
        curves: None,
        last_curves: now,
        last_graph: now,
        last_analyze: now,
        search: None,
        search_cands: Vec::new(),
        search_gen: 0,
        approvals: Vec::new(),
        access_view: AccessView::default(),
        last_access: long_ago(Duration::from_secs(5)),
        notice: None,
        quit: false,
        quit_flag: quit.clone(),
    };
    let join = std::thread::Builder::new()
        .name("airlink-engine".into())
        .spawn(move || {
            while !eng.quit && !eng.quit_flag.load(Ordering::SeqCst) {
                let r = catch_unwind(AssertUnwindSafe(|| eng.step()));
                if r.is_err() {
                    log!("engine: internal error caught; dropping the current track state");
                    eng.track = None;
                    eng.notice = Some(("internal error (see log); state was reset".into(), Instant::now()));
                }
            }
            eng.shutdown_sources();
        })
        .map_err(|e| format!("cannot start engine thread: {e}"))?;
    Ok(EngineHandle { tx, shared, repaint, quit, join: Mutex::new(Some(join)) })
}

// -------------------------------------------------------------------- state

struct ApSession {
    conn_id: u64,
    label: String,
}

struct ApState {
    session: Option<ApSession>,
    tracker: AirTracker,
    cover: Option<Arc<Vec<u8>>>,
    cover_version: u64,
}

type PcIdent = (String, String, String, Option<u64>);

struct PcState {
    np: Option<NowPlaying>,
    clock: SongClock,
    ident: Option<PcIdent>,
    sessions: Vec<airlink_media::SessionInfo>,
    last_poll: Instant,
    last_sessions: Instant,
    /// Since when `now_playing` has been empty (see [`hold_gap`]).
    gap_since: Option<Instant>,
    /// Last time the captured player audio was not silent.
    last_sound: Option<Instant>,
    /// The clock is frozen because the player went silent while still reporting "playing".
    silence_paused: bool,
}

/// A PC player can keep reporting "playing" after the user paused it (seen with
/// Brave). The captured audio decides then: this long without sound while the
/// capture runs counts as paused. A real quiet passage self-corrects: the clock
/// follows the player's reported position again as soon as sound returns.
const PC_SILENCE_PAUSE: Duration = Duration::from_secs(2);
/// Samples with a larger magnitude count as sound (about -72 dBFS).
const PC_SOUND_LEVEL: i16 = 8;

/// True when the player says "playing" but its captured audio has been silent
/// for [`PC_SILENCE_PAUSE`] (only judged while capturing and after sound was heard once).
fn silent_while_playing(reported_playing: bool, capturing: bool, last_sound: Option<Instant>, now: Instant) -> bool {
    reported_playing && capturing && last_sound.is_some_and(|t| now.saturating_duration_since(t) >= PC_SILENCE_PAUSE)
}

enum Cap {
    Idle,
    Starting,
    Running { session: String, handle: AppCapture },
}

enum CapAction {
    Nothing,
    Start(String),
    Stop,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Ident {
    Air(u64, u64),
    Pc(PcIdent),
}

struct PendChunk {
    pos: Option<i64>,
    rate: u32,
    channels: u16,
    data: Vec<i16>,
}

struct TrackCtx {
    tgen: u64,
    ident: Ident,
    src: SourceKind,
    clean_source: bool,
    lookup_due: Option<Instant>,
    /// What the lookup asked for.
    query: Option<TrackQuery>,
    result: Option<Box<LookupResult>>,
    cands: Vec<Candidate>,
    chosen: Option<usize>,
    trusted: bool,
    /// Names and length fit: shown without waiting for the aligner.
    fits: bool,
    /// Lyrics without times, while names and length fit.
    untimed: Option<Untimed>,
    /// The lookup did not know the length: choose among its results again when it arrives.
    length_missing: bool,
    remembered: bool,
    /// Picked by hand during this play.
    user_picked: bool,
    /// The match memory holds a pick by hand for this song (from now or from an earlier play).
    picked: bool,
    hidden: bool,
    base_offset_ms: i64,
    base_tempo: f64,
    aligner: Option<Aligner>,
    aligner_paused: bool,
    pending: VecDeque<PendChunk>,
    pending_samples: usize,
    buffering: bool,
    fed_ms: f64,
    rescored: u8,
    low_conf_logged: bool,
    last_confirm: Option<(Instant, i64)>,
    confirmed_written: bool,
    started: Instant,
    error: Option<String>,
}

struct Engine {
    tx: SyncSender<Msg>,
    rx: Receiver<Msg>,
    shared: Arc<Mutex<Arc<Snapshot>>>,
    repaint: Repaint,
    svc: Arc<LyricsService>,
    watcher: Option<Arc<Mutex<MediaWatcher>>>,
    access: Option<Arc<Access>>,
    stream: Option<airlink_stream::StreamHandle>,
    follow: Follow,
    pc_sel: Option<String>,
    ap: ApState,
    pc: PcState,
    cap: Cap,
    cap_note: String,
    cap_unwanted_since: Option<Instant>,
    source: Option<SourceKind>,
    track: Option<TrackCtx>,
    next_gen: u64,
    manual_ms: i32,
    playout_ms: i32,
    lyrics_enabled: bool,
    graph: VecDeque<GraphPt>,
    graph_arc: Arc<Vec<GraphPt>>,
    graph_dirty: bool,
    curves: Option<Arc<Curves>>,
    last_curves: Instant,
    last_graph: Instant,
    last_analyze: Instant,
    search: Option<Arc<SearchView>>,
    search_cands: Vec<Candidate>,
    search_gen: u64,
    approvals: Vec<(PendingApproval, SyncSender<ApprovalAnswer>)>,
    access_view: AccessView,
    last_access: Instant,
    notice: Option<(String, Instant)>,
    quit: bool,
    quit_flag: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn align_kind(s: State) -> AlignKind {
    match s {
        State::Guessing { .. } => AlignKind::Guessing,
        State::Synced => AlignKind::Synced,
        State::Unsure => AlignKind::Unsure,
        State::Instrumental => AlignKind::Instrumental,
    }
}

fn cand_label(c: &Candidate) -> String {
    let d = c.duration_ms.map(|d| format!("{}:{:02}", d / 60000, d / 1000 % 60)).unwrap_or_else(|| "?".into());
    format!("{} - {} ({d}, {})", short(&c.artist), short(&c.title), c.id.as_str())
}

fn trust_of(clean_source: bool, q: &TrackQuery, c: &Candidate) -> bool {
    gate::trusted_match(&TrustInput {
        clean_source,
        src_artist: q.artist.as_deref().unwrap_or(""),
        src_title: &q.title,
        src_duration_ms: q.duration_ms,
        cand_artist: &c.artist,
        cand_title: &c.title,
        cand_duration_ms: c.duration_ms,
    })
}

/// The first candidate whose names and length both fit.
fn best_fit(cands: &[Candidate], song_ms: Option<u64>) -> Option<usize> {
    cands.iter().position(|c| c.names_fit && gate::length_fits(song_ms, c.duration_ms))
}

impl TrackCtx {
    /// Judges the chosen candidate by names and length, with what the source says now.
    fn judge(&mut self, q: &TrackQuery) {
        let Some(c) = self.chosen.and_then(|i| self.cands.get(i)) else { return };
        self.trusted = trust_of(self.clean_source, q, c);
        // A pick by hand needs no names, but estimated times need the length.
        self.fits = (c.names_fit || self.picked) && gate::length_fits(q.duration_ms, c.duration_ms);
        let song_ms = q.duration_ms.filter(|_| self.fits && !c.is_timed());
        if self.untimed.as_ref().map(|u| u.song_ms) != song_ms {
            self.untimed = song_ms.and_then(|ms| Untimed::new(&c.lyrics, ms));
        }
    }

    /// Stores the sound map, for the next time this song plays.
    fn keep_map(&mut self, svc: &LyricsService) {
        let (Some(u), Some(r)) = (self.untimed.as_mut(), self.result.as_ref()) else { return };
        if u.loaded && u.map.new_steps() > 0 {
            if let Err(e) = svc.keep_sound_map(&r.source_key, &u.map.bytes()) {
                log!("lyrics: could not store the sound map: {e}");
            }
        }
    }
}

/// Lyrics without times: spread over the song, between the lines the player placed on the sound map.
struct Untimed {
    song_ms: u64,
    /// With the times to show.
    lyrics: Lyrics,
    /// Number and start (ms) of the placed lines, both rising.
    placed: Vec<(usize, i64)>,
    map: SoundMap,
    /// What earlier plays left was looked for.
    loaded: bool,
    view: PlaceView,
    /// `map.new_steps()` when `view.bars` was made.
    bars_at: usize,
}

/// Unique, also after a restart: `lines.json` of an earlier run must not look like the current one.
fn next_rev() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::fileipc::unix_ms();
    LAST.try_update(Ordering::Relaxed, Ordering::Relaxed, |l| Some(now.max(l + 1))).map_or(now, |l| now.max(l + 1))
}

impl Untimed {
    fn new(l: &Lyrics, song_ms: u64) -> Option<Untimed> {
        let map = SoundMap::new(song_ms);
        let view = PlaceView { id: next_rev(), song_ms, lines: Default::default(), bars: Arc::new(map.bars(MAP_BARS)) };
        let mut u = Untimed { song_ms, lyrics: l.estimated(song_ms, &[])?, placed: Vec::new(), map, loaded: false, view, bars_at: 0 };
        u.set_placed(Vec::new());
        Some(u)
    }

    fn set_placed(&mut self, placed: Vec<(usize, i64)>) {
        self.placed = placed;
        if let Some(l) = self.lyrics.estimated(self.song_ms, &self.placed) {
            self.lyrics = l;
        }
        let mut since_mark = 0;
        let lines = self
            .lyrics
            .sung_lines()
            .iter()
            .zip(self.lyrics.lines.iter().filter(|l| !l.text.is_empty()))
            .enumerate()
            .map(|(i, (s, l))| {
                let mark = i == 0 || s.verse || since_mark + 1 == MARK_EVERY;
                since_mark = if mark { 0 } else { since_mark + 1 };
                airlink_proto::FileLine { ms: l.t_ms, text: short(s.text), mark, placed: self.placed.iter().any(|p| p.0 == i) }
            })
            .collect();
        let rev = next_rev();
        self.view.lines = Arc::new(airlink_proto::FileLines { rev, lines, end: rev });
    }

    /// Line `line` starts at `ms`; other placed lines that contradict this are dropped. `None`: not placed.
    fn place(&mut self, line: usize, ms: Option<i64>) {
        if line >= self.view.lines.lines.len() {
            return;
        }
        let mut placed = std::mem::take(&mut self.placed);
        placed.retain(|&(i, t)| i != line && ms.is_none_or(|ms| if i < line { t < ms } else { t > ms }));
        if let Some(ms) = ms {
            placed.push((line, ms.clamp(0, self.song_ms as i64)));
            placed.sort_unstable();
        }
        self.set_placed(placed);
    }
}

/// Names from LRCLIB for a list: one line, not endless.
fn short(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect()
}

fn lines_of(c: &Candidate) -> Vec<(i64, String)> {
    if !c.lyrics.synced {
        return Vec::new();
    }
    c.lyrics.lines.iter().map(|l| (l.t_ms, l.text.clone())).collect()
}

impl Engine {
    fn shutdown_sources(&mut self) {
        // Dropping the capture and the watcher stops their threads.
        self.cap = Cap::Idle;
        self.watcher = None;
    }

    /// One loop iteration: wait for a message (or the next tick), handle it,
    /// then tick.
    fn step(&mut self) {
        match self.rx.recv_timeout(TICK) {
            Ok(m) => {
                self.handle(m, Instant::now());
                // Drain what is queued, bounded so a flood cannot starve ticks.
                for _ in 0..2000 {
                    match self.rx.try_recv() {
                        Ok(m) => self.handle(m, Instant::now()),
                        Err(_) => break,
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                self.quit = true;
                return;
            }
        }
        if self.quit {
            return;
        }
        let now = Instant::now();
        self.ap.tracker.tick(now);
        self.tick(now);
    }

    // ------------------------------------------------------------- messages

    fn handle(&mut self, m: Msg, now: Instant) {
        match m {
            Msg::Ap(a) => self.handle_ap(a, now),
            Msg::Audio(c) => {
                audio_taken();
                self.handle_audio(c, now)
            }
            Msg::Cmd(c) => self.handle_cmd(c, now),
            Msg::Lookup { tgen, result } => self.on_lookup(tgen, result),
            Msg::Search { id, result } => self.on_search(id, result, now),
            Msg::Capture { session, result } => match result {
                Ok((handle, what)) => {
                    let wanted = self.source == Some(SourceKind::Pc) && self.pc.np.as_ref().is_some_and(|n| n.session_id == session);
                    if wanted {
                        self.cap_note = what;
                        self.cap = Cap::Running { session, handle };
                    } else {
                        self.cap = Cap::Idle;
                        std::thread::spawn(move || drop(handle));
                    }
                }
                Err(e) => {
                    log!("capture: {e}");
                    self.cap_note = format!("capture failed: {e}");
                    self.cap = Cap::Idle;
                    self.cap_unwanted_since = Some(now); // back off before retrying
                }
            },
            Msg::Approval { req, reply } => {
                if self.approvals.len() >= 16 {
                    let _ = reply.try_send(ApprovalAnswer::Deny);
                } else {
                    let p = PendingApproval {
                        req_id: req.req_id,
                        label: req.label.clone(),
                        ip: req.ip.to_string(),
                        mac: req.mac.clone(),
                        host: req.host.clone(),
                        deadline: now + req.timeout,
                        total: req.timeout,
                        denials: req.denials,
                        recommend_block: req.recommend_block,
                    };
                    self.approvals.push((p, reply));
                }
            }
            Msg::Notice(s) => self.notice = Some((s, now)),
        }
    }

    fn handle_ap(&mut self, a: ApMsg, now: Instant) {
        match a {
            ApMsg::SessionStart { conn_id, label, rate } => {
                self.ap.session = Some(ApSession { conn_id, label });
                self.ap.tracker = AirTracker::new(now, rate);
                self.ap.cover = None;
            }
            ApMsg::Metadata(m) => {
                if self.ap.session.is_some() && self.ap.tracker.on_metadata(&m, now) {
                    self.ap.cover = None;
                }
            }
            ApMsg::Artwork(img) => {
                self.ap.cover = img.filter(|b| b.len() <= COVER_MAX_BYTES);
                self.ap.cover_version += 1;
            }
            ApMsg::Progress { start, cur, end } => {
                if self.ap.session.is_some() {
                    self.ap.tracker.on_progress(start, cur, end, now);
                }
            }
            ApMsg::Flush => self.ap.tracker.on_flush(now),
            ApMsg::SessionEnd { conn_id } => {
                if self.ap.session.as_ref().is_some_and(|s| s.conn_id == conn_id) {
                    self.ap.session = None;
                    self.ap.tracker = AirTracker::new(now, 44100);
                    self.ap.cover = None;
                }
            }
        }
    }

    fn song_pos(&self, now: Instant) -> Option<i64> {
        match self.source? {
            SourceKind::AirPlay => self.ap.tracker.position(now),
            SourceKind::Pc => self.pc.clock.pos(now),
        }
    }

    fn source_running(&self) -> bool {
        match self.source {
            Some(SourceKind::AirPlay) => self.ap.session.is_some() && !self.ap.tracker.paused(),
            Some(SourceKind::Pc) => self.pc.np.as_ref().is_some_and(|n| n.playing) && !self.pc.silence_paused,
            None => false,
        }
    }

    fn handle_audio(&mut self, c: Chunk, now: Instant) {
        if c.src == SourceKind::AirPlay && self.ap.session.is_some() {
            let silent = c.data.iter().all(|&s| s == 0);
            self.ap.tracker.on_audio(c.data.len() / c.channels.max(1) as usize, silent, now);
        }
        if c.src == SourceKind::Pc && c.data.iter().any(|&s| s.unsigned_abs() > PC_SOUND_LEVEL as u16) {
            self.pc.last_sound = Some(now);
        }
        if Some(c.src) != self.source || c.data.is_empty() || !self.source_running() {
            return;
        }
        let pos = self.song_pos(now);
        let Some(t) = self.track.as_mut() else { return };
        if t.src != c.src {
            return;
        }
        let frames = c.data.len() as f64 / c.channels.max(1) as f64;
        t.fed_ms += frames * 1000.0 / c.rate.max(1) as f64;
        if let Some(a) = t.aligner.as_mut() {
            a.push_audio_i16(&c.data, c.rate, c.channels, pos);
        } else if let Some(u) = t.untimed.as_mut() {
            u.map.push_audio_i16(&c.data, c.rate, c.channels, pos);
        } else if t.buffering {
            t.pending_samples += c.data.len();
            t.pending.push_back(PendChunk { pos, rate: c.rate, channels: c.channels, data: c.data });
            let cap = PENDING_SECONDS * 48_000 * 2;
            while t.pending_samples > cap {
                match t.pending.pop_front() {
                    Some(p) => t.pending_samples -= p.data.len(),
                    None => break,
                }
            }
        }
    }

    // ------------------------------------------------------------- commands

    fn handle_cmd(&mut self, c: Cmd, now: Instant) {
        match c {
            Cmd::Quit => self.quit = true,
            Cmd::SetFollow(f) => self.follow = f,
            Cmd::SelectPc(s) => self.pc_sel = s,
            Cmd::SetManualMs(v) => self.manual_ms = v.clamp(-3000, 3000),
            Cmd::SetPlayoutMs(v) => self.playout_ms = v.clamp(0, 10_000),
            Cmd::SetLyricsEnabled(on) => self.lyrics_enabled = on,
            Cmd::Answer { req_id, answer } => {
                if let Some(i) = self.approvals.iter().position(|(p, _)| p.req_id == req_id) {
                    let (_, reply) = self.approvals.remove(i);
                    let _ = reply.try_send(answer);
                }
            }
            Cmd::PcControl(ctl) => {
                let Some(w) = self.watcher.clone() else { return };
                let sel = self.pc_selection();
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let r = {
                        let w = lock(&w);
                        match ctl {
                            PcControl::Play => w.play(&sel),
                            PcControl::Pause => w.pause(&sel),
                            PcControl::Next => w.next(&sel),
                            PcControl::Prev => w.previous(&sel),
                        }
                    };
                    let msg = match r {
                        Ok(true) => return,
                        Ok(false) => "The player did not accept the command".to_string(),
                        Err(e) => format!("Player command failed: {e}"),
                    };
                    let _ = tx.try_send(Msg::Notice(msg));
                });
            }
            Cmd::Resync => {
                if let Some(t) = self.track.as_mut() {
                    if let (Some(a), Some(c)) = (t.aligner.as_mut(), t.chosen.and_then(|i| t.cands.get(i))) {
                        a.set_lyrics(&lines_of(c));
                        t.rescored = 0;
                    }
                }
            }
            Cmd::WrongLyrics => self.wrong_lyrics(),
            Cmd::Hide(h) => {
                let mut relookup = false;
                if let Some(t) = self.track.as_mut() {
                    if let Some(key) = t.result.as_ref().map(|r| r.source_key.clone()) {
                        if h {
                            self.svc.hide(&key);
                        } else {
                            self.svc.unhide(&key);
                            // A lookup that came back "hidden" has no candidates: ask again.
                            relookup = t.result.as_ref().is_some_and(|r| r.status == Status::Hidden);
                        }
                        t.hidden = h;
                    }
                }
                if relookup {
                    self.track = None; // ensure_track starts a fresh lookup
                    self.reset_track_views();
                }
            }
            Cmd::SearchAgain => self.search_again(),
            Cmd::Search(text) => self.start_search(text),
            Cmd::PickResult { search, id } => self.pick_result(search, &id),
            Cmd::AutoLyrics => self.auto_lyrics(now),
            Cmd::PlaceLine { place, line, ms } => self.place_lines(place, |u| u.place(line, ms)),
            Cmd::PlaceClear { place } => self.place_lines(place, |u| u.set_placed(Vec::new())),
        }
    }

    fn pc_selection(&self) -> Selection {
        match &self.pc_sel {
            Some(id) => Selection::Session(id.clone()),
            None => Selection::Auto,
        }
    }

    /// Memory key of the playing song, also while its lookup is not back yet.
    fn track_key(&self) -> Option<String> {
        let t = self.track.as_ref()?;
        if let Some(r) = &t.result {
            return Some(r.source_key.clone());
        }
        let q = match &t.query {
            Some(q) => q.clone(),
            // The source may already report the next song.
            None if self.desired_ident().as_ref() == Some(&t.ident) => self.current_query()?,
            None => return None,
        };
        Some(self.svc.source_key_for(&q))
    }

    fn wrong_lyrics(&mut self) {
        let svc = self.svc.clone();
        let key = self.track_key();
        let song_ms = self.current_query().and_then(|q| q.duration_ms);
        let Some(t) = self.track.as_mut() else { return };
        let (Some(ci), Some(key)) = (t.chosen, key) else { return };
        if ci < t.cands.len() {
            let c = t.cands.remove(ci);
            svc.mark_wrong(&key, &c.id);
        }
        t.chosen = None;
        t.user_picked = false;
        t.picked = false;
        t.remembered = false;
        t.confirmed_written = false;
        t.last_confirm = None;
        t.trusted = false;
        t.base_offset_ms = 0;
        t.base_tempo = 1.0;
        if t.cands.is_empty() {
            t.aligner = None;
        } else {
            let next = best_fit(&t.cands, song_ms).unwrap_or(0);
            self.install_candidate(next);
        }
    }

    /// Changes the placed lines, if `place` still names the lyrics on show, and remembers them.
    fn place_lines(&mut self, place: u64, change: impl FnOnce(&mut Untimed)) {
        let Some(t) = self.track.as_mut() else { return };
        let (Some(u), Some(r), Some(c)) = (t.untimed.as_mut(), t.result.as_ref(), t.chosen.and_then(|i| t.cands.get(i))) else { return };
        if u.view.id != place {
            return;
        }
        change(u);
        log!("lyrics #{}: {} line(s) placed by hand", t.tgen, u.placed.len());
        if let Err(e) = self.svc.keep_placed(&r.source_key, &c.id, &u.placed) {
            log!("lyrics: could not store the placed lines: {e}");
        }
    }

    fn search_again(&mut self) {
        let Some(t) = self.track.as_mut() else { return };
        let Some(key) = t.result.as_ref().map(|r| r.source_key.clone()) else { return };
        t.result = None;
        t.error = None;
        t.cands.clear();
        t.chosen = None;
        t.hidden = false;
        let (svc, tx, tgen) = (self.svc.clone(), self.tx.clone(), t.tgen);
        std::thread::spawn(move || {
            let r = catch_unwind(AssertUnwindSafe(|| svc.search_again(&key)));
            let result = match r {
                Ok(Some(r)) => Ok(Box::new(r)),
                Ok(None) => Err("this song was not looked up in this session".to_string()),
                Err(_) => Err("lookup crashed".to_string()),
            };
            let _ = tx.send(Msg::Lookup { tgen, result });
        });
    }

    fn start_search(&mut self, text: String) {
        let busy = self.search.as_ref().is_some_and(|s| s.state == SearchState::Busy);
        // Lyrics off: no network traffic.
        if !self.lyrics_enabled || busy || text.trim().is_empty() {
            return;
        }
        self.search_gen += 1;
        self.search_cands.clear();
        let id = self.search_gen;
        self.search = Some(Arc::new(SearchView { id, state: SearchState::Busy, hits: Vec::new() }));
        let duration_ms = self.current_query().and_then(|q| q.duration_ms);
        let (svc, tx) = (self.svc.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| svc.search_text(&text, duration_ms))).unwrap_or_else(|_| Err("search crashed".into()));
            let _ = tx.send(Msg::Search { id, result });
        });
    }

    fn on_search(&mut self, id: u64, result: Result<Vec<Candidate>, String>, now: Instant) {
        if self.search.as_ref().is_none_or(|s| s.id != id) {
            return; // for a song that is over
        }
        let (state, cands) = match result {
            Ok(v) => (SearchState::Done, v),
            Err(e) => {
                log!("lyrics search #{id}: {e}");
                self.notice = Some((format!("Search: {e}"), now));
                (SearchState::Failed, Vec::new())
            }
        };
        if state == SearchState::Done && cands.is_empty() {
            self.notice = Some(("Search: nothing found".into(), now));
        }
        let hits = cands
            .iter()
            .map(|c| SearchHit {
                id: c.id.as_str().to_string(),
                title: short(&c.title),
                artist: short(&c.artist),
                album: short(c.album.as_deref().unwrap_or("")),
                duration_ms: c.duration_ms,
                synced: c.is_timed(),
                text: c.lyrics.plain.is_some() && !c.lyrics.instrumental,
            })
            .collect();
        self.search_cands = cands;
        self.search = Some(Arc::new(SearchView { id, state, hits }));
    }

    fn pick_result(&mut self, search: u64, id: &str) {
        // Only from the list on screen: an older list belongs to another search or another song.
        if self.search.as_ref().is_none_or(|s| s.id != search) {
            return;
        }
        let Some(c) = self.search_cands.iter().find(|c| c.id.as_str() == id).cloned() else { return };
        let Some(key) = self.track_key() else { return };
        let Some(t) = self.track.as_mut() else { return };
        let in_use = t.chosen.and_then(|i| t.cands.get(i)).is_some_and(|x| x.id == c.id);
        if in_use && t.picked {
            return; // a double click
        }
        self.svc.pick(&key, &c.id);
        log!("lyrics #{}: {} picked by hand", t.tgen, cand_label(&c));
        t.picked = true;
        t.user_picked = true;
        t.confirmed_written = true;
        t.hidden = false;
        t.error = None;
        if in_use {
            return; // already on screen: keep its timing
        }
        t.remembered = false;
        t.last_confirm = None;
        t.base_offset_ms = 0;
        t.base_tempo = 1.0;
        let idx = match t.cands.iter().position(|x| x.id == c.id) {
            Some(p) => p,
            None => {
                t.cands.insert(0, c);
                0
            }
        };
        self.install_candidate(idx);
    }

    /// Back from a pick to what AirLink finds by itself.
    fn auto_lyrics(&mut self, now: Instant) {
        let Some(key) = self.track_key() else { return };
        let Some(t) = self.track.take_if(|t| t.picked) else { return };
        self.svc.unpick(&key);
        log!("lyrics #{}: pick dropped, back to automatic (track #{})", t.tgen, self.next_gen);
        // As if the song had just started, but the search results stay: another one may be right.
        self.begin_track(t.ident, t.src, t.clean_source, now);
    }

    // ----------------------------------------------------------------- tick

    fn tick(&mut self, now: Instant) {
        self.poll_pc(now);
        self.choose_source();
        self.ensure_track(now);
        self.manage_capture(now);
        self.start_lookup_if_due(now);
        self.sync_aligner_pause();
        self.update_untimed();
        self.approvals.retain(|(p, _)| p.deadline > now);
        if now.duration_since(self.last_analyze) >= ANALYZE_EVERY {
            self.last_analyze = now;
            if let Some(a) = self.track.as_mut().and_then(|t| t.aligner.as_mut()) {
                a.analyze();
            }
            self.refresh_trust();
            self.maybe_rescore();
            self.log_low_confidence();
            self.maybe_confirm(now);
            self.record_graph(now);
        }
        if now.duration_since(self.last_curves) >= Duration::from_secs(1) {
            self.last_curves = now;
            self.curves = self.track.as_ref().and_then(|t| t.aligner.as_ref()).map(|a| {
                let d = a.debug_curves();
                Arc::new(Curves { t0_ms: d.t0_ms, hop_ms: d.hop_ms, measured: d.measured, expected: d.expected, conf: d.correlation_conf })
            });
        }
        if now.duration_since(self.last_access) >= Duration::from_secs(1) {
            self.last_access = now;
            if let Some(a) = &self.access {
                let c = a.config();
                self.access_view = AccessView {
                    mode: format!("{:?}", c.mode),
                    password: c.password.is_some(),
                    allowed: c.allow.len(),
                    blocked: c.block.len(),
                    recent: a.recent_attempts().into_iter().rev().take(10).collect(),
                };
            }
        }
        if self.graph_dirty && now.duration_since(self.last_graph) >= Duration::from_millis(500) {
            self.last_graph = now;
            self.graph_dirty = false;
            self.graph_arc = Arc::new(self.graph.iter().copied().collect());
        }
        if self.notice.as_ref().is_some_and(|(_, at)| now.duration_since(*at) > NOTICE_SHOW) {
            self.notice = None;
        }
        let snap = Arc::new(self.build_snapshot(now));
        *lock(&self.shared) = snap;
        let cb = lock(&self.repaint).clone();
        if let Some(f) = cb {
            f();
        }
    }

    // ------------------------------------------------------------- PC source

    fn poll_pc(&mut self, now: Instant) {
        let Some(w) = self.watcher.clone() else { return };
        if now.duration_since(self.pc.last_poll) < PC_POLL {
            return;
        }
        // A player command may hold the lock for seconds: skip this poll then.
        let Ok(w) = w.try_lock() else { return };
        self.pc.last_poll = now;
        if now.duration_since(self.pc.last_sessions) >= Duration::from_secs(1) {
            self.pc.last_sessions = now;
            self.pc.sessions = w.sessions();
        }
        let np = w.now_playing(&self.pc_selection());
        drop(w);
        if hold_gap(self.pc.np.is_some(), np.is_some(), &mut self.pc.gap_since, now) {
            return; // a short gap in the player data: keep the track and the clock
        }
        match &np {
            Some(n) => {
                self.pc.clock.set_duration(n.duration_ms.map(|d| d as i64));
                let ident: PcIdent = (n.session_id.clone(), n.title.clone(), n.artist.clone(), n.duration_ms);
                if self.pc.ident.as_ref() != Some(&ident) {
                    self.pc.clock.clear(now);
                    self.pc.ident = Some(ident);
                    self.pc.last_sound = None;
                    self.pc.silence_paused = false;
                }
                let capturing = matches!(&self.cap, Cap::Running { session, .. } if *session == n.session_id);
                if silent_while_playing(n.playing, capturing, self.pc.last_sound, now) {
                    if !self.pc.silence_paused {
                        // Freeze where the sound stopped, not 2 s later.
                        let at = self.pc.last_sound.unwrap_or(now);
                        if let Some(p) = self.pc.clock.pos(at) {
                            self.pc.clock.set(p, now, false);
                        }
                        self.pc.silence_paused = true;
                        log!("pc: no sound for 2 s while the player says playing: treating it as paused");
                    }
                } else {
                    if self.pc.silence_paused {
                        self.pc.silence_paused = false;
                        log!("pc: sound is back: following the player's position again");
                    }
                    match n.position_ms {
                        Some(p) => self.pc.clock.observe(p as i64, now, n.playing, 800),
                        None => self.pc.clock.clear(now),
                    }
                }
            }
            None => {
                self.pc.ident = None;
                self.pc.clock.clear(now);
                self.pc.last_sound = None;
                self.pc.silence_paused = false;
            }
        }
        self.pc.np = np;
    }

    fn manage_capture(&mut self, now: Instant) {
        let wanted: Option<String> = if self.source == Some(SourceKind::Pc) {
            self.pc.np.as_ref().filter(|n| n.playing && !n.title.is_empty()).map(|n| n.session_id.clone())
        } else {
            None
        };
        let action = match (&self.cap, &wanted) {
            (Cap::Idle, Some(s)) => {
                if self.cap_unwanted_since.is_some_and(|t| now.duration_since(t) < Duration::from_secs(10)) {
                    CapAction::Nothing // backing off after a failure
                } else {
                    CapAction::Start(s.clone())
                }
            }
            (Cap::Running { session, .. }, Some(s)) if session == s => {
                self.cap_unwanted_since = None;
                CapAction::Nothing
            }
            (Cap::Running { .. }, w) => {
                // Keep the capture a few seconds across pauses and track gaps.
                let since = *self.cap_unwanted_since.get_or_insert(now);
                if w.is_some() || now.duration_since(since) > Duration::from_secs(5) { CapAction::Stop } else { CapAction::Nothing }
            }
            _ => CapAction::Nothing,
        };
        match action {
            CapAction::Nothing => {}
            CapAction::Stop => {
                if let Cap::Running { handle, .. } = std::mem::replace(&mut self.cap, Cap::Idle) {
                    std::thread::spawn(move || drop(handle));
                }
                self.cap_unwanted_since = None;
                self.cap_note.clear();
            }
            CapAction::Start(s) => {
                self.cap_unwanted_since = None;
                let Some(info) = self.pc.sessions.iter().find(|x| x.id == s).cloned() else { return };
                self.cap = Cap::Starting;
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| start_capture(&info, &tx)))
                        .unwrap_or_else(|_| Err("capture start crashed".to_string()));
                    let _ = tx.send(Msg::Capture { session: s, result });
                });
            }
        }
    }

    // -------------------------------------------------------- source / track

    fn choose_source(&mut self) {
        let ap_has = self.ap.session.is_some();
        let pc_has = self.pc.np.is_some();
        let ap_playing = ap_has && self.ap.tracker.meta.title.is_some() && !self.ap.tracker.paused();
        let pc_playing = self.pc.np.as_ref().is_some_and(|n| n.playing);
        let new = match self.follow {
            // The music folder plays as an AirPlay-like session.
            Follow::AirPlay | Follow::Folder => ap_has.then_some(SourceKind::AirPlay),
            Follow::Pc => pc_has.then_some(SourceKind::Pc),
            Follow::Auto => {
                if ap_playing {
                    Some(SourceKind::AirPlay)
                } else if pc_playing {
                    Some(SourceKind::Pc)
                } else {
                    match self.source {
                        Some(SourceKind::AirPlay) if ap_has => Some(SourceKind::AirPlay),
                        Some(SourceKind::Pc) if pc_has => Some(SourceKind::Pc),
                        _ if ap_has => Some(SourceKind::AirPlay),
                        _ if pc_has => Some(SourceKind::Pc),
                        _ => None,
                    }
                }
            }
        };
        if new != self.source {
            log!("source: {:?} -> {:?}", self.source.map(SourceKind::name), new.map(SourceKind::name));
            self.source = new;
            self.track = None;
            self.reset_track_views();
        }
    }

    fn reset_track_views(&mut self) {
        self.graph.clear();
        self.graph_arc = Arc::default();
        self.curves = None;
        self.search = None;
        self.search_cands.clear();
    }

    fn desired_ident(&self) -> Option<Ident> {
        match self.source? {
            SourceKind::AirPlay => {
                let s = self.ap.session.as_ref()?;
                self.ap.tracker.meta.title.as_ref()?;
                Some(Ident::Air(s.conn_id, self.ap.tracker.generation))
            }
            SourceKind::Pc => {
                let n = self.pc.np.as_ref()?;
                if n.title.trim().is_empty() {
                    return None;
                }
                Some(Ident::Pc((n.session_id.clone(), n.title.clone(), n.artist.clone(), n.duration_ms)))
            }
        }
    }

    fn ensure_track(&mut self, now: Instant) {
        let want = self.desired_ident();
        if self.track.as_ref().map(|t| &t.ident) == want.as_ref() {
            return;
        }
        self.reset_track_views();
        let Some(ident) = want else {
            self.track = None;
            return;
        };
        let src = self.source.unwrap_or(SourceKind::AirPlay);
        let clean_source = match src {
            SourceKind::AirPlay => true,
            SourceKind::Pc => self.pc.np.as_ref().is_some_and(|n| gate::is_clean_pc_app(&n.session_id)),
        };
        let debounce = if src == SourceKind::AirPlay { LOOKUP_DEBOUNCE_AIRPLAY } else { LOOKUP_DEBOUNCE_PC };
        log!("track #{}: new track on {}", self.next_gen, src.name());
        self.begin_track(ident, src, clean_source, now + debounce);
    }

    /// A new track state (and number, so that answers for the one before are ignored), looked up at `lookup_at`.
    fn begin_track(&mut self, ident: Ident, src: SourceKind, clean_source: bool, lookup_at: Instant) {
        let tgen = self.next_gen;
        self.next_gen += 1;
        if let Some(t) = self.track.as_mut() {
            t.keep_map(&self.svc);
        }
        self.track = Some(TrackCtx {
            tgen,
            ident,
            src,
            clean_source,
            lookup_due: Some(lookup_at),
            query: None,
            result: None,
            cands: Vec::new(),
            chosen: None,
            trusted: false,
            fits: false,
            untimed: None,
            length_missing: false,
            remembered: false,
            user_picked: false,
            picked: false,
            hidden: false,
            base_offset_ms: 0,
            base_tempo: 1.0,
            aligner: None,
            aligner_paused: false,
            pending: VecDeque::new(),
            pending_samples: 0,
            buffering: true,
            fed_ms: 0.0,
            rescored: 0,
            low_conf_logged: false,
            last_confirm: None,
            confirmed_written: false,
            started: Instant::now(),
            error: None,
        });
    }

    /// What the source says about the current track.
    fn current_query(&self) -> Option<TrackQuery> {
        match self.source? {
            SourceKind::AirPlay => {
                let m = &self.ap.tracker.meta;
                Some(TrackQuery {
                    app: "AirPlay".into(),
                    title: m.title.clone()?,
                    artist: m.artist.clone(),
                    album: m.album.clone(),
                    duration_ms: self.ap.tracker.duration_ms().map(|d| d as u64),
                })
            }
            SourceKind::Pc => {
                let n = self.pc.np.as_ref()?;
                Some(TrackQuery {
                    app: n.session_id.clone(),
                    title: n.title.clone(),
                    artist: Some(n.artist.clone()).filter(|a| !a.trim().is_empty()),
                    album: Some(n.album.clone()).filter(|a| !a.trim().is_empty()),
                    duration_ms: n.duration_ms.filter(|&d| d > 0),
                })
            }
        }
    }

    fn start_lookup_if_due(&mut self, now: Instant) {
        // Lyrics off: no network traffic; the lookup stays due and starts when they are turned on.
        if !self.lyrics_enabled {
            return;
        }
        if !self.track.as_ref().is_some_and(|t| t.lookup_due.is_some_and(|d| now >= d)) {
            return;
        }
        let Some(q) = self.current_query() else { return };
        let (svc, tx) = (self.svc.clone(), self.tx.clone());
        let Some(t) = self.track.as_mut() else { return };
        t.lookup_due = None;
        t.query = Some(q.clone());
        let tgen = t.tgen;
        log!("lookup #{tgen}: {:?} / {:?} ({:?} ms) from {}", q.artist, q.title, q.duration_ms, q.app);
        let spawned = std::thread::Builder::new().name("airlink-lookup".into()).spawn(move || {
            let r = catch_unwind(AssertUnwindSafe(|| svc.lookup(&q)));
            let result = r.map(Box::new).map_err(|_| "lookup crashed".to_string());
            let _ = tx.send(Msg::Lookup { tgen, result });
        });
        if let Err(e) = spawned {
            t.error = Some(format!("cannot start lookup: {e}"));
        }
    }

    fn on_lookup(&mut self, tgen: u64, result: Result<Box<LookupResult>, String>) {
        let song_ms = self.current_query().and_then(|q| q.duration_ms);
        let Some(t) = self.track.as_mut() else { return };
        if t.tgen != tgen {
            return; // an old track
        }
        if t.user_picked && t.chosen.is_some() {
            // Picked by hand while this lookup ran: the pick stays, the rest is there for "Wrong lyrics".
            if let Ok(r) = result {
                let more: Vec<Candidate> = r.candidates.iter().filter(|c| t.cands.iter().all(|x| x.id != c.id)).cloned().collect();
                t.cands.extend(more);
                t.result = Some(r);
            }
            return;
        }
        let r = match result {
            Ok(r) => r,
            Err(e) => {
                log!("lookup #{tgen}: {e}");
                t.error = Some(e);
                t.buffering = false;
                t.pending.clear();
                t.pending_samples = 0;
                return;
            }
        };
        log!(
            "lookup #{tgen}: {:?}, {} candidate(s){}",
            r.status,
            r.candidates.len(),
            r.warnings.first().map(|w| format!(" ({w})")).unwrap_or_default()
        );
        t.error = None;
        t.hidden = r.status == Status::Hidden;
        t.cands = r.candidates.clone();
        t.chosen = None;
        t.remembered = false;
        t.user_picked = false;
        t.picked = r.picked;
        t.trusted = false;
        t.base_offset_ms = 0;
        t.base_tempo = 1.0;
        t.length_missing = song_ms.is_none();
        let mut pick = best_fit(&t.cands, song_ms).unwrap_or(0);
        if let Some(rid) = &r.remembered_id {
            // Remembered text without times gives way to a timed version that appeared since.
            let timed = !r.picked && t.cands.iter().any(Candidate::is_timed);
            if let Some(i) = t.cands.iter().position(|c| &c.id == rid && (c.is_timed() || !timed)) {
                pick = i;
                t.remembered = true;
                t.base_offset_ms = r.remembered_offset_ms.unwrap_or(0);
                t.base_tempo = r.remembered_tempo.unwrap_or(1.0).clamp(0.5, 2.0) as f64;
            }
        }
        let usable = !t.hidden && !t.cands.is_empty() && !matches!(r.status, Status::Instrumental | Status::NotFound | Status::Ad);
        t.result = Some(r);
        if usable {
            self.install_candidate(pick);
        } else {
            t.buffering = false;
            t.pending.clear();
            t.pending_samples = 0;
        }
    }

    /// Make candidate `idx` the current one: names and length check, aligner lines.
    fn install_candidate(&mut self, idx: usize) {
        let Some(q) = self.current_query() else { return };
        let src_dur = q.duration_ms;
        let Some(t) = self.track.as_mut() else { return };
        if idx >= t.cands.len() {
            return;
        }
        t.chosen = Some(idx);
        t.keep_map(&self.svc);
        t.untimed = None;
        t.judge(&q);
        if let Some(u) = t.untimed.as_mut() {
            for p in t.pending.drain(..) {
                u.map.push_audio_i16(&p.data, p.rate, p.channels, p.pos);
            }
        }
        let c = &t.cands[idx];
        let lines = lines_of(c);
        log!(
            "lyrics #{}: using {} (trusted match: {}, names and length fit: {}, remembered: {}, picked: {}{})",
            t.tgen,
            cand_label(c),
            t.trusted,
            t.fits,
            t.remembered,
            t.user_picked,
            if lines.is_empty() { ", no times" } else { "" }
        );
        if lines.is_empty() {
            t.aligner = None; // text only: estimated times would tell the aligner nothing
            t.buffering = false;
            t.pending.clear();
            t.pending_samples = 0;
            return;
        }
        match t.aligner.as_mut() {
            Some(a) => a.set_lyrics(&lines),
            None => {
                let tempo_hint = t.result.as_ref().is_some_and(|r| r.cleaned.tags.tempo_changed);
                let mut a = Aligner::new(
                    &lines,
                    AlignOptions {
                        tempo_hint,
                        expected_duration_ms: src_dur,
                        lyrics_duration_ms: c.duration_ms,
                        defer_analysis: true,
                        ..AlignOptions::default()
                    },
                );
                for p in t.pending.drain(..) {
                    a.push_audio_i16(&p.data, p.rate, p.channels, p.pos);
                }
                t.pending_samples = 0;
                t.buffering = false;
                a.analyze();
                t.aligner = Some(a);
            }
        }
        t.aligner_paused = false;
    }

    fn sync_aligner_pause(&mut self) {
        let running = self.source_running();
        if let Some(t) = self.track.as_mut() {
            if let Some(a) = t.aligner.as_mut() {
                if t.aligner_paused == running {
                    a.on_pause(!running);
                    t.aligner_paused = !running;
                }
            }
        }
    }

    /// Lyrics without times: brings back what earlier plays left, and keeps the sound map up to date.
    fn update_untimed(&mut self) {
        let Some(t) = self.track.as_mut() else { return };
        let (Some(u), Some(r), Some(c)) = (t.untimed.as_mut(), t.result.as_ref(), t.chosen.and_then(|i| t.cands.get(i))) else { return };
        if !u.loaded {
            u.loaded = true;
            if let Some(b) = self.svc.sound_map(&r.source_key) {
                u.map.restore(&b);
                u.view.bars = Arc::new(u.map.bars(MAP_BARS));
            }
            let placed = self.svc.placed(&r.source_key, &c.id);
            if !placed.is_empty() {
                log!("lyrics #{}: {} line(s) placed by hand in an earlier play", t.tgen, placed.len());
                u.set_placed(placed);
            }
        }
        if u.map.new_steps() != u.bars_at {
            u.bars_at = u.map.new_steps();
            u.view.bars = Arc::new(u.map.bars(MAP_BARS));
        }
        if u.map.new_steps() >= MAP_SAVE_STEPS {
            t.keep_map(&self.svc);
        }
    }

    /// The source's duration may arrive after the lookup (AirPlay `progress:`):
    /// judge names and length again with what is known now.
    fn refresh_trust(&mut self) {
        let Some(q) = self.current_query() else { return };
        let Some(t) = self.track.as_mut() else { return };
        t.judge(&q);
        if !t.length_missing || q.duration_ms.is_none() {
            return;
        }
        t.length_missing = false;
        let settled = t.fits || t.remembered || t.picked || t.aligner.as_ref().is_some_and(|a| a.estimate().state == State::Synced);
        if let Some(i) = best_fit(&t.cands, q.duration_ms).filter(|_| !settled) {
            self.install_candidate(i);
        }
    }

    fn log_low_confidence(&mut self) {
        let Some(t) = self.track.as_mut() else { return };
        if t.low_conf_logged || t.fed_ms < LOW_CONF_AT_MS {
            return;
        }
        let Some(a) = t.aligner.as_ref() else { return };
        t.low_conf_logged = true;
        if a.estimate().state != State::Synced {
            log!("aligner: low confidence (track #{}); {}", t.tgen, if t.trusted || t.fits || t.remembered || t.user_picked { "timing from the song position" } else { "lyrics stay hidden" });
        }
    }

    /// With several candidates and no verdict yet, let the aligner pick.
    fn maybe_rescore(&mut self) {
        let Some(t) = self.track.as_mut() else { return };
        if t.cands.len() < 2 || t.user_picked || t.remembered || t.rescored >= 2 {
            return;
        }
        if t.fed_ms < RESCORE_AT_MS * (t.rescored as f64 + 1.0) {
            return;
        }
        t.rescored += 1;
        let Some(a) = t.aligner.as_mut() else { return };
        if a.estimate().state == State::Synced {
            return;
        }
        let lines: Vec<Vec<(i64, String)>> = t.cands.iter().map(lines_of).collect();
        let refs: Vec<&[(i64, String)]> = lines.iter().map(|v| v.as_slice()).collect();
        let scores = a.score_candidates(&refs);
        let best = scores.iter().filter(|s| s.3 >= 0.6).max_by(|a, b| a.3.total_cmp(&b.3)).map(|s| s.0);
        log!("rescore #{}: {:?}", t.tgen, scores);
        if let Some(b) = best {
            if Some(b) != t.chosen {
                self.install_candidate(b);
            }
        }
    }

    /// Remember the match, only when the aligner is confident (a pick by hand is saved at once, here only
    /// its timing is).
    fn maybe_confirm(&mut self, now: Instant) {
        let svc = self.svc.clone();
        let Some(t) = self.track.as_mut() else { return };
        let (Some(ci), Some(key)) = (t.chosen, t.result.as_ref().map(|r| r.source_key.clone())) else { return };
        let Some(c) = t.cands.get(ci) else { return };
        let id: CandidateId = c.id.clone();
        let est = t.aligner.as_ref().map(|a| a.estimate());
        match est {
            Some(e) if e.state == State::Synced && e.confidence >= 0.6 => {
                let again = match t.last_confirm {
                    None => true,
                    Some((at, off)) => now.duration_since(at) >= Duration::from_secs(20) && (e.offset_ms - off).abs() > 100,
                };
                if again {
                    svc.confirm(&key, &id, e.offset_ms, e.tempo);
                    t.last_confirm = Some((now, e.offset_ms));
                    t.confirmed_written = true;
                    log!("confirmed {} for this song (offset {} ms, tempo {:.3})", id.as_str(), e.offset_ms, e.tempo);
                }
            }
            // A trusted match (clean metadata, same names and length) that kept
            // playing for 30 s without "Wrong lyrics" counts as identified, so
            // its search snippets are cleaned up and its lyrics saved. Not without
            // times: a timed version may appear, and the times shown are a guess.
            _ if t.trusted && c.is_timed() && !t.remembered && !t.confirmed_written && now.duration_since(t.started) >= TRUSTED_CONFIRM_AFTER => {
                svc.confirm(&key, &id, 0, 1.0);
                t.confirmed_written = true;
                t.last_confirm = Some((now, 0));
                log!("confirmed {} (trusted match, played 30 s)", id.as_str());
            }
            _ => {}
        }
    }

    fn record_graph(&mut self, now: Instant) {
        let Some(t) = self.track.as_ref() else { return };
        let Some(a) = t.aligner.as_ref() else { return };
        let e = a.estimate();
        let state = match e.state {
            State::Guessing { .. } => 0,
            State::Synced => 1,
            State::Unsure => 2,
            State::Instrumental => 3,
        };
        let pt = GraphPt {
            t_s: now.duration_since(t.started).as_secs_f32(),
            offset_ms: e.offset_ms as f32,
            conf: e.confidence,
            state,
            shown: false,
        };
        let shown = self.compute_lyrics(now).is_some_and(|v| v.shown);
        self.graph.push_back(GraphPt { shown, ..pt });
        while self.graph.len() > GRAPH_MAX {
            self.graph.pop_front();
        }
        self.graph_dirty = true;
    }

    // ------------------------------------------------------------- display

    /// Everything the lyrics half of the snapshot says.
    fn compute_lyrics(&self, now: Instant) -> Option<LyricView> {
        let t = self.track.as_ref()?;
        let mut v = LyricView::idle("");
        if !self.lyrics_enabled {
            v.kind = StatusKind::Hidden;
            v.status = "Lyrics are turned off".into();
            return Some(v);
        }
        v.hidden = t.hidden;
        v.picked = t.picked;
        v.candidates = t.cands.len();
        v.warnings = t.result.as_ref().map(|r| r.warnings.clone()).unwrap_or_default();
        if let Some(e) = &t.error {
            v.kind = StatusKind::Error;
            v.status = format!("Lookup failed: {e}");
            return Some(v);
        }
        if t.hidden {
            v.kind = StatusKind::Hidden;
            v.status = "Lyrics hidden for this song".into();
            return Some(v);
        }
        let Some(c) = t.chosen.and_then(|i| t.cands.get(i)) else {
            let Some(r) = t.result.as_ref() else {
                v.kind = StatusKind::Searching;
                v.status = "Searching…".into();
                return Some(v);
            };
            if r.status == Status::Instrumental {
                v.kind = StatusKind::Instrumental;
                v.status = "Instrumental".into();
            } else if r.status == Status::Ad {
                v.kind = StatusKind::Idle;
                v.status = "Ad playing (no lyrics lookup)".into();
            } else {
                v.kind = StatusKind::NotFound;
                v.status = match (r.warnings.first(), r.candidates.is_empty()) {
                    (Some(w), _) => format!("No lyrics found ({w})"),
                    (None, false) => "No lyrics found (every candidate was rejected)".into(),
                    (None, true) => "No lyrics found".into(),
                };
            }
            return Some(v);
        };
        v.detail = cand_label(c);
        v.id = Some(c.id.as_str().to_string());
        if c.lyrics.instrumental {
            v.kind = StatusKind::Instrumental;
            v.status = "Instrumental".into();
            return Some(v);
        }
        if !c.is_timed() {
            v.plain_text = c.lyrics.plain.clone().map(Arc::new);
            if t.untimed.is_none() {
                v.kind = StatusKind::TextOnly;
                v.status = "Lyrics text only (no timing)".into();
                return Some(v);
            }
        }
        let lyrics = t.untimed.as_ref().map_or(&c.lyrics, |u| &u.lyrics);
        v.place = t.untimed.as_ref().map(|u| u.view.clone());
        v.can_resync = t.aligner.is_some();
        let est = t.aligner.as_ref().map(|a| a.estimate());
        let align = est.as_ref().map(|e| align_kind(e.state)).unwrap_or(AlignKind::None);
        v.align = align;
        if let Some(e) = &est {
            v.offset_ms = Some(e.offset_ms);
            v.confidence = e.confidence;
            v.tempo = e.tempo;
        }
        let pos = self.song_pos(now);
        let g = gate::decide(&GateInput { align, trusted: t.trusted, confirmed: t.remembered || t.user_picked, fits: t.fits, estimated: t.untimed.is_some(), pos_known: pos.is_some() });
        match g {
            Gate::Show(timing) => {
                v.shown = true;
                v.timing = Some(timing);
                let heard = pos.unwrap_or(0) - self.playout_ms as i64 - self.manual_ms as i64;
                let lrc = match (timing, t.aligner.as_ref()) {
                    (Timing::Aligned, Some(a)) => a.song_to_lrc(heard),
                    _ => ((heard - t.base_offset_ms) as f64 / t.base_tempo.max(0.1)).round() as i64,
                };
                v.lrc_ms = Some(lrc);
                let (cur, next) = gate::lines_at(lyrics, lrc);
                let (cur_ms, next_ms) = gate::line_starts_at(lyrics, lrc);
                // lrc = (song - offset) / tempo, so an lrc gap is `gap * tempo` song ms
                let tempo = match (timing, est.as_ref()) {
                    (Timing::Aligned, Some(e)) => e.tempo as f64,
                    _ => t.base_tempo,
                };
                let playing = self.source_running();
                v.next_in_ms = next_ms.filter(|_| playing).map(|n| ((n - lrc).max(0) as f64 * tempo.max(0.1)).round() as i64);
                v.cur_ms = cur_ms.filter(|_| cur.is_some());
                v.next_ms = next_ms;
                v.cur = cur;
                v.next = next;
                v.kind = match timing {
                    Timing::Aligned => StatusKind::Synced,
                    Timing::SongPosition => StatusKind::SongPosition,
                    Timing::Estimated => StatusKind::Estimated,
                };
                v.status = match timing {
                    Timing::Aligned => format!(
                        "Synced to audio ({}, {})",
                        gate::fmt_offset(est.as_ref().map(|e| e.offset_ms).unwrap_or(0)),
                        gate::confidence_label(est.as_ref().map(|e| e.confidence).unwrap_or(0.0))
                    ),
                    Timing::SongPosition if align == AlignKind::Unsure => "Timing from song position (aligner unsure)".into(),
                    Timing::SongPosition => "Timing from song position".into(),
                    Timing::Estimated => match t.untimed.as_ref().map_or(0, |u| u.placed.len()) {
                        0 => "Estimated timing (these lyrics have no times)".into(),
                        1 => "Estimated timing, 1 line placed by you".into(),
                        n => format!("Estimated timing, {n} lines placed by you"),
                    },
                };
            }
            Gate::Hide(why) => {
                match why {
                    HideWhy::WaitingPosition => {
                        v.kind = StatusKind::Waiting;
                        v.status = "Waiting for the song position".into();
                    }
                    HideWhy::Checking => {
                        v.kind = StatusKind::Checking;
                        v.status = "Checking the lyrics against the audio…".into();
                    }
                    HideWhy::NotConfirmed if align == AlignKind::Instrumental => {
                        v.kind = StatusKind::Instrumental;
                        v.status = "Instrumental (no vocals heard)".into();
                    }
                    HideWhy::NotConfirmed => {
                        v.kind = StatusKind::NotFound;
                        v.status = "Lyrics found, but the audio does not confirm them: hidden (aligner unsure)".into();
                    }
                };
            }
        }
        Some(v)
    }

    fn build_snapshot(&self, now: Instant) -> Snapshot {
        let mut s = Snapshot::new();
        s.taken = now;
        s.source = self.source;
        s.follow = self.follow;
        s.airplay_label = self.ap.session.as_ref().map(|a| a.label.clone());
        s.airplay_playing = self.ap.session.is_some() && !self.ap.tracker.paused() && self.ap.tracker.meta.title.is_some();
        s.pc_available = self.watcher.is_some();
        s.pc_selected = self.pc_sel.clone();
        s.pc_sessions = self
            .pc
            .sessions
            .iter()
            .map(|x| PcSessionView { id: x.id.clone(), label: x.label.clone(), status: format!("{:?}", x.status), current: x.is_current })
            .collect();
        s.capture = match &self.cap {
            Cap::Starting => "starting audio capture…".into(),
            _ => self.cap_note.clone(),
        };
        if let Some(src) = self.source {
            let (title, artist, album, label, cover, duration) = match src {
                SourceKind::AirPlay => {
                    let m = &self.ap.tracker.meta;
                    (
                        m.title.clone().unwrap_or_default(),
                        m.artist.clone().unwrap_or_default(),
                        m.album.clone().unwrap_or_default(),
                        format!("AirPlay: {}", self.ap.session.as_ref().map(|a| a.label.as_str()).unwrap_or("-")),
                        self.ap.cover.clone().map(|b| CoverView { version: self.ap.cover_version, bytes: b }),
                        self.ap.tracker.duration_ms(),
                    )
                }
                SourceKind::Pc => match &self.pc.np {
                    Some(n) => (
                        n.title.clone(),
                        n.artist.clone(),
                        n.album.clone(),
                        format!(
                            "PC: {}",
                            self.pc.sessions.iter().find(|x| x.id == n.session_id).map(|x| x.label.as_str()).unwrap_or(&n.session_id)
                        ),
                        n.thumbnail.clone().map(|b| CoverView { version: n.thumbnail_version, bytes: b }),
                        n.duration_ms.map(|d| d as i64),
                    ),
                    None => Default::default(),
                },
            };
            if !title.is_empty() {
                s.track = Some(TrackView {
                    title,
                    artist,
                    album,
                    source: label,
                    duration_ms: duration,
                    position_ms: self.song_pos(now),
                    playing: self.source_running(),
                    cover,
                });
            }
        }
        s.lyric = self
            .compute_lyrics(now)
            .unwrap_or_else(|| LyricView::idle(if self.source.is_none() { "Nothing playing" } else { "Waiting for a track" }));
        s.search = self.search.clone();
        s.manual_ms = self.manual_ms;
        s.playout_ms = self.playout_ms;
        s.graph = self.graph_arc.clone();
        s.curves = self.curves.clone();
        s.approvals = self.approvals.iter().map(|(p, _)| p.clone()).collect();
        s.access = self.access_view.clone();
        s.stream = self
            .stream
            .as_ref()
            .map(|st| {
                let x = st.stats();
                format!("{} | {} client(s), buffer {:.0} ms, underruns {}, drift {:+.0} ppm", st.local_url(), x.clients, x.buffer_ms, x.underruns, x.drift_ppm)
            })
            .unwrap_or_default();
        s.notice = self.notice.as_ref().map(|(m, _)| m.clone());
        s.lyrics_dir = self.svc.lyrics_dir().display().to_string();
        s.lyrics_enabled = self.lyrics_enabled;
        s
    }
}

/// Start the capture of the session's process, falling back to system loopback.
fn start_capture(info: &airlink_media::SessionInfo, tx: &SyncSender<Msg>) -> Result<(AppCapture, String), String> {
    let make = |target: CaptureTarget| {
        let tx = tx.clone();
        AppCapture::start(target, move |f, rate, ch| {
            let data: Vec<i16> = f.iter().map(|&x| (x.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
            send_audio(&tx, Chunk { src: SourceKind::Pc, rate, channels: ch, data });
        })
    };
    if let Some(pid) = airlink_media::pid_for_session(info) {
        match make(CaptureTarget::Pid(pid)) {
            Ok(c) => return Ok((c, format!("capturing {} (pid {pid})", info.label))),
            Err(e) => log!("capture of pid {pid} failed ({e}); trying system loopback"),
        }
    }
    make(CaptureTarget::SystemDefault).map(|c| (c, "capturing system output (mixed with other sound)".to_string()))
}

#[cfg(test)]
mod tests {

    #[test]
    fn pc_silence_counts_as_pause_only_while_capturing_after_sound() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Never heard sound yet (capture just started): not judged.
        assert!(!silent_while_playing(true, true, None, at(10_000)));
        // Sound 1.9 s ago: still playing. 2 s ago: paused.
        assert!(!silent_while_playing(true, true, Some(at(0)), at(1_900)));
        assert!(silent_while_playing(true, true, Some(at(0)), at(2_000)));
        // Not capturing (cannot know) or the player itself says paused: not this rule.
        assert!(!silent_while_playing(true, false, Some(at(0)), at(5_000)));
        assert!(!silent_while_playing(false, true, Some(at(0)), at(5_000)));
    }
    use super::*;
    use airlink_lyrics::lrclib::{GetQuery, LrclibApi, Record};
    use airlink_lyrics::NetError;
    use std::net::{IpAddr, Ipv4Addr};

    struct Mock {
        duration_s: f64,
    }

    impl LrclibApi for Mock {
        fn get(&self, q: &GetQuery) -> Result<Option<Record>, NetError> {
            if q.title.to_lowercase().contains("mariela") {
                Ok(Some(Record {
                    id: 42,
                    track_name: Some("Mariela!?".into()),
                    artist_name: Some("Chek".into()),
                    album_name: None,
                    duration: Some(self.duration_s),
                    instrumental: Some(false),
                    plain_lyrics: None,
                    synced_lyrics: Some("[00:05.00] intro words\n[00:25.00] first line\n[00:35.00] second line\n[00:45.00] third line".into()),
                }))
            } else {
                Ok(None)
            }
        }
        fn get_by_id(&self, _id: i64) -> Result<Option<Record>, NetError> {
            Ok(None)
        }
        fn search_q(&self, _q: &str) -> Result<Vec<Record>, NetError> {
            Ok(Vec::new())
        }
        fn search_fields(&self, _t: &str, _a: Option<&str>) -> Result<Vec<Record>, NetError> {
            Ok(Vec::new())
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("airlink-app-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn engine(tag: &str, duration_s: f64) -> (EngineHandle, PathBuf) {
        let dir = temp_dir(tag);
        (engine_in(&dir, Some(Box::new(Mock { duration_s }))), dir)
    }

    fn engine_in(dir: &std::path::Path, api: Option<Box<dyn LrclibApi>>) -> EngineHandle {
        let cfg = LyricsConfig { dir: Some(dir.into()), ..LyricsConfig::default() };
        let svc = Arc::new(LyricsService::with_backends(cfg, api));
        start(EngineOptions {
            lyrics_dir: Some(dir.into()),
            playout_ms: 0,
            pc: false,
            follow: Follow::Auto,
            stream: None,
            access: None,
            service: Some(svc),
        })
        .unwrap()
    }

    fn play_airplay(h: &EngineHandle, title: &str, artist: &str, dur_ms: u32, at_s: u32) {
        let tx = h.sender();
        let rate = 44100u32;
        tx.send(Msg::Ap(ApMsg::SessionStart { conn_id: 1, label: "Test phone".into(), rate })).unwrap();
        tx.send(Msg::Ap(ApMsg::Metadata(TrackMeta {
            title: Some(title.into()),
            artist: Some(artist.into()),
            duration_ms: Some(dur_ms),
            play_state: Some(1),
            ..Default::default()
        })))
        .unwrap();
        tx.send(Msg::Ap(ApMsg::Progress { start: 0, cur: rate * at_s, end: rate * (dur_ms / 1000) })).unwrap();
    }

    fn wait_for(h: &EngineHandle, secs: u64, f: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let s = h.snapshot();
            if f(&s) || Instant::now() > end {
                return s;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn trusted_airplay_match_shows_lyrics_from_song_position() {
        let (h, dir) = engine("trusted", 254.0);
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        let s = wait_for(&h, 15, |s| s.lyric.shown);
        assert!(s.lyric.shown, "status: {:?}", s.lyric.status);
        assert_eq!(s.lyric.timing, Some(Timing::SongPosition));
        assert_eq!(s.lyric.kind, StatusKind::SongPosition);
        let t = s.track.as_ref().expect("track");
        assert_eq!(t.title, "Mariela!?");
        assert!(t.playing);
        assert_eq!(s.source, Some(SourceKind::AirPlay));
        assert!(matches!(s.lyric.cur.as_deref(), Some("first line") | Some("second line")), "cur {:?}", s.lyric.cur);
        assert_eq!(s.lyric.candidates, 1);
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn untrusted_match_stays_hidden_until_audio_confirms() {
        // Lyrics are 5 s longer than the song the phone plays: not a trusted match.
        let (h, dir) = engine("untrusted", 258.6);
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        let s = wait_for(&h, 6, |s| s.lyric.detail.contains("Mariela"));
        assert!(s.lyric.detail.contains("Mariela"), "status: {:?}", s.lyric.status);
        std::thread::sleep(Duration::from_millis(600));
        let s = h.snapshot();
        assert!(!s.lyric.shown, "wrong lyrics must not show: {:?}", s.lyric);
        assert_eq!(s.lyric.cur, None);
        assert_eq!(s.lyric.kind, StatusKind::Checking);
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// LRCLIB whose search always answers with these records.
    struct Found(Vec<Record>);

    impl LrclibApi for Found {
        fn get(&self, _q: &GetQuery) -> Result<Option<Record>, NetError> {
            Ok(None)
        }
        fn get_by_id(&self, _id: i64) -> Result<Option<Record>, NetError> {
            Ok(None)
        }
        fn search_q(&self, _q: &str) -> Result<Vec<Record>, NetError> {
            Ok(self.0.clone())
        }
        fn search_fields(&self, _t: &str, _a: Option<&str>) -> Result<Vec<Record>, NetError> {
            Ok(self.0.clone())
        }
    }

    fn found(id: i64, artist: &str, duration_s: f64, timed: bool) -> Record {
        Record {
            id,
            track_name: Some("She Said".into()),
            artist_name: Some(artist.into()),
            duration: Some(duration_s),
            plain_lyrics: Some("[Chorus]\nfirst words\nsecond words\n\nlast words".into()),
            synced_lyrics: timed.then(|| "[00:01.00] timed words\n[05:00.00] end".into()),
            ..Default::default()
        }
    }

    /// Plays "Jotay - She Said" at 0:30, past the time after which a trusted match is remembered.
    /// Returns what is shown then, and whether the memory calls the lyrics identified.
    fn play_found(tag: &str, dur_ms: u32, records: Vec<Record>) -> (Arc<Snapshot>, bool) {
        let dir = temp_dir(tag);
        let h = engine_in(&dir, Some(Box::new(Found(records))));
        play_airplay(&h, "She Said", "Jotay", dur_ms, 30);
        wait_for(&h, 5, |s| s.lyric.id.is_some());
        std::thread::sleep(TRUSTED_CONFIRM_AFTER + ANALYZE_EVERY * 2);
        let s = h.snapshot();
        h.shutdown();
        let svc = LyricsService::with_backends(LyricsConfig { dir: Some(dir.clone()), ..LyricsConfig::default() }, None);
        let q = TrackQuery { app: "AirPlay".into(), title: "She Said".into(), artist: Some("Jotay".into()), album: None, duration_ms: Some(dur_ms as u64) };
        let known = svc.lookup(&q).remembered_id.is_some();
        let _ = std::fs::remove_dir_all(dir);
        (s, known)
    }

    #[test]
    fn timed_lyrics_of_a_fitting_length_show_at_once_but_are_not_remembered() {
        let (s, known) = play_found("fit", 168_000, vec![found(1, "Jotay", 170.999, true)]);
        assert_eq!((s.lyric.kind, s.lyric.cur.as_deref()), (StatusKind::SongPosition, Some("timed words")), "2999 ms off");
        assert!(!known);
        let (s, _) = play_found("nofit", 168_000, vec![found(1, "Jotay", 171.0, true)]);
        assert_eq!((s.lyric.kind, s.lyric.shown), (StatusKind::Checking, false), "3000 ms off");
        // Only the title and the length are the same: another song, for all we know.
        let (s, _) = play_found("other", 168_000, vec![found(1, "Somebody Else", 168.0, true)]);
        assert_eq!((s.lyric.kind, s.lyric.shown), (StatusKind::Checking, false));
        // The rule for a trusted match is as it was.
        let (s, known) = play_found("trust", 168_000, vec![found(1, "Jotay", 170.0, true)]);
        assert!(s.lyric.shown && known);
    }

    #[test]
    fn text_only_lyrics_run_with_estimated_times_and_are_not_remembered() {
        let (s, known) = play_found("text", 168_479, vec![found(1, "Jotay", 168.0, false)]);
        let l = &s.lyric;
        assert_eq!((l.kind, l.timing, l.shown, l.can_resync), (StatusKind::Estimated, Some(Timing::Estimated), true, false));
        assert_eq!(l.status, "Estimated timing (these lyrics have no times)");
        assert_eq!((l.cur.as_deref(), l.next.as_deref()), (Some("first words"), Some("second words")));
        assert!(l.next_in_ms.is_some_and(|n| n > 0) && l.cur_ms.is_some());
        assert!(!known);
        let (s, _) = play_found("textoff", 168_000, vec![found(1, "Jotay", 171.0, false)]);
        assert_eq!((s.lyric.kind, s.lyric.shown), (StatusKind::TextOnly, false), "3000 ms off");
        // Real times win, also with the worse length.
        let (s, _) = play_found("both", 168_000, vec![found(1, "Jotay", 168.0, false), found(2, "Jotay", 170.5, true)]);
        assert_eq!((s.lyric.kind, s.lyric.id.as_deref()), (StatusKind::SongPosition, Some("lrclib:2")));
    }

    #[test]
    fn placed_lines_and_the_sound_map_are_shown_and_remembered() {
        let dir = temp_dir("place");
        let text = "first words\nsecond words\n\nthird words\nfourth words\n\nfifth words";
        let song = Record { plain_lyrics: Some(text.into()), ..found(1, "Jotay", 60.0, false) };
        let h = engine_in(&dir, Some(Box::new(Found(vec![song]))));
        play_airplay(&h, "She Said", "Jotay", 60_000, 1);
        let s = wait_for(&h, 5, |s| s.lyric.place.is_some());
        let p = s.lyric.place.clone().unwrap();
        assert_eq!(p.lines.lines.iter().map(|l| (l.text.as_str(), l.mark, l.placed)).collect::<Vec<_>>(), [
            ("first words", true, false),
            ("second words", false, false),
            ("third words", true, false),
            ("fourth words", false, false),
            ("fifth words", true, false),
        ]);
        assert_eq!((p.song_ms, p.lines.end, p.bars.1), (60_000, p.lines.rev, 500));

        let place = |id: u64, line: usize, ms: Option<i64>, want: &[(usize, i64)]| {
            h.cmd(Cmd::PlaceLine { place: id, line, ms });
            let placed = |s: &Snapshot| -> Vec<(usize, i64)> {
                s.lyric.place.iter().flat_map(|p| p.lines.lines.iter().enumerate().filter(|l| l.1.placed).map(|(i, l)| (i, l.ms)).collect::<Vec<_>>()).collect()
            };
            assert_eq!(placed(&wait_for(&h, 5, |s| placed(s) == want)), want);
        };
        place(p.id, 2, Some(30_000), &[(2, 30_000)]);
        place(p.id, 0, Some(20_000), &[(0, 20_000), (2, 30_000)]);
        place(p.id, 4, Some(25_000), &[(0, 20_000), (4, 25_000)]); // line 2 cannot be after line 4
        place(p.id, 4, None, &[(0, 20_000)]);
        place(p.id, 2, Some(40_000), &[(0, 20_000), (2, 40_000)]);
        h.cmd(Cmd::PlaceLine { place: p.id, line: 99, ms: Some(1) });
        h.cmd(Cmd::PlaceLine { place: p.id + 1, line: 1, ms: Some(1) }); // other lyrics
        h.cmd(Cmd::PlaceClear { place: p.id + 1 });
        place(p.id, 3, None, &[(0, 20_000), (2, 40_000)]);
        let s = h.snapshot();
        assert_eq!((s.lyric.status.as_str(), s.lyric.next_ms), ("Estimated timing, 2 lines placed by you", Some(20_000)));

        // 25 s of sound, sent in 2.5 s, each part with the position the phone would report.
        for k in 0..100u32 {
            h.sender().send(Msg::Ap(ApMsg::Progress { start: 0, cur: 44100 * (4 + k) / 4, end: 44100 * 60 })).unwrap();
            let data = (0..44100 / 4 * 2).map(|i| ((i as f32 * 0.03).sin() * 8000.0) as i16).collect();
            send_audio(&h.sender(), Chunk { src: SourceKind::AirPlay, rate: 44100, channels: 2, data });
            std::thread::sleep(Duration::from_millis(25));
        }
        let bars = |s: &Snapshot| s.lyric.place.as_ref().map_or(0, |p| p.bars.0.chars().filter(|c| *c != '-').count());
        assert!(bars(&wait_for(&h, 5, |s| bars(s) >= 40)) >= 40);
        // The next song: the map is stored.
        play_airplay(&h, "Something Else", "Jotay", 90_000, 1);
        wait_for(&h, 5, |s| s.track.as_ref().is_some_and(|t| t.title == "Something Else"));
        std::thread::sleep(Duration::from_millis(300));
        h.shutdown();

        let song = Record { plain_lyrics: Some(text.into()), ..found(1, "Jotay", 60.0, false) };
        let h = engine_in(&dir, Some(Box::new(Found(vec![song]))));
        play_airplay(&h, "She Said", "Jotay", 60_000, 1);
        let s = wait_for(&h, 5, |s| s.lyric.next_ms == Some(20_000));
        assert_eq!(s.lyric.next_ms, Some(20_000), "placed in the earlier run");
        assert!(bars(&s) >= 40, "and the map is there");
        let id = s.lyric.place.as_ref().unwrap().id;
        h.cmd(Cmd::PlaceClear { place: id });
        let s = wait_for(&h, 5, |s| s.lyric.next_ms != Some(20_000));
        assert_eq!((s.lyric.status.as_str(), s.lyric.shown), ("Estimated timing (these lyrics have no times)", true));
        h.shutdown();
        assert!(std::fs::read_dir(dir.join("placed")).unwrap().next().is_none(), "nothing is left of it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_late_length_is_judged_when_it_arrives() {
        for (timed, want) in [(true, StatusKind::SongPosition), (false, StatusKind::Estimated)] {
            let dir = temp_dir("late");
            let h = engine_in(&dir, Some(Box::new(Found(vec![found(1, "Jotay", 180.0, timed), found(2, "Jotay", 170.5, timed)]))));
            let tx = h.sender();
            tx.send(Msg::Ap(ApMsg::SessionStart { conn_id: 1, label: "Test phone".into(), rate: 44100 })).unwrap();
            let meta = TrackMeta { title: Some("She Said".into()), artist: Some("Jotay".into()), play_state: Some(1), ..Default::default() };
            tx.send(Msg::Ap(ApMsg::Metadata(meta))).unwrap();
            let s = wait_for(&h, 5, |s| s.lyric.id.is_some());
            assert!(s.lyric.id.is_some() && !s.lyric.shown);
            std::thread::sleep(Duration::from_millis(400));
            assert!(!h.snapshot().lyric.shown, "length unknown");
            tx.send(Msg::Ap(ApMsg::Progress { start: 0, cur: 44100 * 30, end: 44100 * 168 })).unwrap();
            let s = wait_for(&h, 5, |s| s.lyric.shown);
            assert_eq!((s.lyric.kind, s.lyric.id.as_deref()), (want, Some("lrclib:2")), "the one that fits");
            h.shutdown();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_picked_text_runs_and_survives_a_restart() {
        let dir = temp_dir("picktext");
        let api = SearchMock { open: Arc::new(AtomicBool::new(true)), ..Default::default() };
        let h = engine_in(&dir, Some(Box::new(api.clone())));
        play_airplay(&h, "Mariela!?", "Chek", 202_000, 30);
        wait_for(&h, 5, |s| s.lyric.kind == StatusKind::NotFound);
        let list = searched(&h, "other");
        pick(&h, list.id, "lrclib:8"); // other names: the player knows better
        let s = wait_for(&h, 5, |s| s.lyric.shown);
        assert_eq!((s.lyric.kind, s.lyric.cur.as_deref(), s.lyric.picked), (StatusKind::Estimated, Some("words 8"), true));
        h.shutdown();
        let h = engine_in(&dir, None);
        play_airplay(&h, "Mariela!?", "Chek", 202_000, 30);
        let s = wait_for(&h, 5, |s| s.lyric.shown);
        assert_eq!((s.lyric.kind, s.lyric.id.as_deref(), s.lyric.picked), (StatusKind::Estimated, Some("lrclib:8"), true));
        h.shutdown();
        let h = engine_in(&dir, Some(Box::new(api)));
        play_airplay(&h, "Mariela!?", "Chek", 202_000, 30);
        wait_for(&h, 5, |s| s.lyric.picked);
        h.cmd(Cmd::AutoLyrics);
        let s = wait_for(&h, 5, |s| s.lyric.kind == StatusKind::NotFound);
        assert_eq!((s.lyric.kind, s.lyric.picked), (StatusKind::NotFound, false));
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_offset_moves_the_line_and_is_clamped() {
        let (h, dir) = engine("manual", 254.0);
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        wait_for(&h, 15, |s| s.lyric.shown);
        h.cmd(Cmd::SetManualMs(99_999));
        let s = wait_for(&h, 3, |s| s.manual_ms != 0);
        assert_eq!(s.manual_ms, 3000);
        h.cmd(Cmd::SetPlayoutMs(-5));
        let s = wait_for(&h, 3, |s| s.playout_ms == 0);
        assert_eq!(s.playout_ms, 0);
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// LRCLIB with a held-back automatic answer (`get`) and two search results: 7 (timed) and 8 (text only).
    #[derive(Clone, Default)]
    struct SearchMock {
        /// `get` answers only while this is set.
        open: Arc<AtomicBool>,
        /// The automatic lookup finds record 42 (else nothing).
        auto_hit: bool,
        gets: Arc<AtomicUsize>,
        searches: Arc<AtomicUsize>,
    }

    impl LrclibApi for SearchMock {
        fn get(&self, q: &GetQuery) -> Result<Option<Record>, NetError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            let end = Instant::now() + Duration::from_secs(10);
            while !self.open.load(Ordering::SeqCst) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            if self.auto_hit { Mock { duration_s: 254.0 }.get(q) } else { Err(NetError::Server(503)) }
        }
        fn get_by_id(&self, _id: i64) -> Result<Option<Record>, NetError> {
            Err(NetError::Server(503))
        }
        fn search_q(&self, q: &str) -> Result<Vec<Record>, NetError> {
            self.searches.fetch_add(1, Ordering::SeqCst);
            if q == "down" {
                return Err(NetError::Server(503));
            }
            let r = |id: i64, synced: Option<&str>| Record {
                id,
                track_name: Some("Other \"Song\"\n\u{7c73}".into()),
                artist_name: Some("Somebody".repeat(60)),
                duration: Some(200.0),
                plain_lyrics: Some(format!("words {id}")),
                synced_lyrics: synced.map(str::to_string),
                ..Default::default()
            };
            Ok(vec![r(8, None), r(7, Some("[00:01.00] picked line\n[03:20.00] end"))])
        }
        fn search_fields(&self, _t: &str, _a: Option<&str>) -> Result<Vec<Record>, NetError> {
            Ok(Vec::new())
        }
    }

    fn searched(h: &EngineHandle, text: &str) -> Arc<SearchView> {
        let before = h.snapshot().search.as_ref().map(|s| s.id);
        h.cmd(Cmd::Search(text.into()));
        let s = wait_for(h, 5, |s| s.search.as_ref().is_some_and(|x| Some(x.id) != before && x.state != SearchState::Busy));
        s.search.clone().expect("a finished search")
    }

    fn pick(h: &EngineHandle, search: u64, id: &str) {
        h.cmd(Cmd::PickResult { search, id: id.into() });
    }

    #[test]
    fn a_pick_beats_the_running_lookup_and_is_found_after_a_restart() {
        let dir = temp_dir("pickrun");
        let api = SearchMock { auto_hit: true, ..Default::default() };
        let h = engine_in(&dir, Some(Box::new(api.clone())));
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        wait_for(&h, 5, |_| api.gets.load(Ordering::SeqCst) > 0);
        let found = searched(&h, "somebody other song");
        assert_eq!(found.hits.iter().map(|x| (x.id.as_str(), x.synced)).collect::<Vec<_>>(), [("lrclib:7", true), ("lrclib:8", false)]);
        assert_eq!(found.hits[0].title, "Other \"Song\" \u{7c73}", "one line");
        assert_eq!(found.hits[0].artist.len(), 120);
        pick(&h, found.id, "lrclib:7");
        pick(&h, found.id, "lrclib:7"); // double click
        let s = wait_for(&h, 5, |s| s.lyric.shown);
        assert_eq!((s.lyric.cur.as_deref(), s.lyric.id.as_deref(), s.lyric.picked), (Some("picked line"), Some("lrclib:7"), true));
        // The automatic answer arrives now: the pick stays.
        api.open.store(true, Ordering::SeqCst);
        let s = wait_for(&h, 5, |s| s.lyric.candidates == 2);
        assert_eq!((s.lyric.candidates, s.lyric.id.as_deref(), s.lyric.picked), (2, Some("lrclib:7"), true));
        h.shutdown();

        // Next time, offline.
        let h = engine_in(&dir, None);
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        let s = wait_for(&h, 5, |s| s.lyric.shown);
        assert_eq!((s.lyric.cur.as_deref(), s.lyric.picked), (Some("picked line"), true));
        h.shutdown();

        // Back to automatic; the results stay for another pick.
        let h = engine_in(&dir, Some(Box::new(api)));
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        wait_for(&h, 5, |s| s.lyric.picked);
        let again = searched(&h, "other song");
        h.cmd(Cmd::AutoLyrics);
        h.cmd(Cmd::AutoLyrics);
        let s = wait_for(&h, 5, |s| s.lyric.id.as_deref() == Some("lrclib:42"));
        assert_eq!((s.lyric.id.as_deref(), s.lyric.picked), (Some("lrclib:42"), false));
        assert_eq!(s.search.as_ref().map(|x| x.id), Some(again.id));
        pick(&h, again.id, "lrclib:7");
        assert!(wait_for(&h, 5, |s| s.lyric.picked).lyric.picked);
        // "Wrong lyrics" drops a pick like any other match.
        h.cmd(Cmd::WrongLyrics);
        let s = wait_for(&h, 5, |s| s.lyric.id.as_deref() == Some("lrclib:42"));
        assert_eq!((s.lyric.id.as_deref(), s.lyric.picked), (Some("lrclib:42"), false));
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pick_before_the_lookup_starts_is_saved_too() {
        let dir = temp_dir("pickearly");
        let api = SearchMock { auto_hit: true, ..Default::default() };
        let h = engine_in(&dir, Some(Box::new(api.clone())));
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        wait_for(&h, 5, |s| s.track.is_some());
        let found = searched(&h, "other");
        pick(&h, found.id, "lrclib:7");
        wait_for(&h, 5, |s| s.lyric.picked);
        std::thread::sleep(LOOKUP_DEBOUNCE_AIRPLAY + Duration::from_millis(300));
        let s = h.snapshot();
        assert_eq!((s.lyric.id.as_deref(), s.lyric.picked, s.lyric.shown), (Some("lrclib:7"), true, true));
        assert_eq!(api.gets.load(Ordering::SeqCst), 0, "the lookup finds the pick, no request");
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pick_works_when_the_lookup_failed() {
        let dir = temp_dir("pickfail");
        let api = SearchMock { open: Arc::new(AtomicBool::new(true)), ..Default::default() };
        let h = engine_in(&dir, Some(Box::new(api)));
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        let s = wait_for(&h, 5, |s| s.lyric.kind == StatusKind::NotFound);
        assert_eq!(s.lyric.kind, StatusKind::NotFound);
        let failed = searched(&h, "down");
        assert!(failed.state == SearchState::Failed && failed.hits.is_empty());
        let found = searched(&h, "other");
        pick(&h, failed.id, "lrclib:7"); // from the older list
        std::thread::sleep(Duration::from_millis(200));
        assert!(!h.snapshot().lyric.picked);
        pick(&h, found.id, "lrclib:7");
        let s = wait_for(&h, 5, |s| s.lyric.shown);
        assert_eq!((s.lyric.cur.as_deref(), s.lyric.picked), (Some("picked line"), true));
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_click_after_the_song_changed_ties_nothing() {
        let dir = temp_dir("pickchange");
        let api = SearchMock { open: Arc::new(AtomicBool::new(true)), ..Default::default() };
        let h = engine_in(&dir, Some(Box::new(api.clone())));
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        wait_for(&h, 5, |s| s.track.is_some());
        let found = searched(&h, "other");
        // The song changes and the click comes in the same moment, then once more later.
        let next = TrackMeta { title: Some("Next one".into()), artist: Some("Chek".into()), duration_ms: Some(180_000), ..Default::default() };
        h.sender().send(Msg::Ap(ApMsg::Metadata(next))).unwrap();
        pick(&h, found.id, "lrclib:7");
        let s = wait_for(&h, 5, |s| s.track.as_ref().is_some_and(|t| t.title == "Next one") && s.lyric.kind == StatusKind::NotFound);
        assert!(s.search.is_none(), "results of the song before are gone");
        pick(&h, found.id, "lrclib:7");
        std::thread::sleep(Duration::from_millis(200));
        let s = h.snapshot();
        assert_eq!((s.lyric.id.as_deref(), s.lyric.picked), (None, false));
        // Lyrics switched off: nothing is sent.
        let sent = api.searches.load(Ordering::SeqCst);
        h.cmd(Cmd::SetLyricsEnabled(false));
        h.cmd(Cmd::Search("other".into()));
        let s = wait_for(&h, 1, |s| s.search.is_some());
        assert!(s.search.is_none() && api.searches.load(Ordering::SeqCst) == sent);
        h.shutdown();
        let svc = LyricsService::with_backends(LyricsConfig { dir: Some(dir.clone()), ..LyricsConfig::default() }, None);
        let next = TrackQuery { app: "AirPlay".into(), title: "Next one".into(), artist: Some("Chek".into()), album: None, duration_ms: Some(180_000) };
        assert!(!svc.lookup(&next).picked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn approvals_are_published_and_answered() {
        let (h, dir) = engine("approval", 254.0);
        let (reply, rx) = sync_channel(1);
        let req = ApprovalRequest {
            req_id: 5,
            label: "My iPhone".into(),
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            mac: Some("DA-A1-19-0C-55-7E".into()),
            host: None,
            timeout: Duration::from_secs(20),
            denials: 0,
            recommend_block: false,
        };
        h.sender().send(Msg::Approval { req, reply }).unwrap();
        let s = wait_for(&h, 5, |s| !s.approvals.is_empty());
        assert_eq!(s.approvals.len(), 1);
        assert_eq!(s.approvals[0].req_id, 5);
        h.cmd(Cmd::Answer { req_id: 5, answer: ApprovalAnswer::Once });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ApprovalAnswer::Once);
        let s = wait_for(&h, 5, |s| s.approvals.is_empty());
        assert!(s.approvals.is_empty());
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn session_end_clears_the_track() {
        let (h, dir) = engine("end", 254.0);
        play_airplay(&h, "Mariela!?", "Chek", 253_600, 30);
        wait_for(&h, 15, |s| s.track.is_some());
        h.sender().send(Msg::Ap(ApMsg::SessionEnd { conn_id: 1 })).unwrap();
        let s = wait_for(&h, 5, |s| s.track.is_none());
        assert!(s.track.is_none());
        assert!(!s.lyric.shown);
        assert_eq!(s.source, None);
        h.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn short_source_gap_is_held_then_dropped() {
        let t0 = Instant::now();
        let mut since = None;
        // present
        assert!(!hold_gap(true, true, &mut since, t0));
        // vanishes: held for SOURCE_HOLD
        assert!(hold_gap(true, false, &mut since, t0 + Duration::from_millis(100)));
        assert!(hold_gap(true, false, &mut since, t0 + Duration::from_millis(1900)));
        // back within the hold: the gap is forgotten, a later one starts anew
        assert!(!hold_gap(true, true, &mut since, t0 + Duration::from_millis(2000)));
        assert!(hold_gap(true, false, &mut since, t0 + Duration::from_millis(2100)));
        assert!(hold_gap(true, false, &mut since, t0 + Duration::from_millis(4000)));
        // gone for good
        assert!(!hold_gap(true, false, &mut since, t0 + Duration::from_millis(4200)));
        // nothing to hold when there was nothing before
        let mut s2 = None;
        assert!(!hold_gap(false, false, &mut s2, t0));
    }

    #[test]
    fn shutdown_works_with_a_full_queue() {
        let (h, dir) = engine("fullq", 254.0);
        // Fill the queue so that the Quit message itself cannot be queued.
        for _ in 0..QUEUE * 2 {
            if h.sender().try_send(Msg::Notice("x".into())).is_err() {
                break;
            }
        }
        h.cmd(Cmd::Quit);
        let t0 = Instant::now();
        h.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(dir);
    }
}
