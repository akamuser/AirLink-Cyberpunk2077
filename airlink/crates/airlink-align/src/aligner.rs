//! The streaming aligner: audio in, `(offset, tempo, confidence, state)` out.
//!
//! # Sign convention
//!
//! ```text
//! shown lyric time = LRC time x tempo + offset   (+ playoutDelay, added by the caller)
//! ```
//!
//! "Shown lyric time" lives on the same clock as the audio position fed to
//! [`Aligner::push_audio`] (source position if given, else samples since reset).
//! A line stamped `t` in the LRC is *heard* at `t * tempo + offset`.
//! [`Aligner::lyric_time`] maps LRC -> song clock, [`Aligner::song_to_lrc`] is the inverse.
//! Positive offset = the audio is later than the LRC (silent intro, longer intro).

use crate::corr::{self, Prefix, SearchSpec};
use crate::dsp::{BIN_MS, BinFeature, Frontend};
use crate::expected;
use crate::glide::Glide;
use std::fmt;

/// Number of 50 ms bins of curve history (12 minutes).
const HIST_BINS: usize = 14_400;
/// Bins in the debug curves window (30 s).
const DEBUG_BINS: usize = 600;
const LOCK_CONF: f32 = 0.6;
const WIDE_CONF: f32 = 0.7;
/// Line starts that must lie inside the window before a first lock is accepted.
const MIN_LINES: usize = 8;
/// ... and before re-locking after a mismatch (a cut / other edit).
const RELOCK_LINES: usize = 6;
const START_DB: f32 = -60.0;
/// Curve smoothing: centred moving average over `2 * SMOOTH + 1` bins
/// (350 ms); the newest `SMOOTH` bins are therefore not final yet.
const SMOOTH: usize = 3;

/// Aligner state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// No confident audio fit yet; `offset` is the silence-based guess (or 0).
    Guessing {
        /// True when the offset comes from the detected start of sound.
        from_silence: bool,
    },
    /// Measured against the audio with high confidence.
    Synced,
    /// No confident fit (deadline passed, or sync lost): use plain timestamps.
    Unsure,
    /// Lyrics are empty/instrumental, or the audio has no voice-like content.
    Instrumental,
}

/// Why the state is [`State::Unsure`] / [`State::Instrumental`] (log friendly).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Nothing to report.
    None,
    /// The lyrics contain no text.
    NoLyrics,
    /// Audio has no centre-voice-like content.
    NoVoice,
    /// No correlation peak was confident enough.
    LowConfidence,
    /// Was synced, then the fit disappeared (cut, different version, ...).
    LostSync,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Reason::None => "",
            Reason::NoLyrics => "aligner: lyrics have no text",
            Reason::NoVoice => "aligner: no vocal content in audio",
            Reason::LowConfidence => "aligner: low confidence",
            Reason::LostSync => "aligner: lost sync",
        })
    }
}

/// Options.
#[derive(Clone, Debug)]
pub struct AlignOptions {
    /// Search the tempo factor (title says "sped up", "nightcore", ...).
    pub tempo_hint: bool,
    /// Known duration of the audio actually playing.
    pub expected_duration_ms: Option<u64>,
    /// Duration of the LRCLIB version the lyrics belong to.
    pub lyrics_duration_ms: Option<u64>,
    /// Do not analyse inside `push_audio`; call [`Aligner::analyze`] from a worker instead.
    pub defer_analysis: bool,
    /// Half range of the first offset search (ms).
    pub search_range_ms: i64,
    /// Fall back to `Unsure` if not locked this long after the first lyric could be heard (ms).
    pub unsure_after_ms: i64,
    /// A source-position jump larger than this counts as a seek (ms).
    pub seek_tolerance_ms: i64,
}

impl Default for AlignOptions {
    fn default() -> Self {
        Self {
            tempo_hint: false,
            expected_duration_ms: None,
            lyrics_duration_ms: None,
            defer_analysis: false,
            search_range_ms: 15_000,
            unsure_after_ms: 60_000,
            seek_tolerance_ms: 2_000,
        }
    }
}

/// Current answer.
#[derive(Clone, Debug)]
pub struct Estimate {
    /// Offset in ms (includes an ongoing glide).
    pub offset_ms: i64,
    /// Offset the glide is heading to.
    pub target_offset_ms: i64,
    /// Tempo factor (1.0 = normal).
    pub tempo: f32,
    /// 0..1.
    pub confidence: f32,
    /// State.
    pub state: State,
    /// Reason for Unsure/Instrumental.
    pub reason: Reason,
    /// First sustained sound, on the song clock.
    pub audio_start_ms: Option<i64>,
    /// Latest analysed position on the song clock.
    pub position_ms: i64,
}

