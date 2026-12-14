//! Volume with a short linear ramp (no zipper noise) and saturating output.

use crate::resample::to_i16;

/// Ramp length to cross full scale (0 -> 1), in frames at 48 kHz (20 ms).
const RAMP_FRAMES: f32 = 960.0;

/// Converts dB to linear gain. `<= -100` dB (AirPlay mute is -144) gives 0; clamped to +12 dB.
pub fn db_to_linear(db: f32) -> f32 {
    if db.is_nan() || db <= -100.0 {
        0.0
    } else {
        10f32.powf(db.min(12.0) / 20.0)
    }
}

pub(crate) struct GainRamp {
    cur: f32,
    target: f32,
}

impl GainRamp {
    pub fn new(g: f32) -> Self {
        Self { cur: g, target: g }
    }
    pub fn set_target(&mut self, g: f32) {
        self.target = g;
    }
    /// Apply to interleaved stereo samples (same gain for both channels of a frame).
    pub fn process(&mut self, pcm: &mut [i16]) {
        if self.cur == self.target {
            if self.cur != 1.0 {
                for s in pcm {
                    *s = to_i16(*s as f32 * self.cur);
                }
            }
            return;
        }
        let step = 1.0 / RAMP_FRAMES;
        for f in pcm.chunks_mut(2) {
            if self.cur < self.target {
                self.cur = (self.cur + step).min(self.target);
            } else {
                self.cur = (self.cur - step).max(self.target);
            }
            for s in f {
                *s = to_i16(*s as f32 * self.cur);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_conversion() {
        assert_eq!(db_to_linear(-144.0), 0.0);
        assert_eq!(db_to_linear(f32::NAN), 0.0);
        assert!((db_to_linear(0.0) - 1.0).abs() < 1e-6);
        assert!((db_to_linear(-6.0206) - 0.5).abs() < 1e-3);
        assert!(db_to_linear(100.0) < 4.1);
    }

    #[test]
    fn ramp_is_gradual_and_reaches_target() {
        let mut g = GainRamp::new(1.0);
        g.set_target(0.0);
        let mut pcm = vec![10000i16; 2 * 2000];
        g.process(&mut pcm);
        let mut prev = 10000i32;
        for f in pcm.chunks(2) {
            assert_eq!(f[0], f[1]);
            let d = prev - f[0] as i32;
            assert!((0..=12).contains(&d), "step {d}");
            prev = f[0] as i32;
        }
        assert_eq!(pcm[pcm.len() - 1], 0);
        assert!(pcm[2] > 9000);
    }

    #[test]
    fn saturates() {
        let mut g = GainRamp::new(4.0);
        let mut pcm = vec![30000i16, -30000];
        g.process(&mut pcm);
        assert_eq!(pcm, vec![i16::MAX, i16::MIN]);
    }
}
