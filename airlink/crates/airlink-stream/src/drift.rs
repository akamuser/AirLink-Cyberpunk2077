//! Clock-drift controller (pure logic, no threads, no clock).
//!
//! The sender's clock differs from ours by up to a few hundred ppm, so the jitter buffer would slowly
//! fill or drain. Once per clock tick this controller sees the buffer fill and returns a ratio
//! correction in ppm for the resampler (positive = consume input faster = buffer drains).
//!
//! Chain: fill -> two cascaded one-pole low-pass filters (8 s each) (ignore packet burstiness) -> error against
//! the target, clamped -> PI -> clamp to +-[`MAX_PPM`] -> slew limit.
//!
//! Tuning. The buffer is an integrator: 1 ppm moves the fill by 0.001 ms per second. With error `e`
//! in ms the closed loop is `e'' + 0.001*Kp*e' + 0.001*Ki*e = 0`: natural frequency
//! `wn = sqrt(0.001*Ki)` and damping `zeta = 0.001*Kp / (2*wn)`. We use `Ki = 0.1` ppm/(ms*s) and
//! `Kp = 10` ppm/ms: `wn = 0.01` rad/s (settling in a few minutes) and `zeta = 0.5`. A 200 ppm
//! sender offset then moves the fill by under 10 ms before the loop has caught it. The smoothing
//! (two 8 s stages) adds about 9 degrees of phase lag at `wn` and flattens packet clumps and
//! random network jitter; a low Kp keeps what is left of that noise out of the pitch.

/// Hard limit of the correction.
pub(crate) const MAX_PPM: f64 = 500.0;
/// Fastest change of the correction: 20 ppm per second (0.03 cent/s, far below audibility).
const SLEW_PPM_PER_S: f64 = 20.0;
const KP: f64 = 10.0;
const KI: f64 = 0.1;
/// Time constant of each of the two smoothing stages.
const TAU_S: f64 = 8.0;
/// The error the PI sees is limited to this many ms, so a burst or gap cannot wind it up.
const MAX_ERR_MS: f64 = 30.0;

pub(crate) struct Drift {
    rate: f64,
    target_frames: f64,
    stage1: f64,
    stage2: f64,
    primed: bool,
    integ: f64,
    ppm: f64,
}

impl Drift {
    /// `rate` is the output rate in Hz (frames per second), `target_frames` the fill to hold.
    pub fn new(rate: u32, target_frames: usize) -> Self {
        Self {
            rate: rate.max(1) as f64,
            target_frames: target_frames as f64,
            stage1: 0.0,
            stage2: 0.0,
            primed: false,
            integ: 0.0,
            ppm: 0.0,
        }
    }

    /// Back to "no correction, no history" (new session, flush, rebuffering, long silence).
    pub fn reset(&mut self) {
        self.stage1 = 0.0;
        self.stage2 = 0.0;
        self.primed = false;
        self.integ = 0.0;
        self.ppm = 0.0;
    }

    /// Current correction in ppm (always finite, within +-[`MAX_PPM`]).
    pub fn ppm(&self) -> f64 {
        self.ppm
    }

    /// Smoothed fill in frames (0 before the first update).
    #[cfg(test)]
    pub fn smoothed_frames(&self) -> f64 {
        self.stage2
    }

    /// Feed the fill (frames) seen at a tick of `dt_frames` frames; returns the new correction.
    pub fn update(&mut self, fill_frames: usize, dt_frames: usize) -> f64 {
        let dt = dt_frames as f64 / self.rate;
        let fill = fill_frames as f64;
        if !(dt > 0.0 && dt.is_finite() && fill.is_finite()) {
            return self.ppm;
        }
        if !self.primed {
            self.stage1 = fill;
            self.stage2 = fill;
            self.primed = true;
        }
        let alpha = 1.0 - (-dt / TAU_S).exp();
        self.stage1 += alpha * (fill - self.stage1);
        self.stage2 += alpha * (self.stage1 - self.stage2);
        let err_ms = ((self.stage2 - self.target_frames) * 1000.0 / self.rate).clamp(-MAX_ERR_MS, MAX_ERR_MS);
        self.integ = (self.integ + KI * err_ms * dt).clamp(-MAX_PPM, MAX_PPM);
        let want = (KP * err_ms + self.integ).clamp(-MAX_PPM, MAX_PPM);
        let max_step = SLEW_PPM_PER_S * dt;
        self.ppm = (self.ppm + (want - self.ppm).clamp(-max_step, max_step)).clamp(-MAX_PPM, MAX_PPM);
        self.ppm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_target_gives_zero() {
        let mut d = Drift::new(48000, 14400);
        for _ in 0..10_000 {
            assert_eq!(d.update(14400, 480), 0.0);
        }
    }

    #[test]
    fn clamped_and_slew_limited() {
        let mut d = Drift::new(48000, 14400);
        let mut last = 0.0;
        for _ in 0..200_000 {
            let p = d.update(14400 + 48000, 480); // one second too full, forever
            assert!(p.abs() <= MAX_PPM && (p - last).abs() <= SLEW_PPM_PER_S * 0.01 + 1e-9);
            last = p;
        }
        assert_eq!(last, MAX_PPM);
        // The integrator is clamped too: it unwinds quickly once the fill is right again.
        let mut ticks = 0;
        while d.update(14400 - 480, 480) > 0.0 && ticks < 100_000 {
            ticks += 1;
        }
        assert!(ticks < 60_000, "unwound after {ticks} ticks");
    }

    #[test]
    fn degenerate_input_is_ignored() {
        let mut d = Drift::new(48000, 100);
        d.update(100, 480);
        assert_eq!(d.update(100, 0), 0.0);
        let mut z = Drift::new(0, 0); // rate is forced to at least 1
        assert!(z.update(usize::MAX, usize::MAX).is_finite());
    }

    #[test]
    fn reset_clears() {
        let mut d = Drift::new(48000, 14400);
        for _ in 0..5000 {
            d.update(20000, 480);
        }
        assert!(d.ppm() > 0.0);
        d.reset();
        assert_eq!(d.ppm(), 0.0);
        assert_eq!(d.update(14400, 480), 0.0);
    }
}