/// Data for the live graph.
#[derive(Clone, Debug, Default)]
pub struct DebugCurves {
    /// Song-clock time of element 0.
    pub t0_ms: i64,
    /// Spacing (50).
    pub hop_ms: i64,
    /// Measured voice-present curve 0..1.
    pub measured: Vec<f32>,
    /// Expected curve (0..1) under the current estimate.
    pub expected: Vec<f32>,
    /// Latest correlation profile: (offset_ms, r).
    pub correlation: Vec<(f32, f32)>,
    /// Confidence of that profile.
    pub correlation_conf: f32,
    /// Fraction of loud bins that looked voice-like.
    pub voice_fraction: f32,
    /// Last search: (peak score, second-peak score, mean rise at line starts, lines used).
    pub last_fit: (f32, f32, f32, usize),
}

/// Running mean/variance (slowly forgetting) for z-scoring one feature.
#[derive(Clone, Copy, Debug, Default)]
struct RunStat {
    mean: f32,
    var: f32,
    n: f32,
}

impl RunStat {
    fn z(&mut self, x: f32) -> f32 {
        self.n += 1.0;
        let alpha = (1.0 / self.n).max(1.0 / 3000.0); // ~150 s memory
        let d = x - self.mean;
        self.mean += alpha * d;
        self.var += alpha * (d * d - self.var);
        ((x - self.mean) / (self.var + 1e-4).sqrt()).clamp(-3.0, 3.0)
    }
}

/// Running normalisation: features -> 0..1 "voice present".
///
/// Three cues, each z-scored against the track so far and averaged: centre-band
/// level (within 40 dB of the running peak), centre dominance (|M|^2-|S|^2 based)
/// and centre spectral flux. Which cue carries the information differs a lot
/// between tracks (a sparse mix versus a wall of centre-panned sound), so none
/// is trusted alone.
#[derive(Clone, Debug, Default)]
pub struct VoiceCurve {
    ref_c: f32,
    started: bool,
    s_level: RunStat,
    s_frac: RunStat,
    s_flux: RunStat,
}

impl VoiceCurve {
    /// One bin of features -> voice-present value.
    pub fn push(&mut self, f: &BinFeature) -> f32 {
        if !self.started {
            self.ref_c = -90.0;
            self.started = true;
        }
        if f.centre_db > self.ref_c {
            self.ref_c = f.centre_db;
        } else {
            self.ref_c = (self.ref_c - 0.005).max(-90.0); // 0.1 dB/s
        }
        if f.level_db < -70.0 {
            return 0.0;
        }
        let a = (f.centre_db.max(self.ref_c - 40.0) - self.ref_c) / 40.0;
        let zl = self.s_level.z(a);
        let zr = self.s_frac.z(f.centre_frac);
        let zf = self.s_flux.z(f.flux);
        (0.5 + (zl + zr + zf) / 9.0).clamp(0.0, 1.0)
    }
}

struct History {
    vals: Vec<f32>,
    tags: Vec<i64>,
}

impl History {
    fn new() -> Self {
        Self { vals: vec![0.0; HIST_BINS], tags: vec![i64::MIN; HIST_BINS] }
    }
    fn clear(&mut self) {
        self.tags.iter_mut().for_each(|t| *t = i64::MIN);
    }
    fn set(&mut self, idx: i64, v: f32) {
        let s = idx.rem_euclid(HIST_BINS as i64) as usize;
        self.vals[s] = v;
        self.tags[s] = idx;
    }
    fn get(&self, idx: i64) -> f32 {
        let s = idx.rem_euclid(HIST_BINS as i64) as usize;
        if self.tags[s] == idx { self.vals[s] } else { 0.0 }
    }
}

/// The aligner. See the module docs for the sign convention.
pub struct Aligner {
    opts: AlignOptions,
    iv: Vec<(f64, f64)>,
    first_line_ms: Option<i64>,
    tempo_search: bool,
    fe: Frontend,
    voice: VoiceCurve,
    hist: History,
    px: Prefix,
    // timeline
    base_set: bool,
    next_bin: i64,
    segment_start: i64,
    paused: bool,
    raw: [f32; 2 * SMOOTH + 1],
    raw_n: usize,
    // audio start
    start_bin: Option<i64>,
    start_level: f32,
    run: u32,
    rise_run: u32,
    run_max: f32,
    // estimate
    glide: Glide,
    tempo: f64,
    conf: f32,
    state: State,
    reason: Reason,
    locked: bool,
    lost: bool,
    lock_rise: f32,
    positions_known: bool,
    fit_from: i64,
    // scheduling
    last_attempt: i64,
    last_wide: i64,
    last_track: i64,
    low_streak: u32,
    // stats / debug
    loud_bins: u64,
    voice_bins: u64,
    last_profile: Vec<(f32, f32)>,
    last_profile_conf: f32,
    last_fit: (f32, f32, f32, usize),
    new_bins: bool,
}

