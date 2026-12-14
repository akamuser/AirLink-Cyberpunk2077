//! Synthetic test cases with known ground truth.
//!
//! A song = a wide-stereo bed (pads, noise, hats) plus centre-panned drum hits,
//! plus a centre-panned "voice" (harmonic tone, vibrato, formant-ish envelope,
//! syllable-rate amplitude modulation) that sings the LRC lines, shifted by a
//! known `offset` and stretched by a known `tempo`.

use std::f64::consts::PI;

/// xorshift64* PRNG (deterministic test data).
pub struct Rng(pub u64);

impl Rng {
    /// Next u64.
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform 0..1.
    pub fn f(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in lo..hi.
    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.f()
    }
    /// Index below n.
    pub fn idx(&mut self, n: usize) -> usize {
        (self.next_u64() % n.max(1) as u64) as usize
    }
}

const WORDS: &[&str] = &[
    "night", "city", "light", "forever", "running", "through", "the", "rain", "heart", "falling", "neon", "dream", "wire",
    "burning", "silence", "never", "again", "hold", "on", "me", "tonight", "ghost", "chrome", "signal", "lost", "found",
    "electric", "streets", "you", "I", "we", "stay", "fade", "echo", "somebody", "tomorrow",
];

fn sentence(r: &mut Rng, base: usize, extra: usize) -> String {
    let words = base + r.idx(extra);
    (0..words).map(|_| WORDS[r.idx(WORDS.len())]).collect::<Vec<_>>().join(" ")
}

/// A plausible LRC: verse, chorus, break (empty line), verse, chorus (identical
/// to the first chorus, which makes the structure repetitive on purpose).
pub fn make_lyrics(seed: u64, first_ms: i64) -> Vec<(i64, String)> {
    make_lyrics_styled(seed, first_ms, 0)
}

/// As [`make_lyrics`]; `style` 1 has a different section structure (used for
/// "some other song" decoys).
pub fn make_lyrics_styled(seed: u64, first_ms: i64, style: u8) -> Vec<(i64, String)> {
    let (g0, g1, nc, nv1, nv2, brk) = if style == 0 { (3.2, 6.5, 4, 6, 5, 9000.0) } else { (2.4, 4.6, 3, 8, 7, 16000.0) };
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut out = Vec::new();
    let mut t = first_ms as f64;
    let chorus: Vec<(f64, String)> = (0..nc).map(|_| (r.range(g0 + 0.6, g1) * 1000.0, sentence(&mut r, 4, 4))).collect();
    let add_section = |out: &mut Vec<(i64, String)>, t: &mut f64, sec: &[(f64, String)]| {
        for (gap, s) in sec {
            out.push((*t as i64, s.clone()));
            *t += gap;
        }
    };
    let verse1: Vec<(f64, String)> = (0..nv1).map(|_| (r.range(g0, g1) * 1000.0, sentence(&mut r, 3, 6))).collect();
    let verse2: Vec<(f64, String)> = (0..nv2).map(|_| (r.range(g0, g1) * 1000.0, sentence(&mut r, 3, 6))).collect();
    add_section(&mut out, &mut t, &verse1);
    add_section(&mut out, &mut t, &chorus);
    out.push((t as i64, String::new()));
    t += brk;
    add_section(&mut out, &mut t, &verse2);
    add_section(&mut out, &mut t, &chorus);
    out.push((t as i64, String::new()));
    out
}

/// What to build.
#[derive(Clone, Debug)]
pub struct Spec {
    /// Sample rate.
    pub rate: u32,
    /// Audio length in seconds.
    pub secs: f64,
    /// Lyrics as sung (LRC time).
    pub sung: Vec<(i64, String)>,
    /// Audio time = lrc * tempo + offset.
    pub offset_ms: i64,
    /// Tempo factor.
    pub tempo: f64,
    /// Voice on/off.
    pub voice: bool,
    /// Bed starts this late (silence before).
    pub bed_start_ms: i64,
    /// A spoken, voice-like segment `(start_ms, len_ms)` without bed.
    pub spoken: Option<(i64, i64)>,
    /// Remove audio `[from_ms, to_ms)` (audio time) after rendering.
    pub cut: Option<(i64, i64)>,
    /// Overall level in dB (peak-ish reference -3 dB at 0).
    pub gain_db: f64,
    /// Extra attenuation window `(from_ms, to_ms, db)`.
    pub quiet: Option<(i64, i64, f64)>,
    /// Seed.
    pub seed: u64,
}

