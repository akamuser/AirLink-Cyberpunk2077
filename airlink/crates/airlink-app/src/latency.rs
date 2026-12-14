//! Stream delay measurement (`airlink-latency`): marker, detector, timing, statistics.
//!
//! The tool pushes a short chirp into the local stream at known times, captures the
//! game's audio, finds the chirp again by cross-correlation and reports
//! `heard time - push time`. That number is the `playoutDelay` of HANDOFF 3.6.
//!
//! Everything here is pure or takes the clock as an argument so it can be tested
//! offline; the console tool lives in `bin/airlink-latency.rs`.

use airlink_stream::StreamHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Sample rate of the stream and of the capture.
pub const RATE: u32 = 48_000;
/// Samples per producer tick (10 ms).
const TICK: usize = 480;

/// The marker: a 250 ms linear chirp 400 Hz to 4 kHz with a Hann envelope,
/// peak amplitude 0.12 (about -18 dBFS). A chirp has a sharp correlation peak and
/// survives MP3 coding, the game's mixer and moderate noise.
pub fn marker() -> Vec<f32> {
    let n = (RATE as usize) / 4;
    let (f0, f1) = (400.0f64, 4000.0f64);
    let dur = n as f64 / RATE as f64;
    (0..n)
        .map(|i| {
            let t = i as f64 / RATE as f64;
            let phase = 2.0 * std::f64::consts::PI * (f0 * t + (f1 - f0) * t * t / (2.0 * dur));
            let env = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n as f64 - 1.0)).cos();
            (0.12 * env * phase.sin()) as f32
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Cross-correlation

#[derive(Clone, Copy)]
struct C {
    re: f64,
    im: f64,
}

/// In-place iterative radix-2 FFT; `a.len()` must be a power of two.
fn fft(a: &mut [C], inverse: bool) {
    let n = a.len();
    debug_assert!(n.is_power_of_two());
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            a.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = 2.0 * std::f64::consts::PI / len as f64 * if inverse { 1.0 } else { -1.0 };
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let u = a[start + k];
                let v = a[start + k + len / 2];
                let t = C { re: v.re * cr - v.im * ci, im: v.re * ci + v.im * cr };
                a[start + k] = C { re: u.re + t.re, im: u.im + t.im };
                a[start + k + len / 2] = C { re: u.re - t.re, im: u.im - t.im };
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
        }
        len <<= 1;
    }
    if inverse {
        for v in a.iter_mut() {
            v.re /= n as f64;
            v.im /= n as f64;
        }
    }
}

/// Result of [`find_marker`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Detection {
    /// Index of the template's first sample in the searched signal (fractional, parabolic refinement).
    pub pos: f64,
    /// Normalised correlation at the peak, 0..1 (1 = a perfect scaled copy).
    pub score: f64,
}

/// Finds `template` in `signal` by normalised cross-correlation (FFT based).
///
/// Returns `None` when the signal is shorter than the template, or when the best
/// match is weak: `score < min_score`, or the peak is not clearly above the typical
/// correlation level in the window (peak must be at least 4 times the median).
pub fn find_marker(signal: &[f32], template: &[f32], min_score: f64) -> Option<Detection> {
    let (n, m) = (signal.len(), template.len());
    if m == 0 || n < m {
        return None;
    }
    let size = (n + m).next_power_of_two();
    let mut x = vec![C { re: 0.0, im: 0.0 }; size];
    let mut t = vec![C { re: 0.0, im: 0.0 }; size];
    for (d, s) in x.iter_mut().zip(signal) {
        d.re = *s as f64;
    }
    for (d, s) in t.iter_mut().zip(template) {
        d.re = *s as f64;
    }
    fft(&mut x, false);
    fft(&mut t, false);
    for (a, b) in x.iter_mut().zip(&t) {
        // x * conj(t)
        let re = a.re * b.re + a.im * b.im;
        let im = a.im * b.re - a.re * b.im;
        *a = C { re, im };
    }
    fft(&mut x, true);
    // Local energy of the signal under the template at each lag.
    let mut pre = vec![0.0f64; n + 1];
    for i in 0..n {
        pre[i + 1] = pre[i] + (signal[i] as f64) * (signal[i] as f64);
    }
    let tnorm = template.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>().sqrt();
    if tnorm <= 0.0 {
        return None;
    }
    let lags = n - m + 1;
    let mut score = Vec::with_capacity(lags);
    for k in 0..lags {
        let e = (pre[k + m] - pre[k]).max(0.0).sqrt();
        // Floor on the energy: digital silence must not produce huge ratios.
        let denom = tnorm * e.max(1e-4 * tnorm);
        score.push(x[k].re / denom);
    }
    let (best, &peak) = score.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    if peak < min_score {
        return None;
    }
    let mut abs: Vec<f64> = score.iter().map(|v| v.abs()).collect();
    let mid = abs.len() / 2;
    let median = *abs.select_nth_unstable_by(mid, |a, b| a.total_cmp(b)).1;
    if peak < 4.0 * median {
        return None;
    }
    let mut pos = best as f64;
    if best > 0 && best + 1 < lags {
        let (a, b, c) = (score[best - 1], score[best], score[best + 1]);
        let d = a - 2.0 * b + c;
        if d.abs() > 1e-12 {
            pos += (0.5 * (a - c) / d).clamp(-0.5, 0.5);
        }
    }
    Some(Detection { pos, score: peak.min(1.0) })
}