impl Aligner {
    /// New aligner for the given LRC lines (`t_ms`, text; empty text = break).
    pub fn new(lines: &[(i64, String)], opts: AlignOptions) -> Self {
        let iv = expected::intervals(lines, expected::LINE_CAP_MS);
        let first_line_ms = expected::first_line_ms(lines);
        let ratio_off = match (opts.expected_duration_ms, opts.lyrics_duration_ms) {
            (Some(a), Some(l)) if l > 0 => ((a as f64 / l as f64) - 1.0).abs() > 0.02,
            _ => false,
        };
        let tempo_search = opts.tempo_hint || ratio_off;
        let mut a = Self {
            opts,
            iv,
            first_line_ms,
            tempo_search,
            fe: Frontend::new(),
            voice: VoiceCurve::default(),
            hist: History::new(),
            px: Prefix::new(),
            base_set: false,
            next_bin: 0,
            segment_start: 0,
            paused: false,
            raw: [0.0; 2 * SMOOTH + 1],
            raw_n: 0,
            start_bin: None,
            start_level: -100.0,
            run: 0,
            rise_run: 0,
            run_max: -120.0,
            glide: Glide::new(0.0),
            tempo: 1.0,
            conf: 0.0,
            state: State::Guessing { from_silence: false },
            reason: Reason::None,
            locked: false,
            lost: false,
            lock_rise: 0.1,
            positions_known: false,
            fit_from: i64::MIN / 2,
            last_attempt: i64::MIN / 2,
            last_wide: i64::MIN / 2,
            last_track: 0,
            low_streak: 0,
            loud_bins: 0,
            voice_bins: 0,
            last_profile: Vec::new(),
            last_profile_conf: 0.0,
            last_fit: (0.0, 0.0, 0.0, 0),
            new_bins: false,
        };
        if a.iv.is_empty() {
            a.state = State::Instrumental;
            a.reason = Reason::NoLyrics;
        }
        a
    }

    /// Forget everything (new track). Lyrics and options are kept.
    pub fn reset(&mut self) {
        let lines_empty = self.iv.is_empty();
        self.fe.reset();
        self.voice = VoiceCurve::default();
        self.hist.clear();
        self.base_set = false;
        self.next_bin = 0;
        self.segment_start = 0;
        self.paused = false;
        self.raw_n = 0;
        self.start_bin = None;
        self.start_level = -100.0;
        self.run = 0;
        self.rise_run = 0;
        self.run_max = -120.0;
        self.glide = Glide::new(0.0);
        self.tempo = 1.0;
        self.conf = 0.0;
        self.locked = false;
        self.lost = false;
        self.positions_known = false;
        self.fit_from = i64::MIN / 2;
        self.last_attempt = i64::MIN / 2;
        self.last_wide = i64::MIN / 2;
        self.last_track = 0;
        self.low_streak = 0;
        self.loud_bins = 0;
        self.voice_bins = 0;
        self.last_profile.clear();
        self.last_profile_conf = 0.0;
        self.new_bins = false;
        if lines_empty {
            self.state = State::Instrumental;
            self.reason = Reason::NoLyrics;
        } else {
            self.state = State::Guessing { from_silence: false };
            self.reason = Reason::None;
        }
    }

    /// Replace the lyrics (e.g. another LRCLIB candidate) and restart the search
    /// on the audio already heard.
    pub fn set_lyrics(&mut self, lines: &[(i64, String)]) {
        self.iv = expected::intervals(lines, expected::LINE_CAP_MS);
        self.first_line_ms = expected::first_line_ms(lines);
        self.locked = false;
        self.lost = false;
        self.fit_from = i64::MIN / 2;
        self.conf = 0.0;
        self.low_streak = 0;
        self.last_attempt = i64::MIN / 2;
        self.last_wide = i64::MIN / 2;
        self.tempo = 1.0;
        self.state = State::Guessing { from_silence: self.start_bin.is_some() };
        self.reason = Reason::None;
        if let Some(s) = self.start_bin {
            self.glide.snap(s as f64 * BIN_MS);
        }
        if self.iv.is_empty() {
            self.state = State::Instrumental;
            self.reason = Reason::NoLyrics;
        }
    }

    /// The player seeked: audio now continues at `new_source_pos_ms`.
    /// The offset is kept; only the local window restarts.
    pub fn on_seek(&mut self, new_source_pos_ms: i64) {
        let bin = (new_source_pos_ms.clamp(0, 10_000_000_000) as f64 / BIN_MS).round() as i64;
        self.next_bin = bin;
        self.segment_start = bin;
        self.base_set = true;
        self.raw_n = 0;
        self.fe.discard_partial();
        self.last_track = bin;
        self.low_streak = 0;
    }

