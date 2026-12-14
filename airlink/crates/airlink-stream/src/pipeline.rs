//! Audio path without threads or wall clock: push -> resample -> jitter buffer -> pull, with the
//! clock-drift controller closing the loop between the buffer fill and the resampler ratio.
//! The clock thread calls [`Pipeline::pull`] once per tick; tests call it in simulated time.

use crate::OUT_RATE;
use crate::drift::Drift;
use crate::jitter::Jitter;
use crate::resample::Resampler;

const MAX_PUSH_FRAMES: usize = 8192;
/// No audio pushed for this long: forget the drift estimate (the sender paused or went away).
const IDLE_RESET_FRAMES: u64 = 2 * OUT_RATE as u64;

pub(crate) struct Pipeline {
    pub jitter: Jitter,
    pub drift: Drift,
    resampler: Option<(u32, Resampler)>,
    pub active: bool,
    scratch: Vec<i16>,
    out: Vec<i16>,
    frames_since_push: u64,
}

impl Pipeline {
    pub fn new(target_frames: usize, max_frames: usize) -> Self {
        let jitter = Jitter::new(target_frames, max_frames);
        Self {
            drift: Drift::new(OUT_RATE, jitter.target_frames()),
            jitter,
            resampler: None,
            active: true,
            scratch: Vec::new(),
            out: Vec::new(),
            frames_since_push: 0,
        }
    }

    /// Feed interleaved s16 PCM; unsupported channel counts and rates are ignored.
    pub fn push(&mut self, samples: &[i16], rate: u32, channels: u16) {
        if channels == 0 || channels > 2 || !self.active {
            return;
        }
        self.frames_since_push = 0;
        for chunk in samples.chunks(MAX_PUSH_FRAMES * channels as usize) {
            // Normalise to stereo.
            let stereo: &[i16] = if channels == 2 {
                chunk
            } else {
                self.scratch.clear();
                for &s in chunk {
                    self.scratch.extend([s, s]);
                }
                &self.scratch
            };
            // 48 kHz input goes through the resampler too (identity at 0 ppm): it is the knob
            // the drift controller turns.
            if self.resampler.as_ref().map(|(r, _)| *r) != Some(rate) {
                self.resampler = Resampler::new(rate, OUT_RATE).map(|mut r| {
                    r.set_ppm(self.drift.ppm());
                    (rate, r)
                });
            }
            let Some((_, rs)) = self.resampler.as_mut() else { return };
            self.out.clear();
            self.out.reserve(stereo.len() * 12 / 10 + 8);
            rs.process(stereo, &mut self.out);
            self.jitter.push(&self.out);
        }
    }

    /// Append exactly `frames` stereo frames to `out` (silence when inactive or starved).
    pub fn pull(&mut self, frames: usize, out: &mut Vec<i16>) {
        if !self.active {
            out.resize(out.len() + frames * 2, 0);
            return;
        }
        self.frames_since_push = self.frames_since_push.saturating_add(frames as u64);
        if self.frames_since_push > IDLE_RESET_FRAMES {
            self.reset_drift();
        }
        let was_playing = self.jitter.playing();
        if was_playing {
            let ppm = self.drift.update(self.jitter.frames(), frames);
            if let Some((_, rs)) = self.resampler.as_mut() {
                rs.set_ppm(ppm);
            }
        }
        self.jitter.pull(frames, out);
        if was_playing && !self.jitter.playing() {
            self.reset_drift(); // underrun: the fill history is meaningless now
        }
    }

    fn reset_drift(&mut self) {
        self.drift.reset();
        if let Some((_, rs)) = self.resampler.as_mut() {
            rs.set_ppm(0.0);
        }
    }

    /// Drop all buffered audio and the resampler state; wait for the target again.
    pub fn flush(&mut self) {
        self.jitter.clear();
        self.resampler = None;
        self.drift.reset();
    }

