//! Streaming polyphase windowed-sinc resampler (interleaved stereo i16).
//!
//! Exact rational ratio `out/in` reduced by gcd (44100 -> 48000 is 160/147), so
//! there is no phase drift. [`Resampler::set_ppm`] steers the ratio by a few hundred ppm (clock-drift
//! compensation) by advancing the phase in fractional steps and blending two neighbouring filter rows. A Kaiser-windowed sinc with 48 taps and one
//! pre-computed filter per output phase; state (input history and phase) is kept
//! between calls, so chunked and one-shot processing give identical output.

const HALF: usize = 24;
const TAPS: usize = 2 * HALF;
const BETA: f64 = 9.0;
/// Largest supported reduced numerator (filter table = L * 48 floats).
const MAX_L: usize = 4800;

/// Streaming stereo resampler. Create with [`Resampler::new`].
pub struct Resampler {
    l: usize,
    m: usize,
    table: Vec<f32>,
    buf: Vec<[f32; 2]>,
    pos: usize,
    phase: usize,
    /// Fractional position between filter rows `phase` and `phase + 1`, in [0, 1).
    frac: f64,
    /// Ratio correction in ppm (positive = consume input faster = fewer output frames).
    ppm: f64,
}

/// Smallest number of filter rows; fewer rows (for example 48 kHz to 48 kHz) are oversampled so
/// that blending two rows in the drift-compensated mode stays accurate.
const MIN_ROWS: usize = 64;
/// Largest accepted ratio correction in ppm.
const MAX_PPM: f64 = 5000.0;

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..60 {
        term *= q / ((k * k) as f64);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 {
        1.0
    } else {
        let a = std::f64::consts::PI * x;
        a.sin() / a
    }
}

impl Resampler {
    /// Returns `None` for zero rates or ratios whose reduced numerator exceeds 4800.
    pub fn new(in_rate: u32, out_rate: u32) -> Option<Self> {
        if in_rate == 0 || out_rate == 0 {
            return None;
        }
        let (i, o) = (in_rate as usize, out_rate as usize);
        let g = gcd(i, o);
        let (mut l, mut m) = (o / g, i / g);
        if l > MAX_L {
            return None;
        }
        if l < MIN_ROWS {
            let k = MIN_ROWS.div_ceil(l);
            l *= k;
            m *= k;
        }
        let fc = if in_rate == out_rate { 1.0 } else { (out_rate as f64 / in_rate as f64).min(1.0) * 0.97 };
        let i0b = bessel_i0(BETA);
        let mut table = Vec::with_capacity(l * TAPS);
        for p in 0..l {
            let frac = p as f64 / l as f64;
            let mut row = [0f64; TAPS];
            let mut sum = 0.0;
            for (j, r) in row.iter_mut().enumerate() {
                let x = (j as f64 - (HALF - 1) as f64) - frac;
                let rr = x / HALF as f64;
                let w = if rr.abs() < 1.0 {
                    bessel_i0(BETA * (1.0 - rr * rr).sqrt()) / i0b
                } else {
                    0.0
                };
                *r = fc * sinc(fc * x) * w;
                sum += *r;
            }
            for r in row {
                table.push((r / sum) as f32);
            }
        }
        Some(Self {
            l,
            m,
            table,
            buf: vec![[0.0; 2]; HALF - 1],
            pos: HALF - 1,
            phase: 0,
            frac: 0.0,
            ppm: 0.0,
        })
    }

    /// Steer the ratio: positive `ppm` consumes input faster (the output has `ppm` millionths fewer
    /// frames). Non-finite values count as 0; the magnitude is limited to 5000 ppm. Takes effect
    /// immediately and continuously (no discontinuity in the output).
    pub fn set_ppm(&mut self, ppm: f64) {
        self.ppm = if ppm.is_finite() { ppm.clamp(-MAX_PPM, MAX_PPM) } else { 0.0 };
    }

    /// Current ratio correction in ppm.
    pub fn ppm(&self) -> f64 {
        self.ppm
    }

    fn dot(&self, phase: usize, start: usize) -> (f32, f32) {
        let row = &self.table[phase * TAPS..(phase + 1) * TAPS];
        let (mut a, mut b) = (0f32, 0f32);
        for (h, s) in row.iter().zip(&self.buf[start..start + TAPS]) {
            a += h * s[0];
            b += h * s[1];
        }
        (a, b)
    }