    /// Pause / resume. While paused pushed audio is ignored; on resume the
    /// offset is kept and only the local window restarts.
    pub fn on_pause(&mut self, paused: bool) {
        if self.paused && !paused {
            self.fe.discard_partial();
            self.raw_n = 0;
            self.segment_start = self.next_bin;
            self.last_track = self.next_bin;
            self.low_streak = 0;
        }
        self.paused = paused;
    }

    /// Push interleaved f32 samples. `source_pos_ms`: song position of the first
    /// sample of this chunk, if the source knows it (coarse is fine).
    pub fn push_audio(&mut self, samples: &[f32], rate: u32, channels: u16, source_pos_ms: Option<i64>) {
        self.push_impl(samples.len(), |i| samples[i], rate, channels, source_pos_ms);
    }

    /// Push interleaved i16 samples.
    pub fn push_audio_i16(&mut self, samples: &[i16], rate: u32, channels: u16, source_pos_ms: Option<i64>) {
        self.push_impl(samples.len(), |i| samples[i] as f32 * (1.0 / 32768.0), rate, channels, source_pos_ms);
    }

    fn push_impl(&mut self, n: usize, get: impl Fn(usize) -> f32, rate: u32, ch: u16, pos: Option<i64>) {
        if self.paused || n == 0 {
            return;
        }
        if let Some(p) = pos {
            self.positions_known = true;
            if !self.base_set {
                self.on_seek(p);
            } else {
                let expected = self.next_bin as f64 * BIN_MS;
                if (p as f64 - expected).abs() > self.opts.seek_tolerance_ms as f64 {
                    self.on_seek(p);
                }
            }
        }
        self.base_set = true;
        let mut feats: [BinFeature; 64] = [BinFeature::default(); 64];
        let mut count = 0usize;
        // Collect features; a chunk is short, but guard against huge ones.
        let mut overflow: Vec<BinFeature> = Vec::new();
        self.fe.push_with(n, get, rate, ch, |b| {
            if count < feats.len() {
                feats[count] = b;
                count += 1;
            } else {
                overflow.push(b);
            }
        });
        for f in feats.iter().take(count) {
            self.on_bin(f);
        }
        for f in &overflow {
            self.on_bin(f);
        }
        if self.new_bins && !self.opts.defer_analysis {
            self.analyze();
        }
    }

    fn on_bin(&mut self, f: &BinFeature) {
        let idx = self.next_bin;
        self.next_bin += 1;
        let v = self.voice.push(f);
        self.raw.rotate_left(1);
        self.raw[2 * SMOOTH] = v;
        self.raw_n += 1;
        if self.raw_n >= 2 * SMOOTH + 1 {
            self.hist.set(idx - SMOOTH as i64, self.raw.iter().sum::<f32>() / (2 * SMOOTH + 1) as f32);
        }
        self.glide.advance(BIN_MS);
        self.new_bins = true;
        if f.level_db > -60.0 {
            self.loud_bins += 1;
            if v > 0.45 {
                self.voice_bins += 1;
            }
        }
        // Step 1: audio start.
        match self.start_bin {
            None => {
                self.run_max = self.run_max.max(f.level_db);
                if f.level_db > START_DB && f.level_db > self.run_max - 35.0 {
                    self.run += 1;
                    if self.run >= 4 {
                        self.start_bin = Some(idx - 3);
                        self.start_level = f.level_db;
                    }
                } else {
                    self.run = 0;
                }
            }
            Some(s) => {
                // A much louder real start shortly after a noise-floor start.
                if !self.locked && idx < s + 200 && f.level_db > self.start_level + 25.0 {
                    self.rise_run += 1;
                    if self.rise_run >= 4 {
                        self.start_bin = Some(idx - 3);
                        self.start_level = f.level_db;
                        self.rise_run = 0;
                    }
                } else {
                    self.rise_run = 0;
                }
            }
        }
        if !self.locked
            && let Some(s) = self.start_bin
            && !self.iv.is_empty()
        {
            self.glide.snap(s as f64 * BIN_MS);
            if matches!(self.state, State::Guessing { .. }) {
                self.state = State::Guessing { from_silence: true };
            }
        }
    }

    /// Run the heavy part (correlation). Called by `push_audio` unless
    /// `defer_analysis` is set; then call it from a worker/low priority slice.
    pub fn analyze(&mut self) {
        self.new_bins = false;
        if self.iv.is_empty() || self.paused {
            return;
        }
        let Some(start) = self.start_bin else { return };
        let last = self.last_bin();
        if last < self.segment_start.max(start) {
            return;
        }
        if !self.locked {
            self.try_lock(start, last);
        } else {
            self.track(start, last);
        }
    }

