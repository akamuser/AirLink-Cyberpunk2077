//! Front end: interleaved PCM (any rate, 1-2 channels) -> 16 kHz mid/side ->
//! 20 ms frames every 10 ms -> one [`BinFeature`] per 50 ms.
//!
//! Everything here is streaming, allocation-free per call (after construction)
//! and panic-free for odd input.

use std::f64::consts::PI;

/// Analysis sample rate.
pub const FS: u32 = 16_000;
/// Frame length (20 ms).
pub const FRAME: usize = 320;
/// Frame hop (10 ms).
pub const HOP: usize = 160;
/// FFT size (frame zero padded).
pub const NFFT: usize = 512;
/// Frames per curve bin.
pub const BIN_FRAMES: usize = 5;
/// Curve hop in milliseconds.
pub const BIN_MS: f64 = 50.0;

/// Low edge of the "voice" band (Hz).
const BAND_LO_HZ: f32 = 200.0;
/// High edge of the "voice" band (Hz).
const BAND_HI_HZ: f32 = 4000.0;

/// Features of one 50 ms curve bin.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BinFeature {
    /// Total RMS loudness, dBFS (stereo mix).
    pub level_db: f32,
    /// Mean square of the *centre* content (|M|^2 - |S|^2 per FFT bin, floored at 0)
    /// in 200-4000 Hz, in dB (roughly dBFS^2, only relative values matter).
    pub centre_db: f32,
    /// Centre energy / mid energy in the band, 0..1.
    pub centre_frac: f32,
    /// Spectral flux (half-wave rectified log difference) of the centre spectrum.
    pub flux: f32,
}

/// In-place radix-2 complex FFT of fixed size.
pub struct Fft {
    n: usize,
    cos: Vec<f32>,
    sin: Vec<f32>,
    rev: Vec<u32>,
}

impl Fft {
    /// `n` must be a power of two (rounded up otherwise).
    pub fn new(n: usize) -> Self {
        let n = n.max(2).next_power_of_two();
        let bits = n.trailing_zeros();
        let rev = (0..n as u32)
            .map(|i| i.reverse_bits() >> (32 - bits))
            .collect();
        let cos = (0..n / 2)
            .map(|k| (2.0 * PI * k as f64 / n as f64).cos() as f32)
            .collect();
        let sin = (0..n / 2)
            .map(|k| -(2.0 * PI * k as f64 / n as f64).sin() as f32)
            .collect();
        Self { n, cos, sin, rev }
    }

    /// Size of the transform.
    pub fn len(&self) -> usize {
        self.n
    }

    /// True when the size is zero (never).
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Forward FFT (e^{-i...}). Slices shorter than `len()` are ignored.
    pub fn forward(&self, re: &mut [f32], im: &mut [f32]) {
        let n = self.n;
        if re.len() < n || im.len() < n {
            return;
        }
        for i in 0..n {
            let j = self.rev[i] as usize;
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            let mut start = 0;
            while start < n {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], self.sin[k * step]);
                    let a = start + k;
                    let b = a + half;
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
                start += len;
            }
            len <<= 1;
        }
    }
}

/// Direct-form-I biquad (RBJ low-pass).
#[derive(Clone, Copy, Debug, Default)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    /// Low-pass at `fc` Hz for sample rate `fs`, quality `q`.
    pub fn lowpass(fs: f64, fc: f64, q: f64) -> Self {
        let w = 2.0 * PI * (fc / fs).clamp(1e-4, 0.49);
        let (s, c) = w.sin_cos();
        let alpha = s / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - c) / 2.0 / a0,
            b1: (1.0 - c) / a0,
            b2: (1.0 - c) / 2.0 / a0,
            a1: -2.0 * c / a0,
            a2: (1.0 - alpha) / a0,
            ..Default::default()
        }
    }

    /// Filter one sample.
    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let x = x as f64;
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y as f32
    }
}

/// Streaming linear-interpolation resampler for a (mid, side) pair.
#[derive(Clone, Debug)]
pub struct Resampler {
    step: f64,
    /// Position of the next output, in input-sample units relative to the
    /// first sample of the next chunk (>= -1).
    pos: f64,
    prev: (f32, f32),
}

