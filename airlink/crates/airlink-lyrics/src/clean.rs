//! Name cleaning for YouTube / SoundCloud / file-name style titles (HANDOFF 3.7.2).
//!
//! Input is untrusted: everything is length-capped and nothing here can panic.

use crate::text::{fold, similarity_folded};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    pub remix: bool,
    pub live: bool,
    pub acoustic: bool,
    pub cover: bool,
    /// sped up / slowed / nightcore / 8D / reverb: dropped from the search;
    /// the caller turns on the tempo search in the aligner.
    pub tempo_changed: bool,
    pub feat: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleaned {
    /// Search order: artist from the title, its pieces, alias forms, then the
    /// uploader (fallback). Display case is kept.
    pub artist_candidates: Vec<String>,
    /// Main title. Remix/live/acoustic/cover tags are kept as ` (tag)` so the
    /// "with tag" search is tried first.
    pub title: String,
    /// Further forms to try, best first, never equal to `title`:
    /// without remix/live tags, without unknown brackets, a second name in another script, ...
    pub title_variants: Vec<String>,
    pub tags: Tags,
}

const MAX_RAW: usize = 400;
const MAX_ARTISTS: usize = 6;

#[derive(Default)]
struct Class {
    noise: bool,
    feat: Vec<String>,
    remix: bool,
    live: bool,
    acoustic: bool,
    cover: bool,
    tempo: bool,
    unknown: bool,
}

fn toks(s: &str) -> Vec<String> {
    fold(s).split(' ').filter(|t| !t.is_empty()).map(str::to_string).collect()
}

fn has_seq(t: &[String], seq: &[&str]) -> bool {
    !seq.is_empty() && t.windows(seq.len()).any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
}

fn has(t: &[String], w: &str) -> bool {
    t.iter().any(|x| x == w)
}

fn is_feat_word(w: &str) -> bool {
    let l = w.to_lowercase();
    matches!(l.trim_end_matches('.'), "feat" | "ft" | "featuring" | "feats")
}

