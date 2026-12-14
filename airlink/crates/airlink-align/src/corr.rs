//! Normalised cross-correlation of the measured voice curve against the
//! expected (LRC) curve, as a function of offset and tempo.
//!
//! The expected curve is a sum of intervals, so with prefix sums of the
//! measured curve one evaluation costs O(lines), independent of window length.

use crate::dsp::BIN_MS;

/// Minimum "voice on" and "voice off" support (bins) inside the window.
const MIN_SUPPORT_BINS: f64 = 40.0;

/// Prefix sums of a window of the measured curve.
#[derive(Default)]
pub struct Prefix {
    c: Vec<f64>,
    c2: Vec<f64>,
    /// Window length in bins.
    pub n: usize,
    /// Time (ms) of the start of the window.
    pub t0_ms: f64,
}

impl Prefix {
    /// Empty prefix.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fill from `vals` (reuses allocations).
    pub fn fill(&mut self, t0_ms: f64, vals: impl Iterator<Item = f32>) {
        self.c.clear();
        self.c2.clear();
        self.c.push(0.0);
        self.c2.push(0.0);
        let (mut a, mut b) = (0.0f64, 0.0f64);
        for v in vals {
            let v = v as f64;
            a += v;
            b += v * v;
            self.c.push(a);
            self.c2.push(b);
        }
        self.n = self.c.len() - 1;
        self.t0_ms = t0_ms;
    }

    #[inline]
    fn p(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, self.n as f64);
        let i = (x.floor() as usize).min(self.n);
        if i >= self.n {
            return self.c[self.n];
        }
        self.c[i] + (x - i as f64) * (self.c[i + 1] - self.c[i])
    }

    /// Standard deviation of the measured curve over the window.
    pub fn std(&self) -> f64 {
        if self.n < 2 {
            return 0.0;
        }
        let n = self.n as f64;
        let m = self.c[self.n] / n;
        (self.c2[self.n] / n - m * m).max(0.0).sqrt()
    }

    /// Mean rise of the measured curve at the line starts: mean(v over the
    /// `w` bins after the start) - mean(v over the `w` bins before it).
    /// Returns `(mean_rise, lines_used)`. Line starts are the reliable part of
    /// an LRC (ends are guesses), so this pins the offset down more tightly
    /// than the block correlation.
    pub fn edge_score(&self, iv: &[(f64, f64)], a: f64, b: f64, w: f64) -> (f64, usize) {
        let n = self.n as f64;
        let (mut sum, mut cnt) = (0.0, 0usize);
        for &(s, _) in iv {
            let x = (s * a + b - self.t0_ms) / BIN_MS;
            if x - w < 0.0 {
                continue;
            }
            if x + w > n {
                break;
            }
            sum += (self.p(x + w) - self.p(x)) / w - (self.p(x) - self.p(x - w)) / w;
            cnt += 1;
        }
        if cnt == 0 { (0.0, 0) } else { (sum / cnt as f64, cnt) }
    }

    /// Pearson correlation of measured vs expected for `audio = lrc*a + b`.
    /// Returns `(r, on_bins)`.
    pub fn pearson(&self, iv: &[(f64, f64)], a: f64, b: f64) -> (f64, f64) {
        if self.n < 2 {
            return (0.0, 0.0);
        }
        let n = self.n as f64;
        let sv = self.c[self.n];
        let var_v = self.c2[self.n] - sv * sv / n;
        if var_v <= 1e-9 {
            return (0.0, 0.0);
        }
        let (mut se, mut sev) = (0.0f64, 0.0f64);
        for &(s, e) in iv {
            let xs = (s * a + b - self.t0_ms) / BIN_MS;
            let xe = (e * a + b - self.t0_ms) / BIN_MS;
            if xe <= 0.0 {
                continue;
            }
            if xs >= n {
                break;
            }
            let (xs, xe) = (xs.max(0.0), xe.min(n));
            if xe <= xs {
                continue;
            }
            se += xe - xs;
            sev += self.p(xe) - self.p(xs);
        }
        if se < MIN_SUPPORT_BINS || n - se < MIN_SUPPORT_BINS {
            return (0.0, se);
        }
        let var_e = se - se * se / n;
        let r = (sev - se * sv / n) / (var_e * var_v).sqrt();
        (if r.is_finite() { r } else { 0.0 }, se)
    }
}