impl Resampler {
    /// New resampler from `rate_in` to [`FS`].
    pub fn new(rate_in: u32) -> Self {
        Self {
            step: rate_in.max(1) as f64 / FS as f64,
            pos: 0.0,
            prev: (0.0, 0.0),
        }
    }

    /// Feed one input sample pair; calls `emit` for every produced output pair.
    #[inline]
    pub fn push(&mut self, m: f32, s: f32, mut emit: impl FnMut(f32, f32)) {
        // Input index of this sample is 0 relative to the chunk; we process one
        // sample at a time, so "chunk" length is 1: outputs lie in [pos, pos+..).
        // Sample k=0 is `m`; the previous sample is index -1.
        while self.pos < 0.0 {
            // Between prev (index -1) and current (index 0).
            let f = (self.pos + 1.0) as f32;
            emit(self.prev.0 + (m - self.prev.0) * f, self.prev.1 + (s - self.prev.1) * f);
            self.pos += self.step;
        }
        self.prev = (m, s);
        self.pos -= 1.0;
    }
}

/// Features that need the previous frame's spectrum.
pub struct Frontend {
    rate: u32,
    channels: u16,
    lp_m: [Biquad; 2],
    lp_s: [Biquad; 2],
    rs: Resampler,
    buf_m: Vec<f32>,
    buf_s: Vec<f32>,
    fft: Fft,
    win: Vec<f32>,
    win_pow: f32,
    re: Vec<f32>,
    im: Vec<f32>,
    prev_c: Vec<f32>,
    have_prev: bool,
    k_lo: usize,
    k_hi: usize,
    acc_tot: f64,
    acc_c: f64,
    acc_m: f64,
    acc_flux: f64,
    acc_n: usize,
}

impl Frontend {
    /// New front end; the input format is set on first [`Frontend::push`].
    pub fn new() -> Self {
        let win: Vec<f32> = (0..FRAME)
            .map(|i| (0.5 - 0.5 * (2.0 * PI * (i as f64 + 0.5) / FRAME as f64).cos()) as f32)
            .collect();
        let win_pow = win.iter().map(|w| w * w).sum::<f32>();
        let bin_hz = FS as f32 / NFFT as f32;
        let k_lo = (BAND_LO_HZ / bin_hz).ceil() as usize;
        let k_hi = ((BAND_HI_HZ / bin_hz).floor() as usize).min(NFFT / 2 - 1);
        let mut fe = Self {
            rate: 0,
            channels: 0,
            lp_m: [Biquad::default(); 2],
            lp_s: [Biquad::default(); 2],
            rs: Resampler::new(FS),
            buf_m: Vec::with_capacity(4096),
            buf_s: Vec::with_capacity(4096),
            fft: Fft::new(NFFT),
            win,
            win_pow,
            re: vec![0.0; NFFT],
            im: vec![0.0; NFFT],
            prev_c: vec![0.0; NFFT / 2],
            have_prev: false,
            k_lo,
            k_hi,
            acc_tot: 0.0,
            acc_c: 0.0,
            acc_m: 0.0,
            acc_flux: 0.0,
            acc_n: 0,
        };
        fe.configure(FS, 2);
        fe.rate = 0;
        fe
    }

    fn configure(&mut self, rate: u32, channels: u16) {
        self.rate = rate;
        self.channels = channels;
        let fc = (6500.0f64).min(0.45 * rate as f64);
        let fs = rate.max(1) as f64;
        // 4th-order Butterworth as two biquads.
        self.lp_m = [Biquad::lowpass(fs, fc, 0.5412), Biquad::lowpass(fs, fc, 1.3066)];
        self.lp_s = self.lp_m;
        self.rs = Resampler::new(rate);
        self.discard_partial();
    }

    /// Drop partially built frames/bins (after a seek) but keep the format.
    pub fn discard_partial(&mut self) {
        self.buf_m.clear();
        self.buf_s.clear();
        self.have_prev = false;
        self.acc_tot = 0.0;
        self.acc_c = 0.0;
        self.acc_m = 0.0;
        self.acc_flux = 0.0;
        self.acc_n = 0;
    }

    /// Full reset (new track).
    pub fn reset(&mut self) {
        let (r, c) = (self.rate, self.channels);
        if r != 0 {
            self.configure(r, c);
        } else {
            self.discard_partial();
        }
    }

