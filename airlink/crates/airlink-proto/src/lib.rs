//! The AirLink IPC protocol (HANDOFF section 5): UTF-8 JSON, one message per
//! line, over the named pipe `\\.\pipe\airlink`.
//!
//! Pure data: serde only, no Windows dependencies, so the future bridge DLL
//! and the companion app share exactly these types.
//!
//! - [`ServerMsg`]: companion -> game.
//! - [`ClientMsg`]: game (or any pipe client) -> companion.
//!
//! Heartbeat (added 2026-12-14): the bridge sends `{"t":"ping"}` about every
//! second ([`PING_EVERY_MS`]); the companion answers `{"t":"pong"}`. The
//! companion treats a client that pings as the game bridge.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Protocol version carried by `hello`.
pub const VERSION: u32 = 1;
/// Default pipe name.
pub const PIPE_NAME: &str = r"\\.\pipe\airlink";
/// How often the bridge should send `ping`.
pub const PING_EVERY_MS: u64 = 1000;
/// Longest accepted line (bytes). Longer lines are a protocol error.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Sender {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub ip: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PcSession {
    pub id: String,
    pub label: String,
}

/// One allow/block list entry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ListEntry {
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(default, rename = "namePattern", skip_serializing_if = "Option::is_none")]
    pub name_pattern: Option<String>,
}

/// Companion -> game.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t")]
pub enum ServerMsg {
    #[serde(rename = "hello")]
    Hello { ver: u32, port: u16, name: String, fw: bool },
    /// `rx`: listening, playing, paused, off.
    #[serde(rename = "state")]
    State {
        rx: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<Sender>,
    },
    #[serde(rename = "meta")]
    Meta {
        title: String,
        artist: String,
        album: String,
        #[serde(rename = "durMs", default, skip_serializing_if = "Option::is_none")]
        dur_ms: Option<i64>,
        #[serde(rename = "coverPath", default, skip_serializing_if = "Option::is_none")]
        cover_path: Option<String>,
    },
    #[serde(rename = "progress")]
    Progress {
        #[serde(rename = "posMs")]
        pos_ms: i64,
        #[serde(rename = "durMs", default, skip_serializing_if = "Option::is_none")]
        dur_ms: Option<i64>,
        playing: bool,
    },
    /// `cur: null` clears the line.
    #[serde(rename = "lyrics.line")]
    LyricsLine {
        cur: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        #[serde(rename = "fadeMs", default)]
        fade_ms: u32,
    },
    #[serde(rename = "approval.request")]
    ApprovalRequest {
        #[serde(rename = "reqId")]
        req_id: u64,
        label: String,
        ip: String,
        #[serde(rename = "timeoutMs")]
        timeout_ms: u64,
    },
    /// `result`: allowed, denied, timeout.
    #[serde(rename = "approval.closed")]
    ApprovalClosed {
        #[serde(rename = "reqId")]
        req_id: u64,
        result: String,
    },
    #[serde(rename = "pc.sessions")]
    PcSessions { list: Vec<PcSession> },
    #[serde(rename = "lists")]
    Lists {
        allow: Vec<ListEntry>,
        block: Vec<ListEntry>,
        #[serde(default)]
        recent: Vec<String>,
    },
    #[serde(rename = "error")]
    Error { msg: String },
    /// Answer to `ping`.
    #[serde(rename = "pong")]
    Pong,
}

/// `approval.answer` values.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    Once,
    Always,
    Deny,
    Block,
}

/// `cmd.do` values.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Do {
    Play,
    Pause,
    Next,
    Prev,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ListOp {
    Add,
    Remove,
    Move,
}

/// Game (or any client) -> companion.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t")]
pub enum ClientMsg {
    /// Heartbeat. The sender is treated as the game bridge.
    #[serde(rename = "ping")]
    Ping,
    /// Optional introduction from the bridge (game process id).
    #[serde(rename = "hello")]
    Hello {
        #[serde(default)]
        ver: u32,
        #[serde(default)]
        pid: Option<u32>,
    },
    #[serde(rename = "radio")]
    Radio {
        tuned: bool,
        #[serde(rename = "inVehicle", default)]
        in_vehicle: bool,
        #[serde(default)]
        volume: u32,
    },
    #[serde(rename = "approval.answer")]
    ApprovalAnswer {
        #[serde(rename = "reqId")]
        req_id: u64,
        answer: Answer,
    },
    #[serde(rename = "cmd")]
    Cmd {
        #[serde(rename = "do")]
        action: Do,
    },
    /// `key`: receiverName, mode, password, lyrics, follow.
    #[serde(rename = "set")]
    Set { key: String, value: serde_json::Value },
    #[serde(rename = "list.edit")]
    ListEdit {
        list: String,
        op: ListOp,
        #[serde(default)]
        entry: ListEntry,
    },
    #[serde(rename = "ui")]
    Ui {
        #[serde(rename = "menuOpen")]
        menu_open: bool,
    },
    /// Bring the AirLink window to the front (used by a second start of AirLink.exe).
    #[serde(rename = "show")]
    Show,
}

