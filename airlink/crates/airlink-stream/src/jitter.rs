//! Jitter/FIFO buffer with underrun and overrun policy (pure logic, no threads).

use std::collections::VecDeque;

pub(crate) struct Jitter {
    fifo: VecDeque<i16>,
    target_frames: usize,
    max_frames: usize,
    playing: bool,
    pub underruns: u64,
    pub overruns: u64,
    pub dropped_frames: u64,
}

impl Jitter {
    pub fn new(target_frames: usize, max_frames: usize) -> Self {
        Self {
            fifo: VecDeque::new(),
            target_frames: target_frames.max(1),
            max_frames: max_frames.max(1),
            playing: false,
            underruns: 0,
            overruns: 0,
            dropped_frames: 0,
        }
    }

    pub fn frames(&self) -> usize {
        self.fifo.len() / 2
    }

    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    pub fn playing(&self) -> bool {
        self.playing
    }

    /// Append interleaved stereo; drops the oldest audio when over the maximum.
    pub fn push(&mut self, pcm: &[i16]) {
        self.fifo.extend(&pcm[..pcm.len() & !1]);
        if self.frames() > self.max_frames {
            let drop = self.frames() - self.max_frames;
            self.fifo.drain(..drop * 2);
            self.overruns += 1;
            self.dropped_frames += drop as u64;
        }
    }

    /// Append exactly `frames` stereo frames to `out` (silence when starved).
    pub fn pull(&mut self, frames: usize, out: &mut Vec<i16>) {
        let need = frames * 2;
        if !self.playing && self.frames() >= self.target_frames {
            self.playing = true;
        }
        if !self.playing {
            out.resize(out.len() + need, 0);
            return;
        }
        let take = need.min(self.fifo.len());
        out.extend(self.fifo.drain(..take));
        if take < need {
            out.resize(out.len() + (need - take), 0);
            self.playing = false;
            self.underruns += 1;
        }
    }

    /// Drop everything and wait for `target` again.
    pub fn clear(&mut self) {
        self.fifo.clear();
        self.playing = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_target_then_plays() {
        let mut j = Jitter::new(100, 1000);
        let mut out = Vec::new();
        j.push(&[5; 2 * 50]);
        j.pull(10, &mut out);
        assert_eq!(out, vec![0; 20]);
        assert_eq!(j.underruns, 0);
        j.push(&[5; 2 * 50]);
        out.clear();
        j.pull(10, &mut out);
        assert_eq!(out, vec![5; 20]);
        assert_eq!(j.frames(), 90);
    }

    #[test]
    fn underrun_pads_and_rebuffers() {
        let mut j = Jitter::new(10, 1000);
        j.push(&[7; 2 * 12]);
        let mut out = Vec::new();
        j.pull(10, &mut out);
        out.clear();
        j.pull(10, &mut out);
        assert_eq!(&out[..4], &[7; 4]);
        assert_eq!(&out[4..], &[0; 16]);
        assert_eq!(j.underruns, 1);
        assert!(!j.playing());
        out.clear();
        j.push(&[9; 2 * 5]); // below target: stays silent
        j.pull(5, &mut out);
        assert_eq!(out, vec![0; 10]);
        assert_eq!(j.underruns, 1);
    }

    #[test]
    fn overrun_drops_oldest() {
        let mut j = Jitter::new(10, 100);
        let a: Vec<i16> = (0..120).flat_map(|i| [i, i]).collect();
        j.push(&a);
        assert_eq!(j.frames(), 100);
        assert_eq!(j.overruns, 1);
        assert_eq!(j.dropped_frames, 20);
        let mut out = Vec::new();
        j.pull(1, &mut out);
        assert_eq!(out, vec![20, 20]);
    }

    #[test]
    fn clear_resets() {
        let mut j = Jitter::new(2, 100);
        j.push(&[1; 20]);
        let mut out = Vec::new();
        j.pull(1, &mut out);
        j.clear();
        assert_eq!(j.frames(), 0);
        assert!(!j.playing());
    }
}