    /// Samples (at 16 kHz) buffered but not yet part of a finished frame.
    pub fn pending_ms(&self) -> f64 {
        self.buf_m.len() as f64 * 1000.0 / FS as f64
    }

    /// Feed interleaved samples; `get(i)` yields sample `i` as f32 in -1..1.
    /// Calls `out` with one feature per finished 50 ms bin.
    pub fn push_with(
        &mut self,
        n_samples: usize,
        get: impl Fn(usize) -> f32,
        rate: u32,
        channels: u16,
        mut out: impl FnMut(BinFeature),
    ) {
        if rate == 0 || channels == 0 {
            return;
        }
        if rate != self.rate || channels != self.channels {
            self.configure(rate, channels);
        }
        let ch = channels as usize;
        let n_frames = n_samples / ch;
        for i in 0..n_frames {
            let l = get(i * ch);
            let r = if ch >= 2 { get(i * ch + 1) } else { l };
            let l = if l.is_finite() { l } else { 0.0 };
            let r = if r.is_finite() { r } else { 0.0 };
            let mut m = (l + r) * 0.5;
            let mut s = (l - r) * 0.5;
            for k in 0..2 {
                m = self.lp_m[k].process(m);
                s = self.lp_s[k].process(s);
            }
            let (bm, bs) = (&mut self.buf_m, &mut self.buf_s);
            self.rs.push(m, s, |a, b| {
                bm.push(a);
                bs.push(b);
            });
        }
        // Consume frames.
        let mut start = 0;
        while self.buf_m.len() >= start + FRAME {
            let f = self.frame(start);
            self.acc_tot += f.0;
            self.acc_c += f.1;
            self.acc_m += f.2;
            self.acc_flux += f.3;
            self.acc_n += 1;
            if self.acc_n == BIN_FRAMES {
                let n = BIN_FRAMES as f64;
                let to_db = |x: f64| (10.0 * (x + 1e-12).log10()) as f32;
                out(BinFeature {
                    level_db: to_db(self.acc_tot / n),
                    centre_db: to_db(self.acc_c / n),
                    centre_frac: (self.acc_c / (self.acc_m + 1e-12)).clamp(0.0, 1.0) as f32,
                    flux: (self.acc_flux / n) as f32,
                });
                self.acc_tot = 0.0;
                self.acc_c = 0.0;
                self.acc_m = 0.0;
                self.acc_flux = 0.0;
                self.acc_n = 0;
            }
            start += HOP;
        }
        self.buf_m.drain(..start.min(self.buf_m.len()));
        self.buf_s.drain(..start.min(self.buf_s.len()));
    }

    /// One frame at `start`: (total mean square, centre ms, mid ms, flux).
    fn frame(&mut self, start: usize) -> (f64, f64, f64, f64) {
        let mut tot = 0.0f64;
        for i in 0..FRAME {
            let (m, s) = (self.buf_m[start + i], self.buf_s[start + i]);
            tot += (m * m + s * s) as f64;
            self.re[i] = m * self.win[i];
            self.im[i] = s * self.win[i];
        }
        for i in FRAME..NFFT {
            self.re[i] = 0.0;
            self.im[i] = 0.0;
        }
        self.fft.forward(&mut self.re, &mut self.im);
        let norm = 2.0 / (NFFT as f32 * self.win_pow);
        let mut ec = 0.0f64;
        let mut em = 0.0f64;
        let mut flux = 0.0f64;
        for k in self.k_lo..=self.k_hi {
            let (zr, zi) = (self.re[k], self.im[k]);
            let (nr, ni) = (self.re[NFFT - k], self.im[NFFT - k]);
            let (mr, mi) = ((zr + nr) * 0.5, (zi - ni) * 0.5);
            let (sr, si) = ((zi + ni) * 0.5, -(zr - nr) * 0.5);
            let pm = (mr * mr + mi * mi) * norm;
            let ps = (sr * sr + si * si) * norm;
            let coh = ((pm - ps) / (pm + ps + 1e-20)).max(0.0);
            let c = pm * coh * coh;
            ec += c as f64;
            em += pm as f64;
            let lc = (1.0 + c * 1e8).ln();
            if self.have_prev {
                flux += (lc - self.prev_c[k]).max(0.0) as f64;
            }
            self.prev_c[k] = lc;
        }
        self.have_prev = true;
        (tot / FRAME as f64, ec, em, flux / (self.k_hi - self.k_lo + 1) as f64)
    }
}

