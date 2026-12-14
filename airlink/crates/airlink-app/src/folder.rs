//! Music-folder source: AirLink plays the songs in a folder on this PC itself, like a radio station.
//!
//! It acts like a phone streaming AirPlay: it drives [`EngineEvents`] (session, metadata from the
//! file tags, cover, `progress`, decoded audio), so the engine, the lyrics, the sound output with the
//! game's radio volume, the tune gate and the subtitles work exactly as for an iPhone. Nothing listens
//! on the network.
//!
//! - Files: mp3, flac, m4a / mp4 (AAC, ALAC), aac, ogg (Vorbis), wav; the folder and its sub-folders
//!   (depth [`MAX_DEPTH`], at most [`MAX_FILES`]), in path order or shuffled.
//! - It plays only while active (source = folder) and playing (the radio is tuned to AirLink).
//! - Audio is pushed in [`BLOCK_MS`] blocks, at most [`LEAD_MS`] ahead of the wall clock.

use crate::airplay::EngineEvents;
use airlink_raop::dmap::TrackMeta;
use airlink_raop::log;
use airlink_raop::rtp::PcmSink;
use airlink_raop::server::{Events, SessionInfo};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, RawValue, StandardTag};

pub const EXTS: &[&str] = &["mp3", "flac", "m4a", "mp4", "aac", "ogg", "oga", "wav"];
pub const MAX_FILES: usize = 20_000;
pub const MAX_DEPTH: usize = 8;
const BLOCK_MS: u64 = 20;
const LEAD_MS: f64 = 80.0;
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// `progress` stamps are in this rate (what the session announces), whatever the file's rate.
const RTP_RATE: u32 = 44_100;
/// The session id the engine sees; far from the receiver's small connection numbers.
pub const CONN_ID: u64 = 0xF01D_E400_0000_0001;
/// Prev restarts the song when it played longer than this, else goes to the previous one.
const PREV_RESTART_MS: f64 = 3_000.0;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `%USERPROFILE%\Music`.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Music"))
}

fn is_audio(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// The songs under `dir`, sorted by path (case-insensitive).
pub fn scan(dir: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > MAX_DEPTH || out.len() >= MAX_FILES {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());
        for e in entries {
            if out.len() >= MAX_FILES {
                return;
            }
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&p, depth + 1, out),
                Ok(t) if t.is_file() && is_audio(&p) => out.push(p),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, 0, &mut out);
    out
}

/// Title and artist from a file name like `Artist - Title.mp3` (else the whole stem is the title).
pub fn names_from_file(p: &Path) -> (String, String) {
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    // A leading track number ("01 ", "01. ", "01 - ") is not part of the title; "2Pac" is a name.
    let digits = stem.chars().take_while(|c| c.is_ascii_digit()).count();
    let rest = &stem[digits..];
    let t = if (1..=3).contains(&digits) && rest.starts_with(['.', ' ', '-', '_']) { rest.trim_start_matches(['.', ' ', '-', '_']) } else { stem.as_str() };
    match t.split_once(" - ") {
        Some((a, b)) if !a.trim().is_empty() && !b.trim().is_empty() => (b.trim().to_string(), a.trim().to_string()),
        _ => (t.trim().to_string(), String::new()),
    }
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub cover: Option<(String, Vec<u8>)>,
}

