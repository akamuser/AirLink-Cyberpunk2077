//! Lookup pipeline (HANDOFF 3.5 and 3.7.1) and the public service.
//!
//! IMPORTANT: every [`Candidate`] returned here is **unconfirmed**. The CALLER
//! decides what reaches the HUD: what the aligner (3.6) confirms against the
//! audio, what fits the playing song by names and length, or what the user
//! picked. Scores here only order the candidates.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::clean::{clean, latin, split_names, swapped, Cleaned, Tags};
use crate::http::NetError;
use crate::lrc::Lyrics;
use crate::lrclib::{GetQuery, LrclibApi, LrclibClient, Record};
use crate::store::{self, now_secs, Cache, MatchMemory, NO_LYRICS_RETRY_SECS, RECHECK_SECS, SEARCH_RULES};
use crate::text::{artist_fits_folded, fold, same_artist_folded, similarity_folded};

/// Candidates kept after the fuzzy search ("top 5" of HANDOFF 3.7.1 step 3).
pub const MAX_CANDIDATES: usize = 5;
/// Candidates returned by [`LyricsService::search_text`].
pub const MAX_MANUAL: usize = 8;
/// Longest text (characters) sent to LRCLIB by [`LyricsService::search_text`].
const MAX_SEARCH_CHARS: usize = 200;
/// Exact-match window (HANDOFF 3.5).
pub const EXACT_WINDOW_MS: u64 = 3_000;
/// Every candidate within this window is kept for the aligner.
pub const KEEP_WINDOW_MS: u64 = 15_000;
/// LRCLIB requests one lookup may make.
const MAX_CALLS_PER_LOOKUP: u32 = 12;

#[derive(Debug, Clone)]
pub struct LyricsConfig {
    /// Folder for user `.lrc` files, caches and match memory.
    /// `None`: `%APPDATA%\AirLink\lyrics`.
    pub dir: Option<PathBuf>,
    /// Provider switch: LRCLIB (steps 1-3).
    pub use_lrclib: bool,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        LyricsConfig { dir: None, use_lrclib: true }
    }
}

/// What the player reports about the current track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackQuery {
    /// Source application, for example `"Spotify"` or `"chrome"`.
    pub app: String,
    /// Raw title exactly as reported.
    pub title: String,
    /// Raw artist or uploader exactly as reported.
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CandidateId(pub String);

impl CandidateId {
    pub fn lrclib(id: i64) -> CandidateId {
        CandidateId(format!("lrclib:{id}"))
    }

    pub fn file(name: &str) -> CandidateId {
        CandidateId(format!("file:{name}"))
    }

    pub fn lrclib_id(&self) -> Option<i64> {
        self.0.strip_prefix("lrclib:").and_then(|s| s.parse().ok())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// A match confirmed earlier (or the user's own file chosen before).
    Remembered,
    Found,
    Instrumental,
    /// Only untimed text exists ([`Lyrics::estimated`] can guess the times).
    TextOnly,
    NotFound,
    Hidden,
    /// An ad is playing (Spotify free tier and similar): nothing was looked up.
    Ad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    UserFile,
    Cache,
    LrclibGet,
    LrclibSearch,
}

/// One possible lyrics source. **Unconfirmed**: see the module docs.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: CandidateId,
    pub lyrics: Lyrics,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    /// 0..=1: title, artist and duration closeness. Only an ordering hint.
    pub score: f32,
    /// The artist fits as well (or the user chose it). False: only the title and the length do, and many
    /// songs share a title.
    pub names_fit: bool,
    pub origin: Origin,
}

