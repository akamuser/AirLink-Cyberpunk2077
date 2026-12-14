//! LRCLIB client (<https://lrclib.net/docs>). Free, no key. Honest User-Agent
//! `AirLink/<version>`, at most 2 requests per second, 2 MB response cap.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::http::{enc, Http, NetError};
use crate::lrc::Lyrics;

pub const DEFAULT_BASE: &str = "https://lrclib.net";
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_RESULTS: usize = 20;

/// One LRCLIB track record (fields verified live 2026-12-13; unknown fields,
/// such as `name`, `hasWordSync` and `lyricsfile`, are ignored).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Record {
    pub id: i64,
    pub track_name: Option<String>,
    pub artist_name: Option<String>,
    pub album_name: Option<String>,
    /// Seconds (LRCLIB sends a float, e.g. `254.0`).
    pub duration: Option<f64>,
    pub instrumental: Option<bool>,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

impl Record {
    pub fn duration_ms(&self) -> Option<u64> {
        self.duration.filter(|d| d.is_finite() && *d > 0.0 && *d < 86_400.0).map(|d| (d * 1000.0).round() as u64)
    }

    pub fn is_instrumental(&self) -> bool {
        self.instrumental == Some(true)
    }

    pub fn has_synced(&self) -> bool {
        self.synced_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    /// Converts to [`Lyrics`]. Synced text that fails to parse falls back to plain.
    pub fn to_lyrics(&self) -> Lyrics {
        let mut l = match self.synced_lyrics.as_deref() {
            Some(s) if !s.trim().is_empty() => Lyrics::parse_lrc(s),
            _ => Lyrics::default(),
        };
        if let Some(p) = self.plain_lyrics.as_deref() {
            if !p.trim().is_empty() {
                l.plain = Some(p.chars().take(crate::lrc::MAX_LRC_BYTES).collect());
            }
        }
        l.instrumental = self.is_instrumental();
        l
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GetQuery {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration_s: Option<u64>,
}

/// What the pipeline needs from LRCLIB. Implemented by [`LrclibClient`] and by
/// test doubles.
pub trait LrclibApi: Send + Sync {
    /// `/api/get`: `Ok(None)` for 404.
    fn get(&self, q: &GetQuery) -> Result<Option<Record>, NetError>;
    /// `/api/get/<id>`.
    fn get_by_id(&self, id: i64) -> Result<Option<Record>, NetError>;
    /// `/api/search?q=...`
    fn search_q(&self, q: &str) -> Result<Vec<Record>, NetError>;
    /// `/api/search?track_name=...&artist_name=...`
    fn search_fields(&self, title: &str, artist: Option<&str>) -> Result<Vec<Record>, NetError>;
}

pub struct LrclibClient {
    http: Http,
    base: String,
}

impl LrclibClient {
    pub fn new(user_agent: &str) -> LrclibClient {
        LrclibClient::with_base(user_agent, DEFAULT_BASE)
    }

    pub fn with_base(user_agent: &str, base: &str) -> LrclibClient {
        LrclibClient { http: Http::new(user_agent, Duration::from_millis(500), MAX_RESPONSE), base: base.trim_end_matches('/').to_string() }
    }

    fn fetch_one(&self, url: &str) -> Result<Option<Record>, NetError> {
        let r = self.http.get(url)?;
        match r.status {
            200 => parse_record(&r.body).map(Some),
            404 => Ok(None),
            s => Err(NetError::Status(s)),
        }
    }

    fn fetch_list(&self, url: &str) -> Result<Vec<Record>, NetError> {
        let r = self.http.get(url)?;
        match r.status {
            200 => parse_records(&r.body),
            404 => Ok(Vec::new()),
            s => Err(NetError::Status(s)),
        }
    }
}

impl LrclibApi for LrclibClient {
    fn get(&self, q: &GetQuery) -> Result<Option<Record>, NetError> {
        let mut url = format!("{}/api/get?artist_name={}&track_name={}", self.base, enc(&q.artist), enc(&q.title));
        if let Some(a) = q.album.as_deref().filter(|a| !a.trim().is_empty()) {
            url.push_str(&format!("&album_name={}", enc(a)));
        }
        if let Some(d) = q.duration_s {
            url.push_str(&format!("&duration={d}"));
        }
        self.fetch_one(&url)
    }

    fn get_by_id(&self, id: i64) -> Result<Option<Record>, NetError> {
        self.fetch_one(&format!("{}/api/get/{id}", self.base))
    }

    fn search_q(&self, q: &str) -> Result<Vec<Record>, NetError> {
        self.fetch_list(&format!("{}/api/search?q={}", self.base, enc(q)))
    }

    fn search_fields(&self, title: &str, artist: Option<&str>) -> Result<Vec<Record>, NetError> {
        let mut url = format!("{}/api/search?track_name={}", self.base, enc(title));
        if let Some(a) = artist.filter(|a| !a.trim().is_empty()) {
            url.push_str(&format!("&artist_name={}", enc(a)));
        }
        self.fetch_list(&url)
    }
}

/// Parses a single record. Never panics.
pub fn parse_record(body: &[u8]) -> Result<Record, NetError> {
    let r: Record = serde_json::from_slice(body).map_err(|e| NetError::Parse(e.to_string()))?;
    if r.id <= 0 {
        return Err(NetError::Parse("record without id".into()));
    }
    Ok(r)
}

/// Parses a result list; malformed elements are skipped, at most 20 kept.
pub fn parse_records(body: &[u8]) -> Result<Vec<Record>, NetError> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|e| NetError::Parse(e.to_string()))?;
    let arr = v.as_array().ok_or_else(|| NetError::Parse("expected an array".into()))?;
    Ok(arr
        .iter()
        .filter_map(|e| serde_json::from_value::<Record>(e.clone()).ok())
        .filter(|r| r.id > 0)
        .take(MAX_RESULTS)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shape recorded from a live /api/search call on 2026-12-13 (lyrics shortened).
    const SAMPLE: &str = r#"[{"id":10916533,"name":"Mariela!?","trackName":"Mariela!?","artistName":"Chek","albumName":"Mariela!?","duration":254.0,"instrumental":false,"hasWordSync":false,"plainLyrics":"She is everything\nIt's all been a dream","syncedLyrics":"[00:40.59] She is everything\n[00:45.35] It's all been a dream\n[04:05.56] ","lyricsfile":"version: '1.0'\n"},
        {"id":2,"trackName":null,"artistName":"X","albumName":null,"duration":null,"instrumental":true,"plainLyrics":null,"syncedLyrics":null},
        {"id":"bad"}, 5, {"trackName":"no id"}]"#;

    #[test]
    fn parses_search_sample() {
        let v = parse_records(SAMPLE.as_bytes()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].id, 10916533);
        assert_eq!(v[0].duration_ms(), Some(254_000));
        assert!(!v[0].is_instrumental());
        let l = v[0].to_lyrics();
        assert!(l.synced);
        assert_eq!(l.lines.len(), 3);
        assert_eq!(l.lines[0].t_ms, 40_590);
        assert_eq!(l.lines[2].text, "");
        assert!(l.plain.is_some());
        assert!(v[1].is_instrumental());
        assert_eq!(v[1].duration_ms(), None);
        assert!(v[1].to_lyrics().instrumental);
    }

    #[test]
    fn bad_bodies_error_not_panic() {
        assert!(parse_records(b"{}").is_err());
        assert!(parse_records(b"").is_err());
        assert!(parse_records(b"[").is_err());
        assert!(parse_record(b"{\"id\":0}").is_err());
        assert!(parse_record(b"{\"message\":\"x\",\"statusCode\":404}").is_err());
        assert!(parse_record(&[0xff, 0xfe, 0x00]).is_err());
    }

    #[test]
    fn weird_durations() {
        let r = Record { duration: Some(f64::NAN), ..Record::default() };
        assert_eq!(r.duration_ms(), None);
        let r = Record { duration: Some(-3.0), ..Record::default() };
        assert_eq!(r.duration_ms(), None);
        let r = Record { duration: Some(1e12), ..Record::default() };
        assert_eq!(r.duration_ms(), None);
    }

    #[test]
    #[ignore = "network"]
    fn live_get() {
        let c = LrclibClient::new(&format!("AirLink/{}", env!("CARGO_PKG_VERSION")));
        let r = c.get(&GetQuery { artist: "CHEK".into(), title: "Mariela!?".into(), album: None, duration_s: Some(254) }).unwrap();
        assert!(r.is_some());
    }
}