fn raw_text(v: &RawValue) -> Option<String> {
    match v {
        RawValue::String(s) => Some(s.to_string()),
        RawValue::StringList(l) => Some(l.join(", ")),
        _ => None,
    }
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

fn read_tags(rev: &MetadataRevision, t: &mut Tags) {
    let containers = std::iter::once(&rev.media).chain(rev.per_track.iter().map(|p| &p.metadata));
    for c in containers {
        for tag in &c.tags {
            let Some(v) = raw_text(&tag.raw.value) else { continue };
            match &tag.std {
                Some(StandardTag::TrackTitle(_)) if t.title.is_empty() => t.title = v,
                Some(StandardTag::Artist(_)) if t.artist.is_empty() => t.artist = v,
                Some(StandardTag::AlbumArtist(_)) if t.artist.is_empty() => t.artist = v,
                Some(StandardTag::Album(_)) if t.album.is_empty() => t.album = v,
                _ => {}
            }
        }
        if t.cover.is_none() {
            if let Some(v) = c.visuals.iter().find(|v| !v.data.is_empty()) {
                let mime = v.media_type.clone().unwrap_or_else(|| "image/jpeg".into());
                t.cover = Some((mime, v.data.to_vec()));
            }
        }
    }
}

/// One open file being decoded.
pub struct Decoding {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    pub tags: Tags,
    /// Decoded stereo samples not pushed yet, and their rate.
    pending: Vec<i16>,
    pub rate: u32,
}

impl Decoding {
    pub fn open(path: &Path) -> Result<Decoding, String> {
        let f = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
        let mss = MediaSourceStream::new(Box::new(f), Default::default());
        let mut hint = Hint::new();
        if let Some(e) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(e);
        }
        let mut format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| format!("not a supported audio file: {e}"))?;
        let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
        let track_id = track.id;
        let params = track.codec_params.as_ref().and_then(|c| c.audio()).ok_or("no audio parameters")?.clone();
        let rate = params.sample_rate.unwrap_or(44_100);
        let duration_ms = track.num_frames.filter(|_| rate > 0).map(|n| (n * 1000 / rate as u64).min(u32::MAX as u64) as u32);
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("unsupported codec: {e}"))?;
        let mut tags = Tags { duration_ms, ..Default::default() };
        if let Some(rev) = format.metadata().skip_to_latest() {
            read_tags(rev, &mut tags);
        }
        let (title, artist) = names_from_file(path);
        if tags.title.is_empty() {
            tags.title = title;
        }
        if tags.artist.is_empty() {
            tags.artist = artist;
        }
        Ok(Decoding { format, decoder, track_id, tags, pending: Vec::new(), rate })
    }

    /// Up to `frames` stereo frames; `None` at the end of the file.
    pub fn read(&mut self, frames: usize) -> Option<Vec<i16>> {
        while self.pending.len() < frames * 2 {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) | Err(_) => break,
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    let ch = buf.spec().channels().count().max(1);
                    self.rate = buf.spec().rate();
                    let mut tmp = vec![0i16; buf.samples_interleaved()];
                    buf.copy_to_slice_interleaved(&mut tmp);
                    for f in tmp.chunks_exact(ch) {
                        let (l, r) = if ch == 1 { (f[0], f[0]) } else { (f[0], f[1]) };
                        self.pending.push(l);
                        self.pending.push(r);
                    }
                }
                Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => continue,
                Err(_) => break,
            }
        }
        if self.pending.is_empty() {
            return None;
        }
        let n = (frames * 2).min(self.pending.len());
        Some(self.pending.drain(..n).collect())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FolderStatus {
    /// The folder in use ("" = none).
    pub dir: String,
    pub songs: usize,
    /// "124 songs", "No songs in ...", "Folder not found: ...".
    pub note: String,
    pub shuffle: bool,
}

enum Ctl {
    SetFolder(PathBuf),
    Shuffle(bool),
    Active(bool),
    Playing(bool),
    Next,
    Prev,
}

/// Handle to the player thread.
pub struct FolderPlayer {
    tx: Sender<Ctl>,
    status: Arc<Mutex<FolderStatus>>,
}

impl FolderPlayer {
    pub fn start(events: Arc<EngineEvents>) -> FolderPlayer {
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(FolderStatus::default()));
        let st = status.clone();
        let _ = std::thread::Builder::new().name("music-folder".into()).spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Player::new(events, st).run(rx)));
        });
        FolderPlayer { tx, status }
    }
    pub fn set_folder(&self, dir: PathBuf) {
        let _ = self.tx.send(Ctl::SetFolder(dir));
    }
    pub fn set_shuffle(&self, on: bool) {
        let _ = self.tx.send(Ctl::Shuffle(on));
    }
    /// The music source is (or is no longer) the folder.
    pub fn set_active(&self, on: bool) {
        let _ = self.tx.send(Ctl::Active(on));
    }
    /// Play (the radio is tuned to AirLink) or pause.
    pub fn set_playing(&self, on: bool) {
        let _ = self.tx.send(Ctl::Playing(on));
    }
    pub fn next(&self) {
        let _ = self.tx.send(Ctl::Next);
    }
    pub fn prev(&self) {
        let _ = self.tx.send(Ctl::Prev);
    }
    pub fn status(&self) -> FolderStatus {
        lock(&self.status).clone()
    }
}

