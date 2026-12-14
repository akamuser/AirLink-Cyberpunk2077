//! Local audio (HANDOFF 5b part 3): `AirLink.exe` plays the AirPlay audio on the PC's default output
//! itself, so the CET edition needs no RadioExt.
//!
//! What plays: only the AirPlay audio from the phone (the pipeline the HTTP stream uses is fed by the
//! AirPlay sink only). PC sources already play through the PC's speakers and are never replayed.
//!
//! Gate and volume, from `game.json` ([`target_gain`]):
//! - `never`: nothing, the output device is not even opened.
//! - `always`: plays; the volume follows the game when `game.json` is fresh, else full.
//! - `auto` (default): if `game.json` was updated within [`STALE_AFTER`], play only while
//!   `tuned && (in_vehicle || pocket)`; with no game state, or a stale one, play always, so the app is useful alone.
//! - Volume is `radio_volume/100 * master_volume/100`, each clamped to 0..1 (NaN counts as 1: an unreadable slider must not silence the radio).
//!
//! The render thread ([`airlink_media::Renderer`]) pulls the local pipeline ([`airlink_stream::LocalSource`])
//! and multiplies by a [`Fader`] that slews the gain at full scale per [`FADE_MS`], per sample, so gate and
//! volume changes never click. A gate that is closed still pulls the pipeline and throws the audio away:
//! the jitter buffer and drift control keep running and the music is in the right place when the gate opens.
//! The render callback reads one atomic (the target gain); the 100 ms control thread writes it.