impl Candidate {
    /// Can be shown line by line.
    pub fn is_timed(&self) -> bool {
        self.lyrics.synced && !self.lyrics.lines.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct LookupResult {
    /// Memory key of this source; pass it to `confirm`, `mark_wrong`, `hide`, `search_again`.
    pub source_key: String,
    pub status: Status,
    /// Best first. Synced candidates only, unless there are none (then plain-only ones).
    pub candidates: Vec<Candidate>,
    /// Offset of the match confirmed earlier, applies to `remembered_id`.
    pub remembered_offset_ms: Option<i64>,
    pub remembered_tempo: Option<f32>,
    pub remembered_id: Option<CandidateId>,
    /// The player picked lyrics for this song by hand ([`LyricsService::pick`]).
    pub picked: bool,
    /// Name-cleaning result (for debugging and the tempo flag).
    pub cleaned: Cleaned,
    /// Human-readable notes: network errors, skipped providers.
    pub warnings: Vec<String>,
}

type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

/// Cache files one source's lookups touched (query keys, record ids).
struct Trace {
    key: String,
    queries: Vec<String>,
    records: Vec<i64>,
}

const MAX_TRACES: usize = 32;
const MAX_LATEST: usize = 64;

pub struct LyricsService {
    dir: PathBuf,
    lrclib: Option<Box<dyn LrclibApi>>,
    cache: Cache,
    memory: Mutex<MatchMemory>,
    recent: Mutex<VecDeque<(String, TrackQuery)>>,
    /// Per source key: the cache files a lookup created, removed once the song is confirmed.
    traces: Mutex<VecDeque<Trace>>,
    /// Records of the latest candidates, so `confirm` can save them without a request.
    latest: Mutex<VecDeque<Record>>,
    last_error: Mutex<Option<String>>,
    clock: Clock,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

pub fn user_agent() -> String {
    format!("AirLink/{}", env!("CARGO_PKG_VERSION"))
}

/// Searches spent on finding the space in an artist name written as one word.
const HANDLE_SPLITS: usize = 5;

/// Songs whose sound map is kept (about 0.5 KB each).
const SOUND_MAPS_MAX: usize = 500;

/// `placed/<song>.json`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Placed {
    /// The lyrics the line numbers belong to.
    id: String,
    lines: Vec<(usize, i64)>,
}

impl LyricsService {
    pub fn new(cfg: LyricsConfig) -> LyricsService {
        let ua = user_agent();
        let lrclib: Option<Box<dyn LrclibApi>> = cfg.use_lrclib.then(|| Box::new(LrclibClient::new(&ua)) as Box<dyn LrclibApi>);
        LyricsService::with_backends(cfg, lrclib)
    }

    /// Same as [`new`](Self::new) with explicit providers (tests, offline mode).
    pub fn with_backends(cfg: LyricsConfig, lrclib: Option<Box<dyn LrclibApi>>) -> LyricsService {
        let dir = cfg.dir.clone().unwrap_or_else(store::default_dir);
        let _ = std::fs::create_dir_all(&dir);
        let memory = MatchMemory::load(dir.join("match-memory.json"));
        let cache = Cache::with_saved(Some(dir.join("lrclib-cache")), Some(dir.join("saved")));
        cache.prune_saved(&memory.confirmed_lrclib_ids());
        Self::prune_sound_maps(&dir);
        LyricsService {
            cache,
            memory: Mutex::new(memory),
            dir,
            lrclib,
            recent: Mutex::new(VecDeque::new()),
            traces: Mutex::new(VecDeque::new()),
            latest: Mutex::new(VecDeque::new()),
            last_error: Mutex::new(None),
            clock: Box::new(now_secs),
        }
    }

    #[cfg(test)]
    fn set_clock(&mut self, c: Clock) {
        self.clock = c;
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    /// The folder where users can drop `<artist> - <title>.lrc` files.
    pub fn lyrics_dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Last network error text of any call, if any (cleared by a successful lookup).
    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }

    /// Source key for `q` (stable, readable).
    pub fn source_key_for(&self, q: &TrackQuery) -> String {
        let variants = store::source_key_variants(&q.app, &q.title, q.artist.as_deref(), q.duration_ms);
        lock(&self.memory).resolve_key(&variants)
    }

    // --------------------------------------------------- lyrics placed by hand

    /// The lines of `id` the player placed in this song: number and start (ms), both rising.
    pub fn placed(&self, source_key: &str, id: &CandidateId) -> Vec<(usize, i64)> {
        let read = || -> Option<Placed> { serde_json::from_slice(&std::fs::read(self.song_file("placed", source_key, "json")).ok()?).ok() };
        let mut lines = read().filter(|p| p.id == id.as_str()).map(|p| p.lines).unwrap_or_default();
        lines.sort_unstable();
        lines.dedup_by(|b, a| b.0 == a.0 || b.1 <= a.1);
        lines
    }

    pub fn keep_placed(&self, source_key: &str, id: &CandidateId, lines: &[(usize, i64)]) -> std::io::Result<()> {
        let path = self.song_file("placed", source_key, "json");
        if lines.is_empty() {
            return if path.exists() { std::fs::remove_file(path) } else { Ok(()) };
        }
        let p = Placed { id: id.as_str().to_string(), lines: lines.to_vec() };
        store::atomic_write(&path, &serde_json::to_vec(&p).map_err(std::io::Error::other)?)
    }

    /// The picture of the song's sound that [`keep_sound_map`](Self::keep_sound_map) stored.
    pub fn sound_map(&self, source_key: &str) -> Option<Vec<u8>> {
        std::fs::read(self.song_file("soundmap", source_key, "bin")).ok()
    }

    pub fn keep_sound_map(&self, source_key: &str, data: &[u8]) -> std::io::Result<()> {
        store::atomic_write(&self.song_file("soundmap", source_key, "bin"), data)
    }

    fn song_file(&self, folder: &str, source_key: &str, ext: &str) -> PathBuf {
        self.dir.join(folder).join(format!("{:016x}.{ext}", store::fnv64(source_key)))
    }

    /// Deletes the oldest files beyond [`SOUND_MAPS_MAX`].
    fn prune_sound_maps(dir: &std::path::Path) {
        let Ok(files) = std::fs::read_dir(dir.join("soundmap")) else { return };
        let mut files: Vec<_> = files.flatten().filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path()))).collect();
        files.sort();
        for (_, f) in files.iter().rev().skip(SOUND_MAPS_MAX) {
            let _ = std::fs::remove_file(f);
        }
    }

    // ------------------------------------------------------------ user actions

    /// Remember that the user, or the aligner, confirmed `id` for this source.
    /// The song is identified for sure: its lyrics move to `saved/`, and the
    /// search snippets its lookups left in the cache are deleted.
    pub fn confirm(&self, source_key: &str, id: &CandidateId, offset_ms: i64, tempo: f32) {
        lock(&self.memory).confirm(source_key, id.as_str(), offset_ms, tempo, self.now());
        self.keep_lyrics(source_key, id);
    }

    /// The player chose `id` for this song by hand: it wins over every automatic match, on every later
    /// play and offline, until [`unpick`](Self::unpick).
    pub fn pick(&self, source_key: &str, id: &CandidateId) {
        lock(&self.memory).pick(source_key, id.as_str(), self.now());
        self.keep_lyrics(source_key, id);
    }

    /// Drops the player's pick for this song; the next [`lookup`](Self::lookup) is automatic again.
    pub fn unpick(&self, source_key: &str) {
        lock(&self.memory).unpick(source_key, self.now());
    }

    fn keep_lyrics(&self, source_key: &str, id: &CandidateId) {
        if let Some(lid) = id.lrclib_id() {
            let rec = lock(&self.latest).iter().rev().find(|r| r.id == lid).cloned().or_else(|| self.cache.get_record(lid));
            if let Some(r) = rec {
                self.cache.put_saved(&r);
            }
        }
        self.tidy(source_key);
    }

    fn tidy(&self, source_key: &str) {
        let t = {
            let mut tr = lock(&self.traces);
            tr.iter().position(|t| t.key == source_key).and_then(|i| tr.remove(i))
        };
        let Some(t) = t else { return };
        let keep = lock(&self.memory).confirmed_lrclib_ids();
        for q in &t.queries {
            self.cache.remove_query(q);
        }
        for r in t.records.iter().filter(|r| !keep.contains(r)) {
            self.cache.remove_record(*r);
        }
    }

    fn add_trace(&self, key: &str, queries: Vec<String>, records: Vec<i64>) {
        if queries.is_empty() && records.is_empty() {
            return;
        }
        let mut tr = lock(&self.traces);
        if let Some(t) = tr.iter_mut().find(|t| t.key == key) {
            t.queries.extend(queries);
            t.records.extend(records);
            return;
        }
        tr.push_back(Trace { key: key.to_string(), queries, records });
        while tr.len() > MAX_TRACES {
            tr.pop_front();
        }
    }

    fn remember_latest<'r>(&self, recs: impl IntoIterator<Item = &'r Record>) {
        let mut l = lock(&self.latest);
        for r in recs {
            l.retain(|x| x.id != r.id);
            l.push_back(r.clone());
        }
        while l.len() > MAX_LATEST {
            l.pop_front();
        }
    }

    /// "Wrong lyrics": drop this candidate for this source for good.
    pub fn mark_wrong(&self, source_key: &str, id: &CandidateId) {
        lock(&self.memory).mark_wrong(source_key, id.as_str(), self.now());
    }

    /// "Hide lyrics for this song".
    pub fn hide(&self, source_key: &str) {
        lock(&self.memory).set_hidden(source_key, true, self.now());
    }

    pub fn unhide(&self, source_key: &str) {
        lock(&self.memory).set_hidden(source_key, false, self.now());
    }

    /// "Search again": forgets the "no lyrics" decision, ignores cached
    /// LRCLIB answers, then runs the whole pipeline. `None` if this source was not looked up in this session.
    pub fn search_again(&self, source_key: &str) -> Option<LookupResult> {
        let q = lock(&self.recent).iter().find(|(k, _)| k == source_key).map(|(_, q)| q.clone())?;
        lock(&self.memory).clear_no_lyrics(source_key, self.now());
        Some(self.run(&q, true))
    }

    // ------------------------------------------------------------------ lookup

    /// Runs the pipeline of HANDOFF 3.7.1: user file, remembered match, exact,
    /// cleaned names, fuzzy search, nothing found.
    /// Blocking; takes up to about 5 s.
    pub fn lookup(&self, q: &TrackQuery) -> LookupResult {
        self.run(q, false)
    }

    /// Search by hand: up to 8 LRCLIB results for one line of text (artist, title or both), the ones that
    /// can be shown line by line first, then by how well the names and the playing song's length fit.
    /// Includes text-only records. `Err`: no answer from LRCLIB.
    pub fn search_text(&self, text: &str, duration_ms: Option<u64>) -> Result<Vec<Candidate>, String> {
        let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_SEARCH_CHARS).collect();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let api = self.lrclib.as_ref().ok_or("LRCLIB is switched off")?;
        let mut recs = api.search_q(&text).map_err(|e| format!("LRCLIB: {e}"))?;
        // LRCLIB lists the same lyrics many times (albums, uploads): keep the copy whose length fits best.
        let off_by = |r: &Record| duration_ms.zip(r.duration_ms()).map_or(0, |(a, b)| a.abs_diff(b));
        recs.sort_by_key(off_by);
        let mut seen = HashSet::new();
        recs.retain(|r| seen.insert(r.synced_lyrics.clone().or_else(|| r.plain_lyrics.clone())));
        let typed = fold(&text);
        let mut v: Vec<Candidate> = recs
            .iter()
            .map(|r| {
                let score = 0.7 * typed_names_score(&typed, r) + 0.3 * (1.0 - off_by(r) as f32 / KEEP_WINDOW_MS as f32).max(0.0);
                Cand { score, origin: Origin::LrclibSearch, ..Cand::from_record(r.clone()) }.into_candidate()
            })
            .collect();
        v.sort_by(|a, b| b.is_timed().cmp(&a.is_timed()).then(b.score.total_cmp(&a.score)));
        v.truncate(MAX_MANUAL);
        self.remember_latest(recs.iter().filter(|r| v.iter().any(|c| c.id.lrclib_id() == Some(r.id))));
        Ok(v)
    }

    fn run(&self, q: &TrackQuery, force: bool) -> LookupResult {
        let now = self.now();
        let cleaned = clean(&q.title, q.artist.as_deref());
        if crate::clean::is_ad(&q.title, q.artist.as_deref()) {
            return LookupResult {
                source_key: store::source_key(&q.app, &q.title, q.artist.as_deref(), q.duration_ms),
                status: Status::Ad,
                candidates: Vec::new(),
                remembered_offset_ms: None,
                remembered_tempo: None,
                remembered_id: None,
                picked: false,
                cleaned,
                warnings: Vec::new(),
            };
        }
        let variants = store::source_key_variants(&q.app, &q.title, q.artist.as_deref(), q.duration_ms);
        let (key, entry, pick) = {
            let mem = lock(&self.memory);
            let key = mem.resolve_key(&variants);
            let entry = mem.get(&key).cloned().unwrap_or_default();
            let pick = mem.pick_of(&key).map(|(_, c)| c.clone());
            (key, entry, pick)
        };
        {
            let mut r = lock(&self.recent);
            r.retain(|(k, _)| *k != key);
            r.push_back((key.clone(), q.clone()));
            while r.len() > 32 {
                r.pop_front();
            }
        }
        let mut res = LookupResult {
            source_key: key.clone(),
            status: Status::NotFound,
            candidates: Vec::new(),
            remembered_offset_ms: entry.confirmed.as_ref().map(|c| c.offset_ms),
            remembered_tempo: entry.confirmed.as_ref().map(|c| c.tempo),
            remembered_id: entry.confirmed.as_ref().map(|c| CandidateId(c.id.clone())),
            picked: pick.is_some(),
            cleaned: cleaned.clone(),
            warnings: Vec::new(),
        };
        if entry.hidden {
            res.status = Status::Hidden;
            return res;
        }
        let wrong: HashSet<&str> = entry.wrong.iter().map(String::as_str).collect();

        // 0. Picked by hand: the saved copy, never re-checked. Wins over everything automatic.
        if let Some((c, lid)) = pick.and_then(|c| CandidateId(c.id.clone()).lrclib_id().map(|lid| (c, lid))) {
            if let Some(rec) = Run::new(self, force).record_by_id(lid) {
                self.cache.put_saved(&rec);
                res.status = Status::Remembered;
                res.remembered_offset_ms = Some(c.offset_ms);
                res.remembered_tempo = Some(c.tempo);
                res.remembered_id = Some(CandidateId(c.id));
                res.candidates = vec![Cand { score: 1.0, ..Cand::from_record(rec) }.into_candidate()];
                return res;
            }
        }

        // 0a. User files win over every automatic match.
        let titles = title_forms(q, &cleaned);
        let artists = artist_forms(q, &cleaned);
        let mut pairs: Vec<(String, String)> = Vec::new();
        for a in artists.iter().take(4) {
            for t in titles.iter().take(4) {
                pairs.push((a.clone(), t.clone()));
            }
        }
        let mut user: Vec<Candidate> = store::find_user_files(&self.dir, &pairs)
            .into_iter()
            .filter_map(|f| {
                let lyrics = Lyrics::parse_lrc(&f.text);
                let lyrics = if lyrics.synced { lyrics } else { Lyrics::from_plain(&f.text) };
                if !lyrics.synced && lyrics.plain.is_none() {
                    return None;
                }
                let stem = f.file_name.trim_end_matches(".lrc").trim_end_matches(".LRC").to_string();
                Some(Candidate {
                    id: CandidateId::file(&f.file_name),
                    artist: lyrics.meta.artist.clone().unwrap_or_else(|| stem.split(" - ").next().unwrap_or("").to_string()),
                    title: lyrics.meta.title.clone().unwrap_or(stem),
                    album: lyrics.meta.album.clone(),
                    duration_ms: lyrics.meta.length_ms.and_then(|l| u64::try_from(l).ok()),
                    lyrics,
                    score: 1.0,
                    names_fit: true,
                    origin: Origin::UserFile,
                })
            })
            .filter(|c| !wrong.contains(c.id.as_str()))
            .collect();
        user.sort_by_key(|c| !c.lyrics.synced);
        if !user.is_empty() {
            res.status = if user[0].lyrics.synced || user[0].lyrics.plain.is_none() {
                if res.remembered_id.as_ref() == Some(&user[0].id) { Status::Remembered } else { Status::Found }
            } else {
                Status::TextOnly
            };
            res.candidates = user;
            return res;
        }

        // 0b. Remembered match: served from the saved lyrics, re-checked
        //     against LRCLIB every 14 days (1 request, 2 when the saved
        //     lyrics have no timing and a synced version may exist now).
        if let Some(conf) = entry.confirmed.as_ref().filter(|_| entry.picked.is_none()) {
            let id = CandidateId(conf.id.clone());
            if let (false, Some(lid)) = (wrong.contains(id.as_str()), id.lrclib_id()) {
                let due = !force && self.lrclib.is_some() && now.saturating_sub(conf.last_checked()) >= RECHECK_SECS;
                let mut run = Run::new(self, force);
                run.no_store = true;
                let mut gone = false;
                let rec = if due {
                    match run.fetch_by_id(lid) {
                        Ok(Some(r)) => {
                            lock(&self.memory).mark_checked(&key, now);
                            Some(r)
                        }
                        Ok(None) => {
                            gone = true;
                            None
                        }
                        Err(()) => run.record_by_id(lid), // offline: the saved copy, retried next time
                    }
                } else {
                    run.record_by_id(lid)
                };
                if let Some(rec) = rec {
                    self.cache.put_saved(&rec);
                    let mut out = Vec::new();
                    if due && !rec.has_synced() {
                        if let Some(artist) = q.artist.as_deref() {
                            let names = Names::from_query(q, &cleaned);
                            run.get_exact(artist, &q.title, q.album.as_deref(), q.duration_ms, &names, Origin::LrclibGet);
                            let mut better: Vec<Cand> = run.cands.values().filter(|c| c.rec.id != lid && c.rec.has_synced()).cloned().collect();
                            better.sort_by(|a, b| b.score.total_cmp(&a.score));
                            if let Some(b) = better.into_iter().next() {
                                self.remember_latest([&b.rec]);
                                out.push(b.into_candidate());
                            }
                        }
                    }
                    run.note_error();
                    res.warnings.extend(run.warnings());
                    let c = Cand { score: 1.0, origin: Origin::Cache, ..Cand::from_record(rec) };
                    if out.is_empty() {
                        res.status = Status::Remembered;
                    } else {
                        res.status = Status::Found; // a synced version appeared: verify it again
                    }
                    out.push(c.into_candidate());
                    res.candidates = out;
                    return res;
                }
                if gone {
                    res.warnings.push("the remembered lyrics were removed from LRCLIB; searching again".into());
                    lock(&self.memory).drop_confirmed(&key, now);
                    res.remembered_id = None;
                    res.remembered_offset_ms = None;
                    res.remembered_tempo = None;
                } else {
                    run.note_error();
                    res.warnings.extend(run.warnings());
                }
            }
        }

        // Remembered "no lyrics" (not older than 14 days).
        if let Some(nl) = &entry.no_lyrics {
            let fresh = nl.rules == SEARCH_RULES && now.saturating_sub(nl.ts) < NO_LYRICS_RETRY_SECS;
            if fresh && !force {
                return res;
            }
        }

        if self.lrclib.is_none() {
            res.warnings.push("LRCLIB is switched off".into());
            return res;
        }

        let names = Names::from_query(q, &cleaned);
        let mut run = Run::new(self, force);
        run.wrong = wrong.iter().map(|s| s.to_string()).collect();

        // 1. Exact, metadata as given.
        if let (Some(artist), false) = (q.artist.as_deref(), q.title.trim().is_empty()) {
            run.get_exact(artist, &q.title, q.album.as_deref(), q.duration_ms, &names, Origin::LrclibGet);
        }
        // 2. Cleaned names, also read as "title - artist".
        run.get_cleaned(&cleaned, q, &names);
        let swapped = swapped(&q.title).map(|c| {
            let names = Names::new(c.artist_candidates.clone(), title_forms_clean(&c), q.duration_ms, c.tags.clone());
            (c, names)
        });
        if let Some((c, names)) = &swapped {
            run.get_cleaned(c, q, names);
        }
        // 3. Fuzzy search.
        run.fuzzy(&cleaned, &names, Mode::Fuzzy);
        if let Some((c, names)) = &swapped {
            run.fuzzy(c, names, Mode::Swapped);
        }

        run.note_error();
        res.warnings.extend(run.warnings());
        let had_net_error = run.broken.is_some();
        self.add_trace(&key, std::mem::take(&mut run.trace_q), std::mem::take(&mut run.trace_r));
        let mut cands: Vec<Cand> = run.cands.into_values().filter(|c| !wrong.contains(CandidateId::lrclib(c.rec.id).as_str())).collect();
        cands.sort_by(|a, b| b.score.total_cmp(&a.score));

        let any_synced = cands.iter().any(|c| c.rec.has_synced());
        if any_synced {
            cands.retain(|c| c.rec.has_synced());
            cands.truncate(MAX_CANDIDATES);
            res.status = Status::Found;
        } else if cands.first().is_some_and(|c| c.rec.is_instrumental()) {
            cands.truncate(1);
            res.status = Status::Instrumental;
        } else if cands.iter().any(|c| c.rec.plain_lyrics.as_deref().is_some_and(|p| !p.trim().is_empty())) {
            cands.retain(|c| c.rec.plain_lyrics.as_deref().is_some_and(|p| !p.trim().is_empty()));
            cands.truncate(MAX_CANDIDATES);
            res.status = Status::TextOnly;
        } else {
            cands.clear();
            res.status = Status::NotFound;
        }
        if res.status == Status::NotFound && !had_net_error {
            // Remember it, unless the failure may only be a network problem.
            lock(&self.memory).set_no_lyrics(&key, now);
        }
        self.remember_latest(cands.iter().map(|c| &c.rec));
        res.candidates = cands.into_iter().map(Cand::into_candidate).collect();
        if res.status != Status::NotFound || !had_net_error {
            *lock(&self.last_error) = None;
        }
        res
    }
}