// ---------------------------------------------------------------------------
// Capture log: sample clock to wall clock

/// Records the captured audio (mono) and maps sample indexes to wall-clock time.
///
/// WASAPI packets carry no timestamps here, only arrival times. For every packet
/// `arrival - end_frame / rate` is an upper bound for the time the first captured
/// frame was recorded (a packet cannot arrive before its last frame exists), so
/// the smallest value seen is the best estimate. Sample `i` happened at
/// `base + offset + i / rate`. The estimate is at most the smallest delivery
/// latency too late (a few ms), which makes delays read slightly long.
pub struct CaptureLog {
    base: Instant,
    rate: u32,
    mono: Vec<f32>,
    frames: u64,
    offset_s: f64,
    last_arrival_s: Option<f64>,
    max_frames: usize,
}

impl CaptureLog {
    /// `max_secs` caps memory; frames beyond it are counted but not stored.
    pub fn new(base: Instant, rate: u32, max_secs: u32) -> Self {
        Self { base, rate, mono: Vec::new(), frames: 0, offset_s: f64::INFINITY, last_arrival_s: None, max_frames: rate as usize * max_secs as usize }
    }

    /// Feed one capture packet (interleaved) that arrived at `now`.
    pub fn on_packet(&mut self, now: Instant, interleaved: &[f32], channels: u16) {
        let ch = channels.max(1) as usize;
        let arrival = now.saturating_duration_since(self.base).as_secs_f64();
        // A device that delivers nothing while silent (system loopback does) would shift
        // the sample clock: fill such a gap with silence so sample time stays wall time.
        let dur = (interleaved.len() / ch) as f64 / self.rate as f64;
        if let Some(last) = self.last_arrival_s {
            let gap = arrival - last - dur;
            if gap > 0.08 {
                let pad = (gap * self.rate as f64) as usize;
                let room = self.max_frames.saturating_sub(self.mono.len());
                self.mono.resize(self.mono.len() + pad.min(room), 0.0);
                self.frames += pad as u64;
            }
        }
        self.last_arrival_s = Some(arrival);
        for f in interleaved.chunks_exact(ch) {
            if self.mono.len() < self.max_frames {
                self.mono.push(f.iter().sum::<f32>() / ch as f32);
            }
            self.frames += 1;
        }
        let o = arrival - self.frames as f64 / self.rate as f64;
        if o < self.offset_s {
            self.offset_s = o;
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Seconds after `base` at which captured frame `i` (fractional) was recorded.
    pub fn time_of(&self, i: f64) -> Option<f64> {
        self.offset_s.is_finite().then(|| self.offset_s + i / self.rate as f64)
    }

    pub fn samples(&self) -> &[f32] {
        &self.mono
    }
}

// ---------------------------------------------------------------------------
// Producer

/// Timing of one measurement run.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    /// Number of markers.
    pub rounds: u32,
    /// Seconds between markers.
    pub gap_secs: f64,
    /// Silence before the first marker, counted from the moment a client is connected.
    pub lead_secs: f64,
    /// Time to keep the stream running after the last marker (so it can arrive).
    pub tail_secs: f64,
    /// How long to wait for a player to connect to the stream.
    pub connect_timeout: Duration,
}

impl Default for Params {
    fn default() -> Self {
        // The gap bounds the largest measurable delay (see `analyse`); FMOD's network
        // buffer is expected at 1-3 s, so 6 s leaves room.
        Self { rounds: 8, gap_secs: 6.0, lead_secs: 4.0, tail_secs: 6.0, connect_timeout: Duration::from_secs(180) }
    }
}

/// Real-time producer: pushes silence into the stream, and after a client connects,
/// `rounds` markers `gap_secs` apart. Returns the instant each marker's first sample
/// was handed to the stream. Blocks for the whole run; `stop` aborts it.
///
/// `progress` gets short status lines.
pub fn run_producer(
    h: &StreamHandle,
    p: &Params,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(&str),
) -> Result<Vec<Instant>, String> {
    let mark: Vec<i16> = marker().iter().flat_map(|&v| [(v * 32767.0) as i16; 2]).collect();
    let silence = vec![0i16; TICK * 2];
    let t0 = Instant::now();
    let mut ticks: u64 = 0;
    let pace = |ticks: &mut u64| {
        *ticks += 1;
        let due = t0 + Duration::from_millis(*ticks * 10);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    };
    // Phase 1: silence until a player connects.
    progress("waiting for the game to connect to the stream (tune to the AirLink station in a car)");
    let deadline = Instant::now() + p.connect_timeout;
    while h.stats().clients == 0 {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        if Instant::now() > deadline {
            return Err(format!("nothing connected to the stream within {} s", p.connect_timeout.as_secs()));
        }
        h.push(&silence, RATE, 2);
        pace(&mut ticks);
    }
    progress("game connected; letting the player buffer settle");
    let lead = (p.lead_secs * 100.0).round() as u64;
    let gap = ((p.gap_secs * 100.0).round() as u64).max(mark.len() as u64 / 2 / TICK as u64 + 1);
    let tail = (p.tail_secs * 100.0).round() as u64;
    let mut pushed = Vec::new();
    let total = lead + gap * p.rounds.saturating_sub(1) as u64 + tail + (mark.len() / 2 / TICK) as u64;
    let start_tick = ticks;
    let mark_ticks = mark.len() / 2 / TICK; // marker is a whole number of ticks (12000 = 25 * 480)
    let mut next_round = 0u32;
    while ticks - start_tick < total {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        let rel = ticks - start_tick;
        let marker_start = lead + gap * next_round as u64;
        if next_round < p.rounds && rel >= marker_start {
            let now = Instant::now();
            h.push(&mark[..TICK * 2], RATE, 2);
            pushed.push(now);
            progress(&format!("marker {}/{} sent", next_round + 1, p.rounds));
            next_round += 1;
            // Rest of the marker, one tick at a time, same pacing.
            for k in 1..mark_ticks {
                pace(&mut ticks);
                h.push(&mark[k * TICK * 2..(k + 1) * TICK * 2], RATE, 2);
            }
        } else {
            h.push(&silence, RATE, 2);
        }
        pace(&mut ticks);
    }
    Ok(pushed)
}

// ---------------------------------------------------------------------------
// Analysis

/// One marker round.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Round {
    pub delay_ms: Option<f64>,
    pub score: f64,
}

