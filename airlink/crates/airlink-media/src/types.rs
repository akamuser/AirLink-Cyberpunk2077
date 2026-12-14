//! Platform independent types and pure logic (position estimate, seek
//! detection, AUMID labels, PID heuristic). Everything here is unit tested.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

/// Maximum thumbnail size we keep (bytes). Larger images are dropped.
pub const MAX_THUMBNAIL_BYTES: usize = 2 * 1024 * 1024;

/// A jump bigger than this between the estimated and the reported position
/// is treated as a seek.
pub const SEEK_THRESHOLD_MS: i64 = 1500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackStatus {
    Closed,
    Opened,
    Changing,
    Stopped,
    Playing,
    Paused,
}

impl PlaybackStatus {
    pub fn is_playing(self) -> bool {
        self == PlaybackStatus::Playing
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// `SourceAppUserModelId`, e.g. `Spotify.exe`, `Chrome`, `MSEdge`.
    pub id: String,
    /// Friendly name: "Spotify", "Chrome", ...
    pub label: String,
    pub status: PlaybackStatus,
    /// True for the session Windows considers "current" (the one the volume
    /// flyout shows).
    pub is_current: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// The playing session (preferring the system current one), else the
    /// system current session, else the first session.
    Auto,
    Session(String),
}

#[derive(Clone, Debug)]
pub struct NowPlaying {
    pub session_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track_number: u32,
    pub duration_ms: Option<u64>,
    /// Estimated position at the moment `now_playing()` was called.
    pub position_ms: Option<u64>,
    /// When the app last reported its timeline (monotonic clock, derived
    /// from the SMTC `LastUpdatedTime`). `None` if the app never reported.
    pub position_updated: Option<SystemTime>,
    /// Instant at which `position_ms` was computed.
    pub position_at: Instant,
    pub playing: bool,
    pub status: PlaybackStatus,
    /// Raw image bytes (PNG/JPEG/BMP as given by the app), at most 2 MB.
    /// Shared, so cloning `NowPlaying` is cheap.
    pub thumbnail: Option<Arc<Vec<u8>>>,
    /// Changes whenever the thumbnail bytes change (cheap change detection).
    pub thumbnail_version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaEvent {
    /// Session list changed (added/removed/current changed).
    SessionsChanged,
    /// Title/artist/album changed on a session.
    TrackChanged { session_id: String },
    /// Play/pause/stop state changed.
    PlaybackChanged { session_id: String, playing: bool },
    /// The app reported a new timeline (position/duration).
    TimelineChanged { session_id: String },
    /// The position jumped by more than 1.5 s versus the estimate.
    Seek { session_id: String, position_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
}

// ---------------------------------------------------------------------
// Position estimate
// ---------------------------------------------------------------------

/// Raw SMTC timeline, all values in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Timeline {
    pub start_ms: i64,
    pub end_ms: i64,
    /// Position at `last_updated_unix_ms`.
    pub position_ms: i64,
    /// Unix epoch milliseconds when the app reported `position_ms`.
    /// `<= 0` means unknown.
    pub last_updated_unix_ms: i64,
}

const WINDOWS_TO_UNIX_EPOCH_MS: i64 = 11_644_473_600_000;
/// An age beyond this is considered a bogus `LastUpdatedTime`.
const MAX_PLAUSIBLE_AGE_MS: i64 = 12 * 3600 * 1000;

/// Windows `DateTime` (100 ns ticks since 1601) to Unix ms. Returns 0 when
/// the value is zero/unset or before the Unix epoch.
pub fn filetime_ticks_to_unix_ms(ticks: i64) -> i64 {
    if ticks <= 0 {
        return 0;
    }
    (ticks / 10_000).saturating_sub(WINDOWS_TO_UNIX_EPOCH_MS).max(0)
}

impl Timeline {
    /// Duration (end - start) if the app reported a sane one.
    pub fn duration_ms(&self) -> Option<u64> {
        let d = self.end_ms.saturating_sub(self.start_ms);
        if d > 0 { Some(d as u64) } else { None }
    }

