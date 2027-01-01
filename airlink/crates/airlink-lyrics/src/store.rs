//! Files under the lyrics directory: user `.lrc` overrides, LRCLIB response
//! cache and the match memory (HANDOFF 3.5, 3.7.3, 3.7.4).
//!
//! Layout (default `%APPDATA%\AirLink\lyrics\`):
//! ```text
//! <artist> - <title>.lrc          user files, always win
//! match-memory.json               confirmed / picked / no-lyrics / wrong / hidden per source key
//! lrclib-cache/r-<id>.json        LRCLIB records
//! lrclib-cache/q-<hash>.json      query -> record ids (hits and misses), only matching records
//! saved/r-<id>.json               lyrics of confirmed songs (never pruned by count)
//! *.bad                           copy of a corrupt JSON file
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::lrclib::Record;
use crate::text::{fold, same_artist};

pub const NO_LYRICS_RETRY_SECS: u64 = 14 * 24 * 3600;
/// Counted up when the lookup learns to find more: songs remembered as "no lyrics" before are tried again.
pub const SEARCH_RULES: u32 = 2;
/// A confirmed song is re-checked against LRCLIB this often (1-2 requests).
pub const RECHECK_SECS: u64 = 14 * 24 * 3600;
const POSITIVE_TTL_SECS: u64 = 30 * 24 * 3600;
const NEGATIVE_TTL_SECS: u64 = 3 * 24 * 3600;
const MAX_MEMORY_ENTRIES: usize = 5000;
const MAX_WRONG_PER_KEY: usize = 32;
const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;
const MAX_USER_FILE_BYTES: u64 = 1_000_000;
const MAX_DIR_SCAN: usize = 5000;
const MAX_CACHE_FILES: usize = 4000;

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Default lyrics folder: `%APPDATA%\AirLink\lyrics`.
pub fn default_dir() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(a) if !a.is_empty() => PathBuf::from(a).join("AirLink").join("lyrics"),
        _ => PathBuf::from("airlink-lyrics-data"),
    }
}

/// Writes `bytes` to `path` through a temp file and a rename.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Reads a JSON file. Missing: default. Corrupt or oversized: a `.bad` copy
/// is kept and the default is returned.
pub fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    let Ok(meta) = fs::metadata(path) else { return T::default() };
    let parsed = if meta.len() > MAX_JSON_BYTES { None } else { fs::read(path).ok().and_then(|b| serde_json::from_slice::<T>(&b).ok()) };
    match parsed {
        Some(v) => v,
        None => {
            let mut bad = path.as_os_str().to_owned();
            bad.push(".bad");
            let _ = fs::rename(path, PathBuf::from(bad));
            T::default()
        }
    }
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    atomic_write(path, &bytes)
}

pub(crate) fn fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ---------------------------------------------------------------- source key

fn norm_key_part(s: &str) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase().replace('|', "/");
    t.chars().take(160).collect()
}

fn bucket(duration_ms: Option<u64>) -> Option<u64> {
    duration_ms.map(|d| (d + 1000) / 2000)
}

fn key_with_bucket(app: &str, title: &str, artist: Option<&str>, b: Option<u64>) -> String {
    let b = b.map(|b| b.to_string()).unwrap_or_else(|| "?".into());
    format!("{}|{}|{}|{}", norm_key_part(app), norm_key_part(title), norm_key_part(artist.unwrap_or("")), b)
}

/// Source key `(app, raw title, raw artist, duration bucket of 2 s)`.
pub fn source_key(app: &str, title: &str, artist: Option<&str>, duration_ms: Option<u64>) -> String {
    key_with_bucket(app, title, artist, bucket(duration_ms))
}

/// Keys to try when looking a source up: its own bucket first, then the
/// neighbouring buckets (so durations within about +-2 s hit the same memory).
pub fn source_key_variants(app: &str, title: &str, artist: Option<&str>, duration_ms: Option<u64>) -> Vec<String> {
    let mut v = vec![source_key(app, title, artist, duration_ms)];
    if let Some(b) = bucket(duration_ms) {
        v.push(key_with_bucket(app, title, artist, Some(b + 1)));
        if b > 0 {
            v.push(key_with_bucket(app, title, artist, Some(b - 1)));
        }
    }
    v
}