    fn fill_window(&mut self, w0: i64, w1: i64) {
        let hist = &self.hist;
        self.px.fill(w0 as f64 * BIN_MS, (w0..w1).map(|i| hist.get(i)));
    }

    fn spec(&self, center: f64, range: f64) -> SearchSpec {
        SearchSpec {
            center_ms: center,
            range_ms: range,
            tempo_range: if self.tempo_search { Some((0.75, 1.35)) } else { None },
            fixed_tempo: 1.0,
        }
    }

    /// Recent window `[w0, w1)` for a lock attempt.
    fn lock_window(&self, start: i64, last: i64) -> (i64, i64) {
        let w1 = last + 1;
        let w0 = (start - 20).max(self.segment_start).max(self.fit_from).max(w1 - 2400);
        (w0, w1)
    }

    fn record(&mut self, res: &corr::SearchResult) {
        self.last_profile.clear();
        self.last_profile.extend_from_slice(&res.profile);
        self.last_profile_conf = res.conf;
        self.last_fit = (res.score, res.score2, res.rise, res.lines);
    }

    fn try_lock(&mut self, start: i64, last: i64) {
        let have = last - start.max(self.fit_from) + 1;
        let interval = if self.tempo_search { 100 } else { 50 };
        let first = self.first_line_ms.unwrap_or(0);
        let wait_ms = self.opts.unsure_after_ms.max(first.saturating_add(40_000)).clamp(0, 10_000_000_000);
        let deadline = start.saturating_add((wait_ms as f64 / BIN_MS) as i64);
        let mut centers = [start as f64 * BIN_MS, 0.0];
        let n_centers = if self.positions_known && (start as f64 * BIN_MS) > 2000.0 { 2 } else { 1 };
        if have >= 300 && last - self.last_attempt >= interval {
            self.last_attempt = last;
            let (w0, w1) = self.lock_window(start, last);
            self.fill_window(w0, w1);
            let mut best: Option<corr::SearchResult> = None;
            for c in centers.iter_mut().take(n_centers) {
                let spec = self.spec(*c, self.opts.search_range_ms as f64);
                let res = corr::search(&self.px, &self.iv, &spec);
                if best.as_ref().is_none_or(|b| res.conf > b.conf) {
                    best = Some(res);
                }
            }
            if let Some(res) = best {
                self.record(&res);
                if res.conf >= LOCK_CONF && res.tempo > 0.0 && res.lines >= MIN_LINES {
                    self.lock(&res);
                    return;
                }
                self.conf = res.conf;
            }
        }
        // Widened search once the normal deadline has passed.
        if last >= deadline && last - self.last_wide >= 200 {
            self.last_wide = last;
            let (w0, w1) = self.lock_window(start, last);
            self.fill_window(w0, w1);
            let range = self.opts.search_range_ms as f64 * 3.0;
            let mut best: Option<corr::SearchResult> = None;
            for c in centers.iter_mut().take(n_centers) {
                let spec = self.spec(*c, range);
                let res = corr::search(&self.px, &self.iv, &spec);
                if best.as_ref().is_none_or(|b| res.conf > b.conf) {
                    best = Some(res);
                }
            }
            if let Some(res) = best {
                self.record(&res);
                if res.conf >= WIDE_CONF && res.lines >= MIN_LINES {
                    self.lock(&res);
                    return;
                }
            }
        }
        if last >= deadline {
            let voice_frac = self.voice_fraction();
            if self.loud_bins > 200 && voice_frac < 0.03 {
                self.state = State::Instrumental;
                self.reason = Reason::NoVoice;
            } else {
                self.state = State::Unsure;
                self.reason = if self.lost { Reason::LostSync } else { Reason::LowConfidence };
            }
        }
    }

    fn lock(&mut self, res: &corr::SearchResult) {
        self.glide.snap(res.offset_ms);
        self.tempo = res.tempo;
        self.conf = res.conf;
        self.locked = true;
        self.lost = false;
        self.lock_rise = res.rise.max(0.05);
        self.state = State::Synced;
        self.reason = Reason::None;
        self.last_track = self.next_bin;
        self.low_streak = 0;
    }