impl Spec {
    /// Defaults: 44.1 kHz, 130 s, voice on, no tricks.
    pub fn base(sung: Vec<(i64, String)>, seed: u64) -> Self {
        Self {
            rate: 44100,
            secs: 130.0,
            sung,
            offset_ms: 0,
            tempo: 1.0,
            voice: true,
            bed_start_ms: 0,
            spoken: None,
            cut: None,
            gain_db: 0.0,
            quiet: None,
            seed,
        }
    }
}

#[derive(Clone, Copy)]
struct Syl {
    t0: f64,
    t1: f64,
    f0: f64,
    f1: f64,
    f2: f64,
    spoken: bool,
}

fn gauss(x: f64, c: f64, w: f64) -> f64 {
    (-((x - c) / w).powi(2)).exp()
}

const VOWELS: &[(f64, f64)] = &[(730.0, 1090.0), (270.0, 2290.0), (300.0, 870.0), (570.0, 840.0), (660.0, 1720.0), (400.0, 1900.0)];
const SCALE: &[f64] = &[0.0, 2.0, 3.0, 5.0, 7.0, 8.0, 10.0, 12.0];

fn syllables_for_line(r: &mut Rng, start: f64, dur: f64, text: &str, base: f64) -> Vec<Syl> {
    let n = (text.chars().filter(|c| c.is_alphabetic()).count() / 3).clamp(2, 14);
    let step = dur / n as f64;
    let mut out = Vec::new();
    let mut note = r.idx(SCALE.len());
    for i in 0..n {
        let jump = r.idx(3) as i64 - 1;
        note = (note as i64 + jump).clamp(0, SCALE.len() as i64 - 1) as usize;
        let f0 = base * 2f64.powf(SCALE[note] / 12.0);
        let (f1, f2) = VOWELS[r.idx(VOWELS.len())];
        let gap = r.range(0.03, 0.09).min(step * 0.3);
        out.push(Syl { t0: start + i as f64 * step, t1: start + (i + 1) as f64 * step - gap, f0, f1, f2, spoken: false });
    }
    out
}

fn voice_segments(spec: &Spec, r: &mut Rng) -> Vec<Syl> {
    let mut lines: Vec<&(i64, String)> = spec.sung.iter().collect();
    lines.sort_by_key(|l| l.0);
    let mut out = Vec::new();
    let base = r.range(150.0, 200.0);
    for (i, (t, text)) in lines.iter().map(|l| (&l.0, &l.1)).enumerate() {
        if text.trim().is_empty() {
            continue;
        }
        let next = lines.get(i + 1).map(|l| l.0).unwrap_or(t + 8000);
        let gap = (next - t) as f64 / 1000.0;
        let dur = (text.chars().count() as f64 * 0.09 + 0.6).min(gap - 0.4).min(6.0).max(0.8);
        let start = (*t as f64 * spec.tempo + spec.offset_ms as f64) / 1000.0;
        out.extend(syllables_for_line(r, start, dur * spec.tempo, text, base));
    }
    if let Some((s, l)) = spec.spoken {
        let mut t = s as f64 / 1000.0;
        let end = (s + l) as f64 / 1000.0;
        while t < end {
            let d = r.range(0.10, 0.22);
            let (f1, f2) = VOWELS[r.idx(VOWELS.len())];
            out.push(Syl { t0: t, t1: (t + d).min(end), f0: r.range(105.0, 135.0), f1, f2, spoken: true });
            t += d + if r.f() < 0.15 { r.range(0.2, 0.5) } else { r.range(0.02, 0.06) };
        }
    }
    out
}

