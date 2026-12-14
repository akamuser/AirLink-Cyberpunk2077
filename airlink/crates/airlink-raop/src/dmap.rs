//! DMAP (`application/x-dmap-tagged`) metadata from SET_PARAMETER.

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackMeta {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub duration_ms: Option<u32>,
    pub persistent_id: Option<u64>,
    /// DMAP `caps`: 1 = playing, 2 = paused (seen from iOS 2026-12-13).
    pub play_state: Option<u8>,
}

impl TrackMeta {
    pub fn is_paused(&self) -> bool {
        self.play_state == Some(2)
    }
}

const CONTAINERS: &[&[u8; 4]] = &[b"mlit", b"mlcl", b"cmst", b"mdcl"];

/// Walks the tag tree and returns every leaf as (tag, raw bytes). Depth and
/// lengths are bounds-checked.
pub fn walk(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    walk_inner(data, 0, &mut out);
    out
}

fn walk_inner(mut data: &[u8], depth: u32, out: &mut Vec<(String, Vec<u8>)>) {
    if depth > 8 {
        return;
    }
    while data.len() >= 8 {
        let tag: [u8; 4] = data[..4].try_into().unwrap();
        let len = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        if len > data.len() - 8 {
            return;
        }
        let body = &data[8..8 + len];
        if CONTAINERS.contains(&&tag) {
            walk_inner(body, depth + 1, out);
        } else {
            out.push((String::from_utf8_lossy(&tag).into_owned(), body.to_vec()));
        }
        data = &data[8 + len..];
    }
}

fn be_uint(b: &[u8]) -> Option<u64> {
    if b.is_empty() || b.len() > 8 {
        return None;
    }
    Some(b.iter().fold(0u64, |acc, &x| (acc << 8) | x as u64))
}

pub fn parse(data: &[u8]) -> TrackMeta {
    let mut m = TrackMeta::default();
    for (tag, v) in walk(data) {
        // iOS sends empty strings for missing fields: treat them as absent.
        let s = || (!v.is_empty()).then(|| String::from_utf8_lossy(&v).into_owned());
        match tag.as_str() {
            "minm" => m.title = s(),
            "asar" => m.artist = s(),
            "asal" => m.album = s(),
            "asaa" => m.album_artist = s(),
            "asgn" => m.genre = s(),
            "ascp" => m.composer = s(),
            "astm" => m.duration_ms = be_uint(&v).map(|x| x as u32),
            "mper" => m.persistent_id = be_uint(&v),
            "caps" => m.play_state = be_uint(&v).map(|x| x as u8),
            _ => {}
        }
    }
    m
}

/// Readable dump of all tags, for the log.
pub fn describe(data: &[u8]) -> String {
    walk(data)
        .into_iter()
        .map(|(tag, v)| {
            let printable = !v.is_empty() && v.iter().all(|&b| b >= 0x20 || b == b'\t') && std::str::from_utf8(&v).is_ok();
            if printable {
                format!("{tag}={:?}", String::from_utf8_lossy(&v))
            } else if let Some(n) = be_uint(&v) {
                format!("{tag}={n}")
            } else {
                format!("{tag}=[{} bytes]", v.len())
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = tag.to_vec();
        v.extend_from_slice(&(body.len() as u32).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn parses_nested_items() {
        let mut inner = item(b"minm", b"Song");
        inner.extend(item(b"asar", b"Band"));
        inner.extend(item(b"astm", &215_000u32.to_be_bytes()));
        let data = item(b"mlit", &inner);
        let m = parse(&data);
        assert_eq!(m.title.as_deref(), Some("Song"));
        assert_eq!(m.artist.as_deref(), Some("Band"));
        assert_eq!(m.duration_ms, Some(215_000));
    }

    #[test]
    fn empty_strings_are_absent_and_caps_is_play_state() {
        let mut inner = item(b"minm", b"Song");
        inner.extend(item(b"asal", b""));
        inner.extend(item(b"caps", &[2]));
        let m = parse(&item(b"mlit", &inner));
        assert_eq!(m.album, None);
        assert!(m.is_paused());
    }

    #[test]
    fn survives_truncated_input() {
        let data = item(b"mlit", &item(b"minm", b"Song"));
        for n in 0..data.len() {
            let _ = parse(&data[..n]);
        }
    }
}