    /// Every 10 s: (1) does the current offset still explain the line starts of
    /// the last 20 s? If not for a while, look wider (a cut / another edit), and
    /// finally give up. (2) Over the last 45 s: small drift -> glide.
    fn track(&mut self, start: i64, last: i64) {
        let every = if self.low_streak > 0 { 100 } else { 200 };
        if last - self.last_track < every {
            return;
        }
        let w1 = last + 1;
        let floor = self.segment_start.max(start - 20);
        let w0 = (w1 - if self.tempo_search { 2400 } else { 900 }).max(floor);
        if w1 - w0 < 400 {
            return;
        }
        self.last_track = last;
        let target = self.glide.target();
        // (1) recent evidence
        self.fill_window((w1 - 400).max(floor), w1);
        let (e_s, n_s) = self.px.edge_score(&self.iv, self.tempo, target, corr::EDGE_W);
        let mismatch = n_s >= 3 && (e_s as f32) < 0.4 * self.lock_rise;
        let healthy = n_s >= 3 && (e_s as f32) >= 0.6 * self.lock_rise;
        if mismatch {
            self.low_streak += 1;
            if self.low_streak >= 3 && self.state == State::Synced {
                // The offset no longer explains the audio: stop claiming sync (keep tracking).
                self.state = State::Unsure;
                self.reason = Reason::LostSync;
                self.conf = 0.0;
            }
        } else if healthy {
            self.low_streak = 0;
            self.conf = self.conf.max(0.6);
            if self.state != State::Synced {
                self.state = State::Synced;
                self.reason = Reason::None;
            }
        }
        if self.low_streak >= 1 {
            let len = (400 + 100 * self.low_streak as i64).min(1200);
            let w0 = (w1 - len).max(floor);
            self.fill_window(w0, w1);
            let spec = SearchSpec {
                center_ms: target,
                range_ms: self.opts.search_range_ms as f64,
                tempo_range: None,
                fixed_tempo: self.tempo,
            };
            let wide = corr::search(&self.px, &self.iv, &spec);
            self.record(&wide);
            if wide.conf >= LOCK_CONF && wide.lines >= RELOCK_LINES {
                self.glide.snap(wide.offset_ms);
                self.conf = wide.conf;
                self.lock_rise = wide.rise.max(0.05);
                self.low_streak = 0;
                self.state = State::Synced;
                self.reason = Reason::None;
            } else if self.low_streak >= 12 {
                self.state = State::Unsure;
                self.reason = Reason::LostSync;
                self.conf = wide.conf;
                self.locked = false;
                self.lost = true;
                self.fit_from = last - 900;
                self.last_attempt = i64::MIN / 2;
                self.last_wide = last;
            }
            return;
        }
        // (2) drift over the longer window
        self.fill_window(w0, w1);
        let (e_cur, n_cur) = self.px.edge_score(&self.iv, self.tempo, target, corr::EDGE_W);
        if n_cur < 4 {
            return; // an instrumental stretch: nothing to check
        }
        let sd = self.px.std().max(1e-3);
        let prof: Vec<f32> = (-80..=80)
            .map(|j| self.px.edge_score(&self.iv, self.tempo, target + j as f64 * 25.0, corr::EDGE_W).0 as f32)
            .collect();
        let pk = corr::peak_info(&prof, 8);
        let b_best = target + (pk.i1 as f64 - 80.0 + pk.frac as f64) * 25.0;
        let e_best = pk.r1 as f64;
        self.last_fit = (e_cur as f32, e_best as f32, e_cur as f32, n_cur);
        if self.tempo_search && n_cur >= 8 {
            // Keep refining the tempo while more audio comes in.
            let (a, b, e) = corr::refine_edges(&self.px, &self.iv, self.tempo, target, 6);
            if e > e_cur * 1.05 && e / sd > 0.5 {
                self.tempo = a;
                if (b - target).abs() > 40.0 {
                    self.glide.glide_to(b);
                }
            }
        }
        if e_best - e_cur >= 0.03
            && (e_cur as f32) >= 0.4 * self.lock_rise
            && (e_best as f32) >= 0.6 * self.lock_rise
            && (b_best - target).abs() > 150.0
        {
            self.glide.glide_to(b_best);
        }
    }

    /// Current estimate.
    pub fn estimate(&self) -> Estimate {
        Estimate {
            offset_ms: self.glide.value().round() as i64,
            target_offset_ms: self.glide.target().round() as i64,
            tempo: self.tempo as f32,
            confidence: self.conf,
            state: self.state,
            reason: self.reason,
            audio_start_ms: self.start_bin.map(|b| (b as f64 * BIN_MS) as i64),
            position_ms: (self.next_bin as f64 * BIN_MS) as i64,
        }
    }

    /// LRC time -> song clock: `lrc * tempo + offset`.
    pub fn lyric_time(&self, lrc_ms: i64) -> i64 {
        (lrc_ms as f64 * self.tempo + self.glide.value()).round() as i64
    }

    /// Song clock -> LRC time (inverse of [`Aligner::lyric_time`]).
    pub fn song_to_lrc(&self, song_ms: i64) -> i64 {
        ((song_ms as f64 - self.glide.value()) / self.tempo.max(0.1)).round() as i64
    }

    /// Newest bin whose smoothed value is final.
    fn last_bin(&self) -> i64 {
        self.next_bin - 1 - SMOOTH as i64
    }

