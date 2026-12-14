//! LRC model and tolerant parser.
//!
//! The parser never panics and never fails: unknown or garbage lines are
//! skipped. Input is capped at [`MAX_LRC_BYTES`] and [`MAX_LINES`] lines.

/// Maximum number of bytes of LRC text that is parsed (the rest is ignored).
pub const MAX_LRC_BYTES: usize = 1_000_000;
/// Maximum number of lyric lines kept.
pub const MAX_LINES: usize = 10_000;

/// One timed lyric line. An empty `text` is an instrumental break.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub t_ms: i64,
    pub text: String,
    /// Enhanced LRC word timings `(t_ms, word)`, if the line had `<mm:ss.xx>` tags.
    pub words: Option<Vec<(i64, String)>>,
}

/// Header tags of an LRC file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    pub artist: Option<String>,
    pub title: Option<String>,
    pub album: Option<String>,
    pub length_ms: Option<i64>,
    /// `[offset:+500]` value as written in the file. It is already applied to
    /// every `t_ms`: a positive offset makes lyrics appear earlier (LRC spec).
    pub offset_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lyrics {
    /// Sorted by `t_ms`. Empty when only plain text is known.
    pub lines: Vec<Line>,
    /// True when `lines` has real timed text.
    pub synced: bool,
    /// Plain (untimed) text, when known.
    pub plain: Option<String>,
    pub instrumental: bool,
    pub meta: Meta,
}

impl Lyrics {
    /// Lyrics with text but no timing.
    pub fn from_plain(text: &str) -> Lyrics {
        let t: String = text.chars().take(MAX_LRC_BYTES).collect();
        Lyrics {
            plain: if t.trim().is_empty() { None } else { Some(t) },
            ..Lyrics::default()
        }
    }

    /// Parse LRC text (see module docs).
    pub fn parse_lrc(input: &str) -> Lyrics {
        parse_lrc(input)
    }

    /// Current and next line at playback time `t_ms`.
    /// `cur` is the last line with `t_ms <= t`; `next` the one after it
    /// (before the first line, `cur` is `None` and `next` the first line).
    /// Either may be an empty-text break; callers decide how to show it.
    pub fn line_at(&self, t_ms: i64) -> (Option<&Line>, Option<&Line>) {
        let idx = self.lines.partition_point(|l| l.t_ms <= t_ms);
        let cur = if idx > 0 { self.lines.get(idx - 1) } else { None };
        (cur, self.lines.get(idx))
    }

    /// First `n` non-empty lines (timed text, else plain), for previews.
    pub fn preview(&self, n: usize) -> Vec<String> {
        if !self.lines.is_empty() {
            self.lines.iter().filter(|l| !l.text.is_empty()).take(n).map(|l| l.text.clone()).collect()
        } else if let Some(p) = &self.plain {
            p.lines().map(str::trim).filter(|l| !l.is_empty()).take(n).map(str::to_string).collect()
        } else {
            Vec::new()
        }
    }

    /// Timestamp of the first non-empty line.
    pub fn first_text_ms(&self) -> Option<i64> {
        self.lines.iter().find(|l| !l.text.is_empty()).map(|l| l.t_ms)
    }
}

/// `mm:ss`, `mm:ss.x`, `mm:ss.xx`, `mm:ss.xxx` (also `mm:ss:xx`) to ms.
fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    let (mm, rest) = s.split_once(':')?;
    if mm.is_empty() || mm.len() > 4 || !mm.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (ss, frac) = match rest.find(['.', ':']) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    if ss.len() != 2 || !ss.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut ms: i64 = mm.parse::<i64>().ok()? * 60_000 + ss.parse::<i64>().ok()? * 1000;
    if let Some(f) = frac {
        if f.is_empty() || f.len() > 3 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let v: i64 = f.parse().ok()?;
        ms += match f.len() {
            1 => v * 100,
            2 => v * 10,
            _ => v,
        };
    }
    Some(ms)
}

