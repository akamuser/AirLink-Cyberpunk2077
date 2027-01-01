//! Line times for lyrics that have none: the lines are spread over the song by their length, between the lines
//! the player placed by hand. A guess, and treated as one: the result is never [`Lyrics::synced`].
//!
//! Typical error of a line, 79 songs with known times: 8.9 s with nothing placed, 8.4 s with only the first
//! line, 2.3 s with three lines over the text, 1.0 s with six, 0.8 s with the start of every verse.

use crate::lrc::{Line, Lyrics, MAX_LINES};
use crate::text::{fold, syllables};

// Fitted on 63 songs whose real times are known (a line is then typically 8 s off, and not better with a
// longer pause between verses).
/// Part of the song before the first line, but not more than [`INTRO_MAX_MS`].
const INTRO: f64 = 0.07;
const INTRO_MAX_MS: f64 = 20_000.0;
/// Part of the song after the last line.
const OUTRO: f64 = 0.08;
/// Every line costs this many syllables on top of its own: breath, held notes.
const LINE_BASE: f64 = 8.0;
/// Pause between two verses, in average lines.
const VERSE_GAP: f64 = 0.5;

/// A line of the plain text that is sung.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SungLine<'a> {
    pub text: &'a str,
    /// About how many syllables it has.
    pub syllables: f64,
    /// A new verse starts with it (never the first line).
    pub verse: bool,
}

impl Lyrics {
    /// The lines of the plain text that are sung: no section names, no blank lines.
    pub fn sung_lines(&self) -> Vec<SungLine<'_>> {
        let mut out: Vec<SungLine> = Vec::new();
        let mut verse = false;
        for l in self.plain.as_deref().unwrap_or("").lines() {
            match sung(l) {
                Some(text) if out.len() < MAX_LINES => {
                    out.push(SungLine { text, syllables: text.chars().map(syllables).sum(), verse: std::mem::take(&mut verse) });
                }
                Some(_) => break,
                None => verse = !out.is_empty(),
            }
        }
        // A blank line after almost every line is only spacing.
        if out.iter().filter(|l| l.verse).count() * 2 > out.len() {
            out.iter_mut().for_each(|l| l.verse = false);
        }
        out
    }

    /// The plain text with guessed times for a song of `song_ms`. `None` when there is no text to sing.
    /// `placed`: number of the line in [`sung_lines`](Self::sung_lines) and its start (ms), both rising.
    pub fn estimated(&self, song_ms: u64, placed: &[(usize, i64)]) -> Option<Lyrics> {
        let mut lines = spread(&self.sung_lines(), song_ms as f64);
        place(&mut lines, placed, song_ms as f64);
        (!lines.is_empty()).then(|| Lyrics { lines, synced: false, ..self.clone() })
    }
}

/// The text of a line to sing: without a leading "[...]", `None` for section names ("[Chorus]", "Verse 2:").
fn sung(line: &str) -> Option<&str> {
    let mut s = line.trim();
    for (open, close) in [('[', ']'), ('\u{3010}', '\u{3011}')] {
        if let Some((_, rest)) = s.strip_prefix(open).and_then(|r| r.split_once(close)) {
            s = rest.trim();
        }
    }
    let f = fold(s);
    // Without the count: "verse 2", "chorus x2".
    let name = f.trim_end_matches(|c: char| c.is_ascii_digit() || c == 'x' || c == ' ');
    let section = matches!(
        name,
        "verse" | "chorus" | "pre chorus" | "prechorus" | "post chorus" | "bridge" | "intro" | "outro" | "refrain" | "hook" | "interlude" | "instrumental"
    );
    (!s.is_empty() && !section).then_some(s)
}

fn spread(sung_lines: &[SungLine], song_ms: f64) -> Vec<Line> {
    let total: f64 = sung_lines.iter().map(|l| LINE_BASE + l.syllables).sum();
    let verses = sung_lines.iter().filter(|l| l.verse).count();
    let gap = VERSE_GAP * total / sung_lines.len().max(1) as f64;

    let mut at = (song_ms * INTRO).min(INTRO_MAX_MS);
    let per_syllable = (song_ms * (1.0 - OUTRO) - at) / (total + gap * verses as f64).max(1.0);
    let line = |t: f64, text: &str| Line { t_ms: t as i64, text: text.to_string(), words: None };
    let mut out = Vec::with_capacity(sung_lines.len() + verses + 1);
    for l in sung_lines {
        if l.verse {
            out.push(line(at, ""));
            at += gap * per_syllable;
        }
        out.push(line(at, l.text));
        at += (LINE_BASE + l.syllables) * per_syllable;
    }
    if !out.is_empty() {
        out.push(line(at, "")); // the last line does not stay until the end
    }
    out
}