/// One line of JSON (no trailing newline).
pub fn to_line<T: Serialize>(m: &T) -> String {
    // Serializing these plain types cannot fail; fall back to an error message anyway.
    serde_json::to_string(m).unwrap_or_else(|_| r#"{"t":"error","msg":"serialize failed"}"#.to_string())
}

pub fn parse_client(line: &str) -> Result<ClientMsg, String> {
    serde_json::from_str(line.trim()).map_err(|e| e.to_string())
}

pub fn parse_server(line: &str) -> Result<ServerMsg, String> {
    serde_json::from_str(line.trim()).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// File IPC with the CET Lua mod (HANDOFF 5b part 2). Three files in the mod
// folder (`...\cyber_engine_tweaks\mods\AirLink\`):
// `state.json` (AirLink -> Lua), `cmd.jsonl` (Lua -> AirLink), `game.json`
// (Lua -> AirLink). All field names are snake_case.
// ---------------------------------------------------------------------------

/// File names inside the Lua mod folder.
pub const FILE_STATE: &str = "state.json";
pub const FILE_CMD: &str = "cmd.jsonl";
pub const FILE_GAME: &str = "game.json";
/// AirLink -> Lua: the text of lyrics without times ([`FileLines`]), rewritten only when a line moves.
pub const FILE_LINES: &str = "lines.json";
/// Version carried by `state.json` (`v`).
pub const FILE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileTrack {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// "AirPlay: My iPhone", "PC: Spotify".
    pub source: String,
    pub playing: bool,
    /// Song position at the moment `state.t_ms` was written; extrapolate while `playing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileLyrics {
    /// Current line, only while the display gate lets it through (otherwise null).
    pub cur: Option<String>,
    pub next: Option<String>,
    /// LRC start of `cur` (a line identity: two equal lines in a row differ here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cur_ms: Option<i64>,
    /// LRC start of `next`, only when `next` directly follows `cur`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_ms: Option<i64>,
    /// Ms from `state.t_ms` until `next` starts (only while playing). The reader counts it down on its own clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_in_ms: Option<i64>,
    /// True when `cur`/`next` may be shown.
    pub shown: bool,
    /// Human readable status ("Synced", "No lyrics found", ...).
    pub status: String,
    /// A re-sync / wrong-lyrics request makes sense.
    pub can_resync: bool,
    /// The player picked the lyrics of this song by hand.
    #[serde(default)]
    pub picked: bool,
    /// Shown with estimated times (`status` says so): these lyrics have none of their own.
    #[serde(default)]
    pub estimated: bool,
    /// Only for `estimated` lyrics: what the player needs to place their lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<FilePlace>,
}

/// The sound map of the playing song, for lyrics without times.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FilePlace {
    /// Number of these lyrics in this song; `place_line` and `place_clear` name it.
    pub id: u64,
    /// The `rev` of `lines.json` that belongs to this.
    pub rev: u64,
    /// Voice range loudness, one hex digit per bar; '-' = not heard yet.
    pub bars: String,
    pub bar_ms: i64,
    pub song_ms: u64,
    /// The place in the song (on the scale of the line starts) when `state.t_ms` was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
}

/// `lines.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileLines {
    pub rev: u64,
    pub lines: Vec<FileLine>,
    /// The same as `rev`, and last (see [`FileState::end`]).
    pub end: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileLine {
    pub ms: i64,
    pub text: String,
    /// A good one to place: the start of a verse or of a part of a long one.
    pub mark: bool,
    /// The player placed it.
    pub placed: bool,
}

/// The lyrics search by hand for the playing song.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileSearch {
    /// Number of this search; `pick_lyrics` names it.
    pub id: u64,
    /// busy | done | failed (no answer from the lyrics service)
    pub state: String,
    pub hits: Vec<FileHit>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileHit {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Has line times.
    pub timed: bool,
    /// Has no line times, but its length fits the playing song: it can be picked and runs with estimated times.
    #[serde(default)]
    pub estimated: bool,
    /// These are the lyrics in use.
    pub in_use: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileApproval {
    pub id: u64,
    pub label: String,
    pub seconds_left: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileSettings {
    /// ask | allowlist | open
    pub mode: String,
    pub receiver_name: String,
    /// Whether a password is set. The password itself is never written.
    pub password_set: bool,
    pub lyrics_enabled: bool,
    /// auto | always | never: whether AirLink.exe plays the AirPlay audio itself.
    #[serde(default)]
    pub local_audio: String,
    /// Music source: airplay | pc | auto.
    #[serde(default)]
    pub follow: String,
    /// Whether the AirPlay receiver listens (it starts only when the source is not PC).
    #[serde(default)]
    pub receiver: bool,
    /// The music folder in use, and what was found there ("124 songs", "Folder not found: ...").
    #[serde(default)]
    pub music_folder: String,
    #[serde(default)]
    pub folder_note: String,
    #[serde(default)]
    pub shuffle: bool,
    /// Volume boost in dB and the auto-level switch.
    #[serde(default)]
    pub boost_db: f32,
    #[serde(default)]
    pub auto_level: bool,
    /// The phone is connected and playing, but none of its audio arrives.
    #[serde(default)]
    pub phone_no_audio: bool,
    /// Phones are asked to send audio and sync to one port (a workaround, off by default).
    #[serde(default)]
    pub shared_port: bool,
}

/// `state.json`: everything the Lua mod shows.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FileState {
    pub v: u32,
    /// Unix time in ms when this file was written.
    pub t_ms: u64,
    /// Counts up with every write (a Lua reader can tell it is fresh).
    pub seq: u64,
    pub track: Option<FileTrack>,
    pub lyrics: FileLyrics,
    /// Only after a search, until the song changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<FileSearch>,
    pub approvals: Vec<FileApproval>,
    pub settings: FileSettings,
    /// Text such as "Game bridge: connected (game pid 123)".
    pub bridge: String,
    /// connected | not_yet | lost
    pub bridge_status: String,
    /// The same number as `seq`, and the last field: the file is rewritten in place, so a reader that
    /// finds two different numbers caught it half-written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
    /// Goes to [`FILE_LINES`], not into this file.
    #[serde(skip)]
    pub lines: Option<Arc<FileLines>>,
}

/// One line of `cmd.jsonl` (Lua -> AirLink), e.g. `{"t":"answer","id":3,"answer":"once"}`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum FileCmd {
    Answer { id: u64, answer: Answer },
    Resync,
    WrongLyrics,
    /// Search lyrics by hand: artist, title or both.
    SearchLyrics { text: String },
    /// Use hit `id` of search `search` for the playing song, now and next time.
    PickLyrics { search: u64, id: String },
    /// Drop the pick for the playing song: back to automatic lyrics.
    AutoLyrics,
    /// Lyrics without times: line `line` (from 0) starts at `ms`; without `ms` it is not placed any more.
    PlaceLine {
        place: u64,
        line: usize,
        #[serde(default)]
        ms: Option<i64>,
    },
    /// Forget all placed lines of the playing song.
    PlaceClear { place: u64 },
    SetMode { mode: String },
    /// `null` clears the password.
    SetPassword {
        #[serde(default)]
        password: Option<String>,
    },
    SetName { name: String },
    Tuned { on: bool },
    /// `auto` | `always` | `never` (see [`LocalAudio`]).
    SetLocalAudio { mode: String },
    /// Music source: `airplay` (iPhone) | `pc` (browser / apps) | `folder` (music folder) | `auto`.
    SetFollow { follow: String },
    /// The music folder; "" = the default (`%USERPROFILE%\Music`).
    SetMusicFolder { path: String },
    SetShuffle { on: bool },
    /// Volume boost of AirLink's own output in dB (-12..12).
    SetBoost { db: f32 },
    /// Auto level: even out quiet and loud songs.
    SetAutoLevel { on: bool },
    /// Audio and sync on one port; takes effect when the phone connects again.
    SetSharedPort { on: bool },
    Pause,
    Play,
    Next,
    Prev,
}

/// Whether `AirLink.exe` plays the AirPlay audio on the PC's default output itself (CET edition).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LocalAudio {
    /// Play only while the game says `tuned && (in_vehicle || pocket)`; play always when no (fresh) game state exists.
    #[default]
    Auto,
    /// Play whenever audio arrives (volume still follows `game.json` when it is fresh).
    Always,
    /// Never open the output device.
    Never,
}