struct Player {
    events: Arc<EngineEvents>,
    status: Arc<Mutex<FolderStatus>>,
    info: SessionInfo,
    files: Vec<PathBuf>,
    order: Vec<usize>,
    idx: usize,
    shuffle: bool,
    active: bool,
    playing: bool,
    cur: Option<Decoding>,
    sink: Option<(Box<dyn PcmSink>, u32)>,
    session_open: bool,
    /// Pacing: `sent_ms` of audio pushed since `t0`.
    t0: Instant,
    sent_ms: f64,
    /// Song position (ms) of the audio pushed so far.
    pos_ms: f64,
    last_progress: Instant,
    seed: u64,
}

impl Player {
    fn new(events: Arc<EngineEvents>, status: Arc<Mutex<FolderStatus>>) -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
        Player {
            events,
            status,
            info: SessionInfo {
                conn_id: CONN_ID,
                peer: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
                label: "Music folder".into(),
                dacp_id: None,
                codec: "file".into(),
                rate: RTP_RATE,
                channels: 2,
            },
            files: Vec::new(),
            order: Vec::new(),
            idx: 0,
            shuffle: false,
            active: false,
            playing: false,
            cur: None,
            sink: None,
            session_open: false,
            t0: Instant::now(),
            sent_ms: 0.0,
            pos_ms: 0.0,
            last_progress: Instant::now(),
            seed,
        }
    }

    fn rand(&mut self) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed
    }

    fn reorder(&mut self) {
        self.order = (0..self.files.len()).collect();
        if self.shuffle {
            for i in (1..self.order.len()).rev() {
                let j = (self.rand() % (i as u64 + 1)) as usize;
                self.order.swap(i, j);
            }
        }
    }

    fn run(mut self, rx: Receiver<Ctl>) {
        loop {
            let wait = if self.running() { Duration::from_millis(BLOCK_MS / 2) } else { Duration::from_millis(250) };
            match rx.recv_timeout(wait) {
                Ok(c) => self.handle(c),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.end_session();
                    return;
                }
            }
            while let Ok(c) = rx.try_recv() {
                self.handle(c);
            }
            if self.running() {
                self.pump();
            }
        }
    }

    fn running(&self) -> bool {
        self.active && self.playing && !self.files.is_empty()
    }

    fn handle(&mut self, c: Ctl) {
        match c {
            Ctl::SetFolder(dir) => {
                let t0 = Instant::now();
                let files = if dir.is_dir() { scan(&dir) } else { Vec::new() };
                let note = if !dir.is_dir() {
                    format!("Folder not found: {}", dir.display())
                } else if files.is_empty() {
                    format!("No songs in {}", dir.display())
                } else {
                    format!("{} song{}", files.len(), if files.len() == 1 { "" } else { "s" })
                };
                log!("music folder: {} ({note}, scanned in {:.1} s)", dir.display(), t0.elapsed().as_secs_f32());
                {
                    let mut s = lock(&self.status);
                    s.dir = dir.display().to_string();
                    s.songs = files.len();
                    s.note = note;
                }
                self.files = files;
                self.idx = 0;
                self.reorder();
                self.cur = None;
                if self.files.is_empty() {
                    self.end_session();
                }
            }
            Ctl::Shuffle(on) => {
                lock(&self.status).shuffle = on;
                if on != self.shuffle {
                    self.shuffle = on;
                    // Keep the current song; the rest follows the new order.
                    let cur_file = self.order.get(self.idx).copied();
                    self.reorder();
                    if let Some(f) = cur_file {
                        self.idx = self.order.iter().position(|&x| x == f).unwrap_or(0);
                    }
                }
            }
            Ctl::Active(on) => {
                if on != self.active {
                    self.active = on;
                    if !on {
                        self.end_session();
                        self.cur = None;
                    } else {
                        self.resume_clock();
                    }
                }
            }
            Ctl::Playing(on) => {
                if on != self.playing {
                    self.playing = on;
                    if on {
                        self.resume_clock();
                        if self.cur.is_some() {
                            self.send_meta(Some(1));
                            self.send_progress();
                        }
                    } else if self.cur.is_some() {
                        self.send_meta(Some(2));
                    }
                }
            }
            Ctl::Next => self.skip(1),
            Ctl::Prev => {
                if self.cur.is_some() && self.pos_ms > PREV_RESTART_MS {
                    self.skip(0);
                } else {
                    self.skip(-1);
                }
            }
        }
    }

    fn resume_clock(&mut self) {
        self.t0 = Instant::now();
        self.sent_ms = 0.0;
    }

    fn skip(&mut self, by: i64) {
        if self.files.is_empty() {
            return;
        }
        let n = self.order.len() as i64;
        self.idx = (((self.idx as i64 + by) % n + n) % n) as usize;
        self.cur = None;
        if self.session_open {
            self.events.flush(&self.info, None);
        }
        self.resume_clock();
    }

    fn end_session(&mut self) {
        if self.session_open {
            self.events.session_end(&self.info);
            self.session_open = false;
        }
        self.sink = None;
    }

    fn meta(&self, play_state: Option<u8>) -> TrackMeta {
        let t = self.cur.as_ref().map(|c| c.tags.clone()).unwrap_or_default();
        let path = self.order.get(self.idx).and_then(|&i| self.files.get(i)).map(|p| p.display().to_string()).unwrap_or_default();
        let opt = |s: String| (!s.is_empty()).then_some(s);
        TrackMeta {
            title: opt(t.title),
            artist: opt(t.artist),
            album: opt(t.album),
            duration_ms: t.duration_ms,
            persistent_id: Some(fnv(&path)),
            play_state,
            ..Default::default()
        }
    }

    fn send_meta(&mut self, play_state: Option<u8>) {
        let m = self.meta(play_state);
        self.events.metadata(&self.info, &m);
        self.session_open = true;
    }

    fn send_progress(&mut self) {
        let rtp = |ms: f64| (ms.max(0.0) * RTP_RATE as f64 / 1000.0) as u32;
        let dur = self.cur.as_ref().and_then(|c| c.tags.duration_ms).map(|d| d as f64).unwrap_or(0.0);
        // The audio arriving now is about LEAD_MS behind what was pushed.
        let pos = (self.pos_ms - LEAD_MS).max(0.0);
        let end = if dur > 0.0 { rtp(dur) } else { rtp(pos) + 1 };
        self.events.progress(&self.info, 0, rtp(pos), end);
        self.last_progress = Instant::now();
    }

    /// Opens the song at `idx`, skipping files that fail (at most one full round).
    fn open_current(&mut self) -> bool {
        for _ in 0..self.order.len().max(1) {
            let Some(path) = self.order.get(self.idx).and_then(|&i| self.files.get(i)).cloned() else { return false };
            match Decoding::open(&path) {
                Ok(d) => {
                    log!("music folder: playing {} ({} - {})", path.display(), d.tags.artist, d.tags.title);
                    let cover = d.tags.cover.clone();
                    self.cur = Some(d);
                    self.pos_ms = 0.0;
                    self.send_meta(Some(1));
                    match cover {
                        Some((mime, data)) => self.events.artwork(&self.info, &mime, &data),
                        None => self.events.artwork(&self.info, "image/none", &[]),
                    }
                    self.send_progress();
                    return true;
                }
                Err(e) => {
                    log!("music folder: skipping {}: {e}", path.display());
                    self.idx = (self.idx + 1) % self.order.len().max(1);
                }
            }
        }
        lock(&self.status).note = "None of the songs could be played".into();
        false
    }

    fn pump(&mut self) {
        if self.cur.is_none() && !self.open_current() {
            self.playing = false;
            return;
        }
        loop {
            let ahead = self.sent_ms - self.t0.elapsed().as_secs_f64() * 1000.0;
            if ahead > LEAD_MS {
                break;
            }
            if ahead < -500.0 {
                // We fell far behind (a stall): do not burst to catch up.
                self.resume_clock();
            }
            let Some(cur) = self.cur.as_mut() else { break };
            let rate = cur.rate.max(8000);
            let frames = (rate as u64 * BLOCK_MS / 1000) as usize;
            match cur.read(frames) {
                Some(block) => {
                    let rate = cur.rate.max(8000);
                    if self.sink.as_ref().is_none_or(|(_, r)| *r != rate) {
                        self.sink = Some((self.events.open_sink(&SessionInfo { rate, channels: 2, ..self.info.clone() }), rate));
                    }
                    if let Some((sink, _)) = self.sink.as_mut() {
                        sink.pcm(&block);
                    }
                    let ms = (block.len() / 2) as f64 * 1000.0 / rate as f64;
                    self.sent_ms += ms;
                    self.pos_ms += ms;
                }
                None => {
                    // End of the song: the next one, gapless on the same clock.
                    self.idx += 1;
                    if self.idx >= self.order.len() {
                        self.idx = 0;
                        if self.shuffle {
                            self.reorder();
                        }
                    }
                    self.cur = None;
                    if !self.open_current() {
                        self.playing = false;
                        return;
                    }
                }
            }
        }
        if self.last_progress.elapsed() >= PROGRESS_EVERY {
            self.send_progress();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ApMsg, Msg};
    use std::sync::mpsc::sync_channel;

    fn temp(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let d = std::env::temp_dir().join(format!("airlink-folder-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A 16-bit PCM WAV of `ms` milliseconds of a quiet tone.
    fn wav(path: &Path, rate: u32, channels: u16, ms: u32) {
        let frames = rate * ms / 1000;
        let mut data = Vec::new();
        for i in 0..frames {
            let v = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 3000.0) as i16;
            for _ in 0..channels {
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&channels.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        b.extend_from_slice(&(channels * 2).to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(&data);
        std::fs::write(path, b).unwrap();
    }

    #[test]
    fn names_come_from_the_file_when_there_are_no_tags() {
        assert_eq!(names_from_file(Path::new("x/Drake - Company.mp3")), ("Company".into(), "Drake".into()));
        assert_eq!(names_from_file(Path::new("x/03 - Drake - Company.flac")), ("Company".into(), "Drake".into()));
        assert_eq!(names_from_file(Path::new("x/07. Song.mp3")), ("Song".into(), String::new()));
        assert_eq!(names_from_file(Path::new("x/Just A Title.ogg")), ("Just A Title".into(), String::new()));
        assert_eq!(names_from_file(Path::new("x/2Pac - Changes.mp3")).1, "2Pac", "a name starting with a digit is not a track number");
    }

    #[test]
    fn scan_finds_songs_in_sub_folders_sorted() {
        let d = temp("scan");
        std::fs::create_dir_all(d.join("B")).unwrap();
        for f in ["b.MP3", "a.flac", "notes.txt", "B/c.m4a", "cover.jpg"] {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        let names: Vec<String> = scan(&d).iter().map(|p| p.strip_prefix(&d).unwrap().display().to_string().replace('\\', "/")).collect();
        assert_eq!(names, ["a.flac", "B/c.m4a", "b.MP3"]);
        assert!(scan(&d.join("missing")).is_empty());
    }

    #[test]
    fn decodes_wav_to_stereo_with_the_file_rate() {
        let d = temp("dec");
        let p = d.join("Artist X - Song Y.wav");
        wav(&p, 48_000, 1, 500);
        let mut dec = Decoding::open(&p).unwrap();
        assert_eq!(dec.tags.title, "Song Y");
        assert_eq!(dec.tags.artist, "Artist X");
        assert_eq!(dec.tags.duration_ms, Some(500));
        let mut total = 0;
        while let Some(b) = dec.read(960) {
            assert_eq!(b.len() % 2, 0);
            total += b.len() / 2;
        }
        assert_eq!(dec.rate, 48_000);
        assert_eq!(total, 24_000, "all frames, mono duplicated to stereo");
        assert!(Decoding::open(&d.join("nope.mp3")).is_err());
        std::fs::write(d.join("junk.mp3"), b"not audio at all").unwrap();
        assert!(Decoding::open(&d.join("junk.mp3")).is_err());
    }

    /// The player behaves like a phone: session, metadata, progress and real-time audio, only while
    /// active and playing; next / pause / leaving the folder source.
    #[test]
    fn plays_like_an_airplay_session_in_real_time() {
        let d = temp("play");
        wav(&d.join("A - One.wav"), 44_100, 2, 400);
        std::fs::write(d.join("Broken - File.mp3"), b"garbage").unwrap();
        wav(&d.join("C - Three.wav"), 22_050, 1, 3_000);
        let (tx, rx) = sync_channel::<Msg>(10_000);
        let p = FolderPlayer::start(Arc::new(EngineEvents::new(tx, None)));
        p.set_folder(d.clone());
        let wait_status = |f: &dyn Fn(&FolderStatus) -> bool| {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(5) && !f(&p.status()) {
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_status(&|s| s.songs == 3);
        assert_eq!(p.status().note, "3 songs");
        // Active but not playing (radio off): nothing happens.
        p.set_active(true);
        std::thread::sleep(Duration::from_millis(200));
        assert!(rx.try_recv().is_err(), "nothing before the radio is on");

        p.set_playing(true);
        let t0 = Instant::now();
        let mut titles = Vec::new();
        let mut frames = 0usize;
        let mut started = false;
        while t0.elapsed() < Duration::from_millis(900) {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Msg::Ap(ApMsg::SessionStart { conn_id, rate, .. })) => {
                    assert_eq!((conn_id, rate), (CONN_ID, RTP_RATE));
                    started = true;
                }
                Ok(Msg::Ap(ApMsg::Metadata(m))) if m.play_state == Some(1) => titles.push(m.title.unwrap_or_default()),
                Ok(Msg::Audio(c)) => frames += c.data.len() / 2 * 44_100 / c.rate as usize,
                _ => {}
            }
        }
        assert!(started);
        // One (400 ms) then the broken file is skipped, then Three.
        assert_eq!(titles.first().map(String::as_str), Some("One"));
        assert!(titles.iter().any(|t| t == "Three"), "{titles:?}");
        assert!(!titles.iter().any(|t| t == "File"), "the broken file is skipped: {titles:?}");
        // Real time: about 0.9 s of audio (+ the lead), not the whole folder at once.
        let ms = frames as f64 * 1000.0 / 44_100.0;
        assert!((700.0..1_200.0).contains(&ms), "{ms:.0} ms of audio in 900 ms");

        // Pause: a paused metadata, then no more audio.
        p.set_playing(false);
        std::thread::sleep(Duration::from_millis(100));
        let mut paused = false;
        while let Ok(m) = rx.try_recv() {
            if let Msg::Ap(ApMsg::Metadata(m)) = m {
                paused |= m.play_state == Some(2);
            }
        }
        assert!(paused);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|m| matches!(m, Msg::Audio(_))), "no audio while paused");

        // Next wraps around to the first song.
        p.set_playing(true);
        p.next();
        let t0 = Instant::now();
        let mut next_title = None;
        while t0.elapsed() < Duration::from_secs(2) && next_title.is_none() {
            if let Ok(Msg::Ap(ApMsg::Metadata(m))) = rx.recv_timeout(Duration::from_millis(50)) {
                if m.play_state == Some(1) && m.title.as_deref() != Some("Three") {
                    next_title = m.title;
                }
            }
        }
        assert_eq!(next_title.as_deref(), Some("One"));

        // Leaving the folder source ends the session.
        p.set_active(false);
        let t0 = Instant::now();
        let mut ended = false;
        while t0.elapsed() < Duration::from_secs(2) && !ended {
            ended = matches!(rx.recv_timeout(Duration::from_millis(50)), Ok(Msg::Ap(ApMsg::SessionEnd { conn_id: CONN_ID })));
        }
        assert!(ended);

        // A missing folder says so.
        p.set_folder(d.join("gone"));
        wait_status(&|s| s.note.starts_with("Folder not found"));
        assert_eq!(p.status().songs, 0);
    }
}