    /// Position relative to start, extrapolated to `now_unix_ms` when
    /// `playing`, clamped to `[0, duration]` (if known).
    pub fn estimate_ms(&self, now_unix_ms: i64, playing: bool) -> u64 {
        let mut pos = self.position_ms.saturating_sub(self.start_ms);
        if playing && self.last_updated_unix_ms > 0 {
            let age = now_unix_ms.saturating_sub(self.last_updated_unix_ms);
            if (0..=MAX_PLAUSIBLE_AGE_MS).contains(&age) {
                pos = pos.saturating_add(age);
            }
        }
        if let Some(d) = self.duration_ms() {
            pos = pos.min(d as i64);
        }
        pos.max(0) as u64
    }
}

/// Detects seeks by comparing every new timeline report with what the
/// previous report predicted for the same moment.
#[derive(Debug, Default)]
pub struct PositionTracker {
    last: Option<(Timeline, bool)>,
}

impl PositionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Feed the current timeline. Returns `Some(is_seek)` when the report
    /// is new (differs from the previous one), `None` when unchanged.
    pub fn observe(&mut self, tl: Timeline, playing: bool, now_unix_ms: i64) -> Option<bool> {
        let Some((prev, prev_playing)) = self.last else {
            self.last = Some((tl, playing));
            return Some(false);
        };
        if prev == tl {
            // Remember the playing flag; it matters for later predictions.
            self.last = Some((tl, playing));
            return None;
        }
        let at = if tl.last_updated_unix_ms > 0 { tl.last_updated_unix_ms } else { now_unix_ms };
        let predicted = prev.estimate_ms(at, prev_playing) as i64;
        let actual = tl.position_ms.saturating_sub(tl.start_ms);
        let seek = (actual - predicted).abs() > SEEK_THRESHOLD_MS
            // a new track (different duration) is not a seek
            && prev.end_ms == tl.end_ms;
        self.last = Some((tl, playing));
        Some(seek)
    }
}

// ---------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------

/// (needle in lowercased AUMID, label, exe names to look for)
const KNOWN_APPS: &[(&str, &str, &[&str])] = &[
    ("spotify", "Spotify", &["spotify.exe"]),
    ("msedge", "Edge", &["msedge.exe"]),
    ("microsoftedge", "Edge", &["msedge.exe"]),
    ("chrome", "Chrome", &["chrome.exe"]),
    ("firefox", "Firefox", &["firefox.exe"]),
    ("brave", "Brave", &["brave.exe"]),
    ("vivaldi", "Vivaldi", &["vivaldi.exe"]),
    ("opera", "Opera", &["opera.exe"]),
    ("vlc", "VLC", &["vlc.exe"]),
    ("foobar", "foobar2000", &["foobar2000.exe"]),
    ("musicbee", "MusicBee", &["musicbee.exe"]),
    ("aimp", "AIMP", &["aimp.exe"]),
    ("applemusic", "Apple Music", &["applemusic.exe", "applemusicwin.exe"]),
    ("itunes", "iTunes", &["itunes.exe"]),
    ("zunemusic", "Groove Music", &["music.ui.exe"]),
    ("media.player", "Media Player", &["microsoft.media.player.exe", "wmplayer.exe"]),
    ("tidal", "TIDAL", &["tidal.exe"]),
    ("deezer", "Deezer", &["deezer.exe"]),
    ("amazonmusic", "Amazon Music", &["amazon music.exe"]),
    ("soundcloud", "SoundCloud", &[]),
    ("youtubemusic", "YouTube Music", &["youtube music.exe"]),
    ("discord", "Discord", &["discord.exe"]),
];

fn looks_like_hex_hash(s: &str) -> bool {
    s.len() >= 12 && s.len() <= 20 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Friendly label for a `SourceAppUserModelId`.
pub fn label_for_aumid(aumid: &str) -> String {
    let lower = aumid.to_ascii_lowercase();
    // Firefox registers a bare hex hash as its AUMID.
    if looks_like_hex_hash(&lower) {
        return "Firefox".to_string();
    }
    for (needle, label, _) in KNOWN_APPS {
        if lower.contains(needle) {
            return (*label).to_string();
        }
    }
    // Packaged apps: "Publisher.App_hash!Entry" -> "App".
    let base = aumid.split('!').next().unwrap_or(aumid);
    let base = base.split('_').next().unwrap_or(base);
    let base = base.rsplit(['\\', '/']).next().unwrap_or(base);
    let base = base.strip_suffix(".exe").or_else(|| base.strip_suffix(".EXE")).unwrap_or(base);
    let base = if base.matches('.').count() >= 1 && !base.contains(' ') {
        base.rsplit('.').next().unwrap_or(base)
    } else {
        base
    };
    if base.is_empty() { aumid.to_string() } else { base.to_string() }
}

// ---------------------------------------------------------------------
// PID heuristic
// ---------------------------------------------------------------------

/// Lowercased executable names that may belong to this AUMID, best first.
pub fn exe_candidates_for_aumid(aumid: &str) -> Vec<String> {
    let lower = aumid.to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    // AUMID that is literally an exe ("Spotify.exe", "C:\...\vlc.exe").
    let base = lower.split('!').next().unwrap_or(&lower);
    let file = base.rsplit(['\\', '/']).next().unwrap_or(base);
    if file.ends_with(".exe") {
        out.push(file.to_string());
    }
    if looks_like_hex_hash(&lower) {
        out.push("firefox.exe".to_string());
    }
    for (needle, _, exes) in KNOWN_APPS {
        if lower.contains(needle) {
            for e in *exes {
                if !out.iter().any(|o| o == e) {
                    out.push((*e).to_string());
                }
            }
        }
    }
    if out.is_empty() {
        // Last resort: "Foo" -> "foo.exe"; "Publisher.App_hash!X" -> "app.exe".
        let label = label_for_aumid(aumid).to_ascii_lowercase();
        if !label.is_empty() && !label.contains(' ') {
            out.push(format!("{label}.exe"));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub parent: u32,
    /// Lowercased exe file name.
    pub exe: String,
}

/// Pick the process to capture: among processes whose exe matches one of
/// `exes` (in priority order), take the "tree root" (parent is not a process
/// with the same exe name) that has the most descendants. For browsers this
/// is the main browser process, whose tree includes the audio utility
/// process.
pub fn pick_root_pid(exes: &[String], procs: &[ProcEntry]) -> Option<u32> {
    for exe in exes {
        let same: Vec<&ProcEntry> = procs.iter().filter(|p| &p.exe == exe).collect();
        if same.is_empty() {
            continue;
        }
        let roots: Vec<&ProcEntry> = same
            .iter()
            .copied()
            .filter(|p| !same.iter().any(|q| q.pid == p.parent && q.pid != p.pid))
            .collect();
        let pool = if roots.is_empty() { same } else { roots };
        let best = pool
            .iter()
            .max_by_key(|p| (count_descendants(p.pid, procs), std::cmp::Reverse(p.pid)))?;
        return Some(best.pid);
    }
    None
}

fn count_descendants(root: u32, procs: &[ProcEntry]) -> usize {
    // Bounded BFS (process lists are small; cap anyway).
    let mut frontier = vec![root];
    let mut seen: Vec<u32> = vec![root];
    let mut count = 0usize;
    while let Some(cur) = frontier.pop() {
        for p in procs {
            if p.parent == cur && p.pid != cur && !seen.contains(&p.pid) {
                seen.push(p.pid);
                frontier.push(p.pid);
                count += 1;
                if count > 4096 {
                    return count;
                }
            }
        }
    }
    count
}

/// Parse a user-supplied capture target: `system`, a numeric pid, or an exe
/// name (with or without `.exe`). Returns the lowercased exe candidate list
/// for names.
pub fn parse_target_arg(arg: &str) -> TargetArg {
    let a = arg.trim();
    if a.eq_ignore_ascii_case("system") {
        return TargetArg::System;
    }
    if let Ok(pid) = a.parse::<u32>() {
        return TargetArg::Pid(pid);
    }
    let l = a.to_ascii_lowercase();
    let l = if l.ends_with(".exe") { l } else { format!("{l}.exe") };
    TargetArg::Exe(l)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetArg {
    System,
    Pid(u32),
    Exe(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tl(pos: i64, end: i64, upd: i64) -> Timeline {
        Timeline { start_ms: 0, end_ms: end, position_ms: pos, last_updated_unix_ms: upd }
    }

    #[test]
    fn filetime_conversion() {
        assert_eq!(filetime_ticks_to_unix_ms(0), 0);
        // 1970-01-01 in ticks
        assert_eq!(filetime_ticks_to_unix_ms(116_444_736_000_000_000), 0);
        assert_eq!(filetime_ticks_to_unix_ms(116_444_736_000_000_000 + 10_000 * 1234), 1234);
        assert_eq!(filetime_ticks_to_unix_ms(5), 0);
    }

    #[test]
    fn estimate_playing_and_paused() {
        let t = tl(10_000, 200_000, 1_000_000);
        assert_eq!(t.estimate_ms(1_002_500, true), 12_500);
        assert_eq!(t.estimate_ms(1_002_500, false), 10_000);
        // clock skew: now before last update -> no negative advance
        assert_eq!(t.estimate_ms(999_000, true), 10_000);
    }

    #[test]
    fn estimate_clamps() {
        let t = tl(199_000, 200_000, 1_000_000);
        assert_eq!(t.estimate_ms(1_010_000, true), 200_000);
        let t = tl(-5, 0, 0);
        assert_eq!(t.estimate_ms(5, true), 0);
        assert_eq!(t.duration_ms(), None);
        // bogus (ancient) update time is ignored
        let t = tl(1000, 0, 1);
        assert_eq!(t.estimate_ms(10_000_000_000, true), 1000);
        // start offset
        let t = Timeline { start_ms: 500, end_ms: 10_500, position_ms: 1500, last_updated_unix_ms: 100 };
        assert_eq!(t.estimate_ms(100, true), 1000);
        assert_eq!(t.duration_ms(), Some(10_000));
    }

    #[test]
    fn seek_detection() {
        let mut tr = PositionTracker::new();
        assert_eq!(tr.observe(tl(10_000, 200_000, 1_000), true, 1_000), Some(false));
        // same report -> nothing
        assert_eq!(tr.observe(tl(10_000, 200_000, 1_000), true, 1_500), None);
        // normal sparse update 5 s later: predicted 15_000
        assert_eq!(tr.observe(tl(15_100, 200_000, 6_000), true, 6_000), Some(false));
        // jump forward
        assert_eq!(tr.observe(tl(90_000, 200_000, 8_000), true, 8_000), Some(true));
        // jump back
        assert_eq!(tr.observe(tl(1_000, 200_000, 10_000), true, 10_000), Some(true));
    }

    #[test]
    fn seek_not_flagged_when_paused_or_new_track() {
        let mut tr = PositionTracker::new();
        tr.observe(tl(10_000, 200_000, 1_000), false, 1_000);
        // paused: position stays; a report 60 s later with the same position is not a seek
        assert_eq!(tr.observe(tl(10_000, 200_000, 61_000), false, 61_000), Some(false));
        // new track: different end
        assert_eq!(tr.observe(tl(0, 180_000, 62_000), true, 62_000), Some(false));
    }

    #[test]
    fn labels() {
        assert_eq!(label_for_aumid("Spotify.exe"), "Spotify");
        assert_eq!(label_for_aumid("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "Spotify");
        assert_eq!(label_for_aumid("Chrome"), "Chrome");
        assert_eq!(label_for_aumid("MSEdge"), "Edge");
        assert_eq!(label_for_aumid("308046B0AF4A39CB"), "Firefox");
        assert_eq!(label_for_aumid("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"), "Groove Music");
        assert_eq!(label_for_aumid("C:\\Tools\\mything.exe"), "mything");
        assert_eq!(label_for_aumid("Foo.Bar_abc!App"), "Bar");
    }

    fn p(pid: u32, parent: u32, exe: &str) -> ProcEntry {
        ProcEntry { pid, parent, exe: exe.to_string() }
    }

    #[test]
    fn exe_candidates() {
        assert_eq!(exe_candidates_for_aumid("Spotify.exe"), vec!["spotify.exe"]);
        assert_eq!(exe_candidates_for_aumid("Chrome"), vec!["chrome.exe"]);
        assert_eq!(exe_candidates_for_aumid("MSEdge"), vec!["msedge.exe"]);
        assert_eq!(exe_candidates_for_aumid("308046B0AF4A39CB"), vec!["firefox.exe"]);
        assert_eq!(exe_candidates_for_aumid("C:\\x\\Vlc.exe"), vec!["vlc.exe"]);
    }

    #[test]
    fn pid_pick_browser_root() {
        let procs = vec![
            p(1, 0, "explorer.exe"),
            p(100, 1, "chrome.exe"),
            p(101, 100, "chrome.exe"),
            p(102, 100, "chrome.exe"),
            p(103, 102, "chrome.exe"),
            p(200, 1, "chrome.exe"), // a second, tiny tree
            p(201, 200, "chrome.exe"),
        ];
        assert_eq!(pick_root_pid(&["chrome.exe".into()], &procs), Some(100));
        assert_eq!(pick_root_pid(&["firefox.exe".into()], &procs), None);
        assert_eq!(pick_root_pid(&["firefox.exe".into(), "chrome.exe".into()], &procs), Some(100));
    }

    #[test]
    fn target_parsing() {
        assert_eq!(parse_target_arg("system"), TargetArg::System);
        assert_eq!(parse_target_arg("1234"), TargetArg::Pid(1234));
        assert_eq!(parse_target_arg("Spotify"), TargetArg::Exe("spotify.exe".into()));
        assert_eq!(parse_target_arg("chrome.exe"), TargetArg::Exe("chrome.exe".into()));
    }
}