    /// Resample interleaved stereo `input`, appending interleaved output to `out`.
    /// A trailing odd sample is ignored.
    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for f in input.chunks_exact(2) {
            self.buf.push([f[0] as f32, f[1] as f32]);
        }
        // One input frame more than the nominal lookahead: the blend may read the next row.
        while self.pos + HALF + 1 < self.buf.len() {
            let start = self.pos + 1 - HALF;
            let (mut a, mut b) = self.dot(self.phase, start);
            if self.frac != 0.0 {
                // Row `l` is row 0 one input frame later.
                let (np, ns) = if self.phase + 1 == self.l { (0, start + 1) } else { (self.phase + 1, start) };
                let (a1, b1) = self.dot(np, ns);
                let f = self.frac as f32;
                a += (a1 - a) * f;
                b += (b1 - b) * f;
            }
            out.push(to_i16(a));
            out.push(to_i16(b));
            let lf = self.l as f64;
            let step = self.m as f64 * (1.0 + self.ppm * 1e-6);
            let mut t = self.phase as f64 + self.frac + step;
            let mut carry = (t / lf).floor();
            t -= carry * lf;
            if t < 0.0 {
                t += lf;
                carry -= 1.0;
            } else if t >= lf {
                t -= lf;
                carry += 1.0;
            }
            let ph = (t.floor() as usize).min(self.l - 1);
            self.frac = (t - ph as f64).clamp(0.0, 1.0 - f64::EPSILON);
            self.phase = ph;
            self.pos += carry.max(0.0) as usize;
        }
        let keep_from = self.pos + 1 - HALF;
        if keep_from > 0 {
            self.buf.drain(..keep_from);
            self.pos -= keep_from;
        }
    }
}