/// Titles as given and cleaned, for user-file lookup.
fn title_forms(q: &TrackQuery, c: &Cleaned) -> Vec<String> {
    let mut v = title_forms_clean(c);
    if !q.title.trim().is_empty() {
        v.push(q.title.trim().to_string());
    }
    dedupe_fold(v)
}

fn title_forms_clean(c: &Cleaned) -> Vec<String> {
    let mut v = vec![c.title.clone()];
    v.extend(c.title_variants.iter().cloned());
    dedupe_fold(v)
}

fn artist_forms(q: &TrackQuery, c: &Cleaned) -> Vec<String> {
    let mut v = c.artist_candidates.clone();
    if let Some(a) = q.artist.as_deref().filter(|a| !a.trim().is_empty()) {
        v.push(a.trim().to_string());
    }
    dedupe_fold(v)
}

fn dedupe_fold(v: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|s| !s.trim().is_empty() && seen.insert(fold(s))).collect()
}

// ------------------------------------------------------------------ scoring

struct Names {
    f_artists: Vec<String>,
    f_titles: Vec<String>,
    dur_ms: Option<u64>,
    tags: Tags,
}

impl Names {
    fn new(artists: Vec<String>, titles: Vec<String>, dur_ms: Option<u64>, tags: Tags) -> Names {
        Names {
            f_artists: dedupe_fold(artists).iter().map(|a| fold(a)).collect(),
            f_titles: dedupe_fold(titles).iter().map(|t| fold(t)).collect(),
            dur_ms,
            tags,
        }
    }