use airlink_media::{RENDER_RATE, Renderer};
use airlink_proto::{GameState, LocalAudio};
use airlink_raop::log;
use airlink_stream::{LocalSource, StreamHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// `game.json` older than this (no update) counts as "the game is not talking".
pub const STALE_AFTER: Duration = Duration::from_secs(5);
/// Time for the gain to cross full scale (0 -> 1 or 1 -> 0). Short enough that tuning in is instant,
/// long enough (441 samples) that the gate never clicks.
pub const FADE_MS: f32 = 10.0;
/// Jitter-buffer target of the local pipeline (part of the latency reported to the lyrics clock).
/// 40 ms: AirPlay packets are 8 ms and arrive in Wi-Fi bursts; much lower and the buffer runs dry (crackles).
pub const LOCAL_TARGET_MS: u32 = 40;
/// Control loop: game state -> target gain.
const TICK: Duration = Duration::from_millis(10);
/// `playout_ms` is only changed when the measured value moved by at least this much.
const PLAYOUT_STEP_MS: i32 = 5;

// ------------------------------------------------------------------ boost, auto level, limiter

/// Range of the user's boost in dB.
pub const BOOST_MIN_DB: f32 = -12.0;
pub const BOOST_MAX_DB: f32 = 12.0;
/// Auto level aims the average loudness (RMS) here, and moves at most this far either way.
const LEVEL_TARGET_DBFS: f32 = -16.0;
const LEVEL_MIN_DB: f32 = -9.0;
const LEVEL_MAX_DB: f32 = 9.0;
/// Below this RMS the music counts as silence: auto level holds its gain (no pumping up of noise).
const LEVEL_GATE_DBFS: f32 = -50.0;
/// The RMS window of auto level (seconds) and how fast its gain may move (dB per second).
const LEVEL_WINDOW_S: f32 = 3.0;
const LEVEL_SLEW_DB_PER_S: f32 = 3.0;
/// The limiter keeps peaks under this, and recovers with this time constant.
const LIMIT: f32 = 0.95;
const LIMIT_RELEASE_S: f32 = 0.15;

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Boost (the user's dB), optional auto level (evens out quiet and loud songs) and a peak limiter, per
/// interleaved stereo block. Runs before the game-volume fader, so it never opens a closed gate.
pub struct Leveler {
    rate: f32,
    /// Mean square over the auto-level window.
    ms: f32,
    /// Auto-level gain in dB (0 when off).
    auto_db: f32,
    /// Applied boost in dB, slewed towards the setting (no zipper noise while dragging the slider).
    boost_db: f32,
    /// Limiter gain (<= 1).
    lim: f32,
}

impl Leveler {
    pub fn new(rate: u32) -> Self {
        Self { rate: rate.max(8000) as f32, ms: 0.0, auto_db: 0.0, boost_db: 0.0, lim: 1.0 }
    }

    pub fn auto_db(&self) -> f32 {
        self.auto_db
    }

    pub fn process(&mut self, boost_db: f32, auto: bool, buf: &mut [f32]) {
        let frames = buf.len() / 2;
        if frames == 0 {
            return;
        }
        let dt = frames as f32 / self.rate;
        let want_boost = if boost_db.is_finite() { boost_db.clamp(BOOST_MIN_DB, BOOST_MAX_DB) } else { 0.0 };
        // Boost slews at 60 dB/s: a slider move is heard at once but without steps.
        let step = 60.0 * dt;
        self.boost_db += (want_boost - self.boost_db).clamp(-step, step);

        let block_ms = buf.iter().map(|v| v * v).sum::<f32>() / buf.len() as f32;
        let a = (dt / LEVEL_WINDOW_S).min(1.0);
        self.ms += (block_ms - self.ms) * a;
        if auto {
            let rms_db = 10.0 * self.ms.max(1e-12).log10();
            if rms_db > LEVEL_GATE_DBFS {
                let want = (LEVEL_TARGET_DBFS - rms_db).clamp(LEVEL_MIN_DB, LEVEL_MAX_DB);
                let s = LEVEL_SLEW_DB_PER_S * dt;
                self.auto_db += (want - self.auto_db).clamp(-s, s);
            }
        } else {
            let s = LEVEL_SLEW_DB_PER_S * 4.0 * dt;
            self.auto_db += (0.0 - self.auto_db).clamp(-s, s);
        }

        let g = db_to_gain(self.boost_db + self.auto_db);
        let release = 1.0 - (-1.0 / (LIMIT_RELEASE_S * self.rate)).exp();
        for f in buf.chunks_exact_mut(2) {
            let l = f[0] * g;
            let r = f[1] * g;
            let peak = l.abs().max(r.abs());
            // Instant attack, smooth release.
            let need = if peak * self.lim > LIMIT { LIMIT / peak } else { 1.0 };
            self.lim = if need < self.lim { need } else { self.lim + (1.0 - self.lim) * release };
            f[0] = (l * self.lim).clamp(-1.0, 1.0);
            f[1] = (r * self.lim).clamp(-1.0, 1.0);
        }
    }
}

// ------------------------------------------------------------------ pure logic

fn unit(percent: f32) -> f32 {
    if percent.is_nan() { 1.0 } else { (percent / 100.0).clamp(0.0, 1.0) }
}

/// `radio_volume/100 * master_volume/100`, both 0..100 in (as the Lua mod writes the game's sliders), 0..1 out.
/// NaN counts as 1; infinities are clamped.
pub fn game_volume(g: &GameState) -> f32 {
    unit(g.radio_volume) * unit(g.master_volume)
}

/// Auto mode: AirLink is the selected radio and the player is in a vehicle or has the pocket radio on it.
pub fn gate_open(g: &GameState) -> bool {
    g.tuned && (g.in_vehicle || g.pocket)
}

/// The gain the output should have right now. `game` is the *fresh* game state (`None`: never seen or stale).
pub fn target_gain(mode: LocalAudio, game: Option<&GameState>) -> f32 {
    match (mode, game) {
        (LocalAudio::Never, _) => 0.0,
        (LocalAudio::Always, None) | (LocalAudio::Auto, None) => 1.0,
        (LocalAudio::Always, Some(g)) => game_volume(g),
        (LocalAudio::Auto, Some(g)) => {
            if gate_open(g) {
                game_volume(g)
            } else {
                0.0
            }
        }
    }
}

/// Per-sample gain slew: moves at most `1 / (FADE_MS * rate)` per frame towards the target.
pub struct Fader {
    gain: f32,
    step: f32,
}

impl Fader {
    pub fn new(initial: f32) -> Self {
        Self { gain: unit(initial * 100.0), step: 1.0 / (FADE_MS / 1000.0 * RENDER_RATE as f32) }
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Multiplies interleaved stereo by the sliding gain. A NaN or out-of-range target is made safe first.
    pub fn process(&mut self, target: f32, buf: &mut [f32]) {
        let t = if target.is_finite() { target.clamp(0.0, 1.0) } else { 0.0 };
        if self.gain == t {
            match t {
                v if v == 1.0 => {}
                v if v == 0.0 => buf.fill(0.0),
                v => buf.iter_mut().for_each(|s| *s *= v),
            }
            return;
        }
        for f in buf.chunks_exact_mut(2) {
            if self.gain < t {
                self.gain = (self.gain + self.step).min(t);
            } else {
                self.gain = (self.gain - self.step).max(t);
            }
            f[0] *= self.gain;
            f[1] *= self.gain;
        }
    }
}

/// The render callback: pull the local pipeline (always), then fade towards the target gain.
/// Separate from the device so it is tested without one.
pub fn make_fill(mut src: LocalSource, shared: Arc<LocalShared>) -> impl FnMut(&mut [f32]) + Send + 'static {
    let mut fader = Fader::new(0.0);
    let mut leveler = Leveler::new(RENDER_RATE);
    move |out: &mut [f32]| {
        src.pull(out);
        // Diagnostics: loudest sample before (source) and after (output) the gain.
        let pre = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        leveler.process(f32::from_bits(shared.boost_bits.load(Relaxed)), shared.auto_level.load(Relaxed), out);
        shared.auto_db_bits.store(leveler.auto_db().to_bits(), Relaxed);
        fader.process(f32::from_bits(shared.target_bits.load(Relaxed)), out);
        let post = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        shared.peak_in_bits.fetch_max(pre.to_bits(), Relaxed);
        shared.peak_out_bits.fetch_max(post.to_bits(), Relaxed);
    }
}

// ------------------------------------------------------------------ shared state

/// State shared between the window/commands (mode), the control thread and the render callback.
pub struct LocalShared {
    mode: AtomicU8,
    target_bits: AtomicU32,
    /// Loudest sample since the last diagnostics line, before and after the gain
    /// (non-negative f32 bits compare like the floats, so `fetch_max` works).
    peak_in_bits: AtomicU32,
    peak_out_bits: AtomicU32,
    /// The user's boost in dB (f32 bits) and the auto-level switch; the gain auto level applies now.
    boost_bits: AtomicU32,
    auto_level: AtomicBool,
    auto_db_bits: AtomicU32,
    info: Mutex<LocalInfo>,
}

/// What the window shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalInfo {
    /// One line: why it plays or is silent.
    pub status: String,
    /// Render latency (stream latency plus device buffer) in ms while a device is open.
    pub latency_ms: Option<f32>,
    /// The `playout_ms` AirLink chose from the latency, while it is in charge of it.
    pub playout_ms: Option<i32>,
}

fn mode_to_u8(m: LocalAudio) -> u8 {
    match m {
        LocalAudio::Auto => 0,
        LocalAudio::Always => 1,
        LocalAudio::Never => 2,
    }
}

impl LocalShared {
    pub fn new(mode: LocalAudio) -> Arc<Self> {
        Arc::new(Self {
            mode: AtomicU8::new(mode_to_u8(mode)),
            target_bits: AtomicU32::new(0),
            peak_in_bits: AtomicU32::new(0),
            peak_out_bits: AtomicU32::new(0),
            boost_bits: AtomicU32::new(0f32.to_bits()),
            auto_level: AtomicBool::new(false),
            auto_db_bits: AtomicU32::new(0f32.to_bits()),
            info: Mutex::new(LocalInfo::default()),
        })
    }

    /// The user's boost in dB, clamped to [`BOOST_MIN_DB`]..[`BOOST_MAX_DB`] (NaN = 0).
    pub fn set_boost_db(&self, db: f32) {
        let db = if db.is_finite() { db.clamp(BOOST_MIN_DB, BOOST_MAX_DB) } else { 0.0 };
        self.boost_bits.store(db.to_bits(), Relaxed);
    }

    pub fn boost_db(&self) -> f32 {
        f32::from_bits(self.boost_bits.load(Relaxed))
    }

    pub fn set_auto_level(&self, on: bool) {
        self.auto_level.store(on, Relaxed);
    }

    pub fn auto_level(&self) -> bool {
        self.auto_level.load(Relaxed)
    }

    /// What auto level adds right now (dB).
    pub fn auto_level_db(&self) -> f32 {
        f32::from_bits(self.auto_db_bits.load(Relaxed))
    }

    pub fn mode(&self) -> LocalAudio {
        match self.mode.load(Relaxed) {
            1 => LocalAudio::Always,
            2 => LocalAudio::Never,
            _ => LocalAudio::Auto,
        }
    }

    pub fn set_mode(&self, m: LocalAudio) {
        self.mode.store(mode_to_u8(m), Relaxed);
    }

    pub fn info(&self) -> LocalInfo {
        self.info.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_info(&self, i: LocalInfo) {
        *self.info.lock().unwrap_or_else(|e| e.into_inner()) = i;
    }

    /// The gain the render callback is steering to.
    pub fn target(&self) -> f32 {
        f32::from_bits(self.target_bits.load(Relaxed))
    }
}

/// Who decided `playout_ms`: AirLink (from the render latency) or the user.
pub struct AutoPlayout {
    /// The last value AirLink set; `i32::MIN` = never.
    applied: AtomicI32,
    /// The user set it (settings file or the window): AirLink leaves it alone.
    user_set: AtomicBool,
}

impl AutoPlayout {
    pub fn new(user_set: bool) -> Arc<Self> {
        Arc::new(Self { applied: AtomicI32::new(i32::MIN), user_set: AtomicBool::new(user_set) })
    }

    pub fn applied(&self) -> Option<i32> {
        let v = self.applied.load(Relaxed);
        (v != i32::MIN).then_some(v)
    }

    pub fn user_set(&self) -> bool {
        self.user_set.load(Relaxed)
    }

    pub fn mark_user_set(&self) {
        self.user_set.store(true, Relaxed);
    }

    /// The settings-sync thread saw the engine's `playout_ms` become `v`: was that us? If not, the user did it.
    pub fn observe_engine_value(&self, v: i32) -> bool {
        if self.applied() == Some(v) {
            true
        } else {
            self.mark_user_set();
            false
        }
    }
}

// ------------------------------------------------------------------ the control thread

pub struct Deps {
    pub shared: Arc<LocalShared>,
    pub stream: StreamHandle,
    /// The game state when `game.json` is fresh (see [`STALE_AFTER`]).
    pub game: Arc<dyn Fn() -> Option<GameState> + Send + Sync>,
    pub set_playout: Arc<dyn Fn(i32) + Send + Sync>,
    pub auto: Arc<AutoPlayout>,
}

pub struct Runner {
    stop: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Runner {
    pub fn start(d: Deps) -> Result<Runner, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let join = std::thread::Builder::new()
            .name("local-audio".into())
            .spawn(move || {
                if catch_unwind(AssertUnwindSafe(|| control_loop(&d, &s2))).is_err() {
                    log!("local audio: the control thread panicked; local audio is off");
                    d.shared.target_bits.store(0, Relaxed);
                    d.shared.set_info(LocalInfo { status: "Local audio stopped after an internal error.".into(), ..Default::default() });
                }
            })
            .map_err(|e| format!("spawn: {e}"))?;
        Ok(Runner { stop, join: Mutex::new(Some(join)) })
    }

    /// Stops the thread and closes the output device (waits up to 4 s).
    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
        if let Some(j) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let t0 = Instant::now();
            while !j.is_finished() && t0.elapsed() < Duration::from_secs(4) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if j.is_finished() {
                let _ = j.join();
            }
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_renderer(d: &Deps) -> Result<Renderer, String> {
    let src = d.stream.open_local(LOCAL_TARGET_MS);
    Renderer::start(make_fill(src, d.shared.clone()))
}

fn control_loop(d: &Deps, stop: &AtomicBool) {
    let mut rend: Option<Renderer> = None;
    let mut last_err = String::new();
    let mut last_reopens = 0u32;
    let mut was_open = false;
    let mut failures = 0u32;
    let mut last_gate: Option<(bool, bool)> = None;
    let mut last_level = std::time::Instant::now();
    while !stop.load(Relaxed) {
        let mode = d.shared.mode();
        let game = (d.game)();
        let target = target_gain(mode, game.as_ref());
        d.shared.target_bits.store(target.to_bits(), Relaxed);
        // Diagnostics: why it plays or is silent, logged on every change.
        let gate = (target > 0.0, game.is_some());
        if last_gate != Some(gate) {
            log!("local audio: gate {} (mode {:?}, gain {:.2}, game state {})", if gate.0 { "OPEN" } else { "closed" }, mode, target,
                match &game { Some(g) => format!("fresh: in_vehicle {} tuned {} pocket {} radio {} master {}", g.in_vehicle, g.tuned, g.pocket, g.radio_volume, g.master_volume), None => "none or stale (older than 5 s)".into() });
            last_gate = Some(gate);
        }
        if last_level.elapsed() >= Duration::from_secs(10) {
            last_level = std::time::Instant::now();
            let pin = f32::from_bits(d.shared.peak_in_bits.swap(0, Relaxed));
            let pout = f32::from_bits(d.shared.peak_out_bits.swap(0, Relaxed));
            let db = |v: f32| if v > 0.0 { format!("{:.0} dBFS", 20.0 * v.log10()) } else { "silence".into() };
            if rend.is_some() {
                log!("local audio: level last 10 s: source {} -> output {} (gain {:.2})", db(pin), db(pout), target);
            }
        }

        if mode == LocalAudio::Never {
            if rend.take().is_some() {
                log!("local audio: off (setting), output closed");
            }
        } else if rend.is_none() {
            match start_renderer(d) {
                Ok(r) => {
                    log!("local audio: started ({:?})", mode);
                    rend = Some(r);
                }
                Err(e) => {
                    if e != last_err {
                        log!("local audio: cannot start the output: {e}");
                        last_err = e;
                    }
                }
            }
        }

        let stats = rend.as_ref().map(|r| r.stats());
        let latency = stats.as_ref().filter(|s| s.open && s.latency_ms > 0.0).map(|s| s.latency_ms);
        if let Some(s) = &stats {
            if s.open != was_open {
                log!("local audio: output {} ({:?})", if s.open { "open" } else { "lost" }, s);
                was_open = s.open;
            }
            if s.reopens != last_reopens {
                last_reopens = s.reopens;
                log!("local audio: the output device changed, re-opened ({} times); {:?}", s.reopens, s.last_error);
            }
            if s.failed {
                // The callback panicked: the renderer thread has ended. Drop it so the next tick starts fresh.
                failures += 1;
                log!("local audio: the render thread failed ({:?}); attempt {failures}", s.last_error);
                if failures < 3 {
                    rend = None; // retried on the next tick
                }
            }
        }

        // playout_ms follows the render latency while the user has not chosen one.
        let mut playout = None;
        if let Some(l) = latency.filter(|_| mode != LocalAudio::Never && !d.auto.user_set()) {
            let want = (l + LOCAL_TARGET_MS as f32).round() as i32;
            playout = Some(want);
            if d.auto.applied().is_none_or(|a| (a - want).abs() >= PLAYOUT_STEP_MS) {
                d.auto.applied.store(want, Relaxed);
                (d.set_playout)(want);
                log!("local audio: playout_ms = {want} (render latency {l:.0} ms + buffer {LOCAL_TARGET_MS} ms)");
            } else {
                playout = d.auto.applied();
            }
        } else if !d.auto.user_set() && d.auto.applied().is_some_and(|a| a != 0) {
            // The output closed or was turned off: back to "no delay".
            d.auto.applied.store(0, Relaxed);
            (d.set_playout)(0);
        }

        d.shared.set_info(LocalInfo { status: status_text(mode, game.as_ref(), target, stats.as_ref().map(|s| s.open), latency), latency_ms: latency, playout_ms: playout });
        std::thread::sleep(TICK);
    }
    drop(rend);
    d.shared.target_bits.store(0, Relaxed);
}

/// The one line the window shows.
pub fn status_text(mode: LocalAudio, game: Option<&GameState>, target: f32, open: Option<bool>, latency_ms: Option<f32>) -> String {
    if mode == LocalAudio::Never {
        return "Off: AirLink does not play audio itself (the game's radio or RadioExt does).".into();
    }
    match open {
        None | Some(false) => return "No audio output device is open yet; retrying every second.".into(),
        Some(true) => {}
    }
    let lat = latency_ms.map(|l| format!(", delay about {:.0} ms", l)).unwrap_or_default();
    if target > 0.0 {
        let why = match (mode, game) {
            (_, None) => "no recent game state, so it plays always",
            (LocalAudio::Always, _) => "always on, volume follows the game",
            _ if game.is_some_and(|g| g.pocket && !g.in_vehicle) => "on foot, on the pocket radio",
            _ => "in a vehicle on the AirLink station",
        };
        format!("Playing on the default output at {:.0}%{lat} ({why}).", target * 100.0)
    } else {
        match game {
            Some(g) if mode == LocalAudio::Auto && !gate_open(g) => "Silent: waiting for the game (tune AirLink on a vehicle radio or the pocket radio).".into(),
            Some(_) => "Silent: the game's volume is 0.".into(),
            None => "Silent.".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airlink_stream::{StreamConfig, StreamServer};

    fn g(in_vehicle: bool, tuned: bool, radio: f32, master: f32) -> GameState {
        GameState { in_vehicle, tuned, pocket: false, radio_volume: radio, master_volume: master }
    }

    fn gp(pocket: bool, tuned: bool, radio: f32, master: f32) -> GameState {
        GameState { in_vehicle: false, tuned, pocket, radio_volume: radio, master_volume: master }
    }

    #[test]
    fn volume_mapping() {
        assert_eq!(game_volume(&g(true, true, 100.0, 100.0)), 1.0);
        assert_eq!(game_volume(&g(true, true, 50.0, 50.0)), 0.25);
        assert_eq!(game_volume(&g(true, true, 80.0, 0.0)), 0.0);
        assert_eq!(game_volume(&g(true, true, 250.0, 100.0)), 1.0, "over 100 is clamped");
        assert_eq!(game_volume(&g(true, true, -30.0, 100.0)), 0.0, "negative is clamped");
        assert_eq!(game_volume(&g(true, true, 0.0, 0.0)), 0.0);
        assert_eq!(game_volume(&g(true, true, 50.0, 100.0)), 0.5);
        assert_eq!(game_volume(&g(true, true, 100.0, 50.0)), 0.5);
        assert_eq!(game_volume(&g(true, true, f32::NAN, 100.0)), 1.0, "NaN counts as 1");
        assert_eq!(game_volume(&g(true, true, 100.0, f32::NAN)), 1.0);
        assert_eq!(game_volume(&g(true, true, f32::INFINITY, 100.0)), 1.0);
        assert_eq!(game_volume(&g(true, true, f32::NEG_INFINITY, 100.0)), 0.0);
    }

    #[test]
    fn gate_table() {
        use LocalAudio::*;
        let all = g(true, true, 100.0, 100.0);
        let walking = g(false, true, 100.0, 100.0);
        let untuned = g(true, false, 100.0, 100.0);
        let half = g(true, true, 100.0, 50.0);
        let pocket = gp(true, true, 100.0, 100.0);
        let pocket_quiet = gp(true, true, 40.0, 50.0);
        let pocket_untuned = gp(true, false, 100.0, 100.0);
        let pocket_stale_flag = gp(false, true, 100.0, 100.0);
        assert_eq!(target_gain(Auto, Some(&pocket)), 1.0, "on foot, pocket radio on AirLink: plays");
        assert!((target_gain(Auto, Some(&pocket_quiet)) - 0.2).abs() < 1e-6, "pocket volume follows radio_volume * master");
        assert_eq!(target_gain(Auto, Some(&pocket_untuned)), 0.0, "pocket flag without tuned: silent");
        assert_eq!(target_gain(Auto, Some(&pocket_stale_flag)), 0.0, "tuned on foot without the pocket flag: silent");
        let mut car_and_pocket = g(true, true, 100.0, 100.0);
        car_and_pocket.pocket = true;
        assert_eq!(target_gain(Auto, Some(&car_and_pocket)), 1.0, "either route opens the gate");
        assert_eq!(target_gain(Auto, Some(&all)), 1.0);
        assert_eq!(target_gain(Auto, Some(&walking)), 0.0);
        assert_eq!(target_gain(Auto, Some(&untuned)), 0.0);
        assert_eq!(target_gain(Auto, Some(&half)), 0.5);
        assert_eq!(target_gain(Auto, None), 1.0, "no game state: plays");
        assert_eq!(target_gain(Always, Some(&walking)), 1.0, "always ignores the gate");
        assert_eq!(target_gain(Always, Some(&half)), 0.5, "but follows the volume");
        assert_eq!(target_gain(Always, None), 1.0);
        for s in [Some(&all), None] {
            assert_eq!(target_gain(Never, s), 0.0);
        }
    }

    /// `game.json` freshness: never seen or older than 5 s means "no game state", so Auto plays.
    #[test]
    fn stale_game_state_means_always() {
        use crate::fileipc::GameSlot;
        let t0 = Instant::now();
        let walking = g(false, false, 100.0, 100.0);
        let mut slot = GameSlot::default();
        assert!(slot.fresh(t0, STALE_AFTER).is_none());
        slot.state = walking;
        slot.seen = Some(t0);
        let at = |secs: f32| slot.fresh(t0 + Duration::from_secs_f32(secs), STALE_AFTER);
        assert_eq!(target_gain(LocalAudio::Auto, at(1.0).as_ref()), 0.0, "fresh: gated off");
        assert_eq!(target_gain(LocalAudio::Auto, at(4.9).as_ref()), 0.0);
        assert_eq!(target_gain(LocalAudio::Auto, at(5.1).as_ref()), 1.0, "stale: plays always");
        assert_eq!(target_gain(LocalAudio::Auto, slot.fresh(t0 - Duration::from_secs(1), STALE_AFTER).as_ref()), 0.0, "a clock that went backwards is not stale");
    }

    fn sine(amp: f32, frames: usize, start: usize) -> Vec<f32> {
        (start..start + frames)
            .flat_map(|k| {
                let v = amp * (std::f32::consts::TAU * 1000.0 * (k % 48_000) as f32 / 48_000.0).sin();
                [v, v]
            })
            .collect()
    }

    /// No step in the output larger than the sine's own largest step (plus the gain slew's tiny share):
    /// gate close, gate open, volume change and a NaN target, over buffer boundaries of odd sizes.
    #[test]
    fn fades_have_no_clicks() {
        let amp = 0.5f32;
        let natural = amp * std::f32::consts::TAU * 1000.0 / 48_000.0; // 0.0654
        let mut f = Fader::new(1.0);
        let mut out = Vec::new();
        let mut pos = 0usize;
        // (target, frames) script, 1.0 -> 0.0 -> 1.0 -> 0.3 -> NaN -> 0.7
        for (target, frames) in [(1.0, 500), (0.0, 15_000), (1.0, 15_000), (0.3, 15_000), (f32::NAN, 15_000), (0.7, 15_000)] {
            let mut done = 0;
            while done < frames {
                let n = (frames - done).min(441); // device-sized, never a multiple of the fade
                let mut b = sine(amp, n, pos);
                f.process(target, &mut b);
                out.extend(b.chunks(2).map(|c| c[0]));
                pos += n;
                done += n;
            }
        }
        assert!(out.iter().all(|v| v.is_finite()));
        let max_step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(max_step <= natural + 2e-4, "step {max_step} vs natural {natural}");
        // The gain really ends where it was sent (0.7), after the NaN pushed it to 0 and back.
        assert!((f.gain() - 0.7).abs() < 1e-6);
    }

    #[test]
    fn a_full_fade_takes_about_10_ms_and_a_small_one_is_proportionally_shorter() {
        let mut f = Fader::new(0.0);
        let mut n = 0usize;
        let mut b = vec![1.0f32; 2]; // one frame per block
        while f.gain() < 1.0 && n < 10_000 {
            f.process(1.0, &mut b);
            n += 1;
        }
        let full = RENDER_RATE as usize / 100;
        assert!((full - 2..=full + 2).contains(&n), "{n} frames, want about {full} (10 ms)");
        let mut f = Fader::new(0.5);
        let mut n = 0usize;
        while f.gain() < 0.6 && n < 10_000 {
            f.process(0.6, &mut b);
            n += 1;
        }
        assert!((full / 10 - 2..=full / 10 + 2).contains(&n), "a 10% change takes about 1 ms, took {n} frames");
    }

    #[test]
    fn steady_gain_is_exact_and_closed_gate_is_silence() {
        let mut f = Fader::new(1.0);
        let mut b = sine(0.5, 480, 0);
        let want = b.clone();
        f.process(1.0, &mut b);
        assert_eq!(b, want, "gain 1 leaves the audio untouched");
        let mut f = Fader::new(0.0);
        f.process(0.0, &mut b);
        assert!(b.iter().all(|&v| v == 0.0));
        let mut f = Fader::new(0.25);
        let mut b = vec![0.8f32; 8];
        f.process(0.25, &mut b);
        assert!(b.iter().all(|&v| (v - 0.2).abs() < 1e-7));
    }

    fn stream() -> StreamHandle {
        StreamServer::start(StreamConfig { mp3_kbps: 0, ..Default::default() }).unwrap()
    }

    /// The real callback chain without a device: a closed gate keeps consuming the pipeline (the buffer
    /// does not grow, no underrun, audio is dropped), and opening it fades in the music that is playing now.
    #[test]
    fn closed_gate_keeps_consuming_and_open_gate_fades_in() {
        let h = stream();
        let shared = LocalShared::new(LocalAudio::Auto);
        let probe = h.open_local(LOCAL_TARGET_MS);
        // A second source would replace the first; build the callback from this one and read stats from it
        // through the shared pipeline instead.
        let stats_src = probe;
        let mut fill = make_fill(h.open_local(LOCAL_TARGET_MS), shared.clone());
        drop(stats_src); // dropped source must not detach the newer one
        let mut out = vec![0.0f32; 960];
        let mut pushed = 0usize;
        let push_10ms = |pushed: &mut usize| {
            let pcm: Vec<i16> = (*pushed..*pushed + 480)
                .flat_map(|k| {
                    let v = (12000.0 * (std::f32::consts::TAU * 1000.0 * (k % 48_000) as f32 / 48_000.0).sin()) as i16;
                    [v, v]
                })
                .collect();
            *pushed += 480;
            h.push(&pcm, 48_000, 2);
        };
        // Gate closed for 2 s of real-time-like flow.
        shared.target_bits.store(0f32.to_bits(), Relaxed);
        let mut peak = 0.0f32;
        for _ in 0..200 {
            push_10ms(&mut pushed);
            fill(&mut out);
            peak = peak.max(out.iter().fold(0.0, |m, v| m.max(v.abs())));
        }
        assert_eq!(peak, 0.0, "closed gate is silent");
        // Open it: the pipeline has been playing all along, so sound starts at once, ramping up.
        shared.target_bits.store(1.0f32.to_bits(), Relaxed);
        let mut first = Vec::new();
        for _ in 0..40 {
            push_10ms(&mut pushed);
            fill(&mut out);
            first.extend(out.chunks(2).map(|c| c[0]));
        }
        // the first 1 ms of a 10 ms fade: at most a tenth of the level
        let early = first[..48].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let late = first[first.len() - 480..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(early < 0.2 * late, "fade-in starts quiet: {early} vs {late}");
        assert!((late - 12000.0 / 32768.0).abs() < 0.02, "and reaches the full level: {late}");
        let step = first.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(step < 12000.0 / 32768.0 * std::f32::consts::TAU / 48.0 + 1e-3, "no click: step {step}");
    }

    #[test]
    fn mode_and_playout_bookkeeping() {
        let s = LocalShared::new(LocalAudio::Never);
        assert_eq!(s.mode(), LocalAudio::Never);
        s.set_mode(LocalAudio::Always);
        assert_eq!(s.mode(), LocalAudio::Always);
        let a = AutoPlayout::new(false);
        assert!(a.applied().is_none() && !a.user_set());
        assert!(!a.observe_engine_value(300), "a value we never set is the user's");
        assert!(a.user_set());
        let a = AutoPlayout::new(false);
        a.applied.store(143, Relaxed);
        assert!(a.observe_engine_value(143) && !a.user_set());
        assert!(AutoPlayout::new(true).user_set());
    }

    /// The control thread with the real output device, but nothing is ever pushed, so only silence is written.
    /// Needs a render device: `AIRLINK_RENDER_TEST=1 cargo test -p airlink-app --lib -- --ignored runner_with_device`.
    #[test]
    #[ignore]
    fn runner_with_device_silence_only() {
        if std::env::var("AIRLINK_RENDER_TEST").is_err() {
            eprintln!("skipped: set AIRLINK_RENDER_TEST=1");
            return;
        }
        let shared = LocalShared::new(LocalAudio::Auto);
        let auto = AutoPlayout::new(false);
        let set = Arc::new(Mutex::new(Vec::new()));
        let s2 = set.clone();
        let r = Runner::start(Deps {
            shared: shared.clone(),
            stream: stream(),
            game: Arc::new(|| None),
            set_playout: Arc::new(move |ms| s2.lock().unwrap().push(ms)),
            auto: auto.clone(),
        })
        .unwrap();
        let t0 = Instant::now();
        while shared.info().latency_ms.is_none() && t0.elapsed() < Duration::from_secs(6) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let i = shared.info();
        eprintln!("{i:?} playout calls {:?}", set.lock().unwrap());
        assert!(i.latency_ms.is_some_and(|l| l > 0.0), "{i:?}");
        assert_eq!(shared.target(), 1.0, "no game state: plays always");
        assert!(set.lock().unwrap().first().is_some_and(|&ms| ms >= LOCAL_TARGET_MS as i32), "playout_ms follows the latency");
        shared.set_mode(LocalAudio::Never);
        let t0 = Instant::now();
        while shared.info().latency_ms.is_some() && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(shared.info().latency_ms.is_none(), "never closes the device");
        assert_eq!(set.lock().unwrap().last(), Some(&0), "and playout goes back to 0");
        r.stop();
    }

    #[test]
    fn status_lines_say_why() {
        let in_car = g(true, true, 100.0, 100.0);
        let walking = g(false, false, 100.0, 100.0);
        assert!(status_text(LocalAudio::Never, None, 0.0, None, None).starts_with("Off"));
        assert!(status_text(LocalAudio::Auto, None, 1.0, Some(false), None).contains("No audio output"));
        assert!(status_text(LocalAudio::Auto, Some(&walking), 0.0, Some(true), Some(30.0)).contains("waiting for the game"));
        assert!(status_text(LocalAudio::Auto, Some(&in_car), 1.0, Some(true), Some(30.0)).contains("in a vehicle"));
        let on_foot = gp(true, true, 100.0, 100.0);
        assert!(status_text(LocalAudio::Auto, Some(&on_foot), 1.0, Some(true), Some(30.0)).contains("pocket radio"));
        assert!(status_text(LocalAudio::Auto, Some(&gp(false, false, 100.0, 100.0)), 0.0, Some(true), None).contains("pocket radio"));
        assert!(status_text(LocalAudio::Auto, None, 1.0, Some(true), None).contains("plays always"));
        assert!(status_text(LocalAudio::Always, Some(&in_car), 0.0, Some(true), None).contains("volume is 0"));
    }

    fn rms_db(b: &[f32]) -> f32 {
        10.0 * (b.iter().map(|v| v * v).sum::<f32>() / b.len() as f32).max(1e-12).log10()
    }

    #[test]
    fn boost_raises_and_lowers_and_the_limiter_stops_clipping() {
        let mut lv = Leveler::new(48_000);
        // Settle the boost slew (60 dB/s) with 1 s of quiet tone.
        let mut quiet = sine(0.1, 48_000, 0);
        lv.process(6.0, false, &mut quiet);
        let mut b = sine(0.1, 4_800, 48_000);
        let before = rms_db(&b);
        lv.process(6.0, false, &mut b);
        assert!((rms_db(&b) - before - 6.0).abs() < 0.3, "+6 dB: {:.2} -> {:.2}", before, rms_db(&b));
        let mut lv = Leveler::new(48_000);
        let mut warm = sine(0.5, 48_000, 0);
        lv.process(-6.0, false, &mut warm);
        let mut b = sine(0.5, 4_800, 48_000);
        let before = rms_db(&b);
        lv.process(-6.0, false, &mut b);
        assert!((rms_db(&b) - before + 6.0).abs() < 0.3, "-6 dB");
        // +12 dB on a loud song: never over the limit (no clipping).
        let mut lv = Leveler::new(48_000);
        for k in 0..20 {
            let mut b = sine(0.9, 4_800, k * 4_800);
            lv.process(12.0, false, &mut b);
            assert!(b.iter().all(|v| v.abs() <= 0.951), "limited");
        }
        // Garbage settings are safe.
        let mut b = sine(0.5, 480, 0);
        Leveler::new(48_000).process(f32::NAN, false, &mut b);
        assert!(b.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn auto_level_evens_out_quiet_and_loud_songs_but_leaves_silence_alone() {
        let settle = |amp: f32| {
            let mut lv = Leveler::new(48_000);
            let mut out = Vec::new();
            for k in 0..200 {
                // 20 s
                let mut b = sine(amp, 4_800, k * 4_800);
                lv.process(0.0, true, &mut b);
                out = b;
            }
            (rms_db(&out), lv.auto_db())
        };
        let (quiet, qdb) = settle(0.05);
        let (loud, ldb) = settle(0.5);
        assert!(qdb > 6.0 && ldb < 0.0, "quiet raised ({qdb:.1} dB), loud lowered ({ldb:.1} dB)");
        assert!((quiet - loud).abs() < 21.0 - 6.0, "the 20 dB gap shrinks: {quiet:.1} vs {loud:.1}");
        // Silence: no gain change.
        let mut lv = Leveler::new(48_000);
        let mut z = vec![0.0f32; 96_000];
        lv.process(0.0, true, &mut z);
        assert_eq!(lv.auto_db(), 0.0);
    }

    #[test]
    fn shared_boost_is_clamped() {
        let s = LocalShared::new(LocalAudio::Auto);
        s.set_boost_db(40.0);
        assert_eq!(s.boost_db(), BOOST_MAX_DB);
        s.set_boost_db(f32::NAN);
        assert_eq!(s.boost_db(), 0.0);
        s.set_auto_level(true);
        assert!(s.auto_level());
    }
}