    fn voice_fraction(&self) -> f32 {
        if self.loud_bins == 0 { 0.0 } else { self.voice_bins as f32 / self.loud_bins as f32 }
    }

    /// Rate every candidate lyric set against the audio heard so far.
    /// Returns `(index, offset_ms, tempo, confidence)` in input order.
    pub fn score_candidates(&mut self, candidates: &[&[(i64, String)]]) -> Vec<(usize, i64, f32, f32)> {
        let mut out = Vec::with_capacity(candidates.len());
        let start = self.start_bin;
        let last = self.last_bin();
        for (i, c) in candidates.iter().enumerate() {
            let iv = expected::intervals(c, expected::LINE_CAP_MS);
            let Some(start) = start else {
                out.push((i, 0, 1.0, 0.0));
                continue;
            };
            if iv.is_empty() || last - start < 300 {
                out.push((i, 0, 1.0, 0.0));
                continue;
            }
            let w1 = last + 1;
            let w0 = (start - 20).max(w1 - 3000);
            self.fill_window(w0, w1);
            let spec = self.spec(start as f64 * BIN_MS, self.opts.search_range_ms as f64);
            let r = corr::search(&self.px, &iv, &spec);
            out.push((i, r.offset_ms.round() as i64, r.tempo as f32, r.conf));
        }
        out
    }

    /// Recent measured/expected curves and the last correlation profile.
    pub fn debug_curves(&self) -> DebugCurves {
        let last = self.last_bin();
        let w0 = (last - DEBUG_BINS as i64 + 1).max(self.next_bin.min(0));
        let n = (last - w0 + 1).max(0) as usize;
        let measured: Vec<f32> = (w0..w0 + n as i64).map(|i| self.hist.get(i)).collect();
        let t0 = w0 as f64 * BIN_MS;
        let expected = expected::render(&self.iv, self.tempo, self.glide.value(), t0, n);
        DebugCurves {
            t0_ms: t0 as i64,
            hop_ms: BIN_MS as i64,
            measured,
            expected,
            correlation: self.last_profile.clone(),
            correlation_conf: self.last_profile_conf,
            voice_fraction: self.voice_fraction(),
            last_fit: self.last_fit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> Vec<(i64, String)> {
        vec![(10_000, "a".into()), (15_000, "b".into()), (22_000, "".into()), (30_000, "c".into())]
    }

    #[test]
    fn sign_convention_and_inverse() {
        let mut a = Aligner::new(&lines(), AlignOptions::default());
        a.glide.snap(5000.0);
        a.tempo = 1.0;
        assert_eq!(a.lyric_time(10_000), 15_000);
        assert_eq!(a.song_to_lrc(15_000), 10_000);
        a.tempo = 0.5;
        assert_eq!(a.lyric_time(10_000), 10_000);
        for t in [0i64, 1234, 99_999] {
            assert!((a.song_to_lrc(a.lyric_time(t)) - t).abs() <= 1);
        }
    }

    #[test]
    fn empty_lyrics_is_instrumental() {
        let a = Aligner::new(&[], AlignOptions::default());
        assert_eq!(a.estimate().state, State::Instrumental);
        let a = Aligner::new(&[(0, "".into()), (5, " ".into())], AlignOptions::default());
        assert_eq!(a.estimate().reason, Reason::NoLyrics);
    }

    #[test]
    fn short_and_odd_input_is_safe() {
        let mut a = Aligner::new(&lines(), AlignOptions::default());
        a.push_audio(&[], 44100, 2, None);
        a.push_audio(&[0.1], 44100, 2, None);
        a.push_audio(&[0.1; 7], 0, 2, Some(-5));
        a.push_audio_i16(&[1000; 9], 48000, 7, Some(i64::MAX / 4));
        a.analyze();
        a.on_seek(-1000);
        a.on_pause(true);
        a.push_audio(&[0.3; 100], 44100, 2, None);
        a.on_pause(false);
        let _ = a.debug_curves();
        let _ = a.score_candidates(&[&lines(), &[]]);
        a.reset();
        assert!(matches!(a.estimate().state, State::Guessing { from_silence: false }));
    }

    #[test]
    fn audio_start_after_silence() {
        let mut a = Aligner::new(&lines(), AlignOptions::default());
        let sil = vec![0.0f32; 44100 * 2 * 3];
        a.push_audio(&sil, 44100, 2, None);
        assert!(a.estimate().audio_start_ms.is_none());
        let mut x = 7u32;
        let noise: Vec<f32> = (0..44100 * 2 * 2)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                ((x >> 16) as f32 / 32768.0 - 1.0) * 0.3
            })
            .collect();
        a.push_audio(&noise, 44100, 2, None);
        let e = a.estimate();
        let s = e.audio_start_ms.unwrap();
        assert!((s - 3000).abs() <= 150, "{s}");
        assert_eq!(e.state, State::Guessing { from_silence: true });
        assert!((e.offset_ms - s).abs() <= 1);
    }

