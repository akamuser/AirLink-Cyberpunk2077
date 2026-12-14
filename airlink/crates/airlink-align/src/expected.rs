//! Expected vocal curve built from LRC lines.

use crate::dsp::BIN_MS;

/// Default cap for how long one line is assumed to be sung.
pub const LINE_CAP_MS: i64 = 6000;

/// True if the text carries no lyrics (empty, or only music notes / brackets).
pub fn is_blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || matches!(c, '♪' | '♫' | '♬' | '-' | '_' | '.' | '*' | '#'))
}

/// "Voice on" intervals in LRC milliseconds, sorted, non-overlapping.
/// A line is on from its timestamp until the next line, capped at `cap_ms`.
/// Blank lines and gaps are off.
pub fn intervals(lines: &[(i64, String)], cap_ms: i64) -> Vec<(f64, f64)> {
    let mut idx: Vec<usize> = (0..lines.len()).collect();
    idx.sort_by_key(|&i| lines[i].0);
    let mut out = Vec::with_capacity(lines.len());
    for (n, &i) in idx.iter().enumerate() {
        let (t, text) = (&lines[i].0, &lines[i].1);
        if is_blank(text) {
            continue;
        }
        let next = idx.get(n + 1).map(|&j| lines[j].0).unwrap_or(i64::MAX);
        let end = next.min(t.saturating_add(cap_ms));
        if end > *t {
            out.push((*t as f64, end as f64));
        }
    }
    out
}

/// Time of the first non-blank line, if any.
pub fn first_line_ms(lines: &[(i64, String)]) -> Option<i64> {
    lines.iter().filter(|(_, s)| !is_blank(s)).map(|(t, _)| *t).min()
}

/// Sample the expected curve (fraction of each bin that is "on") for the
/// mapping `audio_ms = lrc_ms * tempo + offset_ms`, for bins starting at
/// `t0_ms`.
pub fn render(iv: &[(f64, f64)], tempo: f64, offset_ms: f64, t0_ms: f64, n_bins: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; n_bins];
    for &(s, e) in iv {
        let xs = (s * tempo + offset_ms - t0_ms) / BIN_MS;
        let xe = (e * tempo + offset_ms - t0_ms) / BIN_MS;
        if xe <= 0.0 || xs >= n_bins as f64 {
            continue;
        }
        let first = xs.max(0.0).floor() as usize;
        let last = (xe.min(n_bins as f64).ceil() as usize).min(n_bins);
        for (b, slot) in v.iter_mut().enumerate().take(last).skip(first) {
            let cov = (xe.min(b as f64 + 1.0) - xs.max(b as f64)).max(0.0);
            *slot += cov as f32;
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(t: i64, s: &str) -> (i64, String) {
        (t, s.to_string())
    }

    #[test]
    fn caps_and_blank_lines() {
        let lines = [l(0, "a"), l(3000, "b"), l(20000, ""), l(30000, "c"), l(31000, "d")];
        let iv = intervals(&lines, 6000);
        assert_eq!(iv, vec![(0.0, 3000.0), (3000.0, 9000.0), (30000.0, 31000.0), (31000.0, 37000.0)]);
    }

    #[test]
    fn unsorted_input_and_notes() {
        let lines = [l(5000, "b"), l(0, "a"), l(8000, "♪")];
        let iv = intervals(&lines, 6000);
        assert_eq!(iv, vec![(0.0, 5000.0), (5000.0, 8000.0)]);
        assert_eq!(first_line_ms(&lines), Some(0));
        assert!(intervals(&[], 6000).is_empty());
    }

    #[test]
    fn render_sign_convention() {
        // line at LRC 1000..2000, offset +500 ms -> on at 1500..2500 audio ms
        let v = render(&[(1000.0, 2000.0)], 1.0, 500.0, 0.0, 100);
        assert_eq!(v[29], 0.0);
        assert!((v[30] - 1.0).abs() < 1e-6);
        assert!((v[49] - 1.0).abs() < 1e-6);
        assert_eq!(v[50], 0.0);
        // tempo 2 doubles positions
        let v = render(&[(1000.0, 2000.0)], 2.0, 0.0, 0.0, 100);
        assert!((v[40] - 1.0).abs() < 1e-6 && v[39] == 0.0 && v[80] == 0.0);
    }
}