pub(crate) fn to_i16(v: f32) -> i16 {
    v.round().clamp(-32768.0, 32767.0) as i16
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn goertzel_power(x: &[f32], freq: f64, rate: f64) -> f64 {
        let w = 2.0 * std::f64::consts::PI * freq / rate;
        let c = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for &v in x {
            let s = v as f64 + c * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        let p = s1 * s1 + s2 * s2 - c * s1 * s2;
        p / (x.len() as f64).powi(2) * 4.0 // = amplitude^2 for a pure tone
    }

    fn sine(freq: f64, rate: f64, n: usize, amp: f64) -> Vec<i16> {
        let mut v = Vec::new();
        for k in 0..n {
            let s = (amp * (2.0 * std::f64::consts::PI * freq * k as f64 / rate).sin()) as i16;
            v.push(s);
            v.push(s);
        }
        v
    }

    #[test]
    fn frequency_and_amplitude_preserved() {
        let input = sine(1000.0, 44100.0, 44100, 10000.0);
        let mut r = Resampler::new(44100, 48000).unwrap();
        let mut out = Vec::new();
        r.process(&input, &mut out);
        // Output lags by the filter lookahead (24 input frames).
        assert!((out.len() / 2).abs_diff(48000) < 40);
        let left: Vec<f32> = out.chunks(2).skip(200).map(|f| f[0] as f32).collect();
        let amp2 = goertzel_power(&left, 1000.0, 48000.0);
        assert!((amp2.sqrt() - 10000.0).abs() < 50.0, "amp {}", amp2.sqrt());
        // Sample-accurate against the ideal sine (no delay, no distortion).
        let mut worst = 0.0f64;
        for (k, f) in out.chunks(2).enumerate().skip(200).take(40000) {
            let ideal = 10000.0 * (2.0 * std::f64::consts::PI * 1000.0 * k as f64 / 48000.0).sin();
            worst = worst.max((ideal - f[0] as f64).abs());
        }
        assert!(worst < 10.0, "worst error {worst}");
        // Zero-crossing count: 1000 per second.
        let mut zc = 0;
        for w in left.windows(2) {
            if w[0] < 0.0 && w[1] >= 0.0 {
                zc += 1;
            }
        }
        assert!((zc as i32 - 1000 * left.len() as i32 / 48000).abs() <= 2, "zc {zc}");
    }

    #[test]
    fn ppm_changes_output_count_and_keeps_tone() {
        let input = sine(1000.0, 44100.0, 44100 * 20, 10000.0);
        let count = |ppm: f64| {
            let mut r = Resampler::new(44100, 48000).unwrap();
            r.set_ppm(ppm);
            let mut out = Vec::new();
            r.process(&input, &mut out);
            out.len() / 2
        };
        let base = count(0.0) as f64;
        for ppm in [500.0, -500.0, 200.0] {
            let want = base / (1.0 + ppm * 1e-6);
            assert!((count(ppm) as f64 - want).abs() < 3.0, "ppm {ppm}: {} vs {want}", count(ppm));
        }
        let mut r = Resampler::new(44100, 48000).unwrap();
        r.set_ppm(300.0);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        let left: Vec<f32> = out.chunks(2).skip(200).map(|f| f[0] as f32).collect();
        // Consuming input 300 ppm faster makes the 1 kHz tone 300 ppm sharp.
        let f_out = 1000.0 * (1.0 + 300e-6);
        let amp = goertzel_power(&left, f_out, 48000.0).sqrt();
        assert!((amp - 10000.0).abs() < 150.0, "amp {amp}");
    }

    /// The ratio can change at any moment without a jump in the output: a pure tone with the
    /// correction swept back and forth (and flipped abruptly every 10 ms) never steps by more than
    /// the tone's own largest sample step.
    #[test]
    fn continuous_while_ppm_changes() {
        for (rin, rout) in [(44100u32, 48000u32), (48000, 48000)] {
            let input = sine(1000.0, rin as f64, rin as usize * 6, 10000.0);
            let mut r = Resampler::new(rin, rout).unwrap();
            let mut out = Vec::new();
            let per = rin as usize / 100;
            for (k, c) in input.chunks(per * 2).enumerate() {
                let ppm = if k < 300 { ((k as f64) * 0.1).sin() * 500.0 } else if k % 2 == 0 { 500.0 } else { -500.0 };
                r.set_ppm(ppm);
                r.process(c, &mut out);
            }
            let left: Vec<i32> = out.chunks(2).skip(100).map(|f| f[0] as i32).collect();
            let worst = left.windows(2).map(|w| (w[1] - w[0]).abs()).max().unwrap();
            assert!(worst <= 1315, "{rin}->{rout}: step {worst}"); // 10000 * 2 pi 1000 / 48000 = 1309
        }
    }

    #[test]
    fn identity_at_48k_is_exact() {
        let input = sine(5000.0, 48000.0, 5000, 12000.0);
        let mut out = Vec::new();
        Resampler::new(48000, 48000).unwrap().process(&input, &mut out);
        assert!(out.len() >= input.len() - 60);
        assert_eq!(&out[..], &input[..out.len()]);
    }

    #[test]
    fn set_ppm_sanitises() {
        let mut r = Resampler::new(44100, 48000).unwrap();
        r.set_ppm(f64::NAN);
        assert_eq!(r.ppm(), 0.0);
        r.set_ppm(1e9);
        assert_eq!(r.ppm(), 5000.0);
        r.set_ppm(-1e9);
        assert_eq!(r.ppm(), -5000.0);
    }

    #[test]
    fn chunked_equals_oneshot() {
        let input = sine(3000.0, 44100.0, 20000, 8000.0);
        let mut a = Vec::new();
        Resampler::new(44100, 48000).unwrap().process(&input, &mut a);
        for chunk in [352usize, 1, 7, 1001] {
            let mut r = Resampler::new(44100, 48000).unwrap();
            let mut b = Vec::new();
            for c in input.chunks(chunk * 2) {
                r.process(c, &mut b);
            }
            assert_eq!(a, b, "chunk {chunk}");
        }
    }

    #[test]
    fn other_rates_and_limits() {
        assert!(Resampler::new(0, 48000).is_none());
        assert!(Resampler::new(22050, 48000).is_some());
        assert!(Resampler::new(96000, 48000).is_some());
        assert!(Resampler::new(44101, 48000).is_none());
        let mut r = Resampler::new(96000, 48000).unwrap();
        let input = sine(1000.0, 96000.0, 96000, 10000.0);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        let left: Vec<f32> = out.chunks(2).skip(100).map(|f| f[0] as f32).collect();
        assert!((goertzel_power(&left, 1000.0, 48000.0).sqrt() - 10000.0).abs() < 100.0);
    }

    #[test]
    fn loud_input_saturates_without_panic() {
        let input = vec![i16::MAX, i16::MIN].repeat(5000);
        let mut out = Vec::new();
        Resampler::new(44100, 48000).unwrap().process(&input, &mut out);
        assert!(!out.is_empty());
    }
}
