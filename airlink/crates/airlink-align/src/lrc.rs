//! LRC parsing (for the offline runner and callers that only have LRC text).

/// Parse `[mm:ss.xx] text` lines (several timestamps per line allowed; other
/// `[tag:..]` lines are ignored). Result is sorted by time.
pub fn parse(text: &str) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start_matches('\u{feff}').trim();
        let mut stamps = Vec::new();
        while let Some(s) = rest.strip_prefix('[') {
            let Some(end) = s.find(']') else { break };
            match parse_stamp(&s[..end]) {
                Some(t) => stamps.push(t),
                None => {
                    stamps.clear();
                    rest = "";
                    break;
                }
            }
            rest = s[end + 1..].trim_start();
        }
        for t in stamps {
            out.push((t, rest.trim().to_string()));
        }
    }
    out.sort_by_key(|l| l.0);
    out
}

fn parse_stamp(s: &str) -> Option<i64> {
    let (m, sec) = s.split_once(':')?;
    let m: i64 = m.trim().parse().ok()?;
    let sec: f64 = sec.trim().parse().ok()?;
    if !(0.0..1000.0).contains(&sec) || !(0..10_000).contains(&m) {
        return None;
    }
    Some(m * 60_000 + (sec * 1000.0).round() as i64)
}

/// Format as LRC text.
pub fn format(lines: &[(i64, String)]) -> String {
    let mut s = String::new();
    for (t, l) in lines {
        let cs = (t / 10).max(0);
        s.push_str(&format!("[{:02}:{:02}.{:02}] {}\n", cs / 6000, (cs / 100) % 60, cs % 100, l));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_roundtrips() {
        let l = parse("[ar:x]\n[00:40.59] She is\n[01:00.00][00:50.5] twice\n[00:03.00]\nbad\n");
        assert_eq!(l[0], (3000, String::new()));
        assert_eq!(l[1], (40_590, "She is".to_string()));
        assert_eq!(l[2], (50_500, "twice".to_string()));
        assert_eq!(l[3].0, 60_000);
        let r = parse(&format(&l));
        assert_eq!(r, l);
    }
}