fn cap_input(input: &str) -> &str {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    if input.len() <= MAX_LRC_BYTES {
        return input;
    }
    let mut end = MAX_LRC_BYTES;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

type RawLine = (i64, String, Option<Vec<(i64, String)>>);

fn parse_lrc(input: &str) -> Lyrics {
    let input = cap_input(input);
    let mut meta = Meta::default();
    let mut raw: Vec<RawLine> = Vec::new();

    for line in input.lines() {
        let mut rest = line.trim();
        let mut times: Vec<i64> = Vec::new();
        let mut meta_line = false;
        while let Some(stripped) = rest.strip_prefix('[') {
            let Some(end) = stripped.find(']') else { break };
            let tag = &stripped[..end];
            if let Some(t) = parse_time(tag) {
                if times.len() < 64 {
                    times.push(t);
                }
            } else if let Some((k, v)) = tag.split_once(':') {
                let v = v.trim();
                let key = k.trim().to_ascii_lowercase();
                match key.as_str() {
                    "ar" => meta.artist = nonempty(v),
                    "ti" => meta.title = nonempty(v),
                    "al" => meta.album = nonempty(v),
                    "offset" => {
                        meta.offset_ms = v.trim_start_matches('+').trim().parse::<i64>().unwrap_or(0).clamp(-600_000, 600_000)
                    }
                    "length" => meta.length_ms = parse_time(v),
                    _ => {}
                }
                meta_line = true;
            } else {
                break;
            }
            rest = stripped[end + 1..].trim_start();
            if meta_line {
                break;
            }
        }
        if meta_line || times.is_empty() {
            continue;
        }
        let (text, words) = parse_words(rest);
        for t in times {
            if raw.len() >= MAX_LINES {
                break;
            }
            raw.push((t, text.clone(), words.clone()));
        }
    }

    let off = meta.offset_ms;
    let mut lines: Vec<Line> = raw
        .into_iter()
        .map(|(t, text, words)| Line {
            t_ms: (t - off).max(0),
            text,
            words: words.map(|w| w.into_iter().map(|(wt, s)| ((wt - off).max(0), s)).collect()),
        })
        .collect();
    lines.sort_by_key(|l| l.t_ms); // stable: equal times keep file order
    let synced = lines.iter().any(|l| !l.text.is_empty());
    Lyrics { lines, synced, plain: None, instrumental: false, meta }
}

fn nonempty(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.chars().take(300).collect()) }
}