    fn from_query(q: &TrackQuery, c: &Cleaned) -> Names {
        Names::new(artist_forms(q, c), title_forms(q, c), q.duration_ms, c.tags.clone())
    }
}

struct Scored {
    score: f32,
    title_sim: f32,
    artist_sim: Option<f32>,
    names_fit: bool,
    diff_ms: Option<u64>,
}

/// How well a record's names fit text typed by hand, which may hold the title alone or with the artist.
fn typed_names_score(f_typed: &str, rec: &Record) -> f32 {
    let title = fold(rec.track_name.as_deref().unwrap_or(""));
    let both = format!("{} {title}", fold(rec.artist_name.as_deref().unwrap_or("")));
    similarity_folded(f_typed, &title).max(similarity_folded(f_typed, both.trim()))
}

fn score_record(rec: &Record, n: &Names) -> Option<Scored> {
    let rec_title = rec.track_name.as_deref().unwrap_or("").trim();
    if rec_title.is_empty() {
        return None;
    }
    let rc = clean(rec_title, None);
    let mut rec_titles = vec![fold(rec_title), fold(&rc.title)];
    rec_titles.extend(rc.title_variants.iter().take(2).map(|t| fold(t)));
    let title_sim = n.f_titles.iter().flat_map(|a| rec_titles.iter().map(move |b| similarity_folded(a, b))).fold(0.0, f32::max);
    let rec_artist = rec.artist_name.as_deref().unwrap_or("");
    let artist_sim = if n.f_artists.is_empty() {
        None
    } else {
        let mut parts = vec![fold(rec_artist)];
        parts.extend(split_names(rec_artist).iter().map(|p| fold(p)));
        let sim = |a: &str, b: &str| if same_artist_folded(a, b) { 1.0 } else { similarity_folded(a, b) };
        Some(n.f_artists.iter().flat_map(|a| parts.iter().map(move |b| sim(a, b))).fold(0.0, f32::max))
    };
    // "Kenshi Yonezu" cannot be compared with his Japanese name. The same Japanese title is then enough, a
    // Latin one ("Lemon") is not.
    let other_script = |a: &str| matches!((latin(a), latin(rec_artist)), (Some(x), Some(y)) if x != y);
    let f_rec_artist = fold(rec_artist);
    let names_fit = n.f_artists.iter().any(|a| artist_fits_folded(a, &f_rec_artist) || (title_sim >= 0.85 && latin(rec_title) == Some(false) && other_script(a)));
    let (mut diff_ms, mut tempo_ok) = (None, true);
    if let (Some(a), Some(b)) = (n.dur_ms, rec.duration_ms()) {
        if n.tags.tempo_changed {
            // Sped up / slowed audio: the length differs by a factor, not by seconds.
            let ratio = a as f64 / b.max(1) as f64;
            tempo_ok = (0.55..=1.8).contains(&ratio);
        } else {
            diff_ms = Some(a.abs_diff(b));
        }
    }
    if !tempo_ok || diff_ms.is_some_and(|d| d > KEEP_WINDOW_MS) {
        return None;
    }
    let dur_score = diff_ms.map(|d| {
        if d <= 1000 {
            1.0
        } else if d <= EXACT_WINDOW_MS {
            0.9
        } else {
            0.9 * (1.0 - (d - EXACT_WINDOW_MS) as f32 / (KEEP_WINDOW_MS - EXACT_WINDOW_MS) as f32)
        }
    });
    let mut score = match (artist_sim, dur_score) {
        (Some(a), Some(d)) => 0.45 * title_sim + 0.30 * a + 0.25 * d,
        (Some(a), None) => 0.6 * title_sim + 0.4 * a,
        // No artist hint: the name alone is weaker evidence, so cap the score at 0.8.
        (None, Some(d)) => 0.8 * (0.65 * title_sim + 0.35 * d),
        (None, None) => 0.8 * title_sim,
    };
    // A live/remix/acoustic recording is a different performance than the studio one.
    let t = &rc.tags;
    for (theirs, ours) in [(t.remix, n.tags.remix), (t.live, n.tags.live), (t.acoustic, n.tags.acoustic), (t.cover, n.tags.cover)] {
        if theirs && !ours {
            score *= 0.8;
        }
    }
    Some(Scored { score: score.clamp(0.0, 1.0), title_sim, artist_sim, names_fit, diff_ms })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// LRCLIB `/api/get` answers: names already matched, only the duration window applies.
    Exact,
    Fuzzy,
    /// "Artist - Title" read the other way round is a guess: both names must fit, a fitting length is not
    /// enough (any song may be called like an artist).
    Swapped,
}

fn accept(s: &Scored, mode: Mode) -> bool {
    match mode {
        Mode::Exact => true,
        Mode::Swapped => s.title_sim >= 0.85 && s.artist_sim.is_some_and(|a| a >= 0.7),
        Mode::Fuzzy => {
            // Without any artist hint a partial title match ("Mariela" in "Leidy Mariela") is not enough.
            let by_names = match s.artist_sim {
                Some(a) => s.title_sim >= 0.6 && a >= 0.5,
                None => s.title_sim >= 0.85,
            };
            let by_duration = s.title_sim >= 0.85 && s.diff_ms.is_some_and(|d| d <= EXACT_WINDOW_MS);
            (by_names || by_duration) && s.score >= 0.5
        }
    }
}

#[derive(Clone)]
struct Cand {
    rec: Record,
    score: f32,
    names_fit: bool,
    origin: Origin,
    diff_ms: Option<u64>,
}

impl Cand {
    fn from_record(rec: Record) -> Cand {
        Cand { rec, score: 0.0, names_fit: true, origin: Origin::Cache, diff_ms: None }
    }

    fn into_candidate(self) -> Candidate {
        Candidate {
            id: CandidateId::lrclib(self.rec.id),
            lyrics: self.rec.to_lyrics(),
            artist: self.rec.artist_name.clone().unwrap_or_default(),
            title: self.rec.track_name.clone().unwrap_or_default(),
            album: self.rec.album_name.clone().filter(|a| !a.is_empty()),
            duration_ms: self.rec.duration_ms(),
            score: self.score,
            names_fit: self.names_fit,
            origin: self.origin,
        }
    }
}

// --------------------------------------------------------------------- run

struct Run<'a> {
    svc: &'a LyricsService,
    force: bool,
    calls: u32,
    broken: Option<NetError>,
    cands: BTreeMap<i64, Cand>,
    wrong: HashSet<String>,
    tried: HashSet<String>,
    notes: Vec<String>,
    /// Write nothing to the cache (re-checks).
    no_store: bool,
    /// Cache files touched, for clean-up once the song is confirmed.
    trace_q: Vec<String>,
    trace_r: Vec<i64>,
}