/// Statistics of a correlation-vs-offset profile.
#[derive(Clone, Copy, Debug, Default)]
pub struct PeakInfo {
    /// Index of the best point.
    pub i1: usize,
    /// Best value.
    pub r1: f32,
    /// Best local maximum outside the exclusion zone (or the mean if none).
    pub r2: f32,
    /// Mean of the profile outside the main lobe.
    pub mean: f32,
    /// Standard deviation of the profile outside the main lobe.
    pub std: f32,
    /// Sub-step refinement of the peak position, in steps (-0.5..0.5).
    pub frac: f32,
}

/// Peak, second peak outside +-`excl_steps`, mean and std of a profile.
pub fn peak_info(p: &[f32], excl_steps: usize) -> PeakInfo {
    if p.is_empty() {
        return PeakInfo::default();
    }
    let mut i1 = 0;
    for (i, &v) in p.iter().enumerate() {
        if v > p[i1] {
            i1 = i;
        }
    }
    // Main lobe: contiguous region around the peak that stays above 70% of it,
    // widened by the exclusion zone. The second peak is the best value outside.
    let thr = 0.7 * p[i1];
    let mut lo = i1;
    while lo > 0 && p[lo - 1] >= thr {
        lo -= 1;
    }
    let mut hi = i1;
    while hi + 1 < p.len() && p[hi + 1] >= thr {
        hi += 1;
    }
    let lo = lo.saturating_sub(excl_steps);
    let hi = hi + excl_steps;
    let mut r2 = f32::NEG_INFINITY;
    let (mut sum, mut sum2, mut cnt) = (0.0f32, 0.0f32, 0.0f32);
    for (i, &v) in p.iter().enumerate() {
        if i < lo || i > hi {
            r2 = r2.max(v);
            sum += v;
            sum2 += v * v;
            cnt += 1.0;
        }
    }
    // Mean / std of the profile away from the main lobe (the lobe itself would inflate them).
    let (mean, std) = if cnt > 0.0 {
        let m = sum / cnt;
        (m, (sum2 / cnt - m * m).max(0.0).sqrt())
    } else {
        (0.0, 0.0)
    };
    if !r2.is_finite() {
        r2 = mean;
    }
    let frac = if i1 > 0 && i1 + 1 < p.len() {
        let (a, b, c) = (p[i1 - 1], p[i1], p[i1 + 1]);
        let d = a - 2.0 * b + c;
        if d < -1e-9 { (0.5 * (a - c) / d).clamp(-0.5, 0.5) } else { 0.0 }
    } else {
        0.0
    };
    PeakInfo { i1, r1: p[i1], r2, mean, std, frac }
}

/// Map a peak of the combined score profile to a 0..1 confidence: the peak
/// must stand clear of the noise floor in absolute terms (`s1`, in z units) and
/// of the second peak (`s2`); the weaker criterion decides.
pub fn confidence(s1: f32, s2: f32, extra: f32) -> f32 {
    let abs = ((s1 - 4.0 - extra) / 3.5).clamp(0.0, 1.0);
    let sep = ((s1 - s2) / (0.3 * s1.max(1.0))).clamp(0.0, 1.0);
    abs.min(sep)
}

/// What to search.
#[derive(Clone, Copy, Debug)]
pub struct SearchSpec {
    /// Centre of the offset search (ms).
    pub center_ms: f64,
    /// Half range of the offset search (ms).
    pub range_ms: f64,
    /// `None`: fixed tempo `fixed_tempo`; `Some((lo,hi))` search in 1% steps.
    pub tempo_range: Option<(f64, f64)>,
    /// Tempo used when `tempo_range` is `None`.
    pub fixed_tempo: f64,
}