    pub fn set_active(&mut self, active: bool) {
        if self.active != active {
            self.active = active;
            self.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PKT: usize = 352; // input frames per AirPlay packet
    const TICK: usize = 480;
    const TARGET_MS: usize = 300;

    fn new_pipe() -> Pipeline {
        Pipeline::new(OUT_RATE as usize * TARGET_MS / 1000, OUT_RATE as usize * 4)
    }

    #[derive(Debug, Default)]
    struct Run {
        underruns: u64,
        overruns: u64,
        /// Fill deviation from the target in ms after `settle_s`.
        worst_dev_ms: f64,
        /// Largest |ppm| and the lowest ppm after settling.
        max_ppm: f64,
        min_ppm: f64,
        /// Mean of the smoothed fill minus the target after settling, in ms.
        mean_dev_ms: f64,
        final_ppm: f64,
    }

    /// Simulated time, no resampler: the sender produces `PKT` input frames per packet at its own
    /// clock (`sender_ppm` fast), packets arrive in clumps every `clump_ms` (0 = as they come), each also delayed by a random
    /// 0..`jitter_ms` (may reorder), and
    /// the resampler is modelled as ideal: it turns a packet into 352*48000/44100/(1+ppm) frames.
    fn simulate(sender_ppm: f64, seconds: u64, clump_ms: u64, jitter_ms: u64, settle_s: u64) -> Run {
        let mut p = new_pipe();
        let mut run = Run::default();
        let mut out = Vec::new();
        let pkt_s = PKT as f64 / (44100.0 * (1.0 + sender_ppm * 1e-6));
        let mut next_nominal = 0.0f64;
        let mut pending: Vec<f64> = Vec::new();
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut carry = 0.0f64;
        let block = vec![0i16; 2 * 1000];
        let ticks = seconds * 100;
        let mut dev_sum = 0.0;
        run.min_ppm = f64::MAX;
        run.max_ppm = f64::MIN;
        for t in 0..ticks {
            let now = t as f64 * 0.01;
            let visible = if clump_ms == 0 { now } else { (now / (clump_ms as f64 / 1000.0)).floor() * clump_ms as f64 / 1000.0 };
            while next_nominal <= now {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let delay = (rng % 1_000_000) as f64 / 1e6 * jitter_ms as f64 / 1000.0;
                pending.push(next_nominal + delay);
                next_nominal += pkt_s;
            }
            let before = pending.len();
            pending.retain(|&a| a > visible);
            for _ in 0..before - pending.len() {
                carry += PKT as f64 * 48000.0 / 44100.0 / (1.0 + p.drift.ppm() * 1e-6);
                let n = carry.floor();
                carry -= n;
                p.jitter.push(&block[..2 * n as usize]);
                p.frames_since_push = 0;
            }
            out.clear();
            p.pull(TICK, &mut out);
            if t >= settle_s * 100 {
                let dev = (p.jitter.frames() as f64 - p.jitter.target_frames() as f64) * 1000.0 / 48000.0;
                run.worst_dev_ms = run.worst_dev_ms.max(dev.abs());
                run.max_ppm = run.max_ppm.max(p.drift.ppm());
                run.min_ppm = run.min_ppm.min(p.drift.ppm());
                dev_sum += (p.drift.smoothed_frames() - p.jitter.target_frames() as f64) * 1000.0 / 48000.0;
            }
        }
        run.underruns = p.jitter.underruns;
        run.overruns = p.jitter.overruns;
        run.final_ppm = p.drift.ppm();
        run.mean_dev_ms = dev_sum / (ticks - settle_s * 100) as f64;
        run
    }

    #[test]
    fn three_hours_fast_sender() {
        let r = simulate(200.0, 3 * 3600, 0, 0, 1800);
        assert_eq!((r.underruns, r.overruns), (0, 0), "{r:?}");
        assert!(r.worst_dev_ms < 20.0, "{r:?}");
        assert!((r.final_ppm - 200.0).abs() < 15.0, "{r:?}");
    }

    #[test]
    fn three_hours_slow_sender() {
        let r = simulate(-200.0, 3 * 3600, 0, 0, 1800);
        assert_eq!((r.underruns, r.overruns), (0, 0), "{r:?}");
        assert!(r.worst_dev_ms < 20.0, "{r:?}");
        assert!((r.final_ppm + 200.0).abs() < 15.0, "{r:?}");
    }

    #[test]
    fn bursty_arrival_does_not_oscillate() {
        // (clump ms, random delay ms): packets in clumps of 120 ms, and each packet randomly late by
        // up to 120 ms (a bad Wi-Fi); sender at +100 ppm. The 300 ms buffer cannot absorb much more.
        for (clump, jitter, flat_ppm) in [(120, 0, 10.0), (0, 120, 50.0), (60, 60, 50.0)] {
            let r = simulate(100.0, 3600, clump, jitter, 1200);
            let what = format!("clump {clump} jitter {jitter}: {r:?}");
            assert_eq!((r.underruns, r.overruns), (0, 0), "{what}");
            assert!((r.final_ppm - 100.0).abs() < flat_ppm, "{what}");
            // After settling the correction stays flat: peak-to-peak under 10 ppm (0.017 cent) for
            // clumps and under 50 ppm (0.09 cent, a slow wander) for random jitter.
            assert!(r.max_ppm - r.min_ppm < flat_ppm, "{what}");
            assert!(r.mean_dev_ms.abs() < 15.0, "{what}");
        }
        // Zero drift: stays at zero within a few ppm.
        let r = simulate(0.0, 3600, 120, 0, 1800);
        assert!(r.max_ppm.abs() < 6.0 && r.min_ppm.abs() < 6.0, "{r:?}");
    }

    #[test]
    fn long_gap_resets_controller() {
        let mut p = new_pipe();
        let block = vec![0i16; 2 * 48000];
        let mut out = Vec::new();
        p.jitter.push(&block[..2 * 24000]);
        for _ in 0..30_000 {
            // Keep it too full for a while so the controller moves.
            p.jitter.push(&block[..2 * 482]);
            p.frames_since_push = 0;
            p.pull(TICK, &mut out);
            out.clear();
        }
        assert!(p.drift.ppm() > 1.0);
        // The sender goes silent; after the idle limit (and the resulting underrun) it is back at 0.
        for _ in 0..1000 {
            p.pull(TICK, &mut out);
            out.clear();
        }
        assert_eq!(p.drift.ppm(), 0.0);
        assert!(!p.jitter.playing());
    }

    #[test]
    fn flush_and_deactivate_reset() {
        let mut p = new_pipe();
        let block = vec![0i16; 2 * 20000];
        let mut out = Vec::new();
        p.jitter.push(&block);
        for _ in 0..20_000 {
            p.jitter.push(&block[..2 * 490]);
            p.frames_since_push = 0;
            p.pull(TICK, &mut out);
            out.clear();
        }
        assert!(p.drift.ppm() > 1.0, "{}", p.drift.ppm());
        p.flush();
        assert_eq!(p.drift.ppm(), 0.0);
        assert_eq!(p.drift.smoothed_frames(), 0.0);
        assert_eq!(p.jitter.frames(), 0);
        p.jitter.push(&block);
        for _ in 0..20_000 {
            p.jitter.push(&block[..2 * 490]);
            p.frames_since_push = 0;
            p.pull(TICK, &mut out);
            out.clear();
        }
        assert!(p.drift.ppm() > 1.0);
        p.set_active(false);
        assert_eq!(p.drift.ppm(), 0.0);
    }

    fn tone(n: usize, rate: f64) -> Vec<i16> {
        (0..n)
            .flat_map(|k| {
                let s = (10000.0 * (2.0 * std::f64::consts::PI * 1000.0 * k as f64 / rate).sin()) as i16;
                [s, s]
            })
            .collect()
    }

    /// Real resampler end to end (short, simulated time): sender +200 ppm, tone, 44.1 and 48 kHz.
    /// The output must have no jump larger than the tone's own largest sample step.
    #[test]
    fn real_audio_path_is_continuous() {
        for (rate, ppm) in [(44100u32, 200.0f64), (44100, -200.0), (48000, 200.0), (48000, -200.0)] {
            let mut p = new_pipe();
            let pkt = PKT * rate as usize / 44100;
            let input = tone(rate as usize * 60, rate as f64);
            let mut out = Vec::new();
            let mut sent = 0usize;
            let mut sender_frames = 0.0f64;
            for t in 0..(40 * 100) {
                sender_frames += rate as f64 * (1.0 + ppm * 1e-6) * 0.01;
                while sent + pkt <= sender_frames as usize {
                    p.push(&input[sent * 2..(sent + pkt) * 2], rate, 2);
                    sent += pkt;
                }
                p.pull(TICK, &mut out);
                let _ = t;
            }
            assert_eq!(p.jitter.underruns, 0);
            let left: Vec<i32> = out.chunks(2).map(|f| f[0] as i32).collect();
            let first = left.iter().position(|&v| v != 0).unwrap();
            let (at, max_step) = left[first + 100..].windows(2).map(|w| (w[1] - w[0]).abs()).enumerate().max_by_key(|&(_, d)| d).unwrap();
            eprintln!("rate {rate} ppm {ppm}: max step {max_step} at {at} of {}", left.len() - first);
            // 10000 * 2*pi*1000/48000 = 1309
            assert!(max_step <= 1315, "rate {rate} ppm {ppm}: step {max_step}");
        }
    }

    #[test]
    fn mono_and_bad_input_are_safe() {
        let mut p = new_pipe();
        p.push(&[1, 2, 3], 44100, 1);
        p.push(&[1, 2, 3], 44100, 0);
        p.push(&[1, 2, 3], 44100, 3);
        p.push(&[1, 2, 3], 0, 2);
        p.push(&[1, 2, 3], 44101, 2);
        p.push(&[], 44100, 2);
        let mut out = Vec::new();
        p.pull(480, &mut out);
        assert_eq!(out.len(), 960);
    }
}
