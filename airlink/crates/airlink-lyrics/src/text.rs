//! Unicode folding and similarity helpers used for matching.

use unicode_normalization::UnicodeNormalization;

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
            _ => pre.push(c),
        }
    }
    let stripped: String = pre
        .nfkd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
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
    // Whole-word containment ("passionfruit" in "passionfruit remastered").
    let (short, long) = if ta.len() <= tb.len() { (&ta, &tb) } else { (&tb, &ta) };
    let contain = if !short.is_empty() && short.len() < long.len() && short.iter().all(|t| long.contains(t)) {
        let ls = short.join(" ").chars().count() as f64;
        let ll = long.join(" ").chars().count() as f64;
        0.72 + 0.2 * (ls / ll.max(1.0))
    } else {
        0.0
    };
    lev.max(sorted).max(contain) as f32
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