/// The same song under two source keys: equal title and artist (spacing aside), and lengths at most one bucket apart, from
/// any app. An unknown length (it can arrive after the lookup) is only accepted from the same app, and a
/// title without an artist could be any song.
fn same_song(a: &str, b: &str) -> bool {
    fn parts(k: &str) -> Option<(&str, &str, &str, Option<u64>)> {
        let mut p = k.split('|');
        Some((p.next()?, p.next()?, p.next()?, p.next()?.parse().ok()))
    }
    let (Some((app_a, title_a, artist_a, len_a)), Some((app_b, title_b, artist_b, len_b))) = (parts(a), parts(b)) else { return a == b };
    let same_length = match (len_a, len_b) {
        (Some(x), Some(y)) => x.abs_diff(y) <= 1,
        _ => app_a == app_b,
    };
    a == b || (!artist_a.is_empty() && title_a == title_b && same_length && (artist_a == artist_b || same_artist(artist_a, artist_b)))
}

// -------------------------------------------------------------- match memory

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Confirmed {
    /// Candidate id (`lrclib:<id>` or `file:<name>`).
    pub id: String,
    pub offset_ms: i64,
    pub tempo: f32,
    pub ts: u64,
    /// Last time the saved lyrics were re-checked against LRCLIB (0 = never; use `ts`).
    pub checked: u64,
}

