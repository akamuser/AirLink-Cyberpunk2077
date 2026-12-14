//! Smooth offset changes: never jump by a small amount, glide over ~1 s.

/// Glide duration for small corrections (ms of audio time).
pub const GLIDE_MS: f64 = 1000.0;

/// A value that eases towards a target over [`GLIDE_MS`].
#[derive(Clone, Copy, Debug)]
pub struct Glide {
    from: f64,
    target: f64,
    elapsed: f64,
    dur: f64,
}

impl Glide {
    /// Start settled at `v`.
    pub fn new(v: f64) -> Self {
        Self { from: v, target: v, elapsed: 0.0, dur: GLIDE_MS }
    }

    /// Current value.
    pub fn value(&self) -> f64 {
        let x = (self.elapsed / self.dur).clamp(0.0, 1.0);
        self.from + (self.target - self.from) * (x * x * (3.0 - 2.0 * x))
    }

    /// Where it is heading.
    pub fn target(&self) -> f64 {
        self.target
    }

    /// True while moving.
    pub fn active(&self) -> bool {
        self.elapsed < self.dur && self.from != self.target
    }

    /// Jump (used for first lock and big re-locks only).
    pub fn snap(&mut self, v: f64) {
        *self = Self::new(v);
    }

    /// Start gliding from the current value to `t` (restarts the ease).
    pub fn glide_to(&mut self, t: f64) {
        self.from = self.value();
        self.target = t;
        self.elapsed = 0.0;
    }

    /// Advance by `dt_ms` of audio time.
    pub fn advance(&mut self, dt_ms: f64) {
        if self.elapsed < self.dur {
            self.elapsed = (self.elapsed + dt_ms.max(0.0)).min(self.dur);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glides_monotonically_without_jump() {
        let mut g = Glide::new(1000.0);
        g.glide_to(1300.0);
        assert_eq!(g.value(), 1000.0);
        let mut last = 1000.0;
        let mut maxstep = 0.0f64;
        for _ in 0..20 {
            g.advance(50.0);
            let v = g.value();
            assert!(v >= last);
            maxstep = maxstep.max(v - last);
            last = v;
        }
        assert_eq!(g.value(), 1300.0);
        assert!(maxstep < 60.0, "{maxstep}");
        assert!(!g.active());
    }

    #[test]
    fn retarget_midway_is_continuous() {
        let mut g = Glide::new(0.0);
        g.glide_to(1000.0);
        g.advance(500.0);
        let mid = g.value();
        g.glide_to(0.0);
        assert!((g.value() - mid).abs() < 1e-9);
        g.advance(1000.0);
        assert_eq!(g.value(), 0.0);
    }
}
