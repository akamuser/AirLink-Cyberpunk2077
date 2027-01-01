//! Unicode folding and similarity helpers used for matching.

use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// NFKC + accent/case folding + small alias table, punctuation to single
/// spaces. Used for comparison only; display text is never folded.
pub fn fold(s: &str) -> String {
    let mut pre = String::with_capacity(s.len());
    for c in s.chars().take(1000) {
        match c {
            '$' => pre.push('s'),
            '&' => pre.push_str(" and "),
            '\u{00f8}' | '\u{00d8}' => pre.push('o'),
            '\u{00df}' => pre.push_str("ss"),
            '\u{00e6}' | '\u{00c6}' => pre.push_str("ae"),
            '\u{0153}' | '\u{0152}' => pre.push_str("oe"),
            '\u{0111}' | '\u{0110}' => pre.push('d'),
            '\u{0142}' | '\u{0141}' => pre.push('l'),
            '\u{2019}' | '\u{2018}' | '\'' | '`' => {} // don't -> dont
            '\u{200b}'..='\u{200f}' | '\u{0640}' => {}  // invisible joiners and the Arabic stretch mark
            _ => pre.push(c),
        }
    }
    let stripped: String = pre
        .nfkd()
        // Accents, and the Arabic vowel and hamza marks, which are often left out.
        .filter(|c| !matches!(c, '\u{0300}'..='\u{036f}' | '\u{064b}'..='\u{0655}' | '\u{0670}'))
        .nfc()
        .collect();
    let mut out = String::with_capacity(stripped.len());
    let mut last_space = true;
    for c in stripped.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if is_combining_mark(c) {
            out.push(c); // Thai tone, Hindi virama: part of a word, not a gap
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Artist names that differ only in spacing: "fayewebster", "faye-webster", "FayeWebster" (SoundCloud and
/// YouTube handles) are Faye Webster. Not for titles: "Nowhere" and "Now Here" are two songs.
pub fn same_artist(a: &str, b: &str) -> bool {
    same_artist_folded(&fold(a), &fold(b))
}

pub(crate) fn same_artist_folded(a: &str, b: &str) -> bool {
    let glued = |s: &str| s.replace(' ', "");
    !a.is_empty() && glued(a) == glued(b)
}

/// The same artist as far as names tell: spacing aside, with a typo, or with more words around it
/// ("Drake, Future", "Drake - Topic"). Stricter than a similarity: "John Legend" is close to "John Lennon".
pub(crate) fn artist_fits_folded(a: &str, b: &str) -> bool {
    let (ta, tb) = (tokens(a), tokens(b));
    let (short, long) = if ta.len() <= tb.len() { (ta, tb) } else { (tb, ta) };
    let inside = !short.is_empty() && short.iter().all(|t| long.contains(t));
    inside || same_artist_folded(a, b) || similarity_folded(a, b) >= 0.85
}

/// About how long `c` takes to sing, in syllables. An alphabet needs several letters for one; Japanese kana
/// and Korean are one each, a Chinese character is one to three.
pub(crate) fn syllables(c: char) -> f64 {
    match c {
        '\u{3041}'..='\u{30ff}' | '\u{ff66}'..='\u{ff9d}' if c.is_alphanumeric() => 1.0,
        '\u{ac00}'..='\u{d7a3}' => 1.2,
        '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{3ffff}' => 1.6,
        _ if c.is_alphanumeric() => 0.36,
        _ => 0.0,
    }
}

fn tokens(s: &str) -> Vec<&str> {
    s.split(' ').filter(|t| !t.is_empty()).collect()
}

/// Similarity in 0..=1 of two display strings (folded internally).
pub fn similarity(a: &str, b: &str) -> f32 {
    similarity_folded(&fold(a), &fold(b))
}

/// Like [`similarity`] for strings already passed through [`fold`].
pub fn similarity_folded(a: &str, b: &str) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let lev = strsim::normalized_levenshtein(a, b);
    let mut ta = tokens(a);
    let mut tb = tokens(b);
    ta.sort_unstable();
    tb.sort_unstable();
    let sorted = strsim::normalized_levenshtein(&ta.join(" "), &tb.join(" "));
    // Where a character is a syllable or a word, one that differs means more than one letter does.
    let dense = |s: &str| s.chars().any(|c| syllables(c) >= 1.0);
    let by_char = if dense(a) && dense(b) { lev.max(sorted).powi(2) } else { lev.max(sorted) };
    // Whole-word containment ("passionfruit" in "passionfruit remastered").
    let (short, long) = if ta.len() <= tb.len() { (&ta, &tb) } else { (&tb, &ta) };
    let contain = if !short.is_empty() && short.len() < long.len() && short.iter().all(|t| long.contains(t)) {
        let ls = short.join(" ").chars().count() as f64;
        let ll = long.join(" ").chars().count() as f64;
        0.72 + 0.2 * (ls / ll.max(1.0))
    } else {
        0.0
    };
    by_char.max(contain) as f32
}

/// Best similarity of `a` against any of `candidates`.
pub fn best_similarity(a: &str, candidates: &[String]) -> f32 {
    candidates.iter().map(|c| similarity(a, c)).fold(0.0, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding() {
        assert_eq!(fold("Beyoncé"), "beyonce");
        assert_eq!(fold("$uicideboy$"), "suicideboys");
        assert_eq!(fold("A$AP Rocky"), "asap rocky");
        assert_eq!(fold("Don’t  Stop!"), "dont stop");
        assert_eq!(fold("ＡＢＣ１２３"), "abc123");
        assert_eq!(fold("Мария"), "мария");
        assert_eq!(fold("米津玄師 - ひまわり"), "米津玄師 ひまわり");
        assert_eq!(fold("Mötley Crüe"), "motley crue");
        assert_eq!(fold("Simon & Garfunkel"), "simon and garfunkel");
        assert_eq!(fold(""), "");
        assert_eq!(fold("!!!"), "");
        // Other scripts: accents of their own, full and half width, marks inside a word.
        assert_eq!(fold("\u{ff92}\u{ff7d}\u{ff9e}\u{ff8f}"), "\u{30e1}\u{30ba}\u{30de}");
        assert_eq!(fold("\u{0e01}\u{0e48}\u{0e2d}\u{0e19}"), "\u{0e01}\u{0e48}\u{0e2d}\u{0e19}", "Thai tone mark");
        assert_eq!(fold("\u{0645}\u{064e}\u{0631}\u{0640}\u{062d}\u{0628}\u{0627}"), "\u{0645}\u{0631}\u{062d}\u{0628}\u{0627}", "Arabic");
        assert_eq!(fold("\u{0623}\u{0646}\u{062a}"), "\u{0627}\u{0646}\u{062a}", "Arabic alef with hamza");
        assert_eq!(fold("\u{0401}\u{043b}\u{043a}\u{0430}"), "\u{0435}\u{043b}\u{043a}\u{0430}", "Cyrillic io");
        assert_eq!(fold("\u{1112}\u{1161}\u{11ab}"), "\u{d55c}", "Korean in pieces");
    }

    #[test]
    fn artist_names_ignore_spacing_only() {
        for a in ["fayewebster", "faye-webster", "faye_webster", "FayeWebster", "Faye Webster"] {
            assert!(same_artist(a, "Faye Webster"), "{a}");
        }
        assert!(same_artist("\u{7c73}\u{6d25} \u{7384}\u{5e2b}", "\u{7c73}\u{6d25}\u{7384}\u{5e2b}"));
        for b in ["Faye West", "Webster Faye", "fayewebsterfan", "", "!!!"] {
            assert!(!same_artist("fayewebster", b), "{b}");
        }
        assert!(!same_artist("", "") && !same_artist("!!!", "???"));
    }

    #[test]
    fn one_other_character_weighs_more_in_dense_scripts() {
        // "rainy day" / "snowy day", and two people who share a surname.
        assert!(similarity("\u{96e8}\u{306e}\u{65e5}", "\u{96ea}\u{306e}\u{65e5}") < 0.5);
        assert!(similarity("\u{5c71}\u{7530}\u{592a}\u{90ce}", "\u{5c71}\u{7530}\u{82b1}\u{5b50}") < 0.5);
        assert_eq!(similarity("\u{591c}\u{660e}\u{3051}", "\u{591c}\u{660e}\u{3051}"), 1.0);
        // A whole word more is still the same name.
        assert!(similarity("\u{521d}\u{97f3}\u{30df}\u{30af}", "\u{521d}\u{97f3}\u{30df}\u{30af}\u{3001}\u{91cd}\u{97f3}\u{30c6}\u{30c8}") > 0.7);
    }

    #[test]
    fn similarity_basics() {
        assert_eq!(similarity("Passionfruit", "passionfruit"), 1.0);
        assert!(similarity("Passionfruit", "Passionfruit - Remastered") > 0.75);
        assert!(similarity("Passionfruit", "Hotline Bling") < 0.4);
        assert!(similarity("Mariela!?", "mariela") > 0.95);
        assert!(similarity("Drake feat Future", "Future Drake feat") > 0.9);
        assert_eq!(similarity("", "x"), 0.0);
    }
}