impl Default for Frontend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, secs: f32, freq: f32, l: f32, r: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let x = (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin();
            v.push(x * l);
            v.push(x * r);
        }
        v
    }

    fn run(x: &[f32], rate: u32, ch: u16) -> Vec<BinFeature> {
        let mut fe = Frontend::new();
        let mut out = Vec::new();
        for c in x.chunks(704) {
            fe.push_with(c.len(), |i| c[i], rate, ch, |b| out.push(b));
        }
        out
    }

    #[test]
    fn fft_matches_dft() {
        let n = 16;
        let f = Fft::new(n);
        let x: Vec<f32> = (0..n).map(|i| ((i * 7 % 5) as f32) - 2.0).collect();
        let mut re = x.clone();
        let mut im = vec![0.0; n];
        f.forward(&mut re, &mut im);
        for k in 0..n {
            let (mut sr, mut si) = (0.0f64, 0.0f64);
            for (t, v) in x.iter().enumerate() {
                let a = -2.0 * PI * (k * t) as f64 / n as f64;
                sr += *v as f64 * a.cos();
                si += *v as f64 * a.sin();
            }
            assert!((sr - re[k] as f64).abs() < 1e-3 && (si - im[k] as f64).abs() < 1e-3);
        }
    }

    #[test]
    fn bin_count_matches_duration_for_all_rates() {
        for &rate in &[16000u32, 22050, 44100, 48000] {
            let x = tone(rate, 10.0, 1000.0, 0.5, 0.5);
            let out = run(&x, rate, 2);
            assert!((out.len() as i64 - 199).abs() <= 2, "rate {rate}: {}", out.len());
        }
    }

    #[test]
    fn level_is_about_right_and_downmix_works() {
        let x = tone(44100, 4.0, 1000.0, 0.5, 0.5);
        let out = run(&x, 44100, 2);
        let l = out[40].level_db;
        assert!((l - (-9.0)).abs() < 1.0, "{l}"); // 0.5 amp sine = -9 dBFS
        // mono input equals dual-mono
        let mono: Vec<f32> = x.iter().step_by(2).copied().collect();
        let om = run(&mono, 44100, 1);
        assert!((om[40].level_db - l).abs() < 0.2);
    }

    #[test]
    fn centre_vs_wide() {
        let centre = run(&tone(48000, 4.0, 800.0, 0.4, 0.4), 48000, 2);
        let wide = run(&tone(48000, 4.0, 800.0, 0.4, -0.4), 48000, 2);
        let hard = run(&tone(48000, 4.0, 800.0, 0.4, 0.0), 48000, 2);
        assert!(centre[40].centre_frac > 0.95);
        assert!(wide[40].centre_frac < 0.05);
        assert!(hard[40].centre_frac < 0.05);
        assert!(centre[40].centre_db > wide[40].centre_db + 30.0);
    }

    #[test]
    fn aliasing_is_suppressed() {
        // 20 kHz tone at 48k must not show up in the 200-4000 band after decimation.
        let out = run(&tone(48000, 3.0, 20000.0, 0.5, 0.5), 48000, 2);
        // an in-band 0.5 tone reads about -9 dB; the alias must be >40 dB below that
        assert!(out[30].centre_db < -50.0, "{}", out[30].centre_db);
    }

    #[test]
    fn odd_input_does_not_panic() {
        let mut fe = Frontend::new();
        let mut n = 0;
        fe.push_with(0, |_| 0.0, 44100, 2, |_| n += 1);
        fe.push_with(3, |_| f32::NAN, 44100, 2, |_| n += 1);
        fe.push_with(10, |_| 0.1, 0, 2, |_| n += 1);
        fe.push_with(10, |_| 0.1, 44100, 0, |_| n += 1);
        fe.push_with(7, |_| 0.1, 1, 5, |_| n += 1);
        assert_eq!(n, 0);
    }
}