/// Splits "A, B & C", "A x B", "A and B" into names.
pub(crate) fn split_names(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let words: Vec<&str> = s.split_whitespace().collect();
    for (i, w) in words.iter().copied().enumerate() {
        let sep = !cur.is_empty() && i + 1 < words.len() && matches!(w, "&" | "x" | "X" | "\u{d7}" | "and" | "+" | "vs" | "vs." | "w/");
        if sep {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(w.trim_end_matches(','));
            if w.ends_with(',') {
                out.push(cur.trim().to_string());
                cur.clear();
            }
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out.retain(|n| !n.is_empty());
    out.truncate(8);
    out
}

const NOISE_WORDS: [&str; 29] = [
    "official", "lyrics", "lyric", "video", "audio", "visualizer", "visualiser", "hq", "hd", "4k", "8k", "1080p", "720p", "mv",
    "explicit", "premiere", "hifi", "uhd", "remaster", "remastered", "remasters", "deluxe", "mono", "stereo", "oficial", "letra",
    "lirik", "karaoke", "edition",
];

/// `loose`: the text came from a bracket, so any noise word is enough.
fn classify(content: &str, loose: bool) -> Class {
    let t = toks(content);
    let mut c = Class::default();
    if t.is_empty() {
        c.noise = true; // emoji / symbols only
        return c;
    }
    let trimmed = content.trim_start();
    let first = trimmed.split_whitespace().next().unwrap_or("");
    if is_feat_word(first) || first.eq_ignore_ascii_case("with") || first.eq_ignore_ascii_case("w/") {
        let after = trimmed[first.len()..].trim_start_matches(['.', ' ', ':']).trim();
        c.feat = split_names(after);
        c.noise = true;
        return c;
    }
    if t[0] == "prod" || t[0] == "produced" {
        c.noise = true;
        return c;
    }
    let tempo = has_seq(&t, &["sped", "up"])
        || has_seq(&t, &["speed", "up"])
        || has_seq(&t, &["slowed", "down"])
        || ["slowed", "nightcore", "daycore", "8d", "16d", "reverb", "reverbed", "spedup"].iter().any(|w| has(&t, w));
    if tempo {
        c.tempo = true;
        return c;
    }
    let plain_edit_word = |x: &String| {
        matches!(x.as_str(), "radio" | "single" | "album" | "extended" | "clean" | "explicit" | "video" | "original" | "short" | "full")
    };
    let generic_edit = has(&t, "edit") && !t.iter().any(plain_edit_word);
    let generic_mix = has(&t, "mix") && !t.iter().any(plain_edit_word);
    let mut known = false;
    if ["remix", "rmx", "bootleg", "rework", "flip", "refix", "vip", "remixed"].iter().any(|w| has(&t, w)) || generic_edit || generic_mix {
        c.remix = true;
        known = true;
    }
    if has(&t, "cover") {
        c.cover = true;
        known = true;
    }
    if has(&t, "acoustic") || has(&t, "unplugged") || has(&t, "stripped") {
        c.acoustic = true;
        known = true;
    }
    if has(&t, "live") || has_seq(&t, &["on", "tour"]) {
        c.live = true;
        known = true;
    }
    if known {
        return c;
    }
    let noise_phrase = has_seq(&t, &["radio", "edit"])
        || has_seq(&t, &["single", "edit"])
        || has_seq(&t, &["album", "version"])
        || has_seq(&t, &["single", "version"])
        || has_seq(&t, &["radio", "version"])
        || has_seq(&t, &["extended", "mix"])
        || has_seq(&t, &["original", "mix"])
        || has_seq(&t, &["extended", "version"])
        || has_seq(&t, &["original", "version"])
        || has_seq(&t, &["free", "download"])
        || has_seq(&t, &["out", "now"])
        || has_seq(&t, &["bonus", "track"])
        || has_seq(&t, &["with", "lyrics"])
        || has_seq(&t, &["bass", "boosted"])
        || has_seq(&t, &["sub", "espanol"])
        || has_seq(&t, &["audio", "only"]);
    const PHRASE_WORDS: [&str; 24] = [
        "radio", "edit", "single", "album", "version", "extended", "mix", "original", "free", "download", "out", "now", "bonus", "track",
        "with", "lyrics", "bass", "boosted", "sub", "espanol", "audio", "only", "clip", "visual",
    ];
    let allowed = |w: &String| {
        NOISE_WORDS.contains(&w.as_str())
            || PHRASE_WORDS.contains(&w.as_str())
            || w.chars().all(|ch| ch.is_ascii_digit())
            || matches!(w.as_str(), "and" | "full" | "channel" | "clean")
    };
    let any_strong = t.iter().any(|w| NOISE_WORDS.contains(&w.as_str()));
    let year_only = t.len() == 1 && t[0].len() == 4 && t[0].chars().all(|ch| ch.is_ascii_digit());
    let loose_ok = loose && t.len() <= 6 && (noise_phrase || any_strong);
    if year_only || loose_ok || ((noise_phrase || any_strong) && t.iter().all(allowed)) {
        c.noise = true;
        return c;
    }
    c.unknown = true;
    c
}

#[derive(Default)]
struct Acc {
    tags: Tags,
    tag_texts: Vec<String>,
    unknown_brackets: bool,
}

impl Acc {
    fn absorb(&mut self, c: &Class, content: &str, into_title: bool) {
        for f in &c.feat {
            push_unique(&mut self.tags.feat, f.clone());
        }
        if c.tempo {
            self.tags.tempo_changed = true;
        }
        if c.remix || c.live || c.acoustic || c.cover {
            self.tags.remix |= c.remix;
            self.tags.live |= c.live;
            self.tags.acoustic |= c.acoustic;
            self.tags.cover |= c.cover;
            let t = content.trim();
            if into_title && !t.is_empty() && self.tag_texts.len() < 4 {
                self.tag_texts.push(t.to_string());
            }
        }
    }
}

fn push_unique(v: &mut Vec<String>, s: String) {
    let f = fold(&s);
    if f.is_empty() || v.iter().any(|x| fold(x) == f) || v.len() >= 8 {
        return;
    }
    v.push(s);
}

fn is_symbol(c: char) -> bool {
    let u = c as u32;
    (0x1F000..0x20000).contains(&u) // above are rare Chinese characters, and at the end invisible tags
        || u >= 0xE0000
        || ((0x2190..=0x2BFF).contains(&u) && c != '\u{2212}')
        || (0x2600..=0x27BF).contains(&u)
        || matches!(u, 0xFE0F | 0x200D | 0x20E3 | 0x2122 | 0x00A9 | 0x00AE)
}

/// NFKC, control chars, emoji, dash/quote variants, hashtags.
fn sanitize(raw: &str) -> String {
    let limited: String = raw.chars().take(MAX_RAW).collect();
    let mut s = String::with_capacity(limited.len());
    for c in limited.nfkc() {
        if c.is_control() || is_symbol(c) {
            s.push(' ');
        } else if matches!(c, '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' | '\u{2012}' | '\u{FE58}' | '\u{FF0D}') {
            s.push('-');
        } else if matches!(c, '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{00ab}' | '\u{00bb}') {
            s.push('"');
        } else if matches!(c, '\u{2018}' | '\u{2019}' | '\u{02bc}') {
            s.push('\'');
        } else {
            s.push(c);
        }
    }
    s.split_whitespace().filter(|w| !(w.starts_with('#') && w.chars().count() > 1)).collect::<Vec<_>>().join(" ")
}

const EXTENSIONS: [&str; 12] = ["mp3", "flac", "wav", "m4a", "ogg", "opus", "mp4", "webm", "aac", "wma", "aiff", "mkv"];

fn strip_extension(s: &str) -> &str {
    if let Some((stem, ext)) = s.rsplit_once('.') {
        if EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) && !stem.trim().is_empty() {
            return stem;
        }
    }
    s
}

fn strip_track_number(s: &str) -> &str {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && i < 3 && b[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i <= 2 && i < b.len() {
        let rest = &s[i..];
        for p in [". ", ") ", " - ", ".-"] {
            if let Some(r) = rest.strip_prefix(p) {
                let r = r.trim_start();
                if !r.is_empty() {
                    return r;
                }
            }
        }
    }
    let low = s.to_ascii_lowercase();
    if let Some(r) = low.strip_prefix("track ") {
        let n = r.chars().take_while(char::is_ascii_digit).count();
        if n > 0 && n <= 3 && r.len() > n {
            let rest = s[6 + n..].trim_start_matches([' ', '.', '-', ':']);
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    s
}

const BRACKETS: [(char, char); 6] =
    [('(', ')'), ('[', ']'), ('{', '}'), ('\u{3010}', '\u{3011}'), ('\u{ff08}', '\u{ff09}'), ('\u{3014}', '\u{3015}')];

/// Replaces bracket groups with `\u{1}N\u{1}` markers; returns the groups' contents.
fn extract_brackets(s: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(s.len());
    let mut groups: Vec<String> = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(&(_, close)) = BRACKETS.iter().find(|(o, _)| *o == c) {
            if groups.len() < 20 {
                if let Some(j) = chars[i + 1..].iter().position(|&x| x == close) {
                    let content: String = chars[i + 1..i + 1 + j].iter().collect();
                    out.push_str(&format!(" \u{1}{}\u{1} ", groups.len()));
                    groups.push(content);
                    i += j + 2;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    (out, groups)
}

/// Splits a segment into text (markers kept as `\u{1}`) and its group indices.
fn split_markers(seg: &str) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut idx = Vec::new();
    let mut parts = seg.split('\u{1}');
    if let Some(first) = parts.next() {
        text.push_str(first);
    }
    let mut is_marker = true;
    for p in parts {
        if is_marker {
            if let Ok(n) = p.parse::<usize>() {
                idx.push(n);
                text.push('\u{1}');
            }
        } else {
            text.push_str(p);
        }
        is_marker = !is_marker;
    }
    (text, idx)
}

const TAIL_NOISE: [&str; 22] = [
    "official music video", "official lyric video", "official audio", "official video", "official visualizer", "lyric video", "lyrics video",
    "music video", "video oficial", "audio oficial", "with lyrics", "free download", "out now", "lyrics", "lyric", "official", "visualizer",
    "hq", "hd", "4k", "1080p", "audio",
];
const TAIL_TEMPO: [&str; 12] =
    ["sped up", "speed up", "slowed down", "slowed and reverb", "slowed reverb", "slowed", "nightcore", "daycore", "8d audio", "8d", "reverb", "reverbed"];

/// Removes trailing noise words and "prod. by ..." from a bare segment.
fn strip_bare_noise(seg: &str, acc: &mut Acc) -> String {
    let mut words: Vec<String> = seg.split_whitespace().map(str::to_string).collect();
    if let Some(p) = words.iter().position(|w| matches!(w.to_lowercase().as_str(), "prod." | "prod" | "produced")) {
        if p > 0 {
            words.truncate(p);
        }
    }
    let mut changed = true;
    while changed && words.len() > 1 {
        changed = false;
        'outer: for (list, tempo) in [(&TAIL_NOISE[..], false), (&TAIL_TEMPO[..], true)] {
            for ph in list {
                let n = ph.split(' ').count();
                if words.len() > n {
                    let tail = words[words.len() - n..].iter().map(|w| fold(w)).collect::<Vec<_>>().join(" ");
                    if tail == *ph {
                        words.truncate(words.len() - n);
                        if tempo {
                            acc.tags.tempo_changed = true;
                        }
                        changed = true;
                        break 'outer;
                    }
                }
            }
        }
    }
    words.join(" ")
}

/// Pulls bare "feat. X" tails out of a segment.
fn strip_bare_feat(seg: &str, acc: &mut Acc) -> String {
    let words: Vec<&str> = seg.split_whitespace().collect();
    if let Some(p) = words.iter().position(|w| is_feat_word(w)) {
        if p > 0 {
            for n in split_names(&words[p + 1..].join(" ")) {
                push_unique(&mut acc.tags.feat, n);
            }
            return words[..p].join(" ");
        }
    }
    seg.to_string()
}

/// "TaylorSwift" -> "Taylor Swift"
fn split_camel(s: &str) -> String {
    let mut spaced = String::new();
    let mut prev_lower = false;
    for c in s.chars() {
        if c.is_uppercase() && prev_lower {
            spaced.push(' ');
        }
        prev_lower = c.is_lowercase();
        spaced.push(c);
    }
    spaced
}

/// Letters of `s` are all Latin, or not; `None` without letters.
pub(crate) fn latin(s: &str) -> Option<bool> {
    let mut letters = s.chars().filter(|c| c.is_alphabetic()).peekable();
    letters.peek()?;
    Some(letters.all(|c| c < '\u{250}' || ('\u{1e00}'..'\u{1f00}').contains(&c)))
}

/// `bracket` is the title once more in another script: "\u{6b4c} (Uta)", but not "\u{6b4c} (TV size)".
fn is_second_name(title: &str, bracket: &str) -> bool {
    const NOTES: [&str; 12] = ["ver", "version", "size", "tv", "op", "ed", "ost", "theme", "inst", "piano", "edit", "mix"];
    matches!((latin(title), latin(bracket)), (Some(a), Some(b)) if a != b) && !toks(bracket).iter().any(|w| NOTES.contains(&w.as_str()))
}

fn clean_artist_name(s: &str) -> String {
    let mut t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let low = t.to_lowercase();
    if low.ends_with(" - topic") {
        t.truncate(t.len() - 8);
    } else if low.ends_with("vevo") && t.chars().count() > 4 {
        let base: String = t.chars().take(t.chars().count() - 4).collect();
        t = split_camel(&base); // "TaylorSwiftVEVO" -> "Taylor Swift"
    }
    for suffix in [" official youtube channel", " official channel", " - official", " official"] {
        if t.to_lowercase().ends_with(suffix) && t.len() > suffix.len() {
            t.truncate(t.len() - suffix.len());
            break;
        }
    }
    t.trim().trim_matches(['-', '|', ':', ',']).trim().to_string()
}

fn join_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn add_artist(v: &mut Vec<String>, s: &str) {
    let s = join_ws(s);
    let s = s.trim_matches(['-', '|', ',', '"']).trim().to_string();
    if s.is_empty() || s.chars().count() > 80 {
        return;
    }
    let f = fold(&s);
    if f.is_empty() || v.iter().any(|x| fold(x) == f) {
        return;
    }
    v.push(s);
}

/// Cleans a raw title and optional uploader/artist field.
///
/// `raw_artist` is whatever the source reports as the artist: a real artist
/// (Spotify, Apple Music) or the channel/uploader (YouTube, SoundCloud).
/// An ad reported as "now playing" (Spotify free tier, podcast and radio
/// spots). Such tracks are never looked up.
pub fn is_ad(raw_title: &str, raw_artist: Option<&str>) -> bool {
    const TITLES: &[&str] = &["advertisement", "advertisment", "advert", "ad", "ads", "ad break", "sponsored", "spotify", "spotify free", "spotify ad"];
    const ARTISTS: &[&str] = &["spotify", "spotify ad", "advertisement"];
    let t = fold(raw_title);
    let a = raw_artist.map(fold).unwrap_or_default();
    TITLES.contains(&t.as_str()) || ARTISTS.contains(&a.as_str())
}

pub fn clean(raw_title: &str, raw_artist: Option<&str>) -> Cleaned {
    let mut acc = Acc::default();
    let mut s = sanitize(raw_title);
    s = strip_extension(&s).to_string();
    s = strip_track_number(&s).to_string();
    let uploader = raw_artist.map(sanitize).map(|u| clean_artist_name(&u)).filter(|u| !u.is_empty());

    let (marked, groups) = extract_brackets(&s);

    // '|' and '//' segments: drop noise segments.
    let mut marked = marked.replace(" // ", " | ");
    if marked.contains(" | ") {
        let keep: Vec<&str> = marked
            .split(" | ")
            .filter(|sg| {
                let plain = split_markers(sg).0.replace('\u{1}', " ");
                !plain.trim().is_empty() && !classify(&plain, false).noise
            })
            .collect();
        if keep.len() == 2 && !keep[0].contains(" - ") && !keep[1].contains(" - ") {
            marked = keep.join(" - ");
        } else if let Some(k) = keep.first() {
            marked = (*k).to_string();
        }
    }

    // Japanese corner brackets: Artist 「Title」
    let mut corner: Option<(String, String)> = None;
    for (o, c) in [('\u{300c}', '\u{300d}'), ('\u{300e}', '\u{300f}')] {
        if let (Some(a), Some(b)) = (marked.find(o), marked.find(c)) {
            let inner_start = a + o.len_utf8();
            if b > inner_start && marked[inner_start..b].trim().len() > 0 {
                let inner = marked[inner_start..b].trim().to_string();
                let outside = format!("{} {}", &marked[..a], &marked[b + c.len_utf8()..]);
                corner = Some((outside, inner));
                break;
            }
        }
    }

    let mut artist_part: Option<String> = None;
    let title_part: String;
    let mut suffix_parts: Vec<String> = Vec::new();
    let mut colon_split: Option<(String, String)> = None;
    if let Some((outside, inner)) = corner {
        artist_part = Some(outside).filter(|a| !a.trim().is_empty());
        title_part = inner;
    } else {
        let parts: Vec<String> = marked.split(" - ").map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            let up = uploader.as_deref().map(fold).unwrap_or_default();
            let mut head: Vec<String> = Vec::new();
            for (i, p) in parts.iter().enumerate() {
                let (text, idx) = split_markers(p);
                let plain = text.replace('\u{1}', " ");
                let c = classify(&plain, false);
                let bare = idx.is_empty() && i >= 1;
                let tempo_only = c.tempo
                    && toks(&plain).iter().all(|w| {
                        matches!(w.as_str(), "sped" | "speed" | "up" | "slowed" | "down" | "reverb" | "reverbed" | "nightcore" | "daycore" | "8d" | "16d" | "and" | "audio" | "version" | "spedup")
                    });
                let tagish = bare && (c.noise || tempo_only) && !c.unknown;
                let first_word = fold(&plain).split(' ').next().unwrap_or("").to_string();
                let live_like = bare && (c.live || c.acoustic) && matches!(first_word.as_str(), "live" | "acoustic" | "unplugged");
                let remix_like = bare && c.remix && {
                    // "Song - Skrillex Remix" (Spotify) vs "Skrillex - Bangarang Remix"
                    let left = fold(&split_markers(&head.first().cloned().unwrap_or_default()).0.replace('\u{1}', " "));
                    let left_is_uploader = i == 1 && !up.is_empty() && similarity_folded(&left, &up) >= 0.8;
                    !left_is_uploader && (i >= 2 || !up.is_empty())
                };
                if tagish || live_like || remix_like {
                    suffix_parts.push(p.clone());
                } else {
                    head.push(p.clone());
                }
            }
            match head.len() {
                0 => title_part = String::new(),
                1 => title_part = head[0].clone(),
                _ => {
                    artist_part = Some(head[0].clone());
                    title_part = head[1..].join(" - ");
                }
            }
        } else if let Some(p) = parts.first() {
            title_part = p.clone();
            if let Some((l, r)) = p.split_once(": ") {
                if l.chars().count() <= 30 && !r.trim().is_empty() && !l.contains('\u{1}') && classify(l, false).unknown {
                    colon_split = Some((l.trim().to_string(), r.trim().to_string()));
                }
            }
        } else {
            title_part = String::new();
        }
    }

    // Resolve markers.
    let mut unknown_in_title: Vec<String> = Vec::new();
    let mut resolve = |seg: &str, is_title: bool, acc: &mut Acc| -> String {
        let (text, idx) = split_markers(seg);
        let mut out = String::new();
        let mut it = idx.into_iter();
        for ch in text.chars() {
            if ch != '\u{1}' {
                out.push(ch);
                continue;
            }
            let Some(content) = it.next().and_then(|n| groups.get(n)) else { continue };
            let c = classify(content, true);
            acc.absorb(&c, content, is_title);
            if c.unknown && is_title {
                acc.unknown_brackets = true;
                let piece = format!("({})", content.trim());
                unknown_in_title.push(piece.clone());
                out.push_str(&format!(" {piece} "));
            }
        }
        out
    };
    let mut artist_text = artist_part.as_deref().map(|a| resolve(a, false, &mut acc));
    let mut title_text = resolve(&title_part, true, &mut acc);
    for sp in &suffix_parts {
        let (text, idx) = split_markers(sp);
        let plain = text.replace('\u{1}', " ");
        let c = classify(&plain, false);
        acc.absorb(&c, &plain, true);
        for n in idx {
            if let Some(g) = groups.get(n) {
                acc.absorb(&classify(g, true), g, true);
            }
        }
    }

    if let Some(a) = artist_text.as_mut() {
        *a = strip_bare_feat(a, &mut acc);
        *a = strip_bare_noise(a, &mut acc);
    }
    title_text = strip_bare_feat(&title_text, &mut acc);
    title_text = strip_bare_noise(&title_text, &mut acc);
    let base_title = join_ws(&title_text).trim_matches(['-', '|', '~', ',', '"', '\u{300c}', '\u{300d}']).trim().to_string();
    if toks(&base_title).iter().any(|w| w == "remix") {
        acc.tags.remix = true;
    }

    // Artist candidates.
    let mut artists: Vec<String> = Vec::new();
    if let Some(a) = artist_text.as_deref() {
        let a = clean_artist_name(a);
        add_artist(&mut artists, &a);
        let pieces = split_names(&a);
        if pieces.len() > 1 {
            for p in &pieces {
                add_artist(&mut artists, p);
            }
        }
    }
    if let Some(u) = uploader.as_deref() {
        add_artist(&mut artists, u);
        let pieces = split_names(u);
        if pieces.len() > 1 {
            for p in &pieces {
                add_artist(&mut artists, p);
            }
        }
    }
    if let Some((l, _)) = &colon_split {
        add_artist(&mut artists, l);
    }
    // A handle: LRCLIB finds "Faye Webster", not "FayeWebster".
    if let Some(u) = uploader.as_deref().filter(|u| !u.contains(' ')).map(split_camel) {
        if u.split(' ').all(|w| w.chars().count() >= 3) {
            add_artist(&mut artists, &u);
        }
    }
    let alias: Vec<String> = artists.iter().filter(|a| a.contains('$')).map(|a| a.replace('$', "s")).collect();
    for a in alias {
        // Same fold, different spelling: LRCLIB may store either, so keep both.
        if !artists.contains(&a) {
            artists.push(a);
        }
    }
    artists.truncate(MAX_ARTISTS);

    // Title forms.
    let tag_suffix: String = acc.tag_texts.iter().map(|t| format!(" ({t})")).collect();
    let title = format!("{base_title}{tag_suffix}");
    let mut variants: Vec<String> = Vec::new();
    let mut add_variant = |s: String| {
        let s = join_ws(&s);
        let f = fold(&s);
        if f.is_empty() || f == fold(&title) || variants.iter().any(|x| fold(x) == f) || variants.len() >= 6 {
            return;
        }
        variants.push(s);
    };
    if !tag_suffix.is_empty() {
        add_variant(base_title.clone());
    }
    if acc.unknown_brackets {
        let mut no_unknown = base_title.clone();
        for u in &unknown_in_title {
            no_unknown = no_unknown.replace(u.as_str(), " ");
        }
        for u in &unknown_in_title {
            let inner = &u[1..u.len() - 1]; // without the "()" put around it
            if is_second_name(&no_unknown, inner) {
                add_variant(inner.to_string());
            }
        }
        add_variant(no_unknown);
    }
    if let Some((l, _)) = base_title.rsplit_once(" - ") {
        add_variant(l.to_string());
    }
    if let Some((_, r)) = &colon_split {
        add_variant(r.clone());
    }

    Cleaned { artist_candidates: artists, title, title_variants: variants, tags: acc.tags }
}

/// The other way to read "A - B" (and "A / B", common in Japan): title first, then the artist. `None` when
/// the title does not have exactly two such parts or the second one is a note ("Song - Live"). The uploader
/// plays no part in this reading.
pub fn swapped(raw_title: &str) -> Option<Cleaned> {
    let s = sanitize(raw_title);
    let s = strip_track_number(strip_extension(&s));
    let sep = if s.contains(" - ") { " - " } else { " / " };
    let outside_brackets = extract_brackets(s).0;
    let (a, b) = s.split_once(sep)?;
    if outside_brackets.matches(sep).count() != 1 || b.contains(sep) || !classify(b, false).unknown {
        return None;
    }
    Some(clean(&format!("{b} - {a}"), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_name_in_another_script_is_a_variant() {
        let ja = "\u{30e1}\u{30ba}\u{30de}\u{30e9}\u{30a4}\u{30b6}\u{30fc}";
        for (raw, want) in [
            (format!("{ja} (Mesmerizer)"), vec!["Mesmerizer", ja]),
            (format!("Mesmerizer [{ja}]"), vec![ja, "Mesmerizer"]),
            (format!("{ja} (TV size)"), vec![ja]),
            ("Wake Me Up (When September Ends)".into(), vec!["Wake Me Up"]),
            ("\u{0413}\u{0440}\u{0443}\u{043f}\u{043f}\u{0430} (Gruppa)".into(), vec!["Gruppa", "\u{0413}\u{0440}\u{0443}\u{043f}\u{043f}\u{0430}"]),
        ] {
            assert_eq!(c(&raw, Some("Somebody")).title_variants, want, "{raw}");
        }
        assert_eq!(c("\u{20bb7} (Yoshi)", None).title, "\u{20bb7} (Yoshi)", "a rare character is no emoji");
    }

    #[test]
    fn title_before_artist() {
        let ja = "\u{30e1}\u{30ba}\u{30de}\u{30e9}\u{30a4}\u{30b6}\u{30fc}";
        let r = swapped(&format!("{ja} (Mesmerizer) - 32ki")).unwrap();
        assert_eq!(r.artist_candidates, ["32ki"]);
        assert_eq!((r.title, r.title_variants), (format!("{ja} (Mesmerizer)"), vec!["Mesmerizer".to_string(), ja.to_string()]));
        let r = swapped("KING / Kanaria (Official Video)").unwrap();
        assert_eq!((r.artist_candidates, r.title.as_str()), (vec!["Kanaria".to_string()], "KING"));
        for none in ["Song", "Song - Live", "Song - Remastered 2011", "Song - Skrillex Remix", "A - B - C", "Song (A - B)", "AC/DC", " - ", ""] {
            assert!(swapped(none).is_none(), "{none:?}");
        }
    }

    #[test]
    fn handles_are_split_at_capitals() {
        assert_eq!(c("In A Good Way", Some("FayeWebster")).artist_candidates, ["FayeWebster", "Faye Webster"]);
        assert_eq!(c("In A Good Way", Some("fayewebster")).artist_candidates, ["fayewebster"]);
        assert_eq!(c("Song", Some("McFly")).artist_candidates, ["McFly"]);
    }

    fn c(t: &str, u: Option<&str>) -> Cleaned {
        clean(t, u)
    }

    #[test]
    fn drake_official_audio() {
        let r = c("Drake - Passionfruit (Official Audio) [HQ]", Some("xXmusicXx"));
        assert_eq!(r.artist_candidates, vec!["Drake", "xXmusicXx"]);
        assert_eq!(r.title, "Passionfruit");
        assert!(r.title_variants.is_empty());
        assert_eq!(r.tags, Tags::default());
    }

    #[test]
    fn feat_and_noise_with_4k() {
        let r = c("Artist \u{2013} Title (feat. X) [Official Music Video] 4K", None);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
        assert_eq!(r.title, "Title");
        assert_eq!(r.tags.feat, vec!["X"]);
        assert!(!r.tags.remix);
    }

    #[test]
    fn vevo_uploader_lyrics_title() {
        let r = c("Blinding Lights (Lyrics)", Some("TheWeekndVEVO"));
        assert_eq!(r.artist_candidates, vec!["The Weeknd"]);
        assert_eq!(r.title, "Blinding Lights");
    }

    #[test]
    fn topic_channel() {
        let r = c("Mariela!?", Some("CHEK - Topic"));
        assert_eq!(r.artist_candidates, vec!["CHEK"]);
        assert_eq!(r.title, "Mariela!?");
    }

    #[test]
    fn file_name_with_track_number() {
        let r = c("03. song name.mp3", Some("Some Band"));
        assert_eq!(r.title, "song name");
        assert_eq!(r.artist_candidates, vec!["Some Band"]);
        let r = c("07 - Artist - Cool Song.flac", None);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
        assert_eq!(r.title, "Cool Song");
        let r = c("Track 3 - Hidden Gem.mp3", None);
        assert_eq!(r.title, "Hidden Gem");
    }

    #[test]
    fn numbers_that_are_titles_survive() {
        assert_eq!(c("1999", Some("Prince")).title, "1999");
        assert_eq!(c("21 Savage - a lot", None).artist_candidates, vec!["21 Savage"]);
        assert_eq!(c("7 rings", Some("Ariana Grande")).title, "7 rings");
    }

    #[test]
    fn dollar_artists() {
        let r = c("$uicideboy$ - Paris (Official Video)", None);
        assert_eq!(r.artist_candidates[0], "$uicideboy$");
        assert!(r.artist_candidates.contains(&"suicideboys".to_string()));
        assert_eq!(r.title, "Paris");
        let r = c("A$AP Rocky - Praise The Lord (Da Shine) ft. Skepta", None);
        assert_eq!(r.title, "Praise The Lord (Da Shine)");
        assert_eq!(r.tags.feat, vec!["Skepta"]);
        assert!(r.title_variants.contains(&"Praise The Lord".to_string()));
    }

    #[test]
    fn sped_up_and_slowed() {
        let r = c("Die For You (sped up)", Some("Weeknd Edits"));
        assert_eq!(r.title, "Die For You");
        assert!(r.tags.tempo_changed);
        let r = c("Artist - Song [slowed + reverb]", None);
        assert_eq!(r.title, "Song");
        assert!(r.tags.tempo_changed);
        let r = c("Artist - Song nightcore", None);
        assert_eq!(r.title, "Song");
        assert!(r.tags.tempo_changed);
        let r = c("Song - Sped Up", Some("Artist"));
        assert_eq!(r.title, "Song");
        assert!(r.tags.tempo_changed);
        let r = c("Artist - Song (8D Audio)", None);
        assert!(r.tags.tempo_changed);
    }

    #[test]
    fn remix_kept_and_variant_without() {
        let r = c("Title (X Remix)", Some("Artist"));
        assert_eq!(r.title, "Title (X Remix)");
        assert_eq!(r.title_variants, vec!["Title"]);
        assert!(r.tags.remix);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
    }

    #[test]
    fn remix_in_dash_suffix_spotify_style() {
        let r = c("Bangarang - Skrillex Remix", Some("Skrillex"));
        assert_eq!(r.title, "Bangarang (Skrillex Remix)");
        assert!(r.tags.remix);
        let r = c("Skrillex - Bangarang Remix", Some("Skrillex"));
        assert_eq!(r.artist_candidates, vec!["Skrillex"]);
        assert_eq!(r.title, "Bangarang Remix");
        assert!(r.tags.remix);
    }

    #[test]
    fn live_acoustic_cover() {
        let r = c("Artist - Song (Live at Wembley 1986)", None);
        assert!(r.tags.live);
        assert_eq!(r.title, "Song (Live at Wembley 1986)");
        assert_eq!(r.title_variants, vec!["Song"]);
        let r = c("Song - Live", Some("Artist"));
        assert!(r.tags.live);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
        assert!(r.title.starts_with("Song"));
        let r = c("Artist - Song (Acoustic)", None);
        assert!(r.tags.acoustic);
        let r = c("Song (Cover by Someone)", Some("Someone"));
        assert!(r.tags.cover);
        assert_eq!(r.title_variants, vec!["Song"]);
    }

    #[test]
    fn remastered_and_radio_edit_are_noise() {
        let r = c("Song - Remastered 2011", Some("Queen"));
        assert_eq!(r.title, "Song");
        assert_eq!(r.artist_candidates, vec!["Queen"]);
        let r = c("Queen - Bohemian Rhapsody (Remastered 2011)", None);
        assert_eq!(r.title, "Bohemian Rhapsody");
        let r = c("Artist - Song (Radio Edit)", None);
        assert_eq!(r.title, "Song");
        assert!(!r.tags.remix);
        let r = c("Artist - Song (Extended Mix)", None);
        assert!(!r.tags.remix);
        assert_eq!(r.title, "Song");
    }

    #[test]
    fn japanese_cyrillic_accents() {
        let r = c("\u{7c73}\u{6d25}\u{7384}\u{5e2b} - Lemon (Official Video)", None);
        assert_eq!(r.artist_candidates, vec!["\u{7c73}\u{6d25}\u{7384}\u{5e2b}"]);
        assert_eq!(r.title, "Lemon");
        let r = c("\u{7c73}\u{6d25}\u{7384}\u{5e2b} \u{300c}\u{30c0}\u{30f3}\u{30c7}\u{30e9}\u{30a4}\u{30aa}\u{30f3}\u{300d} Official Video", None);
        assert_eq!(r.title, "\u{30c0}\u{30f3}\u{30c7}\u{30e9}\u{30a4}\u{30aa}\u{30f3}");
        assert_eq!(r.artist_candidates, vec!["\u{7c73}\u{6d25}\u{7384}\u{5e2b}"]);
        let r = c("\u{041c}\u{0430}\u{043a}\u{0441}\u{0438}\u{043c} - \u{0422}\u{0440}\u{0443}\u{0434}\u{043d}\u{043e} \u{0431}\u{044b}\u{0442}\u{044c} \u{0431}\u{043e}\u{0433}\u{043e}\u{043c} [\u{041e}\u{0444}\u{0438}\u{0446}\u{0438}\u{0430}\u{043b}\u{044c}\u{043d}\u{044b}\u{0439} \u{043a}\u{043b}\u{0438}\u{043f}]", None);
        assert_eq!(r.artist_candidates, vec!["\u{041c}\u{0430}\u{043a}\u{0441}\u{0438}\u{043c}"]);
        assert!(r.title.starts_with("\u{0422}\u{0440}\u{0443}\u{0434}\u{043d}\u{043e}"));
        let r = c("Beyonc\u{00e9} - Halo (Live)", None);
        assert_eq!(r.artist_candidates, vec!["Beyonc\u{00e9}"]);
        assert!(r.tags.live);
    }

    #[test]
    fn emojis_hashtags_prod() {
        let r = c("\u{1F525}\u{1F525} Artist - Song \u{1F525} #newmusic #rap OUT NOW", None);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
        assert_eq!(r.title, "Song");
        let r = c("Artist - Song (prod. by Metro Boomin)", None);
        assert_eq!(r.title, "Song");
        let r = c("Artist - Song prod. Metro Boomin", None);
        assert_eq!(r.title, "Song");
        let r = c("Artist - Song [Free Download]", None);
        assert_eq!(r.title, "Song");
        let r = c("Artist - Song \u{266a}", None);
        assert_eq!(r.title, "Song");
    }

    #[test]
    fn pipe_separated_and_noise_segments() {
        let r = c("Artist - Song | Official Video", None);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
        assert_eq!(r.title, "Song");
        let r = c("Artist | Song", None);
        assert_eq!(r.artist_candidates, vec!["Artist"]);
        assert_eq!(r.title, "Song");
    }

    #[test]
    fn multiple_artists() {
        let r = c("Simon & Garfunkel - The Sound of Silence", None);
        assert_eq!(r.artist_candidates, vec!["Simon & Garfunkel", "Simon", "Garfunkel"]);
        let r = c("A x B - Song ft. C, D", None);
        assert_eq!(r.tags.feat, vec!["C", "D"]);
        assert_eq!(r.artist_candidates[0], "A x B");
    }

    #[test]
    fn unknown_brackets_are_kept_with_variant() {
        let r = c("Wake Me Up (When September Ends)", Some("Green Day"));
        assert_eq!(r.title, "Wake Me Up (When September Ends)");
        assert_eq!(r.title_variants, vec!["Wake Me Up"]);
        let r = c("Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)", None);
        assert_eq!(r.title, "Never Gonna Give You Up");
    }

    #[test]
    fn clean_metadata_passes_through() {
        let r = c("Passionfruit", Some("Drake"));
        assert_eq!(r.title, "Passionfruit");
        assert_eq!(r.artist_candidates, vec!["Drake"]);
        let r = c("Mariela!?", Some("CHEK"));
        assert_eq!(r.title, "Mariela!?");
        let r = c("Clean Bandit - Clean", None);
        assert_eq!(r.title, "Clean");
    }

    #[test]
    fn title_with_colon_and_dashes() {
        let r = c("Hello: World", None);
        assert_eq!(r.title, "Hello: World");
        assert_eq!(r.title_variants, vec!["World"]);
        assert_eq!(r.artist_candidates, vec!["Hello"]);
        let r = c("Wu-Tang Clan - C.R.E.A.M.", None);
        assert_eq!(r.artist_candidates, vec!["Wu-Tang Clan"]);
        assert_eq!(r.title, "C.R.E.A.M.");
        let r = c("Artist - Song - Part 2", None);
        assert_eq!(r.title, "Song - Part 2");
        assert!(r.title_variants.contains(&"Song".to_string()));
    }

    #[test]
    fn lyrics_bare_suffix() {
        assert_eq!(c("Artist - Song Lyrics", None).title, "Song");
        assert_eq!(c("Artist - Song (Lyrics)", None).title, "Song");
        assert_eq!(c("Artist - Song HD", None).title, "Song");
        assert_eq!(c("Artist - Song [Official Lyric Video]", None).title, "Song");
    }

    #[test]
    fn never_panics_on_garbage() {
        for s in [
            "", " ", "-", " - ", "()", "((((", "))))", "[", "\u{1}0\u{1}", "\u{1}\u{1}\u{1}", "feat.", "ft", "prod.", "#", "\u{300c}",
            "\u{300c}\u{300d}", "\u{300d}\u{300c}x", ".mp3", "03.", "- - -", "|", " | ", "a | b | c | d", "\u{300c}\u{300c}\u{300d}",
        ] {
            let _ = c(s, None);
            let _ = c(s, Some(s));
        }
        let long = "x".repeat(100_000);
        let r = c(&long, Some(&long));
        assert!(r.title.chars().count() <= MAX_RAW);
        let nested = "(".repeat(5000) + &")".repeat(5000);
        let _ = c(&nested, None);
        let many = "[a]".repeat(5000);
        let _ = c(&many, None);
    }
}
