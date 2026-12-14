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
use airlink_align::{AlignOptions, Aligner, State};
use airlink_lyrics::{Candidate, CandidateId, LookupResult, LyricsConfig, LyricsService, Status, TrackQuery};
use airlink_media::{AppCapture, CaptureTarget, MediaWatcher, NowPlaying, Selection};
use airlink_raop::access::{Access, ApprovalAnswer, ApprovalRequest};
use airlink_raop::dmap::TrackMeta;
use airlink_raop::log;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
const TRUSTED_CONFIRM_AFTER: Duration = Duration::from_secs(30);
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
    Search { tgen: u64, results: Vec<Candidate> },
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
        search_hits: Vec::new(),
        search_cands: Vec::new(),
        search_busy: false,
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
    result: Option<Box<LookupResult>>,
    cands: Vec<Candidate>,
    chosen: Option<usize>,
    trusted: bool,
    remembered: bool,
    user_picked: bool,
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
    search_hits: Vec<SearchHit>,
    search_cands: Vec<Candidate>,
    search_busy: bool,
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
    format!("{} - {} ({d}, {})", c.artist, c.title, c.id.as_str())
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
            Msg::Search { tgen, results } => {
                if tgen == self.search_gen {
                    self.search_busy = false;
                    self.search_hits = results
                        .iter()
                        .map(|c| SearchHit {
                            label: format!("{} - {}", c.artist, c.title),
                            duration_ms: c.duration_ms,
                            synced: c.lyrics.synced && !c.lyrics.lines.is_empty(),
                        })
                        .collect();
                    self.search_cands = results;
                    if self.search_cands.is_empty() {
                        let why = self.svc.last_error().unwrap_or_else(|| "nothing found".into());
                        self.notice = Some((format!("Search: {why}"), now));
                    }
                }
            }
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
            Cmd::Search { artist, title } => {
                self.search_gen += 1;
                self.search_busy = true;
                self.search_hits.clear();
                self.search_cands.clear();
                let (svc, tx, tgen) = (self.svc.clone(), self.tx.clone(), self.search_gen);
                std::thread::spawn(move || {
                    let results = catch_unwind(AssertUnwindSafe(|| svc.search_manual(&artist, &title))).unwrap_or_default();
                    let _ = tx.send(Msg::Search { tgen, results });
                });
            }
            Cmd::PickResult(i) => self.pick_result(i, now),
        }
    }

    fn pc_selection(&self) -> Selection {
        match &self.pc_sel {
            Some(id) => Selection::Session(id.clone()),
            None => Selection::Auto,
        }
    }

    fn wrong_lyrics(&mut self) {
        let svc = self.svc.clone();
        let Some(t) = self.track.as_mut() else { return };
        let (Some(ci), Some(key)) = (t.chosen, t.result.as_ref().map(|r| r.source_key.clone())) else { return };
        if ci < t.cands.len() {
            let c = t.cands.remove(ci);
            svc.mark_wrong(&key, &c.id);
        }
        t.chosen = None;
        t.user_picked = false;
        t.remembered = false;
        t.confirmed_written = false;
        t.last_confirm = None;
        t.trusted = false;
        t.base_offset_ms = 0;
        t.base_tempo = 1.0;
        if t.cands.is_empty() {
            t.aligner = None;
        } else {
            self.install_candidate(0);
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

    fn pick_result(&mut self, i: usize, now: Instant) {
        let Some(c) = self.search_cands.get(i).cloned() else { return };
        let Some(t) = self.track.as_mut() else { return };
        t.hidden = false;
        if let Some(key) = t.result.as_ref().map(|r| r.source_key.clone()) {
            self.svc.unhide(&key);
        }
        let idx = match t.cands.iter().position(|x| x.id == c.id) {
            Some(p) => p,
            None => {
                t.cands.insert(0, c);
                0
            }
        };
        t.user_picked = true;
        t.remembered = false;
        t.confirmed_written = false;
        t.last_confirm = None;
        self.install_candidate(idx);
        self.maybe_confirm(now);
    }

    // ----------------------------------------------------------------- tick

    fn tick(&mut self, now: Instant) {
        self.poll_pc(now);
        self.choose_source();
        self.ensure_track(now);
        self.manage_capture(now);
        self.start_lookup_if_due(now);
        self.sync_aligner_pause();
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
        self.search_hits.clear();
        self.search_cands.clear();
        self.search_busy = false;
        self.search_gen += 1;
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
        let tgen = self.next_gen;
        self.next_gen += 1;
        log!("track #{tgen}: new track on {}", src.name());
        let debounce = if src == SourceKind::AirPlay { LOOKUP_DEBOUNCE_AIRPLAY } else { LOOKUP_DEBOUNCE_PC };
        self.track = Some(TrackCtx {
            tgen,
            ident,
            src,
            clean_source,
            lookup_due: Some(now + debounce),
            result: None,
            cands: Vec::new(),
            chosen: None,
            trusted: false,
            remembered: false,
            user_picked: false,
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
            started: now,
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
        let Some(t) = self.track.as_mut() else { return };
        if t.tgen != tgen {
            return; // an old track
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
        t.trusted = false;
        t.base_offset_ms = 0;
        t.base_tempo = 1.0;
        let mut pick = 0;
        if let Some(rid) = &r.remembered_id {
            if let Some(i) = t.cands.iter().position(|c| &c.id == rid) {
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

    /// Make candidate `idx` the current one: trust check, aligner lines.
    fn install_candidate(&mut self, idx: usize) {
        let Some(q) = self.current_query() else { return };
        let src_dur = q.duration_ms;
        let Some(t) = self.track.as_mut() else { return };
        let Some(c) = t.cands.get(idx) else { return };
        t.chosen = Some(idx);
        t.trusted = trust_of(t.clean_source, &q, c);
        let lines = lines_of(c);
        log!("lyrics #{}: using {} (trusted match: {}, remembered: {}, picked: {})", t.tgen, cand_label(c), t.trusted, t.remembered, t.user_picked);
        if lines.is_empty() {
            t.aligner = None; // text only: nothing to time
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

    /// The source's duration may arrive after the lookup (AirPlay `progress:`):
    /// judge the trusted-match rule again with what is known now.
    fn refresh_trust(&mut self) {
        let Some(q) = self.current_query() else { return };
        let Some(t) = self.track.as_mut() else { return };
        let Some(c) = t.chosen.and_then(|i| t.cands.get(i)) else { return };
        t.trusted = trust_of(t.clean_source, &q, c);
    }

    fn log_low_confidence(&mut self) {
        let Some(t) = self.track.as_mut() else { return };
        if t.low_conf_logged || t.fed_ms < LOW_CONF_AT_MS {
            return;
        }
        let Some(a) = t.aligner.as_ref() else { return };
        t.low_conf_logged = true;
        if a.estimate().state != State::Synced {
            log!("aligner: low confidence (track #{}); {}", t.tgen, if t.trusted || t.remembered || t.user_picked { "timing from the song position" } else { "lyrics stay hidden" });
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

    /// Remember the match: only when the aligner is confident or the user picked it.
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
            // its search snippets are cleaned up and its lyrics saved.
            _ if t.trusted && !t.remembered && !t.confirmed_written && now.duration_since(t.started) >= TRUSTED_CONFIRM_AFTER => {
                svc.confirm(&key, &id, 0, 1.0);
                t.confirmed_written = true;
                t.last_confirm = Some((now, 0));
                log!("confirmed {} (trusted match, played 30 s)", id.as_str());
            }
            _ if t.user_picked && !t.confirmed_written => {
                svc.confirm(&key, &id, 0, 1.0);
                t.confirmed_written = true;
                t.last_confirm = Some((now, 0));
                log!("confirmed {} (picked by the user)", id.as_str());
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
        v.candidates = t.cands.len();
        v.warnings = t.result.as_ref().map(|r| r.warnings.clone()).unwrap_or_default();
        if let Some(e) = &t.error {
            v.kind = StatusKind::Error;
            v.status = format!("Lookup failed: {e}");
            return Some(v);
        }
        let Some(r) = t.result.as_ref() else {
            v.kind = StatusKind::Searching;
            v.status = "Searching…".into();
            return Some(v);
        };
        if t.hidden {
            v.kind = StatusKind::Hidden;
            v.status = "Lyrics hidden for this song".into();
            return Some(v);
        }
        let Some(c) = t.chosen.and_then(|i| t.cands.get(i)) else {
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
        if c.lyrics.instrumental {
            v.kind = StatusKind::Instrumental;
            v.status = "Instrumental".into();
            return Some(v);
        }
        if lines_of(c).is_empty() {
            v.kind = StatusKind::TextOnly;
            v.status = "Lyrics text only (no timing)".into();
            v.plain_text = c.lyrics.plain.clone().map(Arc::new);
            return Some(v);
        }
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
        let g = gate::decide(&GateInput { align, trusted: t.trusted, confirmed: t.remembered || t.user_picked, pos_known: pos.is_some() });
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
                let (cur, next) = gate::lines_at(&c.lyrics, lrc);
                let (cur_ms, next_ms) = gate::line_starts_at(&c.lyrics, lrc);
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
                v.kind = if timing == Timing::Aligned { StatusKind::Synced } else { StatusKind::SongPosition };
                v.status = match timing {
                    Timing::Aligned => format!(
                        "Synced to audio ({}, {})",
                        gate::fmt_offset(est.as_ref().map(|e| e.offset_ms).unwrap_or(0)),
                        gate::confidence_label(est.as_ref().map(|e| e.confidence).unwrap_or(0.0))
                    ),
                    Timing::SongPosition if align == AlignKind::Unsure => "Timing from song position (aligner unsure)".into(),
                    Timing::SongPosition => "Timing from song position".into(),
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
        s.search_busy = self.search_busy;
        s.search_hits = self.search_hits.clone();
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
        let cfg = LyricsConfig { dir: Some(dir.clone()), ..LyricsConfig::default() };
        let svc = Arc::new(LyricsService::with_backends(cfg, Some(Box::new(Mock { duration_s }))));
        let h = start(EngineOptions {
            lyrics_dir: Some(dir.clone()),
            playout_ms: 0,
            pc: false,
            follow: Follow::Auto,
            stream: None,
            access: None,
            service: Some(svc),
        })
        .unwrap();
        (h, dir)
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