/// Looks for each marker in the capture within `[push, push + window]` and returns the delays.
///
/// A round's window also ends one marker length before the next push, so a round
/// can never lock onto a neighbouring (identical) marker. The largest measurable
/// delay is therefore about `gap - 0.25 s`; a longer one is reported as not heard.
pub fn analyse(log: &CaptureLog, pushes: &[Instant], window: Duration, min_score: f64) -> Vec<Round> {
    let tpl = marker();
    let rate = RATE as f64;
    let marker_s = tpl.len() as f64 / rate;
    pushes
        .iter()
        .enumerate()
        .map(|(k, &pt)| {
            let window_s = match pushes.get(k + 1) {
                Some(&next) => window.as_secs_f64().min(next.saturating_duration_since(pt).as_secs_f64() - marker_s),
                None => window.as_secs_f64(),
            };
            let miss = Round { delay_ms: None, score: 0.0 };
            let (Some(t_zero), push_s) = (log.time_of(0.0), pt.saturating_duration_since(log.base).as_secs_f64()) else {
                return miss;
            };
            // Search from slightly before the push (clock estimate error) to push + window.
            let from_s = (push_s - 0.05 - t_zero).max(0.0);
            let to_s = push_s + window_s + marker_s - t_zero;
            let (a, b) = ((from_s * rate) as usize, (to_s * rate).max(0.0) as usize);
            let sig = log.samples();
            if a >= sig.len() {
                return miss;
            }
            let b = b.min(sig.len());
            match find_marker(&sig[a..b], &tpl, min_score) {
                Some(d) => {
                    let heard = log.time_of(a as f64 + d.pos).unwrap_or(0.0);
                    Round { delay_ms: Some((heard - push_s) * 1000.0), score: d.score }
                }
                None => miss,
            }
        })
        .collect()
}

