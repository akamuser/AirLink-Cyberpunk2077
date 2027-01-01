//! How loud the voice range of a song is, over the whole song: the picture the player places lyrics on.
//!
//! It fills while the song plays and is kept for the next time (numbers, no sound). The voice range (200-4000 Hz,
//! centre of the stereo picture) shows singing better than the full loudness: a sung moment is louder than one
//! without singing in 92 % of the cases, against 82 % (79 songs).

use crate::dsp::{Frontend, BIN_MS};

pub const STEP_MS: i64 = 500;
const STEP_BINS: i64 = STEP_MS / BIN_MS as i64;
const MAX_STEPS: usize = 30 * 60 * 1000 / STEP_MS as usize;
/// The position may differ this much from the counted one before it is a jump.
const JUMP_MS: i64 = 300;
/// From the empty bar to the full one, in half dB. Loud modern songs move by a few dB only: on a fixed range of
/// 30 dB they are a wall in which no verse can be seen.
const RANGE: (u8, u8) = (12, 60);

pub struct SoundMap {
    fe: Frontend,
    /// Per step: (dB + 100) * 2, 0 = not heard.
    steps: Vec<u8>,
    /// The next bin, counted from the start of the song; `None` until the first position.
    bin: Option<i64>,
    /// The step being filled: its number, the bins it has, their energy.
    open: (i64, i64, f64),
    new_steps: usize,
}

impl SoundMap {
    pub fn new(song_ms: u64) -> SoundMap {
        let steps = (song_ms.div_ceil(STEP_MS as u64) as usize).clamp(1, MAX_STEPS);
        SoundMap { fe: Frontend::new(), steps: vec![0; steps], bin: None, open: (-1, 0, 0.0), new_steps: 0 }
    }

    /// Interleaved samples whose first one is at `pos_ms` of the song. Without a position nothing is noted.
    pub fn push_audio_i16(&mut self, samples: &[i16], rate: u32, channels: u16, pos_ms: Option<i64>) {
        let Some(pos) = pos_ms else { return };
        let bin_ms = BIN_MS as i64;
        if self.bin.is_none_or(|b| (b * bin_ms + self.fe.pending_ms() as i64 - pos).abs() > JUMP_MS) {
            self.fe.reset();
            self.bin = Some(pos.div_euclid(bin_ms));
        }
        let mut level = Vec::new();
        self.fe.push_with(samples.len(), |i| samples[i] as f32 / 32768.0, rate, channels, |f| level.push(f.centre_db));
        for db in level {
            let at = self.bin.unwrap_or(0);
            self.bin = Some(at + 1);
            self.note(at.div_euclid(STEP_BINS), db);
        }
    }

    fn note(&mut self, step: i64, db: f32) {
        if step != self.open.0 {
            self.open = (step, 0, 0.0);
        }
        self.open.1 += 1;
        self.open.2 += 10f64.powf(db as f64 / 10.0);
        if self.open.1 < STEP_BINS {
            return;
        }
        if let Some(s) = usize::try_from(step).ok().and_then(|s| self.steps.get_mut(s)) {
            let mean = 10.0 * (self.open.2 / STEP_BINS as f64).max(1e-12).log10();
            *s = ((mean + 100.0) * 2.0).round().clamp(1.0, 250.0) as u8;
            self.new_steps += 1;
        }
    }

    /// Steps heard since the last [`bytes`](Self::bytes).
    pub fn new_steps(&self) -> usize {
        self.new_steps
    }

    /// For the next time this song plays: one byte per step.
    pub fn bytes(&mut self) -> Vec<u8> {
        self.new_steps = 0;
        self.steps.clone()
    }

    /// Fills what was not heard yet with what [`bytes`](Self::bytes) returned earlier.
    pub fn restore(&mut self, bytes: &[u8]) {
        for (s, b) in self.steps.iter_mut().zip(bytes) {
            if *s == 0 {
                *s = *b;
            }
        }
    }

    /// At most `max` bars, one hex digit each ('-' = not heard), and the ms one bar stands for.
    pub fn bars(&self, max: usize) -> (String, i64) {
        let per = self.steps.len().div_ceil(max.max(1));
        let bars: Vec<u8> = self.steps.chunks(per).map(|c| c.iter().copied().max().unwrap_or(0)).collect();
        let mut heard: Vec<u8> = bars.iter().copied().filter(|b| *b > 0).collect();
        heard.sort_unstable();
        // The quietest and loudest few do not count: a silent end would flatten all the rest.
        let part = |percent: usize| heard.get(heard.len() * percent / 100).copied().unwrap_or(0);
        let top = part(98);
        let low = part(8).clamp(top.saturating_sub(RANGE.1), top.saturating_sub(RANGE.0));
        let digit = |b: u8| match b {
            0 => '-',
            b => char::from_digit(b.clamp(low, top).saturating_sub(low) as u32 * 15 / (top - low).max(1) as u32, 16).unwrap_or('f'),
        };
        (bars.iter().map(|b| digit(*b)).collect(), per as i64 * STEP_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ms` of a 1 kHz tone, played at `from` ms of the song in pieces like the phone's.
    fn play(m: &mut SoundMap, from: i64, ms: i64, level: f32) {
        let n = (ms * 44_100 / 1000) as usize;
        let s: Vec<i16> = (0..n).flat_map(|i| [((i as f32 * 0.1425).sin() * level * 32767.0) as i16; 2]).collect();
        for (k, c) in s.chunks(352 * 2).enumerate() {
            m.push_audio_i16(c, 44_100, 2, Some(from + (k * 352 * 1000 / 44_100) as i64));
        }
    }

    #[test]
    fn bars_show_what_was_heard_where_it_was_heard() {
        let mut m = SoundMap::new(20_000);
        assert_eq!(m.bars(100), ("-".repeat(40), 500));
        play(&mut m, 2_000, 4_100, 0.01);
        play(&mut m, 6_100, 4_000, 0.5);
        play(&mut m, 15_000, 1_100, 0.5); // a jump
        let (b, _) = m.bars(100);
        assert!(b.starts_with("----0"), "{b}");
        assert!(b[4..12].chars().all(|c| c == '0') && b[13..19].chars().all(|c| c == 'f'), "{b}");
        assert!(b[21..30].chars().all(|c| c == '-') && b[30..32] == *"ff", "{b}");
        // Fewer bars than steps: each takes the loudest.
        let (few, ms) = m.bars(10);
        assert_eq!((few.len(), ms), (10, 2_000));
        assert!(few.starts_with("-00f"), "{few}");
        m.push_audio_i16(&[1; 700], 44_100, 2, None);
        play(&mut m, 60_000, 1_000, 0.5); // behind the end
        assert_eq!(m.bars(100).0, b);
    }

    #[test]
    fn a_kept_map_fills_the_gaps() {
        let mut a = SoundMap::new(10_000);
        play(&mut a, 0, 5_100, 0.5);
        assert!(a.new_steps() >= 9);
        let kept = a.bytes();
        assert_eq!((kept.len(), a.new_steps()), (20, 0));
        let mut b = SoundMap::new(12_000); // the length can be told a bit differently
        play(&mut b, 5_000, 5_100, 0.5);
        b.restore(&kept);
        let (s, _) = b.bars(100);
        assert!(s[..19].chars().all(|c| c != '-') && s.ends_with("---"), "{s}");
    }
}