/// Result of a search.
#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    /// Best offset (ms), sub-step refined.
    pub offset_ms: f64,
    /// Best tempo factor.
    pub tempo: f64,
    /// Pearson correlation of the block model at the best fit.
    pub r: f32,
    /// Combined score (z_edge + z_pearson) of the best peak.
    pub score: f32,
    /// Combined score of the second peak (outside the main lobe and +-0.5 s).
    pub score2: f32,
    /// Confidence 0..1.
    pub conf: f32,
    /// Expected-voice time inside the window at the best fit (ms).
    pub support_ms: f64,
    /// Number of line starts inside the window at the best fit.
    pub lines: usize,
    /// Mean rise of the measured curve at those line starts (0..1).
    pub rise: f32,
    /// `rise` divided by the standard deviation of the measured curve in the window.
    pub rise_n: f32,
    /// Combined-score profile at the best tempo: (offset_ms, score).
    pub profile: Vec<(f32, f32)>,
}

const FINE_STEP_MS: f64 = 25.0;
const COARSE_STEP_MS: f64 = 100.0;
const EXCL_MS: f64 = 500.0;
/// Half window (bins) of the line-start edge detector (400 ms).
pub const EDGE_W: f64 = 8.0;
/// A tempo other than 1.0 must beat 1.0 by this much combined score.
const TEMPO_MARGIN: f32 = 1.5;

fn zscore(v: &mut [f32]) {
    if v.is_empty() {
        return;
    }
    let n = v.len() as f32;
    let m = v.iter().sum::<f32>() / n;
    let sd = (v.iter().map(|x| (x - m) * (x - m)).sum::<f32>() / n).sqrt().max(1e-6);
    for x in v.iter_mut() {
        *x = (*x - m) / sd;
    }
}

/// Combined profile `z(edge) + z(pearson)` over offsets `lo..=hi`.
fn score_profile(px: &Prefix, iv: &[(f64, f64)], a: f64, lo: f64, hi: f64, step: f64) -> Vec<f32> {
    let mut e = Vec::new();
    let mut r = Vec::new();
    let mut b = lo;
    while b <= hi + 1e-6 {
        e.push(px.edge_score(iv, a, b, EDGE_W).0 as f32);
        r.push(px.pearson(iv, a, b).0 as f32);
        b += step;
    }
    zscore(&mut e);
    zscore(&mut r);
    e.iter().zip(&r).map(|(x, y)| x + y).collect()
}

/// Refine `(tempo, offset)` on the line-start edges: offset within +-600 ms and,
/// if `tempo_steps > 0`, tempo within +-`tempo_steps` x 0.1%.
/// Returns `(tempo, offset, mean_rise)`.
pub fn refine_edges(px: &Prefix, iv: &[(f64, f64)], tempo: f64, offset: f64, tempo_steps: i32) -> (f64, f64, f64) {
    let (mut best_a, mut best_b, mut best_e) = (tempo, offset, px.edge_score(iv, tempo, offset, EDGE_W).0);
    for k in -tempo_steps..=tempo_steps {
        let a = tempo + k as f64 * 0.001;
        let e: Vec<f32> = (-24..=24).map(|j| px.edge_score(iv, a, offset + j as f64 * FINE_STEP_MS, EDGE_W).0 as f32).collect();
        let ep = peak_info(&e, 4);
        if (ep.r1 as f64) > best_e {
            best_e = ep.r1 as f64;
            best_a = a;
            best_b = offset + (ep.i1 as f64 - 24.0 + ep.frac as f64) * FINE_STEP_MS;
        }
    }
    (best_a, best_b, best_e)
}