/// Moves the lines so that the placed ones start where they should; those between keep their proportions.
fn place(lines: &mut [Line], placed: &[(usize, i64)], song_ms: f64) {
    let sung: Vec<f64> = lines.iter().filter(|l| !l.text.is_empty()).map(|l| l.t_ms as f64).collect();
    let at: Vec<(f64, f64)> = placed.iter().filter_map(|&(i, ms)| Some((*sung.get(i)?, (ms as f64).clamp(0.0, song_ms)))).collect();
    let (Some(&first), Some(&last), Some(end)) = (at.first(), at.last(), lines.last().map(|l| l.t_ms as f64)) else { return };
    // The rest of the text ends where it did, unless that leaves it less than a quarter of its time.
    let new_end = end.max(last.1 + (end - last.0) * 0.25).min(song_ms);
    for l in lines {
        let t = l.t_ms as f64;
        let i = at.partition_point(|a| a.0 <= t);
        let new = if i == 0 {
            first.1 - (first.0 - t) * (first.1 / first.0.max(1.0)).min(1.0)
        } else {
            let (from, to) = (at[i - 1], at.get(i).copied().unwrap_or((end, new_end)));
            from.1 + (t - from.0) * (to.1 - from.1) / (to.0 - from.0).max(1.0)
        };
        l.t_ms = new.round() as i64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn est(text: &str, ms: u64) -> Vec<(i64, String)> {
        let l = Lyrics::from_plain(text).estimated(ms, &[]).expect("lines");
        assert!(!l.synced, "a guess is not synced");
        assert!(l.lines.windows(2).all(|w| w[0].t_ms <= w[1].t_ms), "in order");
        assert!(l.lines.iter().all(|x| x.t_ms >= 0 && (x.t_ms as u64) < ms), "inside the song");
        l.lines.into_iter().map(|x| (x.t_ms, x.text)).collect()
    }

    #[test]
    fn longer_lines_get_more_time_and_verses_a_pause() {
        let v = est("[Verse 1: Somebody]\nshort\na line that is a good deal longer than that\n\n(Chorus)\n[x2] la la\nVerse 2:\nend", 200_000);
        let text: Vec<&str> = v.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(text, ["short", "a line that is a good deal longer than that", "", "la la", "", "end", ""]);
        assert_eq!(v[0].0, 14_000, "room for the intro");
        assert!((v[6].0 - 184_000).abs() <= 1, "and the outro: {}", v[6].0);
        assert!(v[2].0 - v[1].0 > (v[1].0 - v[0].0) * 2, "{v:?}");
        assert!(v[3].0 > v[2].0, "a pause");
        // The start of a long song is not a minute of nothing.
        assert_eq!(est("a", 1_000_000)[0].0, 20_000);
    }

    #[test]
    fn scripts_without_spaces_are_weighed_by_their_characters() {
        // Japanese, Korean, Chinese, Cyrillic, Arabic, Thai: a word, and the same word several times.
        for (one, times) in [("\u{3042}\u{3044}\u{6b4c}", 4), ("\u{c0ac}\u{b791}\u{d574}", 3), ("\u{6211}\u{7231}\u{4f60}", 3), ("\u{043b}\u{044e}\u{0431}\u{043e}\u{0432}\u{044c}", 4), ("\u{062d}\u{0628}\u{064a}\u{0628}\u{064a}", 4), ("\u{0e23}\u{0e31}\u{0e01}", 8)] {
            let v = est(&format!("{one}\n{}\n{one}", one.repeat(times)), 157_048);
            assert_eq!(v.len(), 4);
            assert_eq!(v[1].1, one.repeat(times));
            assert!(v[2].0 - v[1].0 > (v[1].0 - v[0].0) * 5 / 4, "{v:?}");
        }
    }

    #[test]
    fn placed_lines_start_where_the_player_wants() {
        let l = Lyrics::from_plain("one\ntwo\n\nthree\nfour\n\nfive\nsix");
        let est = |placed: &[(usize, i64)]| -> Vec<i64> {
            let v = l.estimated(100_000, placed).unwrap().lines;
            assert!(v.windows(2).all(|w| w[0].t_ms <= w[1].t_ms) && v[0].t_ms >= 0 && v.last().unwrap().t_ms <= 100_000, "{placed:?}: {v:?}");
            v.iter().filter(|l| !l.text.is_empty()).map(|l| l.t_ms).collect()
        };
        let free = est(&[]);
        let one = est(&[(0, 30_000)]);
        assert_eq!(one[0], 30_000);
        assert!((1..6).all(|i| one[i] > free[i]) && one[5] < 92_000, "all move, inside the song: {one:?}");
        let v = est(&[(0, 10_000), (2, 50_000), (4, 60_000)]);
        assert_eq!((v[0], v[2], v[4]), (10_000, 50_000, 60_000));
        assert!((20_000..45_000).contains(&v[1]) && (52_000..59_000).contains(&v[3]), "{v:?}");
        // A line in the middle takes those before it along, but not over the start.
        assert_eq!(est(&[(2, free[2] + 5_000)])[0], free[0] + 5_000);
        assert!(est(&[(2, 3_000)])[..2].iter().all(|t| *t < 3_000));
        // The edges, a line that does not exist, and more of them than fit.
        for odd in [&[(5, 100_000)][..], &[(0, 0)], &[(5, 0)], &[(0, 99_999)], &[(0, -5), (1, 999_999)], &[(77, 5)]] {
            assert_eq!(est(odd).len(), 6);
        }
        assert_eq!(est(&[(77, 5)]), free);
    }

    #[test]
    fn one_line_many_lines_and_no_lines() {
        assert_eq!(est("only", 100_000), [(7_000, "only".to_string()), (92_000, String::new())]);
        let many = "la\n".repeat(MAX_LINES + 50);
        assert_eq!(est(&many, 1_000).len(), MAX_LINES + 1);
        // Every line followed by a blank one: no verses.
        assert!(est("a\n\nb\n\nc\n\nd", 60_000)[..4].iter().all(|x| !x.1.is_empty()));
        for none in ["", " \n\n", "[Instrumental]", "[Intro]\n\nChorus x2\n"] {
            assert!(Lyrics::from_plain(none).estimated(200_000, &[]).is_none(), "{none:?}");
        }
        assert!(Lyrics::parse_lrc("[00:01.00]timed").estimated(200_000, &[]).is_none(), "no plain text");
    }
}
