//! What the engine publishes (`Snapshot`) and what the UI can ask (`Cmd`).
//! No egui, no threads: both the window and the headless printer read this.

use crate::gate::{AlignKind, StatusKind, Timing};
use airlink_raop::access::{ApprovalAnswer, Attempt};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceKind {
    AirPlay,
    Pc,
}

impl SourceKind {
    pub fn name(self) -> &'static str {
        match self {
            SourceKind::AirPlay => "AirPlay",
            SourceKind::Pc => "PC",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Follow {
    /// Whichever is playing; AirPlay wins when both are.
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "airplay")]
    AirPlay,
    #[serde(rename = "pc")]
    Pc,
    /// AirLink plays a music folder itself (`folder.rs`); it shows up as an AirPlay-like session.
    #[serde(rename = "folder")]
    Folder,
}

impl Follow {
    pub fn as_str(self) -> &'static str {
        match self {
            Follow::Auto => "auto",
            Follow::AirPlay => "airplay",
            Follow::Pc => "pc",
            Follow::Folder => "folder",
        }
    }
    /// Whether the AirPlay receiver (network) is needed.
    pub fn wants_receiver(self) -> bool {
        matches!(self, Follow::Auto | Follow::AirPlay)
    }
}

impl std::str::FromStr for Follow {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Follow::Auto),
            "airplay" => Ok(Follow::AirPlay),
            "pc" => Ok(Follow::Pc),
            "folder" => Ok(Follow::Folder),
            _ => Err(format!("unknown follow {s:?} (auto|airplay|pc|folder)")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CoverView {
    pub version: u64,
    pub bytes: Arc<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct TrackView {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// "AirPlay: My iPhone", "PC: Spotify".
    pub source: String,
    pub duration_ms: Option<i64>,
    /// Song position at `Snapshot::taken` (the UI extrapolates while `playing`).
    pub position_ms: Option<i64>,
    pub playing: bool,
    pub cover: Option<CoverView>,
}

#[derive(Clone, Debug)]
pub struct LyricView {
    pub cur: Option<String>,
    pub next: Option<String>,
    /// LRC start of `cur` and of `next` (only when `next` follows `cur` directly): line identities.
    pub cur_ms: Option<i64>,
    pub next_ms: Option<i64>,
    /// Song ms from `Snapshot::taken` until `next` starts (only while playing and `next_ms` is set).
    pub next_in_ms: Option<i64>,
    /// The gate lets the lines through.
    pub shown: bool,
    pub kind: StatusKind,
    pub status: String,
    /// Which lyrics: "Chek - Mariela!? (4:14, lrclib:1234)".
    pub detail: String,
    pub timing: Option<Timing>,
    pub align: AlignKind,
    pub offset_ms: Option<i64>,
    pub confidence: f32,
    pub tempo: f32,
    /// LRC time of the current moment.
    pub lrc_ms: Option<i64>,
    pub candidates: usize,
    pub hidden: bool,
    pub plain_text: Option<Arc<String>>,
    pub can_resync: bool,
    /// Index of the chosen candidate / number of candidates.
    pub warnings: Vec<String>,
}

impl LyricView {
    pub fn idle(status: &str) -> Self {
        Self {
            cur: None,
            next: None,
            cur_ms: None,
            next_ms: None,
            next_in_ms: None,
            shown: false,
            kind: StatusKind::Idle,
            status: status.to_string(),
            detail: String::new(),
            timing: None,
            align: AlignKind::None,
            offset_ms: None,
            confidence: 0.0,
            tempo: 1.0,
            lrc_ms: None,
            candidates: 0,
            hidden: false,
            plain_text: None,
            can_resync: false,
            warnings: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub label: String,
    pub duration_ms: Option<u64>,
    pub synced: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct GraphPt {
    pub t_s: f32,
    pub offset_ms: f32,
    pub conf: f32,
    /// 0 guessing, 1 synced, 2 unsure, 3 instrumental
    pub state: u8,
    pub shown: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Curves {
    pub t0_ms: i64,
    pub hop_ms: i64,
    pub measured: Vec<f32>,
    pub expected: Vec<f32>,
    pub conf: f32,
}

#[derive(Clone, Debug)]
pub struct PendingApproval {
    pub req_id: u64,
    pub label: String,
    pub ip: String,
    pub mac: Option<String>,
    pub host: Option<String>,
    pub deadline: Instant,
    pub total: Duration,
    pub denials: u32,
    pub recommend_block: bool,
}

#[derive(Clone, Debug, Default)]
pub struct AccessView {
    pub mode: String,
    pub password: bool,
    pub allowed: usize,
    pub blocked: usize,
    pub recent: Vec<Attempt>,
}

#[derive(Clone, Debug)]
pub struct PcSessionView {
    pub id: String,
    pub label: String,
    pub status: String,
    pub current: bool,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub taken: Instant,
    pub source: Option<SourceKind>,
    pub follow: Follow,
    pub airplay_label: Option<String>,
    pub airplay_playing: bool,
    pub pc_sessions: Vec<PcSessionView>,
    /// `None` = Auto.
    pub pc_selected: Option<String>,
    pub pc_available: bool,
    pub capture: String,
    pub track: Option<TrackView>,
    pub lyric: LyricView,
    pub search_busy: bool,
    pub search_hits: Vec<SearchHit>,
    pub manual_ms: i32,
    pub playout_ms: i32,
    pub graph: Arc<Vec<GraphPt>>,
    pub curves: Option<Arc<Curves>>,
    pub approvals: Vec<PendingApproval>,
    pub access: AccessView,
    pub stream: String,
    pub notice: Option<String>,
    pub lyrics_dir: String,
    pub lyrics_enabled: bool,
}

impl Snapshot {
    pub fn new() -> Self {
        Self {
            taken: Instant::now(),
            source: None,
            follow: Follow::Auto,
            airplay_label: None,
            airplay_playing: false,
            pc_sessions: Vec::new(),
            pc_selected: None,
            pc_available: false,
            capture: String::new(),
            track: None,
            lyric: LyricView::idle("Nothing playing"),
            search_busy: false,
            search_hits: Vec::new(),
            manual_ms: 0,
            playout_ms: 0,
            graph: Arc::new(Vec::new()),
            curves: None,
            approvals: Vec::new(),
            access: AccessView::default(),
            stream: String::new(),
            notice: None,
            lyrics_dir: String::new(),
            lyrics_enabled: true,
        }
    }

    /// Song position now (extrapolated from the snapshot).
    pub fn position_now(&self, now: Instant) -> Option<i64> {
        let t = self.track.as_ref()?;
        let p = t.position_ms?;
        let el = if t.playing { now.saturating_duration_since(self.taken).as_millis() as i64 } else { 0 };
        let p = p + el;
        Some(match t.duration_ms {
            Some(d) if d > 0 => p.min(d),
            _ => p,
        })
    }

    /// Anything the UI should keep redrawing for.
    pub fn is_live(&self) -> bool {
        self.track.as_ref().is_some_and(|t| t.playing) || !self.approvals.is_empty() || self.search_busy
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcControl {
    Play,
    Pause,
    Next,
    Prev,
}

/// Requests from the UI (or headless input).
#[derive(Debug)]
pub enum Cmd {
    SetFollow(Follow),
    /// `None` = Auto.
    SelectPc(Option<String>),
    PcControl(PcControl),
    Resync,
    WrongLyrics,
    Hide(bool),
    SearchAgain,
    Search { artist: String, title: String },
    PickResult(usize),
    SetManualMs(i32),
    SetPlayoutMs(i32),
    /// Lyrics on/off (off: no lookups, nothing shown).
    SetLyricsEnabled(bool),
    Answer { req_id: u64, answer: ApprovalAnswer },
    Quit,
}