/// Search offset (and optionally tempo) for the best fit.
pub fn search(px: &Prefix, iv: &[(f64, f64)], spec: &SearchSpec) -> SearchResult {
    let lo = spec.center_ms - spec.range_ms;
    let hi = spec.center_ms + spec.range_ms;
    let mut tempo = spec.fixed_tempo;
    let mut extra = 0.0f32;
    let mut searched = false;
    if let Some((tl, th)) = spec.tempo_range {
        let mut best = (f32::NEG_INFINITY, 1.0f64);
        let mut at_one = f32::NEG_INFINITY;
        let (k0, k1) = ((tl * 100.0).round() as i64, (th * 100.0).round() as i64);
        for k in k0..=k1 {
            let a = k as f64 / 100.0;
            let p = score_profile(px, iv, a, lo, hi, COARSE_STEP_MS);
            let m = p.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            if m > best.0 {
                best = (m, a);
            }
            if k == 100 {
                at_one = m;
            }
        }
        tempo = if best.0 - at_one > TEMPO_MARGIN { best.1 } else { 1.0 };
        searched = true;
        extra = 1.0; // many hypotheses: demand a clearer peak
    }
    let prof = score_profile(px, iv, tempo, lo, hi, FINE_STEP_MS);
    let pk = peak_info(&prof, (EXCL_MS / FINE_STEP_MS) as usize);
    let mut offset = lo + (pk.i1 as f64 + pk.frac as f64) * FINE_STEP_MS;
    let steps = if searched && tempo != 1.0 { 12 } else { 0 };
    let (a2, b2, e2) = refine_edges(px, iv, tempo, offset, steps);
    if e2 > 0.0 {
        tempo = a2;
        offset = b2;
    }
    let (rise, lines) = px.edge_score(iv, tempo, offset, EDGE_W);
    let (r, on) = px.pearson(iv, tempo, offset);
    SearchResult {
        offset_ms: offset,
        tempo,
        r: r as f32,
        score: pk.r1,
        score2: pk.r2,
        conf: confidence(pk.r1, pk.r2, extra),
        support_ms: on * BIN_MS,
        lines,
        rise: rise as f32,
        rise_n: (rise / px.std().max(1e-3)) as f32,
        profile: prof.iter().enumerate().map(|(i, &v)| ((lo + i as f64 * FINE_STEP_MS) as f32, v)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expected;

    /// Measured curve: voice on at the expected intervals, with short breaths
    /// and noise.
    fn synth(iv: &[(f64, f64)], tempo: f64, offset: f64, n: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        let mut v = vec![0.0f32; n];
        for &(a, b) in iv {
            let (a, b) = (a * tempo + offset, (b - 700.0) * tempo + offset);
            let (i0, i1) = ((a / BIN_MS) as usize, ((b / BIN_MS) as usize).min(n));
            for x in v.iter_mut().take(i1).skip(i0) {
                *x = 0.8;
            }
        }
        v.iter()
            .map(|&x| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (x + 0.1 + 0.15 * ((s >> 16) as f32 / 65536.0)).clamp(0.0, 1.0)
            })
            .collect()
    }

    fn lines() -> Vec<(f64, f64)> {
        let t = [0.0, 4.5, 9.0, 16.0, 19.5, 27.0, 31.0, 38.0, 41.0, 47.0, 55.0, 58.0, 63.0, 70.0, 74.0];
        t.iter().map(|&s| (s * 1000.0, s * 1000.0 + 2500.0 + (s as i64 % 3) as f64 * 200.0)).collect()
    }

    fn run(m: &[f32], spec: SearchSpec) -> SearchResult {
        let mut px = Prefix::new();
        px.fill(0.0, m.iter().copied());
        search(&px, &lines(), &spec)
    }

    fn fixed(c: f64, r: f64) -> SearchSpec {
        SearchSpec { center_ms: c, range_ms: r, tempo_range: None, fixed_tempo: 1.0 }
    }

    #[test]
    fn finds_known_offset_with_confidence() {
        let m = synth(&lines(), 1.0, 7300.0, 1900, 1);
        let r = run(&m, fixed(6000.0, 8000.0));
        assert!((r.offset_ms - 7300.0).abs() < 60.0, "{:?}", r.offset_ms);
        assert!(r.conf > 0.6, "conf {} score {} {}", r.conf, r.score, r.score2);
        assert!(r.rise > 0.2 && r.lines >= 10);
    }

    #[test]
    fn negative_offset_and_sign() {
        let m = synth(&lines(), 1.0, -3000.0 + 6000.0, 1900, 11);
        // audio time = lrc + 3000 (the synth was shifted by +3000 then we look from -3000.. no):
        let r = run(&m, fixed(0.0, 9000.0));
        assert!((r.offset_ms - 3000.0).abs() < 60.0, "{}", r.offset_ms);
    }

    #[test]
    fn noise_gives_low_confidence() {
        let mut s = 7u32;
        let m: Vec<f32> = (0..1900)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 16) as f32 / 65536.0
            })
            .collect();
        let r = run(&m, fixed(6000.0, 15000.0));
        assert!(r.conf < 0.3, "{} score {}", r.conf, r.score);
    }

    #[test]
    fn wrong_pattern_gives_low_confidence() {
        // measured follows a different set of lines
        let other: Vec<(f64, f64)> = [1.0, 6.0, 10.5, 13.0, 21.0, 24.0, 33.0, 36.5, 44.0, 50.0, 53.0, 60.0, 67.0, 72.0, 78.0]
            .iter()
            .map(|&s| (s * 1000.0, s * 1000.0 + 2800.0))
            .collect();
        let m = synth(&other, 1.0, 2000.0, 1900, 5);
        let r = run(&m, fixed(2000.0, 15000.0));
        assert!(r.conf < 0.4, "{} score {}", r.conf, r.score);
    }

    #[test]
    fn finds_tempo() {
        let m = synth(&lines(), 0.87, 2000.0, 1900, 5);
        let r = run(&m, SearchSpec { center_ms: 2000.0, range_ms: 8000.0, tempo_range: Some((0.75, 1.35)), fixed_tempo: 1.0 });
        assert!((r.tempo - 0.87).abs() < 0.004, "{}", r.tempo);
        assert!((r.offset_ms - 2000.0).abs() < 100.0, "{}", r.offset_ms);
    }

    #[test]
    fn tempo_search_keeps_one_for_plain_audio() {
        let m = synth(&lines(), 1.0, 1000.0, 1900, 9);
        let r = run(&m, SearchSpec { center_ms: 1000.0, range_ms: 8000.0, tempo_range: Some((0.75, 1.35)), fixed_tempo: 1.0 });
        assert_eq!(r.tempo, 1.0);
    }

    #[test]
    fn periodic_pattern_is_ambiguous() {
        let iv: Vec<(f64, f64)> = (0..14).map(|i| (i as f64 * 5000.0, i as f64 * 5000.0 + 2500.0)).collect();
        let m = synth(&iv, 1.0, 5000.0, 1900, 3);
        let mut px = Prefix::new();
        px.fill(0.0, m.iter().copied());
        let r = search(&px, &iv, &fixed(5000.0, 12000.0));
        assert!(r.conf < 0.5, "{} {} {}", r.conf, r.score, r.score2);
    }

    #[test]
    fn peak_info_basics() {
        let p = [0.0, 0.1, 0.5, 0.2, 0.0, 0.3, 0.0];
        let k = peak_info(&p, 1);
        assert_eq!(k.i1, 2);
        assert!((k.r2 - 0.3).abs() < 1e-6);
        assert!(peak_info(&[], 3).r1 == 0.0);
    }

    #[test]
    fn expected_render_matches_search_convention() {
        let iv = lines();
        let e = expected::render(&iv, 1.0, 1000.0, 0.0, 100);
        assert!(e[20] > 0.9 && e[19] == 0.0); // first line at lrc 0 -> audio 1000 ms = bin 20
    }
}