    #[test]
    fn seek_keeps_offset_and_moves_clock() {
        let mut a = Aligner::new(&lines(), AlignOptions::default());
        a.glide.snap(2500.0);
        a.locked = true;
        a.state = State::Synced;
        a.on_seek(60_000);
        assert_eq!(a.estimate().offset_ms, 2500);
        assert_eq!(a.estimate().state, State::Synced);
        assert_eq!(a.estimate().position_ms, 60_000);
        // a chunk with a consistent position does not re-seek, a jump does
        let x = vec![0.1f32; 4410 * 2];
        a.push_audio(&x, 44100, 2, Some(60_000));
        assert!((a.estimate().position_ms - 60_100).abs() <= 100);
        a.push_audio(&x, 44100, 2, Some(10_000));
        assert!((a.estimate().position_ms - 10_100).abs() <= 100);
    }

    #[test]
    fn pause_ignores_audio() {
        let mut a = Aligner::new(&lines(), AlignOptions::default());
        a.on_pause(true);
        a.push_audio(&vec![0.2; 44100 * 2], 44100, 2, None);
        assert_eq!(a.estimate().position_ms, 0);
        a.on_pause(false);
        a.push_audio(&vec![0.2; 44100 * 2], 44100, 2, None);
        assert!(a.estimate().position_ms > 900);
    }

    #[test]
    fn tempo_search_gating() {
        let a = Aligner::new(&lines(), AlignOptions::default());
        assert!(!a.tempo_search);
        let a = Aligner::new(&lines(), AlignOptions { tempo_hint: true, ..Default::default() });
        assert!(a.tempo_search);
        let o = |e, l| AlignOptions { expected_duration_ms: Some(e), lyrics_duration_ms: Some(l), ..Default::default() };
        assert!(!Aligner::new(&lines(), o(254_000, 253_000)).tempo_search);
        assert!(Aligner::new(&lines(), o(220_000, 254_000)).tempo_search);
    }

    #[test]
    fn history_ring_is_bounded() {
        let mut h = History::new();
        h.set(5, 1.0);
        assert_eq!(h.get(5), 1.0);
        h.set(5 + HIST_BINS as i64, 2.0);
        assert_eq!(h.get(5), 0.0);
        assert_eq!(h.get(5 + HIST_BINS as i64), 2.0);
        assert_eq!(h.get(-3), 0.0);
    }

    fn feed(a: &mut Aligner, audio: &[f32], rate: u32, pos0: Option<i64>) {
        for (i, c) in audio.chunks(352 * 2).enumerate() {
            let p = pos0.map(|p0| p0 + (i as f64 * 352.0 / rate as f64 * 1000.0) as i64);
            a.push_audio(c, rate, 2, p);
        }
    }

    #[test]
    fn end_to_end_lock_candidates_seek_pause() {
        use crate::synth;
        let truth = synth::make_lyrics(31, 10_000);
        let decoy = synth::make_lyrics_styled(77, 8_000, 1);
        let mut spec = synth::Spec::base(truth.clone(), 5);
        spec.offset_ms = 2500;
        spec.secs = 110.0;
        let audio = synth::render(&spec);
        let mut a = Aligner::new(&truth, AlignOptions::default());
        feed(&mut a, &audio, 44100, None);
        let e = a.estimate();
        assert_eq!(e.state, State::Synced, "{e:?}");
        assert!((e.offset_ms - 2500).abs() < 150, "{e:?}");
        assert_eq!(a.lyric_time(10_000), 10_000 + e.offset_ms);
        // candidates: the true lyrics must beat the decoy
        let sc = a.score_candidates(&[&decoy, &truth]);
        assert!(sc[1].3 > sc[0].3 && sc[1].3 > 0.5, "{sc:?}");
        assert!((sc[1].1 - 2500).abs() < 150);
        // seek + pause keep the offset
        a.on_pause(true);
        a.on_seek(30_000);
        a.on_pause(false);
        feed(&mut a, &audio[..44100 * 2 * 20], 44100, Some(30_000));
        let e2 = a.estimate();
        assert_eq!(e2.state, State::Synced);
        assert!((e2.offset_ms - e.offset_ms).abs() < 200, "{e2:?}");
        // the curves for the debug graph exist and are consistent
        let d = a.debug_curves();
        assert_eq!(d.measured.len(), d.expected.len());
        assert!(!d.measured.is_empty());
        // wrong lyrics are never confident
        let mut w = Aligner::new(&decoy, AlignOptions::default());
        feed(&mut w, &audio, 44100, None);
        assert_ne!(w.estimate().state, State::Synced);
    }
}
