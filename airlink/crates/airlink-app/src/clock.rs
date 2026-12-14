//! Song position clock: an anchor (position at an instant) advanced by the
//! wall clock while playing.

use std::time::Instant;

#[derive(Debug, Clone)]
pub struct SongClock {
    anchor_ms: i64,
    anchor_at: Instant,
    running: bool,
    known: bool,
    duration_ms: Option<i64>,
}

impl SongClock {
    pub fn new(now: Instant) -> Self {
        Self { anchor_ms: 0, anchor_at: now, running: false, known: false, duration_ms: None }
    }

    /// Forget the position (new track, flush): `pos` returns `None` until `set`.
    pub fn clear(&mut self, now: Instant) {
        self.known = false;
        self.anchor_ms = 0;
        self.anchor_at = now;
    }

    pub fn is_known(&self) -> bool {
        self.known
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn set_duration(&mut self, d: Option<i64>) {
        self.duration_ms = d.filter(|&d| d > 0);
    }

    /// Position `pos_ms` at `now`.
    pub fn set(&mut self, pos_ms: i64, now: Instant, running: bool) {
        self.anchor_ms = pos_ms.max(0);
        self.anchor_at = now;
        self.running = running;
        self.known = true;
    }

    /// Like `set`, but keeps the current anchor when the prediction is within
    /// `tol_ms` of the report (sources that report sparsely and coarsely).
    pub fn observe(&mut self, pos_ms: i64, now: Instant, running: bool, tol_ms: i64) {
        if self.known && self.running == running {
            let predicted = self.raw_pos(now);
            if (predicted - pos_ms).abs() <= tol_ms {
                return;
            }
        }
        self.set(pos_ms, now, running);
    }

    /// Freeze or resume at the current position.
    pub fn set_running(&mut self, running: bool, now: Instant) {
        if self.running == running {
            return;
        }
        if self.known {
            self.anchor_ms = self.raw_pos(now);
        }
        self.anchor_at = now;
        self.running = running;
    }

    fn raw_pos(&self, now: Instant) -> i64 {
        let el = if self.running { now.saturating_duration_since(self.anchor_at).as_millis().min(i64::MAX as u128 / 4) as i64 } else { 0 };
        let p = self.anchor_ms.saturating_add(el);
        match self.duration_ms {
            Some(d) => p.min(d),
            None => p,
        }
    }

    pub fn pos(&self, now: Instant) -> Option<i64> {
        self.known.then(|| self.raw_pos(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn advances_only_while_running() {
        let t0 = Instant::now();
        let mut c = SongClock::new(t0);
        assert_eq!(c.pos(t0), None);
        c.set(10_000, t0, true);
        assert_eq!(c.pos(t0 + Duration::from_millis(1500)), Some(11_500));
        c.set_running(false, t0 + Duration::from_secs(2));
        assert_eq!(c.pos(t0 + Duration::from_secs(9)), Some(12_000));
        c.set_running(true, t0 + Duration::from_secs(10));
        assert_eq!(c.pos(t0 + Duration::from_secs(11)), Some(13_000));
    }

    #[test]
    fn clamps_to_duration_and_observe_keeps_anchor() {
        let t0 = Instant::now();
        let mut c = SongClock::new(t0);
        c.set_duration(Some(5_000));
        c.set(4_000, t0, true);
        assert_eq!(c.pos(t0 + Duration::from_secs(10)), Some(5_000));
        c.set_duration(None);
        c.set(1_000, t0, true);
        c.observe(1_400, t0 + Duration::from_millis(500), true, 700); // predicted 1500, within tolerance
        assert_eq!(c.pos(t0 + Duration::from_millis(500)), Some(1_500));
        c.observe(9_000, t0 + Duration::from_millis(500), true, 700); // seek
        assert_eq!(c.pos(t0 + Duration::from_millis(500)), Some(9_000));
        c.clear(t0);
        assert_eq!(c.pos(t0), None);
    }
}