fn render_voice(m: &mut [f32], rate: u32, syls: &[Syl], r: &mut Rng, amp: f64) {
    let sr = rate as f64;
    let mut vib_phase = r.range(0.0, 6.0);
    for s in syls {
        let i0 = ((s.t0 * sr).max(0.0)) as usize;
        let i1 = ((s.t1 * sr).max(0.0) as usize).min(m.len());
        if i1 <= i0 {
            continue;
        }
        let nh = ((3500.0 / s.f0) as usize).clamp(3, 30);
        let amps: Vec<f64> = (1..=nh)
            .map(|h| {
                let f = h as f64 * s.f0;
                (gauss(f, s.f1, 130.0) + 0.6 * gauss(f, s.f2, 220.0) + 0.04) / h as f64
            })
            .collect();
        let mut ph = r.range(0.0, 6.28);
        let am_rate = if s.spoken { 0.0 } else { r.range(0.0, 0.0) };
        let _ = am_rate;
        let len = (i1 - i0) as f64;
        for (k, slot) in m.iter_mut().enumerate().take(i1).skip(i0) {
            let x = (k - i0) as f64;
            let env = (x / (0.02 * sr)).min(1.0) * ((len - x) / (0.04 * sr)).clamp(0.0, 1.0);
            let t = k as f64 / sr;
            vib_phase += 2.0 * PI * 5.5 / sr;
            let vib = if s.spoken { 0.0 } else { 0.004 * vib_phase.sin() };
            let jitter = if s.spoken { 0.15 * (2.0 * PI * 1.7 * t).sin() } else { 0.0 };
            ph += 2.0 * PI * s.f0 * (1.0 + vib + jitter) / sr;
            let mut v = 0.0;
            for (h, a) in amps.iter().enumerate() {
                v += a * (ph * (h + 1) as f64).sin();
            }
            // syllable-rate amplitude modulation + breath
            let am = 0.75 + 0.25 * (2.0 * PI * 5.0 * t).sin();
            let breath = (r.f() - 0.5) * 0.05;
            *slot += (amp * env * am * (v * 0.9 + breath)) as f32;
        }
    }
}

fn render_bed(l: &mut [f32], rr: &mut [f32], rate: u32, from: usize, r: &mut Rng) {
    let sr = rate as f64;
    let bpm = r.range(98.0, 126.0);
    let beat = 60.0 / bpm;
    let roots = [110.0f64, 82.4, 98.0, 87.3];
    let n = l.len();
    // pads: wide stereo (independent detune/phase per channel)
    let mut note_phase = [[0.0f64; 4]; 2];
    let (mut nl1, mut nr1) = (0.0f32, 0.0f32);
    for i in from..n {
        let t = (i - from) as f64 / sr;
        let chord = ((t / (beat * 8.0)) as usize) % roots.len();
        let root = roots[chord];
        let mut pl = 0.0;
        let mut pr = 0.0;
        for (c, mult) in [1.0, 1.5, 2.0, 3.0].iter().enumerate() {
            note_phase[0][c] += 2.0 * PI * root * mult * 1.003 / sr;
            note_phase[1][c] += 2.0 * PI * root * mult * 0.997 / sr;
            // soft saw-ish (3 partials)
            for h in 1..=3 {
                pl += (note_phase[0][c] * h as f64).sin() / h as f64;
                pr += (note_phase[1][c] * h as f64 + 1.3).sin() / h as f64;
            }
        }
        let lfo = 1.0 + 0.3 * (2.0 * PI * t / 17.0).sin();
        // independent pink-ish noise per channel
        nl1 += 0.2 * (((r.f() * 2.0 - 1.0) as f32) - nl1);
        nr1 += 0.2 * (((r.f() * 2.0 - 1.0) as f32) - nr1);
        l[i] += (pl * 0.012 * lfo) as f32 + nl1 * 0.04;
        rr[i] += (pr * 0.012 * lfo) as f32 + nr1 * 0.04;
    }
    // drums
    let mut t = 0.0;
    let mut k = 0usize;
    let mut prev = 0.0f32;
    while from + (t * sr) as usize + 10 < n {
        let i0 = from + (t * sr) as usize;
        match k % 4 {
            0 | 2 => {
                // kick: centre, sweep 120 -> 50 Hz
                let len = (0.18 * sr) as usize;
                let mut ph = 0.0f64;
                for j in 0..len.min(n - i0) {
                    let x = j as f64 / sr;
                    let f = 50.0 + 70.0 * (-x * 30.0).exp();
                    ph += 2.0 * PI * f / sr;
                    let v = (ph.sin() * (-x * 14.0).exp() * 0.35) as f32;
                    l[i0 + j] += v;
                    rr[i0 + j] += v;
                }
            }
            _ => {
                // snare: centre-panned noise burst, in the voice band
                let len = (0.14 * sr) as usize;
                for j in 0..len.min(n - i0) {
                    let x = j as f64 / sr;
                    let w = (r.f() * 2.0 - 1.0) as f32;
                    let v = (w - prev * 0.3) * (-x * 22.0).exp() as f32 * 0.16;
                    prev = w;
                    l[i0 + j] += v;
                    rr[i0 + j] += v;
                }
            }
        }
        // hats on the off beat, alternating hard L / hard R
        let ih = i0 + (beat * 0.5 * sr) as usize;
        let len = (0.03 * sr) as usize;
        for j in 0..len {
            if ih + j >= n {
                break;
            }
            let x = j as f64 / sr;
            let w = (r.f() * 2.0 - 1.0) as f32;
            let v = w * (-x * 120.0).exp() as f32 * 0.08;
            if k % 2 == 0 { l[ih + j] += v } else { rr[ih + j] += v }
        }
        t += beat;
        k += 1;
    }
}