impl Confirmed {
    /// When the next LRCLIB re-check is due.
    pub fn last_checked(&self) -> u64 {
        self.checked.max(self.ts)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoLyrics {
    pub ts: u64,
    /// [`SEARCH_RULES`] of the lookup that found nothing.
    pub rules: u32,
}

/// Marks `MemEntry::confirmed` as the player's own choice and keeps what it replaced, for the way back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Picked {
    /// The automatic match the song had.
    pub replaced: Option<Confirmed>,
    /// The picked lyrics were on the `wrong` list.
    pub was_wrong: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemEntry {
    pub confirmed: Option<Confirmed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picked: Option<Picked>,
    pub no_lyrics: Option<NoLyrics>,
    pub wrong: Vec<String>,
    pub hidden: bool,
    pub last_used: u64,
}

impl MemEntry {
    fn valuable(&self) -> bool {
        self.confirmed.is_some() || self.hidden || !self.wrong.is_empty()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct MemFile {
    version: u32,
    entries: BTreeMap<String, MemEntry>,
}

/// Persistent per-source memory. Every mutating call saves atomically.
pub struct MatchMemory {
    path: Option<PathBuf>,
    entries: BTreeMap<String, MemEntry>,
}

impl MatchMemory {
    /// In-memory only (tests, or when no directory is usable).
    pub fn transient() -> MatchMemory {
        MatchMemory { path: None, entries: BTreeMap::new() }
    }

    pub fn load(path: PathBuf) -> MatchMemory {
        let f: MemFile = read_json_or_default(&path);
        MatchMemory { path: Some(path), entries: f.entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&MemEntry> {
        self.entries.get(key)
    }

    /// First key of `variants` that exists, else the first variant.
    pub fn resolve_key(&self, variants: &[String]) -> String {
        variants.iter().find(|k| self.entries.contains_key(*k)).or(variants.first()).cloned().unwrap_or_default()
    }

    fn entry(&mut self, key: &str, now: u64) -> &mut MemEntry {
        let e = self.entries.entry(key.to_string()).or_default();
        e.last_used = now;
        e
    }

    fn save(&mut self) {
        // Bound the size: drop the least valuable, least recently used entries.
        if self.entries.len() > MAX_MEMORY_ENTRIES {
            let mut order: Vec<(bool, u64, String)> = self.entries.iter().map(|(k, e)| (e.valuable(), e.last_used, k.clone())).collect();
            order.sort();
            let excess = self.entries.len() - MAX_MEMORY_ENTRIES;
            for (_, _, k) in order.into_iter().take(excess) {
                self.entries.remove(&k);
            }
        }
        if let Some(p) = &self.path {
            let f = MemFile { version: 1, entries: std::mem::take(&mut self.entries) };
            let _ = write_json(p, &f); // best effort: lyrics still work without persistence
            self.entries = f.entries;
        }
    }

    /// Remembers a match. A song with lyrics picked by hand keeps those: only their timing is updated.
    pub fn confirm(&mut self, key: &str, id: &str, offset_ms: i64, tempo: f32, now: u64) {
        let tempo = if tempo.is_finite() && tempo > 0.25 && tempo < 4.0 { tempo } else { 1.0 };
        let pick = self.pick_of(key).map(|(k, c)| (k.to_string(), c.id.clone()));
        if pick.as_ref().is_some_and(|(_, picked)| picked != id) {
            return;
        }
        let key = pick.as_ref().map_or(key, |(k, _)| k);
        let e = self.entry(key, now);
        let id: String = id.chars().take(300).collect();
        // Re-confirming the same song (offset updates, replays) keeps its re-check date.
        let checked = e.confirmed.as_ref().filter(|c| c.id == id).map(|c| c.last_checked()).unwrap_or(now);
        e.confirmed = Some(Confirmed { id: id.clone(), offset_ms: offset_ms.clamp(-600_000, 600_000), tempo, ts: now, checked });
        e.no_lyrics = None;
        e.wrong.retain(|w| *w != id);
        self.save();
    }

    /// The lyrics picked by hand for this song, and the key they are stored under (another app's key when
    /// they were picked there).
    pub fn pick_of(&self, key: &str) -> Option<(&str, &Confirmed)> {
        self.entries.iter().filter(|(k, e)| e.picked.is_some() && same_song(k, key)).find_map(|(k, e)| Some((k.as_str(), e.confirmed.as_ref()?)))
    }

    /// The player chose these lyrics by hand. A song has one pick: an earlier one is taken back first.
    pub fn pick(&mut self, key: &str, id: &str, now: u64) {
        self.take_back_pick(key);
        let e = self.entry(key, now);
        let replaced = e.confirmed.take();
        let known_timing = replaced.clone().filter(|c| c.id == id);
        e.confirmed = Some(known_timing.unwrap_or_else(|| Confirmed { id: id.to_string(), offset_ms: 0, tempo: 1.0, ts: now, checked: now }));
        let was_wrong = e.wrong.iter().any(|w| w == id);
        e.wrong.retain(|w| w != id);
        e.picked = Some(Picked { replaced, was_wrong });
        e.no_lyrics = None;
        e.hidden = false;
        self.save();
    }

    /// Back to automatic lyrics: the song is as it was before the pick, and is looked up again.
    pub fn unpick(&mut self, key: &str, now: u64) {
        self.take_back_pick(key);
        if let Some(e) = self.entries.get_mut(key) {
            e.no_lyrics = None;
            e.last_used = now;
        }
        self.save();
    }

    fn take_back_pick(&mut self, key: &str) {
        for (_, e) in self.entries.iter_mut().filter(|(k, e)| e.picked.is_some() && same_song(k, key)) {
            let Some(p) = e.picked.take() else { continue };
            let picked = std::mem::replace(&mut e.confirmed, p.replaced);
            if p.was_wrong {
                e.wrong.extend(picked.map(|c| c.id));
            }
        }
    }

    /// The saved lyrics were re-checked against LRCLIB now.
    pub fn mark_checked(&mut self, key: &str, now: u64) {
        if let Some(c) = self.entries.get_mut(key).and_then(|e| e.confirmed.as_mut()) {
            c.checked = now;
            self.save();
        }
    }

    /// The confirmed record no longer exists on LRCLIB: forget the match.
    pub fn drop_confirmed(&mut self, key: &str, now: u64) {
        if let Some(e) = self.entries.get_mut(key) {
            e.confirmed = None;
            e.last_used = now;
            self.save();
        }
    }

    /// LRCLIB ids of every confirmed match, and of those a pick replaced (their saved lyrics must stay).
    pub fn confirmed_lrclib_ids(&self) -> std::collections::HashSet<i64> {
        self.entries
            .values()
            .flat_map(|e| e.confirmed.iter().chain(e.picked.iter().filter_map(|p| p.replaced.as_ref())))
            .filter_map(|c| c.id.strip_prefix("lrclib:").and_then(|n| n.parse().ok()))
            .collect()
    }

    pub fn mark_wrong(&mut self, key: &str, id: &str, now: u64) {
        // A pick made under another app's key is wrong there too.
        if let Some(k) = self.pick_of(key).filter(|(k, c)| *k != key && c.id == id).map(|(k, _)| k.to_string()) {
            self.mark_wrong(&k, id, now);
        }
        let e = self.entry(key, now);
        if e.confirmed.as_ref().is_some_and(|c| c.id == id) {
            e.confirmed = None;
            e.picked = None;
        }
        if !e.wrong.iter().any(|w| w == id) {
            e.wrong.push(id.chars().take(300).collect());
            if e.wrong.len() > MAX_WRONG_PER_KEY {
                e.wrong.remove(0);
            }
        }
        self.save();
    }

    pub fn set_hidden(&mut self, key: &str, hidden: bool, now: u64) {
        self.entry(key, now).hidden = hidden;
        self.save();
    }

    pub fn set_no_lyrics(&mut self, key: &str, now: u64) {
        self.entry(key, now).no_lyrics = Some(NoLyrics { ts: now, rules: SEARCH_RULES });
        self.save();
    }

    pub fn clear_no_lyrics(&mut self, key: &str, now: u64) {
        if let Some(e) = self.entries.get_mut(key) {
            e.no_lyrics = None;
            e.last_used = now;
            self.save();
        }
    }

    pub fn touch(&mut self, key: &str, now: u64) {
        if let Some(e) = self.entries.get_mut(key) {
            e.last_used = now; // not persisted on its own
        }
    }

    pub fn forget_wrong(&mut self, key: &str, now: u64) {
        if let Some(e) = self.entries.get_mut(key) {
            e.wrong.clear();
            e.last_used = now;
            self.save();
        }
    }
}

// ------------------------------------------------------------------- caches

/// LRCLIB response cache on disk.
pub struct Cache {
    dir: Option<PathBuf>,
    /// Lyrics of confirmed songs, kept apart from the throw-away search cache.
    saved: Option<PathBuf>,
}

impl Cache {
    pub fn new(dir: Option<PathBuf>) -> Cache {
        Cache::with_saved(dir, None)
    }

    pub fn with_saved(dir: Option<PathBuf>, saved: Option<PathBuf>) -> Cache {
        let c = Cache { dir, saved };
        c.prune();
        c
    }

    fn file(&self, name: &str) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(name))
    }

    fn prune(&self) {
        let Some(d) = &self.dir else { return };
        let Ok(rd) = fs::read_dir(d) else { return };
        let mut files: Vec<(SystemTime, PathBuf)> = rd
            .filter_map(Result::ok)
            .take(MAX_CACHE_FILES * 2)
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        if files.len() > MAX_CACHE_FILES {
            files.sort();
            for (_, p) in files.iter().take(files.len() - MAX_CACHE_FILES + 500) {
                let _ = fs::remove_file(p);
            }
        }
    }

    /// Cached result of a query: `Some(ids)` (possibly empty = known miss), or
    /// `None` when unknown or expired.
    pub fn get_query(&self, key: &str, now: u64) -> Option<Vec<i64>> {
        let p = self.file(&format!("q-{:016x}.json", fnv64(key)))?;
        let q: QueryFile = read_json_or_default(&p);
        if q.key != key {
            return None;
        }
        let ttl = if q.ids.is_empty() { NEGATIVE_TTL_SECS } else { POSITIVE_TTL_SECS };
        (now.saturating_sub(q.ts) < ttl).then_some(q.ids)
    }

    pub fn put_query(&self, key: &str, ids: &[i64], now: u64) {
        if let Some(p) = self.file(&format!("q-{:016x}.json", fnv64(key))) {
            let _ = write_json(&p, &QueryFile { key: key.to_string(), ts: now, ids: ids.to_vec() });
        }
    }

    /// A record from the saved lyrics, else from the search cache.
    pub fn get_record(&self, id: i64) -> Option<Record> {
        let read = |p: PathBuf| read_json_or_default::<Option<Record>>(&p).filter(|r| r.id == id);
        self.saved.as_ref().and_then(|d| read(d.join(format!("r-{id}.json")))).or_else(|| read(self.file(&format!("r-{id}.json"))?))
    }

    /// Keep this record as the lyrics of a confirmed song.
    pub fn put_saved(&self, r: &Record) {
        if let Some(d) = &self.saved {
            let _ = fs::create_dir_all(d);
            let _ = write_json(&d.join(format!("r-{}.json", r.id)), r);
            if let Some(p) = self.file(&format!("r-{}.json", r.id)) {
                let _ = fs::remove_file(p); // no second copy in the search cache
            }
        }
    }

    pub fn remove_query(&self, key: &str) {
        if let Some(p) = self.file(&format!("q-{:016x}.json", fnv64(key))) {
            let _ = fs::remove_file(p);
        }
    }

    /// Removes a record from the search cache (never from the saved lyrics).
    pub fn remove_record(&self, id: i64) {
        if let Some(p) = self.file(&format!("r-{id}.json")) {
            let _ = fs::remove_file(p);
        }
    }

    /// Deletes saved lyrics no confirmed match points to any more.
    pub fn prune_saved(&self, keep: &std::collections::HashSet<i64>) {
        let Some(d) = &self.saved else { return };
        let Ok(rd) = fs::read_dir(d) else { return };
        for e in rd.filter_map(Result::ok).take(MAX_DIR_SCAN * 2) {
            let name = e.file_name().to_string_lossy().to_string();
            let id = name.strip_prefix("r-").and_then(|n| n.strip_suffix(".json")).and_then(|n| n.parse::<i64>().ok());
            if id.is_some_and(|id| !keep.contains(&id)) {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    pub fn put_record(&self, r: &Record) {
        if let Some(p) = self.file(&format!("r-{}.json", r.id)) {
            let _ = write_json(&p, r);
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct QueryFile {
    key: String,
    ts: u64,
    ids: Vec<i64>,
}

// --------------------------------------------------------------- user files

/// A `.lrc` file the user placed in the lyrics folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserFile {
    pub file_name: String,
    pub text: String,
}

/// Finds user `.lrc` files whose name (case, accent and punctuation
/// insensitive) equals `<artist> - <title>` for one of `pairs`.
pub fn find_user_files(dir: &Path, pairs: &[(String, String)]) -> Vec<UserFile> {
    let wanted: Vec<String> = pairs.iter().map(|(a, t)| fold(&format!("{a} - {t}"))).filter(|w| !w.is_empty()).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.filter_map(Result::ok).take(MAX_DIR_SCAN) {
        let path = e.path();
        let is_lrc = path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("lrc"));
        if !is_lrc {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let f = fold(stem);
        if !wanted.contains(&f) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() || meta.len() > MAX_USER_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        out.push(UserFile { file_name: path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string(), text });
        if out.len() >= 4 {
            break;
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let p = std::env::temp_dir().join(format!("airlink-lyrics-test-{}-{}-{}", std::process::id(), tag, N.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_bucket_durations() {
        let a = source_key("YouTube", "Song", Some("Chan"), Some(253_600));
        let b = source_key("youtube", " song ", Some("CHAN"), Some(253_900));
        assert_eq!(a, b);
        let v = source_key_variants("YouTube", "Song", Some("Chan"), Some(255_700));
        assert!(v.len() == 3 && v.contains(&a));
        assert!(source_key("a", "b|c", None, None).ends_with("|?"));
        assert_eq!(source_key_variants("a", "b", None, None).len(), 1);
    }

    #[test]
    fn memory_roundtrip_and_semantics() {
        let dir = temp_dir("mem");
        let p = dir.join("match-memory.json");
        let mut m = MatchMemory::load(p.clone());
        m.confirm("k", "lrclib:5", 400, 1.0, 100);
        m.mark_wrong("k", "lrclib:6", 101);
        m.set_hidden("h", true, 102);
        m.set_no_lyrics("n", 103);
        let m2 = MatchMemory::load(p);
        assert_eq!(m2.get("k").unwrap().confirmed.as_ref().unwrap().offset_ms, 400);
        assert_eq!(m2.get("k").unwrap().wrong, vec!["lrclib:6"]);
        assert!(m2.get("h").unwrap().hidden);
        assert_eq!(m2.get("n").unwrap().no_lyrics, Some(NoLyrics { ts: 103, rules: SEARCH_RULES }));
        let mut m2 = m2;
        m2.mark_wrong("k", "lrclib:5", 104);
        assert!(m2.get("k").unwrap().confirmed.is_none());
        m2.confirm("k", "lrclib:6", 0, f32::NAN, 105);
        assert!(!m2.get("k").unwrap().wrong.contains(&"lrclib:6".to_string()));
        assert_eq!(m2.get("k").unwrap().confirmed.as_ref().unwrap().tempo, 1.0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn old_memory_file_with_acoustid_keys_still_loads() {
        // Files written before the AcoustID / fingerprint feature was removed
        // carry `acoustid` and `no_lyrics.fingerprinted`; they must load unchanged.
        let dir = temp_dir("oldmem");
        let p = dir.join("match-memory.json");
        let old = r#"{
          "version": 1,
          "entries": {
            "k": {
              "confirmed": {"id": "lrclib:5", "offset_ms": 400, "tempo": 1.0, "ts": 100, "checked": 0},
              "wrong": ["lrclib:6"],
              "hidden": false,
              "acoustid": {"ts": 50, "found": true, "artist": "Drake", "title": "Passionfruit", "album": null, "duration_s": 299},
              "last_used": 100
            },
            "n": {
              "no_lyrics": {"ts": 103, "fingerprinted": true},
              "acoustid": {"ts": 50, "found": false, "artist": "", "title": "", "album": null, "duration_s": null}
            }
          }
        }"#;
        fs::write(&p, old).unwrap();
        let m = MatchMemory::load(p);
        assert_eq!(m.len(), 2);
        let k = m.get("k").unwrap();
        assert_eq!(k.confirmed.as_ref().unwrap().id, "lrclib:5");
        assert_eq!(k.confirmed.as_ref().unwrap().offset_ms, 400);
        assert_eq!(k.wrong, vec!["lrclib:6"]);
        assert!(k.picked.is_none(), "an old match counts as automatic");
        assert_eq!(m.get("n").unwrap().no_lyrics, Some(NoLyrics { ts: 103, rules: 0 }));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pick_is_kept_apart_from_an_automatic_match_and_can_be_taken_back() {
        let dir = temp_dir("pick");
        let p = dir.join("match-memory.json");
        let mut m = MatchMemory::load(p.clone());
        m.confirm("k", "lrclib:1", 400, 1.01, 100);
        m.mark_wrong("k", "lrclib:2", 101);
        m.pick("k", "lrclib:2", 102);
        // Later automatic matches do not replace it; its own timing is learned.
        m.confirm("k", "lrclib:3", 7, 1.0, 103);
        m.confirm("k", "lrclib:2", 250, 1.0, 104);
        let mut m = MatchMemory::load(p.clone());
        let e = m.get("k").unwrap();
        assert!(e.picked.is_some() && e.wrong.is_empty());
        assert_eq!(e.confirmed.as_ref().map(|c| (c.id.as_str(), c.offset_ms)), Some(("lrclib:2", 250)));
        assert_eq!(m.confirmed_lrclib_ids(), [1, 2].into(), "the replaced match keeps its saved lyrics");
        // A second pick, then back: the state from before the first one.
        m.pick("k", "lrclib:4", 105);
        m.set_no_lyrics("k", 106);
        m.unpick("k", 107);
        let m = MatchMemory::load(p);
        let e = m.get("k").unwrap();
        assert!(e.picked.is_none() && e.no_lyrics.is_none());
        assert_eq!(e.confirmed.as_ref().map(|c| (c.id.as_str(), c.offset_ms)), Some(("lrclib:1", 400)));
        assert_eq!(e.wrong, vec!["lrclib:2"], "wrong before the pick, wrong again after it");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pick_counts_for_the_same_song_from_another_app() {
        let key = |app: &str, artist: Option<&str>, ms: Option<u64>| source_key(app, "Song", artist, ms);
        let phone = key("AirPlay", Some("Artist"), Some(200_000));
        assert!(same_song(&phone, &key("Spotify.exe", Some("ARTIST"), Some(201_500))));
        assert!(!same_song(&phone, &key("Spotify.exe", Some("Artist"), Some(230_000))), "another version");
        assert!(!same_song(&phone, &key("Spotify.exe", Some("Other"), Some(200_000))));
        let handle = source_key("Brave", "In A Good Way", Some("fayewebster"), Some(224_709));
        assert!(same_song(&handle, &source_key("AirPlay", "In A Good Way", Some("Faye Webster"), Some(225_000))));
        assert!(!same_song(&handle, &source_key("AirPlay", "In A Good Way", Some("Faye West"), Some(225_000))));
        assert!(!same_song(&key("a", None, Some(200_000)), &key("b", None, Some(200_000))), "a bare title is not enough");
        assert!(same_song(&phone, &key("AirPlay", Some("Artist"), None)), "the length can arrive late");
        assert!(!same_song(&phone, &key("Spotify.exe", Some("Artist"), None)));

        let pc = key("Spotify.exe", Some("Artist"), Some(200_000));
        let mut m = MatchMemory::transient();
        m.pick(&phone, "lrclib:1", 1);
        assert_eq!(m.pick_of(&pc).map(|(k, c)| (k, c.id.as_str())), Some((phone.as_str(), "lrclib:1")));
        // Learned timing goes to the pick, not into an automatic match of the other app.
        m.confirm(&pc, "lrclib:1", 300, 1.0, 2);
        assert!(m.get(&pc).is_none());
        assert_eq!(m.pick_of(&pc).unwrap().1.offset_ms, 300);
        // One pick per song: the newest, and going back drops it everywhere.
        m.pick(&pc, "lrclib:2", 3);
        assert_eq!(m.pick_of(&phone).unwrap().1.id, "lrclib:2");
        m.unpick(&phone, 4);
        assert!(m.pick_of(&phone).is_none() && m.pick_of(&pc).is_none());
        // Wrong is wrong for both.
        m.pick(&phone, "lrclib:5", 5);
        m.mark_wrong(&pc, "lrclib:5", 6);
        assert!(m.pick_of(&pc).is_none());
        assert!([&phone, &pc].iter().all(|k| m.get(k).unwrap().wrong == ["lrclib:5"]));
    }

    #[test]
    fn corrupt_memory_keeps_bad_copy() {
        let dir = temp_dir("bad");
        let p = dir.join("match-memory.json");
        fs::write(&p, b"{ not json").unwrap();
        let m = MatchMemory::load(p.clone());
        assert!(m.is_empty());
        assert!(dir.join("match-memory.json.bad").exists());
        assert!(!p.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn memory_is_bounded() {
        let mut m = MatchMemory::transient();
        for i in 0..(MAX_MEMORY_ENTRIES + 50) {
            m.set_no_lyrics(&format!("k{i}"), i as u64);
        }
        m.confirm("keep", "lrclib:1", 0, 1.0, 0); // oldest, but valuable
        assert!(m.len() <= MAX_MEMORY_ENTRIES);
        assert!(m.get("keep").is_some());
    }

    #[test]
    fn query_cache_ttl() {
        let dir = temp_dir("cache");
        let c = Cache::new(Some(dir.clone()));
        c.put_query("get|a|b", &[1, 2], 1000);
        c.put_query("get|miss", &[], 1000);
        assert_eq!(c.get_query("get|a|b", 1000 + 10), Some(vec![1, 2]));
        assert_eq!(c.get_query("get|miss", 1000 + 10), Some(vec![]));
        assert_eq!(c.get_query("get|miss", 1000 + NEGATIVE_TTL_SECS + 1), None);
        assert_eq!(c.get_query("get|a|b", 1000 + NEGATIVE_TTL_SECS + 1), Some(vec![1, 2]));
        assert_eq!(c.get_query("nope", 1000), None);
        let r = Record { id: 7, track_name: Some("T".into()), ..Record::default() };
        c.put_record(&r);
        assert_eq!(c.get_record(7), Some(r));
        assert_eq!(c.get_record(8), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn user_files_match_loosely() {
        let dir = temp_dir("user");
        fs::write(dir.join("Chek - Mariela!.lrc"), "[00:01.00]hi").unwrap();
        fs::write(dir.join("other - song.lrc"), "[00:01.00]no").unwrap();
        fs::write(dir.join("chek - mariela.txt"), "no").unwrap();
        let f = find_user_files(&dir, &[("CHEK".into(), "Mariela!?".into())]);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].file_name, "Chek - Mariela!.lrc");
        assert!(find_user_files(&dir, &[("x".into(), "y".into())]).is_empty());
        assert!(find_user_files(&dir.join("missing"), &[("x".into(), "y".into())]).is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn atomic_write_replaces() {
        let dir = temp_dir("atomic");
        let p = dir.join("a.json");
        atomic_write(&p, b"1").unwrap();
        atomic_write(&p, b"22").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"22");
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1);
        let _ = fs::remove_dir_all(dir);
    }
}