impl<'a> Run<'a> {
    fn new(svc: &'a LyricsService, force: bool) -> Run<'a> {
        Run { svc, force, calls: 0, broken: None, cands: BTreeMap::new(), wrong: HashSet::new(), tried: HashSet::new(), notes: Vec::new(), no_store: false, trace_q: Vec::new(), trace_r: Vec::new() }
    }

    fn warnings(&self) -> Vec<String> {
        self.notes.clone()
    }

    fn note_error(&mut self) {
        if let Some(e) = &self.broken {
            let s = format!("LRCLIB: {e}");
            *lock(&self.svc.last_error) = Some(s.clone());
            self.notes.push(s);
        }
    }

    /// True when a synced candidate that fits the audio length is already known.
    fn good(&self) -> bool {
        self.cands.values().any(|c| c.rec.has_synced() && c.score >= 0.8 && c.diff_ms.is_none_or(|d| d <= EXACT_WINDOW_MS))
    }

    fn budget(&mut self) -> bool {
        if self.broken.is_some() || self.calls >= MAX_CALLS_PER_LOOKUP {
            return false;
        }
        self.calls += 1;
        true
    }

    fn fail(&mut self, e: NetError) {
        self.broken = Some(e);
    }

    fn consider(&mut self, rec: Record, names: &Names, mode: Mode, origin: Origin) {
        if self.wrong.contains(CandidateId::lrclib(rec.id).as_str()) {
            return;
        }
        let Some(s) = score_record(&rec, names) else { return };
        if !accept(&s, mode) {
            return;
        }
        let better = self.cands.get(&rec.id).is_none_or(|old| s.score > old.score);
        if better {
            self.cands.insert(rec.id, Cand { rec, score: s.score, names_fit: s.names_fit, origin, diff_ms: s.diff_ms });
        }
    }

    fn record_by_id(&mut self, id: i64) -> Option<Record> {
        if let Some(r) = self.svc.cache.get_record(id) {
            return Some(r);
        }
        let api = self.svc.lrclib.as_ref()?;
        if !self.budget() {
            return None;
        }
        match api.get_by_id(id) {
            Ok(Some(r)) => {
                self.svc.cache.put_record(&r);
                Some(r)
            }
            Ok(None) => None,
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    /// Network only: `Ok(None)` = the record no longer exists, `Err` = no answer.
    fn fetch_by_id(&mut self, id: i64) -> Result<Option<Record>, ()> {
        let Some(api) = self.svc.lrclib.as_ref() else { return Err(()) };
        if !self.budget() {
            return Err(());
        }
        api.get_by_id(id).map_err(|e| self.fail(e))
    }

    /// Cached ids of a query, only if every record is on disk.
    fn cached(&mut self, key: &str) -> Option<Vec<Record>> {
        if self.force {
            return None;
        }
        let ids = self.svc.cache.get_query(key, self.svc.now())?;
        let recs: Option<Vec<Record>> = ids.into_iter().map(|id| self.svc.cache.get_record(id)).collect();
        if let Some(r) = &recs {
            self.trace_q.push(key.to_string());
            self.trace_r.extend(r.iter().map(|r| r.id));
        }
        recs
    }

    /// Caches a query answer: only the records that could match this song are
    /// kept (an empty list remembers a miss), junk results are not written.
    fn store(&mut self, key: &str, recs: &[Record], names: &Names, mode: Mode) {
        if self.no_store {
            return;
        }
        let useful: Vec<&Record> = recs.iter().filter(|r| score_record(r, names).is_some_and(|s| accept(&s, mode))).collect();
        for r in &useful {
            self.svc.cache.put_record(r);
        }
        let ids: Vec<i64> = useful.iter().map(|r| r.id).collect();
        self.svc.cache.put_query(key, &ids, self.svc.now());
        self.trace_q.push(key.to_string());
        self.trace_r.extend(ids);
    }

    fn get_exact(&mut self, artist: &str, title: &str, album: Option<&str>, dur_ms: Option<u64>, names: &Names, origin: Origin) {
        let Some(api) = self.svc.lrclib.as_ref() else { return };
        let gq = GetQuery {
            artist: artist.trim().to_string(),
            title: title.trim().to_string(),
            album: album.map(str::trim).filter(|a| !a.is_empty()).map(str::to_string),
            duration_s: dur_ms.map(|d| (d + 500) / 1000),
        };
        if gq.artist.is_empty() || gq.title.is_empty() {
            return;
        }
        let key = format!("get|{}|{}|{}|{:?}", fold(&gq.artist), fold(&gq.title), gq.album.as_deref().map(fold).unwrap_or_default(), gq.duration_s);
        if !self.tried.insert(key.clone()) {
            return;
        }
        if let Some(recs) = self.cached(&key) {
            for r in recs {
                self.consider(r, names, Mode::Exact, Origin::Cache);
            }
            return;
        }
        if !self.budget() {
            return;
        }
        match api.get(&gq) {
            Ok(Some(r)) => {
                self.store(&key, std::slice::from_ref(&r), names, Mode::Exact);
                self.consider(r, names, Mode::Exact, origin);
            }
            Ok(None) => self.store(&key, &[], names, Mode::Exact),
            Err(e) => self.fail(e),
        }
    }

    /// Step 2: `/api/get` with every cleaned form, at most 4 tries.
    fn get_cleaned(&mut self, c: &Cleaned, q: &TrackQuery, names: &Names) {
        let mut tries = 0;
        for t in title_forms_clean(c).into_iter().take(3) {
            for a in c.artist_candidates.iter().take(3) {
                if tries >= 4 || self.good() || self.broken.is_some() {
                    return;
                }
                tries += 1;
                self.get_exact(a, &t, q.album.as_deref(), q.duration_ms, names, Origin::LrclibGet);
            }
        }
    }

    fn search_q(&mut self, q: &str, names: &Names, mode: Mode, origin: Origin) {
        let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
        if q.is_empty() {
            return;
        }
        let key = format!("sq|{}", fold(&q));
        self.search_common(key, names, mode, origin, |api| api.search_q(&q));
    }

    fn search_fields(&mut self, title: &str, artist: Option<&str>, names: &Names, mode: Mode, origin: Origin) {
        let key = format!("sf|{}|{}", fold(title), artist.map(fold).unwrap_or_default());
        self.search_common(key, names, mode, origin, |api| api.search_fields(title, artist));
    }

    fn search_common(&mut self, key: String, names: &Names, mode: Mode, origin: Origin, call: impl FnOnce(&dyn LrclibApi) -> Result<Vec<Record>, NetError>) {
        let Some(api) = self.svc.lrclib.as_ref() else { return };
        if !self.tried.insert(key.clone()) {
            return;
        }
        if let Some(recs) = self.cached(&key) {
            for r in recs {
                self.consider(r, names, mode, Origin::Cache);
            }
            return;
        }
        if !self.budget() {
            return;
        }
        match call(api.as_ref()) {
            Ok(recs) => {
                self.store(&key, &recs, names, mode);
                for r in recs {
                    self.consider(r, names, mode, origin);
                }
            }
            Err(e) => self.fail(e),
        }
    }

    /// Step 3: several queries, stop as soon as a good synced candidate exists.
    fn fuzzy(&mut self, c: &Cleaned, names: &Names, mode: Mode) {
        let origin = Origin::LrclibSearch;
        let artist = c.artist_candidates.first().map(String::as_str);
        let mut queries: Vec<(Option<String>, String)> = Vec::new(); // (artist for field search, text for q search)
        queries.push((artist.map(str::to_string), c.title.clone()));
        if let Some(a) = artist {
            queries.push((None, format!("{a} {}", c.title)));
        }
        queries.push((None, c.title.clone()));
        for v in c.title_variants.iter().take(2) {
            queries.push((None, v.clone()));
        }
        // Typos in the title: LRCLIB search is not fuzzy, so list the artist's tracks and
        // let the duration window and our own similarity pick (only with a known length).
        if let (Some(a), Some(_)) = (artist, names.dur_ms) {
            queries.push((None, a.to_string()));
        }
        for (i, (field_artist, text)) in queries.into_iter().enumerate() {
            if self.good() || self.broken.is_some() {
                break;
            }
            if i == 0 && field_artist.is_some() {
                self.search_fields(&text, field_artist.as_deref(), names, mode, origin);
            } else {
                self.search_q(&text, names, mode, origin);
            }
        }
        // "fayewebster": the search knows only whole words, and many songs share the title. Where the name
        // is split is a guess; first names of about five letters are the most common.
        let handle = artist.filter(|a| (8..=20).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_alphabetic()));
        if let (Some(a), Mode::Fuzzy, true) = (handle, mode, self.cands.is_empty()) {
            let mut splits: Vec<usize> = (3..=a.len() - 3).collect();
            splits.sort_by_key(|i| i.abs_diff(5));
            for i in splits.into_iter().take(HANDLE_SPLITS) {
                if !self.cands.is_empty() || self.broken.is_some() {
                    break;
                }
                self.search_q(&format!("{} {} {}", &a[..i], &a[i..], c.title), names, mode, origin);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct MockLr {
        get_db: Vec<(String, String, Record)>,
        search_db: Vec<Record>,
        gets: AtomicUsize,
        searches: AtomicUsize,
        fail: Option<NetError>,
    }

    impl LrclibApi for Arc<MockLr> {
        fn get(&self, q: &GetQuery) -> Result<Option<Record>, NetError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            if let Some(e) = &self.fail {
                return Err(e.clone());
            }
            Ok(self.get_db.iter().find(|(a, t, _)| fold(a) == fold(&q.artist) && fold(t) == fold(&q.title)).map(|(_, _, r)| r.clone()))
        }

        fn get_by_id(&self, id: i64) -> Result<Option<Record>, NetError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(self.get_db.iter().map(|x| &x.2).chain(self.search_db.iter()).find(|r| r.id == id).cloned())
        }

        fn search_q(&self, q: &str) -> Result<Vec<Record>, NetError> {
            self.searches.fetch_add(1, Ordering::SeqCst);
            if let Some(e) = &self.fail {
                return Err(e.clone());
            }
            let f = fold(q);
            Ok(self
                .search_db
                .iter()
                .filter(|r| {
                    let hay = fold(&format!("{} {}", r.artist_name.clone().unwrap_or_default(), r.track_name.clone().unwrap_or_default()));
                    f.split(' ').all(|w| hay.contains(w))
                })
                .cloned()
                .collect())
        }

        fn search_fields(&self, title: &str, artist: Option<&str>) -> Result<Vec<Record>, NetError> {
            self.search_q(&format!("{} {title}", artist.unwrap_or("")))
        }
    }

    fn rec(id: i64, artist: &str, title: &str, dur: f64, synced: bool) -> Record {
        Record {
            id,
            track_name: Some(title.into()),
            artist_name: Some(artist.into()),
            album_name: Some("Album".into()),
            duration: Some(dur),
            instrumental: Some(false),
            plain_lyrics: Some("la la\nlo lo".into()),
            synced_lyrics: synced.then(|| "[00:10.00]la la\n[00:20.00]lo lo\n".to_string()),
        }
    }

    fn q(title: &str, artist: Option<&str>, dur: Option<u64>) -> TrackQuery {
        TrackQuery { app: "test".into(), title: title.into(), artist: artist.map(str::to_string), album: None, duration_ms: dur }
    }

    struct Env {
        svc: LyricsService,
        mock: Arc<MockLr>,
        clock: Arc<AtomicU64>,
        dir: PathBuf,
    }

    fn env(mock: MockLr) -> Env {
        let dir = store::temp_dir("svc");
        let mock = Arc::new(mock);
        let clock = Arc::new(AtomicU64::new(1_000_000));
        let mut svc = LyricsService::with_backends(LyricsConfig { dir: Some(dir.clone()), ..LyricsConfig::default() }, Some(Box::new(mock.clone())));
        let c = clock.clone();
        svc.set_clock(Box::new(move || c.load(Ordering::SeqCst)));
        Env { svc, mock, clock, dir }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn files(dir: &std::path::Path, sub: &str) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir.join(sub)).map(|rd| rd.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    fn calls(e: &Env) -> usize {
        e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst)
    }

    #[test]
    fn ads_are_never_looked_up() {
        assert!(crate::clean::is_ad("Advertisement", None));
        assert!(crate::clean::is_ad("Something", Some("Spotify")));
        assert!(crate::clean::is_ad("Spotify Free", Some("")));
        assert!(!crate::clean::is_ad("Ad Astra", Some("Max Richter")));
        assert!(!crate::clean::is_ad("Mariela!?", Some("Chek")));
        let mock = MockLr { search_db: (1..=20).map(|i| rec(i, "NN", "Advertisement", 15.0, false)).collect(), ..MockLr::default() };
        let e = env(mock);
        let r = e.svc.lookup(&q("Advertisement", None, Some(15_000)));
        assert_eq!(r.status, Status::Ad);
        assert_eq!(calls(&e), 0);
        assert!(files(&e.dir, "lrclib-cache").is_empty());
    }

    fn mariela_env() -> (Env, String) {
        let mock = MockLr {
            search_db: vec![
                rec(1, "Chek", "Mariela!?", 254.0, true),
                rec(3, "Chek", "Mariela!?", 300.0, true),     // 46 s too long: junk
                rec(7, "Nobody", "Totally Different", 254.0, true),
                rec(8, "Chek", "Mariela!? Interview", 30.0, false),
            ],
            ..MockLr::default()
        };
        let e = env(mock);
        let r = e.svc.lookup(&q("mariela!? lyrics", Some("CHEK uploads"), Some(253_600)));
        assert_eq!(r.status, Status::Found);
        (e, r.source_key)
    }

    #[test]
    fn only_matching_records_are_cached() {
        let (e, _) = mariela_env();
        let f = files(&e.dir, "lrclib-cache");
        assert!(f.contains(&"r-1.json".to_string()), "{f:?}");
        assert!(!f.contains(&"r-3.json".to_string()), "{f:?}");
        assert!(!f.contains(&"r-8.json".to_string()), "{f:?}");
        // Manual searches cache nothing.
        let before = files(&e.dir, "lrclib-cache");
        let hits = e.svc.search_text("Chek Mariela", None).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(files(&e.dir, "lrclib-cache"), before);
    }

    #[test]
    fn confirmed_song_keeps_only_its_lyrics_and_rechecks_every_14_days() {
        let (e, key) = mariela_env();
        assert!(!files(&e.dir, "lrclib-cache").is_empty());
        e.svc.confirm(&key, &CandidateId::lrclib(1), 1200, 1.0);
        assert!(files(&e.dir, "lrclib-cache").is_empty(), "{:?}", files(&e.dir, "lrclib-cache"));
        assert_eq!(files(&e.dir, "saved"), vec!["r-1.json".to_string()]);

        // Replays come from the saved lyrics, without any request.
        let n = calls(&e);
        let query = q("mariela!? lyrics", Some("CHEK uploads"), Some(253_600));
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::Remembered);
        assert_eq!(r.remembered_offset_ms, Some(1200));
        assert_eq!(calls(&e), n);

        // 13 days later: still nothing. 15 days: one re-check request, then quiet again.
        e.clock.fetch_add(13 * 24 * 3600, Ordering::SeqCst);
        e.svc.lookup(&query);
        assert_eq!(calls(&e), n);
        e.clock.fetch_add(2 * 24 * 3600, Ordering::SeqCst);
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::Remembered);
        assert_eq!(calls(&e), n + 1);
        e.svc.lookup(&query);
        assert_eq!(calls(&e), n + 1);
        // Re-confirming (offset update) does not reset the re-check date.
        e.svc.confirm(&key, &CandidateId::lrclib(1), 1300, 1.0);
        assert_eq!(files(&e.dir, "saved"), vec!["r-1.json".to_string()]);
    }

    #[test]
    fn confirmed_record_removed_from_lrclib_is_forgotten() {
        let (e, key) = mariela_env();
        e.svc.cache.put_saved(&rec(99, "Chek", "Mariela!?", 254.0, true));
        e.svc.confirm(&key, &CandidateId::lrclib(99), 0, 1.0);
        e.clock.fetch_add(15 * 24 * 3600, Ordering::SeqCst);
        let r = e.svc.lookup(&q("mariela!? lyrics", Some("CHEK uploads"), Some(253_600)));
        assert_ne!(r.status, Status::Remembered);
        assert!(r.warnings.iter().any(|w| w.contains("removed")), "{:?}", r.warnings);
        assert!(lock(&e.svc.memory).get(&key).and_then(|m| m.confirmed.clone()).is_none());
        assert_eq!(r.candidates.first().map(|c| c.id.clone()), Some(CandidateId::lrclib(1)));
    }

    #[test]
    fn exact_hit_then_cache() {
        let mock = MockLr { get_db: vec![("Drake".into(), "Passionfruit".into(), rec(1, "Drake", "Passionfruit", 299.0, true))], ..MockLr::default() };
        let e = env(mock);
        let r = e.svc.lookup(&q("Passionfruit", Some("Drake"), Some(299_400)));
        assert_eq!(r.status, Status::Found);
        assert_eq!(r.candidates.len(), 1);
        assert_eq!(r.candidates[0].id, CandidateId::lrclib(1));
        assert_eq!(r.candidates[0].origin, Origin::LrclibGet);
        assert!(r.candidates[0].score > 0.9);
        assert!(r.candidates[0].lyrics.synced);
        assert_eq!(e.mock.gets.load(Ordering::SeqCst), 1);
        // Second lookup of another source with the same names comes from the cache.
        let r2 = e.svc.lookup(&TrackQuery { app: "other".into(), ..q("Passionfruit", Some("Drake"), Some(299_400)) });
        assert_eq!(r2.status, Status::Found);
        assert_eq!(r2.candidates[0].origin, Origin::Cache);
        assert_eq!(e.mock.gets.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cleaned_names_get() {
        let mock = MockLr { get_db: vec![("Drake".into(), "Passionfruit".into(), rec(1, "Drake", "Passionfruit", 299.0, true))], ..MockLr::default() };
        let e = env(mock);
        let r = e.svc.lookup(&q("Drake - Passionfruit (Official Audio) [HQ]", Some("xXmusicXx"), Some(299_000)));
        assert_eq!(r.status, Status::Found);
        assert_eq!(r.cleaned.artist_candidates[0], "Drake");
        assert_eq!(r.candidates[0].id, CandidateId::lrclib(1));
        assert_eq!(e.mock.searches.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn fuzzy_search_filters_and_ranks() {
        let mock = MockLr {
            search_db: vec![
                rec(1, "Chek", "Mariela!?", 254.0, true),
                rec(2, "Chek", "Mariela!?", 261.0, true),  // 7 s off: kept
                rec(3, "Chek", "Mariela!?", 300.0, true),  // too far
                rec(4, "Someone Else", "Mariela", 254.0, true), // other artist, same title and length
                rec(5, "Chek", "Mariela!? (Live)", 254.0, true),
                rec(6, "Chek", "Other Song", 254.0, true),
            ],
            ..MockLr::default()
        };
        let e = env(mock);
        let r = e.svc.lookup(&q("mariela!? lyrics", Some("CHEK uploads"), Some(253_600)));
        assert_eq!(r.status, Status::Found);
        let ids: Vec<i64> = r.candidates.iter().filter_map(|c| c.id.lrclib_id()).collect();
        assert_eq!(ids[0], 1, "{ids:?}");
        assert!(ids.contains(&2));
        assert!(!ids.contains(&3));
        assert!(!ids.contains(&6));
        assert!(r.candidates.len() <= MAX_CANDIDATES);
        assert!(r.candidates.windows(2).all(|w| w[0].score >= w[1].score));
        let live = r.candidates.iter().position(|c| c.id == CandidateId::lrclib(5));
        let studio = r.candidates.iter().position(|c| c.id == CandidateId::lrclib(1)).unwrap();
        if let Some(l) = live {
            assert!(l > studio);
        }
    }

    #[test]
    fn not_found_is_remembered_for_14_days() {
        let e = env(MockLr::default());
        let query = q("Some Obscure Track", Some("Nobody"), Some(180_000));
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::NotFound);
        let calls = e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst);
        assert!(calls > 0);
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::NotFound);
        assert_eq!(e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst), calls);
        // Search again forces a retry (cache bypassed).
        let again = e.svc.search_again(&r.source_key).unwrap();
        assert_eq!(again.status, Status::NotFound);
        assert!(e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst) > calls);
        // After 14 days it is retried automatically; the negative query cache has expired by then too.
        let calls = e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst);
        e.clock.fetch_add(13 * 24 * 3600, Ordering::SeqCst);
        e.svc.lookup(&query);
        assert_eq!(e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst), calls);
        e.clock.fetch_add(2 * 24 * 3600, Ordering::SeqCst);
        e.svc.lookup(&query);
        assert!(e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst) > calls);
        assert!(e.svc.search_again("never-seen").is_none());
        // Remembered by an older AirLink: tried again at once.
        drop(e);
        let e = env(MockLr::default());
        std::fs::write(e.dir.join("match-memory.json"), format!(r#"{{"version":1,"entries":{{"{}":{{"no_lyrics":{{"ts":1000000}}}}}}}}"#, r.source_key)).unwrap();
        let mock = Arc::new(MockLr { search_db: vec![rec(1, "Nobody", "Some Obscure Track", 180.0, true)], ..MockLr::default() });
        let mut svc = LyricsService::with_backends(LyricsConfig { dir: Some(e.dir.clone()), ..LyricsConfig::default() }, Some(Box::new(mock)));
        svc.set_clock(Box::new(|| 1_000_100));
        assert_eq!(svc.lookup(&query).status, Status::Found);
    }

    #[test]
    fn network_failure_is_not_remembered_as_no_lyrics() {
        let mock = MockLr { fail: Some(NetError::RateLimited { retry_after_s: Some(30) }), ..MockLr::default() };
        let e = env(mock);
        let query = q("Song", Some("Artist"), Some(200_000));
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::NotFound);
        assert!(r.warnings.iter().any(|w| w.contains("rate limited")));
        assert!(e.svc.last_error().is_some());
        // Circuit breaker: one request, not twelve.
        assert_eq!(e.mock.gets.load(Ordering::SeqCst) + e.mock.searches.load(Ordering::SeqCst), 1);
        assert!(lock(&e.svc.memory).get(&r.source_key).and_then(|m| m.no_lyrics.clone()).is_none());
    }

    #[test]
    fn confirm_wrong_hide() {
        let mock = MockLr { search_db: vec![rec(1, "Artist", "Song", 200.0, true), rec(2, "Artist", "Song", 203.0, true)], ..MockLr::default() };
        let e = env(mock);
        let query = q("Song", Some("Artist"), Some(200_000));
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::Found);
        let key = r.source_key.clone();
        e.svc.confirm(&key, &CandidateId::lrclib(1), 400, 1.0);
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::Remembered);
        assert_eq!(r.remembered_offset_ms, Some(400));
        assert_eq!(r.remembered_id, Some(CandidateId::lrclib(1)));
        assert_eq!(r.candidates[0].id, CandidateId::lrclib(1));
        // Duration +-2 s still hits the same memory.
        let r = e.svc.lookup(&q("Song", Some("Artist"), Some(201_500)));
        assert_eq!(r.status, Status::Remembered);
        // Wrong: dropped for good, next candidate is offered.
        e.svc.mark_wrong(&key, &CandidateId::lrclib(1));
        let r = e.svc.lookup(&query);
        assert_ne!(r.status, Status::Remembered);
        assert!(r.candidates.iter().all(|c| c.id != CandidateId::lrclib(1)));
        assert!(r.candidates.iter().any(|c| c.id == CandidateId::lrclib(2)));
        e.svc.mark_wrong(&key, &CandidateId::lrclib(2));
        assert_eq!(e.svc.lookup(&query).status, Status::NotFound);
        // Hide.
        e.svc.hide(&key);
        let r = e.svc.lookup(&query);
        assert_eq!(r.status, Status::Hidden);
        assert!(r.candidates.is_empty());
        e.svc.unhide(&key);
        assert_ne!(e.svc.lookup(&query).status, Status::Hidden);
        // The memory survives a restart.
        e.svc.confirm(&key, &CandidateId::lrclib(2), 400, 1.0);
        let svc2 = LyricsService::with_backends(LyricsConfig { dir: Some(e.dir.clone()), ..LyricsConfig::default() }, None);
        assert_eq!(svc2.lookup(&query).remembered_offset_ms, Some(400));
    }

    #[test]
    fn user_file_always_wins() {
        let mock = MockLr { get_db: vec![("Artist".into(), "Song".into(), rec(1, "Artist", "Song", 200.0, true))], ..MockLr::default() };
        let e = env(mock);
        std::fs::write(e.dir.join("artist - song.lrc"), "[ar:Me]\n[00:05.00]mine\n[00:09.00]own\n").unwrap();
        let r = e.svc.lookup(&q("Song", Some("Artist"), Some(200_000)));
        assert_eq!(r.candidates[0].origin, Origin::UserFile);
        assert_eq!(r.candidates[0].lyrics.lines[0].text, "mine");
        assert_eq!(r.status, Status::Found);
        assert_eq!(e.mock.gets.load(Ordering::SeqCst), 0);
        e.svc.confirm(&r.source_key, &r.candidates[0].id, 0, 1.0);
        assert_eq!(e.svc.lookup(&q("Song", Some("Artist"), Some(200_000))).status, Status::Remembered);
    }

    #[test]
    fn instrumental_and_text_only() {
        let mut inst = rec(1, "Artist", "Theme", 100.0, false);
        inst.instrumental = Some(true);
        inst.plain_lyrics = None;
        let mut plain = rec(2, "Artist", "Words", 100.0, false);
        plain.synced_lyrics = None;
        let mock = MockLr { get_db: vec![("Artist".into(), "Theme".into(), inst), ("Artist".into(), "Words".into(), plain)], ..MockLr::default() };
        let e = env(mock);
        let r = e.svc.lookup(&q("Theme", Some("Artist"), Some(100_000)));
        assert_eq!(r.status, Status::Instrumental);
        assert!(r.candidates[0].lyrics.instrumental);
        let r = e.svc.lookup(&q("Words", Some("Artist"), Some(100_000)));
        assert_eq!(r.status, Status::TextOnly);
        assert!(r.candidates[0].lyrics.plain.is_some() && !r.candidates[0].lyrics.synced);
    }

    #[test]
    fn search_text_ranks_usable_and_fitting_results_first() {
        let mut db: Vec<Record> = (1..=12).map(|i| rec(i, "Artist", &format!("Song {i}"), 200.0 + i as f64, i % 2 == 0)).collect();
        for r in &mut db {
            r.synced_lyrics = r.synced_lyrics.take().map(|l| format!("{l}[00:30.00]{}\n", r.id));
            r.plain_lyrics = Some(format!("words {}", r.id));
        }
        let copy = Record { id: 99, duration: Some(208.0), ..db[1].clone() }; // the lyrics of 2 again
        db.push(copy);
        let e = env(MockLr { search_db: db, ..MockLr::default() });
        let v = e.svc.search_text("  artist \n song ", Some(208_000)).unwrap();
        assert_eq!(v.len(), MAX_MANUAL);
        let timed = v.iter().take_while(|c| c.is_timed()).count();
        assert_eq!(timed, 6, "timed results come first");
        assert!(v[timed..].iter().all(|c| !c.is_timed()));
        assert!(v.iter().any(|c| c.id == CandidateId::lrclib(99)) && v.iter().all(|c| c.id != CandidateId::lrclib(2)), "one copy, the fitting length");
        assert_eq!(calls(&e), 1);
        assert!(e.svc.search_text("  ", None).unwrap().is_empty());
        assert_eq!(calls(&e), 1, "nothing typed, nothing sent");
        assert!(e.svc.search_text("no such words", None).unwrap().is_empty());
        let down = env(MockLr { fail: Some(NetError::Server(503)), ..MockLr::default() });
        assert!(down.svc.search_text("artist song", None).unwrap_err().contains("503"));
    }

    #[test]
    fn a_pick_wins_offline_and_for_other_apps_until_it_is_taken_back() {
        let mock = MockLr { search_db: vec![rec(1, "Artist", "Song", 200.0, true), rec(2, "Someone", "Else", 90.0, true)], ..MockLr::default() };
        let e = env(mock);
        let query = q("Song", Some("Artist"), Some(200_000));
        let key = e.svc.lookup(&query).source_key;
        e.svc.confirm(&key, &CandidateId::lrclib(1), 400, 1.0);
        e.svc.search_text("someone else", None).unwrap();
        e.svc.pick(&key, &CandidateId::lrclib(2));
        std::fs::write(e.dir.join("artist - song.lrc"), "[00:05.00]mine\n").unwrap();

        // After a restart, without a network, from this and another app, also a month later.
        let mut off = LyricsService::with_backends(LyricsConfig { dir: Some(e.dir.clone()), ..LyricsConfig::default() }, None);
        off.set_clock(Box::new(|| 1_000_000 + 30 * 24 * 3600));
        for app in ["test", "other.exe"] {
            let r = off.lookup(&TrackQuery { app: app.into(), ..query.clone() });
            assert!(r.picked);
            assert_eq!((r.status, r.remembered_id), (Status::Remembered, Some(CandidateId::lrclib(2))));
            assert_eq!(r.candidates.len(), 1);
        }
        assert!(!off.lookup(&q("Song", Some("Artist"), Some(300_000))).picked, "another version of the song");

        // Back: the player's own file, and without it the automatic match with its timing.
        off.unpick(&key);
        assert_eq!(off.lookup(&query).candidates[0].origin, Origin::UserFile);
        std::fs::remove_file(e.dir.join("artist - song.lrc")).unwrap();
        let r = off.lookup(&query);
        assert!(!r.picked);
        assert_eq!((r.status, r.remembered_id, r.remembered_offset_ms), (Status::Remembered, Some(CandidateId::lrclib(1)), Some(400)));
    }

    const JA: &str = "\u{30e1}\u{30ba}\u{30de}\u{30e9}\u{30a4}\u{30b6}\u{30fc}";

    #[test]
    fn title_dash_artist_with_a_second_name_is_found() {
        // As uploaded: the title in two scripts, then the artist, by somebody else. LRCLIB holds either name.
        for title in [JA, "Mesmerizer"] {
            let mock = MockLr { get_db: vec![("32ki".into(), title.into(), rec(9, "32ki", title, 157.0, true))], ..MockLr::default() };
            let e = env(mock);
            let r = e.svc.lookup(&q(&format!("{JA} (Mesmerizer) - 32ki"), Some("rintrus"), Some(157_048)));
            assert_eq!((r.status, r.candidates.len()), (Status::Found, 1), "{title}");
            assert!(r.candidates[0].score > 0.95, "both names fit: {}", r.candidates[0].score);
            assert!(calls(&e) <= 7, "{}", calls(&e));
        }
        // Artist first, and only a search finds it.
        let e = env(MockLr { search_db: vec![rec(9, "Hatsune Miku; Kasane Teto", "Mesmerizer", 157.0, true)], ..MockLr::default() });
        let r = e.svc.lookup(&q(&format!("{JA} (Mesmerizer)"), Some("rintrus"), Some(157_048)));
        assert_eq!(r.status, Status::Found);
    }

    #[test]
    fn the_other_reading_needs_both_names() {
        // A song called "Drake", as long as the wanted one by chance.
        let e = env(MockLr { search_db: vec![rec(1, "Somebody", "Drake", 299.0, true)], ..MockLr::default() });
        let r = e.svc.lookup(&q("Drake - Passionfruit", Some("Drake"), Some(299_000)));
        assert_eq!(r.status, Status::NotFound);
        assert!(calls(&e) <= MAX_CALLS_PER_LOOKUP as usize);
    }

    #[test]
    fn names_fit_needs_the_artist_too() {
        let fit = |artist: &str, title: &str, rec_artist: &str, rec_title: &str| {
            let n = Names::new(vec![artist.into()], vec![title.into()], Some(200_000), Tags::default());
            score_record(&rec(1, rec_artist, rec_title, 200.0, true), &n).unwrap().names_fit
        };
        let yonezu = "\u{7c73}\u{6d25}\u{7384}\u{5e2b}";
        for a in ["fayewebster", "Faye Webster", "Faye Webster - Topic", "Faye Webster, Somebody", "Fay Webster"] {
            assert!(fit(a, "Home", "Faye Webster", "Home"), "{a}");
        }
        for a in ["Faye West", "Somebody", ""] {
            assert!(!fit(a, "Home", "Faye Webster", "Home"), "{a}");
        }
        assert!(!fit("John Legend", "Home", "John Lennon", "Home"));
        assert!(fit(yonezu, JA, "Kenshi Yonezu", JA), "same Japanese title, artist in another script");
        assert!(!fit(yonezu, "Lemon", "Fools Garden", "Lemon"));
        assert!(!fit(yonezu, JA, "\u{521d}\u{97f3}\u{30df}\u{30af}", JA), "same script, another artist");
    }

    #[test]
    fn a_handle_without_spaces_is_the_same_artist() {
        // LRCLIB finds nothing for "fayewebster"; the search for the title alone does.
        let db = vec![
            rec(2, "Beady Belle", "In A Good Way", 226.0, true),
            rec(1, "Faye Webster", "In A Good Way", 225.0, true),
            rec(3, "Faye West", "In A Good Way", 225.0, true),
            rec(4, "Faye Webster", "In A Good Way", 260.0, true),
            rec(5, "Faye Webster", "Kingston", 225.0, true),
        ];
        let e = env(MockLr { search_db: db, ..MockLr::default() });
        let r = e.svc.lookup(&q("In A Good Way", Some("fayewebster"), Some(224_709)));
        assert_eq!(r.status, Status::Found);
        assert_eq!(r.candidates[0].id, CandidateId::lrclib(1));
        assert_eq!(r.candidates[0].score, 1.0);
        assert!(r.candidates[1..].iter().all(|c| c.score < 0.95), "another artist is not the same");
        assert_eq!(r.candidates.iter().filter(|c| c.names_fit).count(), 1, "{:?}", r.candidates);
        assert!(r.candidates.iter().all(|c| ![4, 5].contains(&c.id.lrclib_id().unwrap())), "length and title still count");
        // Too many songs share the title, so the search for it alone does not list the right one.
        struct Crowded(Arc<MockLr>);
        impl LrclibApi for Crowded {
            fn get(&self, q: &GetQuery) -> Result<Option<Record>, NetError> {
                self.0.get(q)
            }
            fn get_by_id(&self, id: i64) -> Result<Option<Record>, NetError> {
                self.0.get_by_id(id)
            }
            fn search_q(&self, q: &str) -> Result<Vec<Record>, NetError> {
                Ok(if fold(q) == "a stranger" { Vec::new() } else { self.0.search_q(q)? })
            }
            fn search_fields(&self, title: &str, artist: Option<&str>) -> Result<Vec<Record>, NetError> {
                self.0.search_fields(title, artist)
            }
        }
        let mock = Arc::new(MockLr { search_db: vec![rec(7, "Faye Webster", "A Stranger", 179.6, true)], ..MockLr::default() });
        let dir = env(MockLr::default());
        let svc = LyricsService::with_backends(LyricsConfig { dir: Some(dir.dir.clone()), ..LyricsConfig::default() }, Some(Box::new(Crowded(mock.clone()))));
        let r = svc.lookup(&q("A Stranger", Some("fayewebster"), Some(179_691)));
        assert_eq!((r.status, r.candidates[0].names_fit), (Status::Found, true));
        assert_eq!(svc.lookup(&q("A Stranger", Some("somebodyelse"), Some(179_691))).status, Status::NotFound);
        // Known capitals find it at once, also under a title that many songs have.
        let e = env(MockLr { get_db: vec![("Faye Webster".into(), "Home".into(), rec(6, "Faye Webster", "Home", 225.0, true))], ..MockLr::default() });
        assert_eq!(e.svc.lookup(&q("Home", Some("FayeWebster"), Some(225_000))).candidates[0].id, CandidateId::lrclib(6));
    }

    #[test]
    fn tempo_changed_ignores_duration_but_not_title() {
        let n = Names::new(vec![], vec!["Mariela!?".into()], Some(235_000), Tags { tempo_changed: true, ..Tags::default() });
        let s = score_record(&rec(1, "Chek", "Mariela!?", 254.0, true), &n).unwrap();
        assert!(accept(&s, Mode::Fuzzy) && s.diff_ms.is_none());
        // Partial title, no artist: refused.
        let s = score_record(&rec(2, "Kevin Kaarl", "Leidy Mariela", 244.0, true), &n).unwrap();
        assert!(!accept(&s, Mode::Fuzzy));
        // Absurd length ratio: refused even with tempo change.
        assert!(score_record(&rec(3, "Chek", "Mariela!?", 900.0, true), &n).is_none());
    }

    #[test]
    fn scoring_sanity() {
        let n = Names::new(vec!["Drake".into()], vec!["Passionfruit".into()], Some(299_000), Tags::default());
        let exact = score_record(&rec(1, "Drake", "Passionfruit", 299.0, true), &n).unwrap();
        let off = score_record(&rec(1, "Drake", "Passionfruit", 305.0, true), &n).unwrap();
        assert!(exact.score > off.score && off.score > 0.7);
        assert!(score_record(&rec(1, "Drake", "Passionfruit", 330.0, true), &n).is_none());
        let other = score_record(&rec(1, "Zed", "Zzz", 299.0, true), &n).unwrap();
        assert!(!accept(&other, Mode::Fuzzy));
        assert!(score_record(&Record { id: 1, ..Record::default() }, &n).is_none());
    }
}