/// Splits `text <mm:ss.xx>word ...` into plain text and word timings.
fn parse_words(s: &str) -> (String, Option<Vec<(i64, String)>>) {
    if !s.contains('<') {
        return (s.trim().to_string(), None);
    }
    let mut words: Vec<(i64, String)> = Vec::new();
    let mut plain = String::new();
    let mut cur_t: Option<i64> = None;
    let mut cur_w = String::new();
    let mut rest = s;
    fn flush(t: &mut Option<i64>, w: &mut String, words: &mut Vec<(i64, String)>) {
        if let Some(tt) = t.take() {
            let wt = w.trim();
            if !wt.is_empty() && words.len() < 2000 {
                words.push((tt, wt.to_string()));
            }
        }
        w.clear();
    }
    loop {
        match rest.find('<') {
            None => {
                plain.push_str(rest);
                cur_w.push_str(rest);
                break;
            }
            Some(i) => {
                let after = &rest[i + 1..];
                let tag_t = after.find('>').and_then(|e| parse_time(&after[..e]).map(|t| (t, e)));
                match tag_t {
                    Some((t, e)) => {
                        plain.push_str(&rest[..i]);
                        cur_w.push_str(&rest[..i]);
                        flush(&mut cur_t, &mut cur_w, &mut words);
                        cur_t = Some(t);
                        rest = &after[e + 1..];
                    }
                    None => {
                        plain.push_str(&rest[..=i]);
                        cur_w.push_str(&rest[..=i]);
                        rest = after;
                    }
                }
            }
        }
    }
    flush(&mut cur_t, &mut cur_w, &mut words);
    let text = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    (text, if words.is_empty() { None } else { Some(words) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_formats() {
        let l = Lyrics::parse_lrc("[00:01.5]a\n[00:02.50]b\n[00:03.123]c\n[01:04]d\n");
        let t: Vec<i64> = l.lines.iter().map(|x| x.t_ms).collect();
        assert_eq!(t, vec![1500, 2500, 3123, 64000]);
        assert!(l.synced);
    }

    #[test]
    fn multiple_tags_sort_and_breaks() {
        let l = Lyrics::parse_lrc("[00:30.00][00:10.00]chorus\n[00:20.00]\n[00:05.00]intro");
        let v: Vec<(i64, &str)> = l.lines.iter().map(|x| (x.t_ms, x.text.as_str())).collect();
        assert_eq!(v, vec![(5000, "intro"), (10000, "chorus"), (20000, ""), (30000, "chorus")]);
    }

    #[test]
    fn metadata_and_offset() {
        let l = Lyrics::parse_lrc("\u{feff}[ar:Artist]\n[ti:Title]\n[al:Album]\n[length: 03:20]\n[offset:+500]\n[00:10.00]x\r\n[by:me]\n");
        assert_eq!(l.meta.artist.as_deref(), Some("Artist"));
        assert_eq!(l.meta.title.as_deref(), Some("Title"));
        assert_eq!(l.meta.album.as_deref(), Some("Album"));
        assert_eq!(l.meta.length_ms, Some(200_000));
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].t_ms, 9500);
        let l = Lyrics::parse_lrc("[offset:-250]\n[00:01.00]x\n[00:00.10]y");
        assert_eq!(l.lines[0].t_ms, 350);
    }

    #[test]
    fn garbage_is_ignored() {
        let l = Lyrics::parse_lrc("hello\n[xx:yy]z\n[00:1]no\n[00:99:99:99]no\n[]\n[\n[00:05.00]ok\n<00:01.00>stray\n[99999:00]no");
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].text, "ok");
        assert!(!Lyrics::parse_lrc("").synced);
        assert!(!Lyrics::parse_lrc("[00:01.00]\n").synced);
    }

    #[test]
    fn enhanced_words() {
        let l = Lyrics::parse_lrc("[00:10.00]<00:10.00>Hello <00:10.50>big <00:11.00>world\n[00:12.00]a < b <3");
        let w = l.lines[0].words.as_ref().unwrap();
        assert_eq!(w, &vec![(10000, "Hello".to_string()), (10500, "big".to_string()), (11000, "world".to_string())]);
        assert_eq!(l.lines[0].text, "Hello big world");
        assert_eq!(l.lines[1].text, "a < b <3");
        assert!(l.lines[1].words.is_none());
    }

    #[test]
    fn line_at_binary_search() {
        let l = Lyrics::parse_lrc("[00:10.00]a\n[00:20.00]b\n[00:30.00]c");
        assert_eq!(l.line_at(0).0, None);
        assert_eq!(l.line_at(0).1.unwrap().text, "a");
        assert_eq!(l.line_at(10_000).0.unwrap().text, "a");
        assert_eq!(l.line_at(19_999).1.unwrap().text, "b");
        assert_eq!(l.line_at(20_000).0.unwrap().text, "b");
        assert_eq!(l.line_at(99_999_999).0.unwrap().text, "c");
        assert!(l.line_at(99_999_999).1.is_none());
        assert_eq!(l.line_at(-5).0, None);
    }

    #[test]
    fn size_cap_and_unicode_boundary() {
        let big = format!("[00:01.00]{}\n", "é".repeat(MAX_LRC_BYTES));
        let l = Lyrics::parse_lrc(&big);
        assert!(l.lines.len() <= 1);
        let many = "[00:01.00]x\n".repeat(50_000);
        assert!(Lyrics::parse_lrc(&many).lines.len() <= MAX_LINES);
    }

    #[test]
    fn plain_only() {
        let l = Lyrics::from_plain("a\n\nb");
        assert!(!l.synced);
        assert_eq!(l.preview(5), vec!["a", "b"]);
    }
}