/// Median and spread of the detected delays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub median_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    /// Median absolute deviation.
    pub mad_ms: f64,
}

pub fn summarize(delays: &[f64]) -> Option<Summary> {
    let mut v: Vec<f64> = delays.iter().copied().filter(|d| d.is_finite()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let median = |s: &[f64]| {
        let n = s.len();
        if n % 2 == 1 { s[n / 2] } else { (s[n / 2 - 1] + s[n / 2]) / 2.0 }
    };
    let med = median(&v);
    let mut dev: Vec<f64> = v.iter().map(|x| (x - med).abs()).collect();
    dev.sort_by(|a, b| a.total_cmp(b));
    Some(Summary { count: v.len(), median_ms: med, min_ms: v[0], max_ms: v[v.len() - 1], mad_ms: median(&dev) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic noise in [-1, 1].
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0
        }
    }

    fn delayed(total: usize, at: usize, gain: f32, noise: f32) -> Vec<f32> {
        let mut rng = Lcg(7);
        let mut v: Vec<f32> = (0..total).map(|_| rng.next() * noise).collect();
        for (i, m) in marker().iter().enumerate() {
            if at + i < total {
                v[at + i] += m * gain;
            }
        }
        v
    }

    #[test]
    fn marker_is_whole_ticks_and_quiet() {
        let m = marker();
        assert_eq!(m.len() % TICK, 0);
        let peak = m.iter().fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(peak > 0.1 && peak <= 0.12 + 1e-6, "{peak}");
    }

    #[test]
    fn recovers_delay_within_10ms_clean_and_noisy() {
        // Delays from 0 to 3 s, including odd sample counts.
        for &d in &[0usize, 1, 480, 7_777, 24_001, 72_345, 144_000] {
            for &(gain, noise) in &[(1.0f32, 0.0f32), (0.5, 0.02), (0.25, 0.05)] {
                let sig = delayed(48_000 * 5, d, gain, noise);
                let det = find_marker(&sig, &marker(), 0.25).unwrap_or_else(|| panic!("no detection d={d} g={gain} n={noise}"));
                let err_ms = (det.pos - d as f64).abs() * 1000.0 / RATE as f64;
                assert!(err_ms < 1.0, "d={d} gain={gain} noise={noise}: error {err_ms} ms (limit 10)");
                assert!(det.score > 0.3, "{det:?}");
            }
        }
    }

    #[test]
    fn no_marker_in_noise_or_silence() {
        let mut rng = Lcg(99);
        let noise: Vec<f32> = (0..48_000 * 4).map(|_| rng.next() * 0.1).collect();
        assert_eq!(find_marker(&noise, &marker(), 0.25), None);
        assert_eq!(find_marker(&vec![0.0; 48_000 * 2], &marker(), 0.25), None);
        assert_eq!(find_marker(&[0.1; 100], &marker(), 0.25), None); // shorter than the template
        assert_eq!(find_marker(&noise, &[], 0.25), None);
        // A tone is not the chirp.
        let tone: Vec<f32> = (0..48_000 * 2).map(|i| 0.1 * (i as f32 * 0.13).sin()).collect();
        assert_eq!(find_marker(&tone, &marker(), 0.25), None);
    }

    #[test]
    fn capture_log_maps_samples_to_time_despite_jitter() {
        let base = Instant::now();
        let mut log = CaptureLog::new(base, RATE, 60);
        // True capture start is 120 ms after `base`; packets of 10 ms arrive 0..9 ms late (jitter).
        let sig = delayed(48_000 * 3, 48_000, 1.0, 0.0);
        let mut rng = Lcg(5);
        for (k, chunk) in sig.chunks(480).enumerate() {
            let end_s = 0.120 + ((k + 1) * 480) as f64 / RATE as f64;
            let late = (rng.next().abs() as f64) * 0.009;
            let stereo: Vec<f32> = chunk.iter().flat_map(|&s| [s, s]).collect();
            log.on_packet(base + Duration::from_secs_f64(end_s + late), &stereo, 2);
        }
        assert_eq!(log.frames(), 48_000 * 3);
        // The marker really starts at capture time 0.120 + 1.0 s.
        let det = find_marker(log.samples(), &marker(), 0.25).unwrap();
        let t = log.time_of(det.pos).unwrap();
        assert!((t - 1.120).abs() < 0.010, "marker time {t}");
    }

    #[test]
    fn silent_gaps_do_not_shift_the_sample_clock() {
        let base = Instant::now();
        let mut log = CaptureLog::new(base, RATE, 60);
        // Device delivers nothing between t=0.5 s and t=2.0 s (silence), then the marker at 2.3 s.
        let cap_start = 0.0;
        let total = delayed(48_000 * 4, (2.3 * 48_000.0) as usize, 0.8, 0.0);
        for (k, chunk) in total.chunks(480).enumerate() {
            let end_s = cap_start + ((k + 1) * 480) as f64 / RATE as f64;
            if end_s > 0.5 && end_s <= 2.0 {
                continue;
            }
            let stereo: Vec<f32> = chunk.iter().flat_map(|&s| [s, s]).collect();
            log.on_packet(base + Duration::from_secs_f64(end_s + 0.001), &stereo, 2);
        }
        let det = find_marker(log.samples(), &marker(), 0.25).unwrap();
        let t = log.time_of(det.pos).unwrap();
        assert!((t - 2.3).abs() < 0.015, "marker time {t}");
    }

    #[test]
    fn analyse_recovers_known_delay_with_clock_offset() {
        let base = Instant::now();
        let mut log = CaptureLog::new(base, RATE, 60);
        // Marker pushed at base+2.0 s, heard (in capture time) 0.730 s later; capture clock starts 0.3 s after base.
        let cap_start = 0.3;
        let heard_at = 2.0 + 0.730;
        let marker_at_sample = ((heard_at - cap_start) * RATE as f64) as usize;
        let sig = delayed(48_000 * 6, marker_at_sample, 0.6, 0.01);
        for (k, chunk) in sig.chunks(480).enumerate() {
            let end_s = cap_start + ((k + 1) * 480) as f64 / RATE as f64 + 0.002;
            let stereo: Vec<f32> = chunk.iter().flat_map(|&s| [s, s]).collect();
            log.on_packet(base + Duration::from_secs_f64(end_s), &stereo, 2);
        }
        let rounds = analyse(&log, &[base + Duration::from_secs(2), base + Duration::from_secs(5)], Duration::from_secs(4), 0.25);
        let d = rounds[0].delay_ms.expect("first marker found");
        assert!((d - 730.0).abs() < 10.0, "delay {d}");
        assert_eq!(rounds[1].delay_ms, None, "no second marker in the capture");
    }

    #[test]
    fn a_round_never_locks_onto_the_next_louder_marker() {
        let base = Instant::now();
        let mut log = CaptureLog::new(base, RATE, 60);
        // Markers pushed at 2.0 s and 3.5 s, both heard 0.730 s later; the second is much louder.
        let at = |t: f64| (t * RATE as f64) as usize;
        let quiet = delayed(48_000 * 7, at(2.73), 0.3, 0.01);
        let loud = delayed(48_000 * 7, at(4.23), 1.0, 0.0);
        let sig: Vec<f32> = quiet.iter().zip(&loud).map(|(a, b)| a + b).collect();
        for (k, chunk) in sig.chunks(480).enumerate() {
            let end_s = ((k + 1) * 480) as f64 / RATE as f64 + 0.002;
            let stereo: Vec<f32> = chunk.iter().flat_map(|&s| [s, s]).collect();
            log.on_packet(base + Duration::from_secs_f64(end_s), &stereo, 2);
        }
        let pushes = [base + Duration::from_secs(2), base + Duration::from_millis(3500)];
        let rounds = analyse(&log, &pushes, Duration::from_secs(8), 0.25);
        for r in &rounds {
            let d = r.delay_ms.expect("both markers found");
            assert!((d - 730.0).abs() < 10.0, "delay {d} (a round matched the wrong marker)");
        }
    }

    #[test]
    fn summary_median_and_spread() {
        assert_eq!(summarize(&[]), None);
        assert_eq!(summarize(&[f64::NAN]), None);
        let s = summarize(&[100.0, 110.0, 90.0, 105.0, 400.0]).unwrap();
        assert_eq!((s.count, s.median_ms, s.min_ms, s.max_ms), (5, 105.0, 90.0, 400.0));
        assert_eq!(s.mad_ms, 5.0);
        assert_eq!(summarize(&[10.0, 20.0]).unwrap().median_ms, 15.0);
    }
}