impl LocalAudio {
    pub fn as_str(self) -> &'static str {
        match self {
            LocalAudio::Auto => "auto",
            LocalAudio::Always => "always",
            LocalAudio::Never => "never",
        }
    }
}

impl std::str::FromStr for LocalAudio {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(LocalAudio::Auto),
            "always" => Ok(LocalAudio::Always),
            "never" => Ok(LocalAudio::Never),
            _ => Err(format!("unknown local_audio {s:?} (auto|always|never)")),
        }
    }
}

/// `game.json` (Lua -> AirLink, at least every 2 s, about twice a second). Missing fields keep their
/// defaults: not in a vehicle, not tuned, both volumes 100 (so a Lua mod that leaves them out is not silent).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct GameState {
    pub in_vehicle: bool,
    /// The AirLink radio station is selected (on a vehicle radio or on the pocket radio).
    pub tuned: bool,
    /// On foot: the pocket radio is on and tuned to AirLink (so `tuned` and not `in_vehicle`). Missing in
    /// old files: false, so they behave as before (vehicle only).
    pub pocket: bool,
    /// Volume (0..=100) of the radio that is in use: the game's `CarRadioVolume` in a vehicle, its
    /// `RadioportVolume` (the pocket radio's own slider) on foot. The Lua mod picks which one.
    pub radio_volume: f32,
    /// Master volume, 0..=100.
    pub master_volume: f32,
}