/// Render a spec into interleaved stereo f32.
pub fn render(spec: &Spec) -> Vec<f32> {
    let sr = spec.rate as f64;
    let n = (spec.secs * sr) as usize;
    let mut r = Rng(spec.seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let mut l = vec![0.0f32; n];
    let mut rr = vec![0.0f32; n];
    let from = ((spec.bed_start_ms.max(0) as f64 / 1000.0) * sr) as usize;
    if from < n {
        render_bed(&mut l, &mut rr, spec.rate, from, &mut r);
    }
    let mut v = vec![0.0f32; n];
    let syls = if spec.voice || spec.spoken.is_some() {
        let mut s = spec.clone();
        if !spec.voice {
            s.sung.clear();
        }
        voice_segments(&s, &mut r)
    } else {
        Vec::new()
    };
    render_voice(&mut v, spec.rate, &syls, &mut r, 0.22);
    for i in 0..n {
        l[i] += v[i];
        rr[i] += v[i];
    }
    let g = 10f64.powf(spec.gain_db / 20.0) as f32;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let mut gi = g;
        if let Some((a, b, db)) = spec.quiet {
            let t = i as f64 / sr * 1000.0;
            if t >= a as f64 && t < b as f64 {
                gi *= 10f64.powf(db / 20.0) as f32;
            }
        }
        out.push((l[i] * gi).clamp(-1.0, 1.0));
        out.push((rr[i] * gi).clamp(-1.0, 1.0));
    }
    if let Some((a, b)) = spec.cut {
        let ia = ((a as f64 / 1000.0 * sr) as usize * 2).min(out.len());
        let ib = ((b as f64 / 1000.0 * sr) as usize * 2).clamp(ia, out.len());
        out.drain(ia..ib);
    }
    out
}

/// Convert to i16.
pub fn to_i16(x: &[f32]) -> Vec<i16> {
    x.iter().map(|v| (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_bounded() {
        let ly = make_lyrics(1, 12_000);
        assert!(ly.len() > 15);
        let mut s = Spec::base(ly, 3);
        s.secs = 5.0;
        let a = render(&s);
        let b = render(&s);
        assert_eq!(a, b);
        assert_eq!(a.len(), 5 * 44100 * 2);
        assert!(a.iter().all(|v| v.abs() <= 1.0));
    }

    #[test]
    fn cut_shortens() {
        let mut s = Spec::base(make_lyrics(1, 1000), 3);
        s.secs = 10.0;
        s.cut = Some((2000, 5000));
        assert_eq!(render(&s).len(), 7 * 44100 * 2);
    }
}