impl Default for GameState {
    fn default() -> Self {
        Self { in_vehicle: false, tuned: false, pocket: false, radio_volume: 100.0, master_volume: 100.0 }
    }
}

pub fn parse_file_cmd(line: &str) -> Result<FileCmd, String> {
    serde_json::from_str(line.trim()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_examples_parse() {
        let m = parse_server(r#"{"t":"hello","ver":1,"port":5000,"name":"Night City Radio","fw":true}"#).unwrap();
        assert_eq!(m, ServerMsg::Hello { ver: 1, port: 5000, name: "Night City Radio".into(), fw: true });
        let m = parse_server(r#"{"t":"lyrics.line","cur":null}"#).unwrap();
        assert_eq!(m, ServerMsg::LyricsLine { cur: None, next: None, fade_ms: 0 });
        let m = parse_server(r#"{"t":"approval.request","reqId":17,"label":"x","ip":"1.2.3.4","timeoutMs":12000}"#).unwrap();
        assert!(matches!(m, ServerMsg::ApprovalRequest { req_id: 17, timeout_ms: 12000, .. }));
        assert_eq!(parse_client(r#"{"t":"approval.answer","reqId":17,"answer":"once"}"#).unwrap(), ClientMsg::ApprovalAnswer { req_id: 17, answer: Answer::Once });
        assert_eq!(parse_client(r#"{"t":"cmd","do":"next"}"#).unwrap(), ClientMsg::Cmd { action: Do::Next });
        assert_eq!(parse_client(r#"{"t":"ping"}"#).unwrap(), ClientMsg::Ping);
        assert!(matches!(parse_client(r#"{"t":"set","key":"mode","value":"open"}"#).unwrap(), ClientMsg::Set { .. }));
        assert!(matches!(parse_client(r#"{"t":"list.edit","list":"block","op":"add","entry":{"label":"a"}}"#).unwrap(), ClientMsg::ListEdit { op: ListOp::Add, .. }));
        assert_eq!(parse_client(r#"{"t":"ui","menuOpen":true}"#).unwrap(), ClientMsg::Ui { menu_open: true });
    }

    #[test]
    fn round_trip_and_wire_names() {
        let m = ServerMsg::Meta { title: "t".into(), artist: "a".into(), album: "b".into(), dur_ms: Some(5), cover_path: None };
        let l = to_line(&m);
        assert!(l.contains("\"durMs\":5") && !l.contains("coverPath"), "{l}");
        assert_eq!(parse_server(&l).unwrap(), m);
        assert_eq!(to_line(&ServerMsg::Pong), r#"{"t":"pong"}"#);
        assert_eq!(to_line(&ClientMsg::Ping), r#"{"t":"ping"}"#);
    }

    #[test]
    fn unknown_or_bad_input_is_an_error_not_a_panic() {
        for t in ["", "x", "{}", r#"{"t":"nope"}"#, r#"{"t":"cmd","do":"explode"}"#, r#"{"t":"approval.answer","reqId":"a"}"#] {
            assert!(parse_client(t).is_err(), "{t:?}");
        }
    }

    #[test]
    fn file_cmds_parse() {
        assert_eq!(parse_file_cmd(r#"{"t":"answer","id":3,"answer":"once"}"#).unwrap(), FileCmd::Answer { id: 3, answer: Answer::Once });
        assert_eq!(parse_file_cmd(r#"{"t":"wrong_lyrics"}"#).unwrap(), FileCmd::WrongLyrics);
        // The same lines as in cet/tests/run.lua ("search: ... line").
        assert_eq!(parse_file_cmd(r#"{"t":"search_lyrics","text":"The \"Artist\" 米"}"#).unwrap(), FileCmd::SearchLyrics { text: "The \"Artist\" \u{7c73}".into() });
        assert_eq!(parse_file_cmd(r#"{"t":"place_line","place":9,"line":2,"ms":61500}"#).unwrap(), FileCmd::PlaceLine { place: 9, line: 2, ms: Some(61_500) });
        assert_eq!(parse_file_cmd(r#"{"t":"place_line","place":9,"line":2}"#).unwrap(), FileCmd::PlaceLine { place: 9, line: 2, ms: None });
        assert_eq!(parse_file_cmd(r#"{"t":"place_clear","place":9}"#).unwrap(), FileCmd::PlaceClear { place: 9 });
        assert_eq!(parse_file_cmd(r#"{"t":"pick_lyrics","search":3,"id":"lrclib:42"}"#).unwrap(), FileCmd::PickLyrics { search: 3, id: "lrclib:42".into() });
        assert_eq!(parse_file_cmd(r#"{"t":"auto_lyrics"}"#).unwrap(), FileCmd::AutoLyrics);
        assert_eq!(parse_file_cmd(r#"{"t":"set_password","password":null}"#).unwrap(), FileCmd::SetPassword { password: None });
        assert_eq!(parse_file_cmd(r#"{"t":"tuned","on":true}"#).unwrap(), FileCmd::Tuned { on: true });
        assert!(parse_file_cmd(r#"{"t":"nope"}"#).is_err());
        let g: GameState = serde_json::from_str(r#"{"in_vehicle":true,"radio_volume":55}"#).unwrap();
        assert!(g.in_vehicle && !g.tuned && !g.pocket && g.radio_volume == 55.0 && g.master_volume == 100.0);
        let p: GameState = serde_json::from_str(r#"{"in_vehicle":false,"tuned":true,"pocket":true,"radio_volume":30,"master_volume":90}"#).unwrap();
        assert!(!p.in_vehicle && p.tuned && p.pocket && p.radio_volume == 30.0);
        let old: GameState = serde_json::from_str(r#"{"in_vehicle":true,"tuned":true,"radio_volume":55,"master_volume":80}"#).unwrap();
        assert!(old.tuned && !old.pocket, "a game.json from before the pocket radio still parses");
        assert_eq!(parse_file_cmd(r#"{"t":"set_local_audio","mode":"never"}"#).unwrap(), FileCmd::SetLocalAudio { mode: "never".into() });
        assert_eq!(parse_file_cmd(r#"{"t":"set_follow","follow":"pc"}"#).unwrap(), FileCmd::SetFollow { follow: "pc".into() });
        assert_eq!(parse_file_cmd(r#"{"t":"set_music_folder","path":"D:\\Music"}"#).unwrap(), FileCmd::SetMusicFolder { path: "D:\\Music".into() });
        assert_eq!(parse_file_cmd(r#"{"t":"set_shuffle","on":true}"#).unwrap(), FileCmd::SetShuffle { on: true });
        assert_eq!(parse_file_cmd(r#"{"t":"set_boost","db":4}"#).unwrap(), FileCmd::SetBoost { db: 4.0 });
        assert_eq!(parse_file_cmd(r#"{"t":"set_auto_level","on":true}"#).unwrap(), FileCmd::SetAutoLevel { on: true });
        assert_eq!(parse_file_cmd(r#"{"t":"set_shared_port","on":true}"#).unwrap(), FileCmd::SetSharedPort { on: true });
        assert_eq!("Always".parse::<LocalAudio>().unwrap(), LocalAudio::Always);
        assert!("loud".parse::<LocalAudio>().is_err());
        assert_eq!(serde_json::to_string(&LocalAudio::Auto).unwrap(), "\"auto\"");
    }
}
