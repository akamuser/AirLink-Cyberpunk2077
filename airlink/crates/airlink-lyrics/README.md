# airlink-lyrics

Lyrics for AirLink: LRC parser, LRCLIB client, title cleaning, lookup pipeline
(HANDOFF 3.5, 3.7), cache and match memory. LRCLIB is the only lyrics source
(the AcoustID / fingerprint step was removed 2026-12-13, user decision).
Blocking API, thread-safe (`&self`), run it on a worker thread.

**Every returned candidate is unconfirmed.** "Wrong lyrics are worse than none"
(HANDOFF 3.7 rule 1) is enforced by the caller: it shows what the aligner
confirms against the audio, what fits by names (`names_fit`) and length, or what
the user picked.

## API

```rust
let svc = LyricsService::new(LyricsConfig::default());   // dir, use_lrclib
let r = svc.lookup(&TrackQuery { app, title, artist, album, duration_ms });
// r.status: Remembered | Found | Instrumental | TextOnly | NotFound | Hidden
// r.candidates[i]: { id, lyrics, artist, title, album, duration_ms, score, names_fit, origin }
// r.remembered_offset_ms / remembered_tempo / remembered_id, r.source_key, r.cleaned, r.warnings
svc.confirm(&key, &id, offset_ms, tempo);   svc.mark_wrong(&key, &id);   svc.hide(&key);   svc.unhide(&key);
svc.search_manual("artist", "title");        // <= 8 candidates
svc.search_again(&key);                      // forget "no lyrics", bypass cache, rerun (needs a lookup in this session)
lyrics.estimated(song_ms, &[(line, ms)])      // text-only lyrics: line times spread between the placed ones (never `synced`)
svc.placed(&key, &id);   svc.keep_placed(&key, &id, &lines);   svc.sound_map(&key);   svc.keep_sound_map(&key, &bytes);
Lyrics::parse_lrc(text).line_at(t_ms)        // -> (Option<&Line> cur, Option<&Line> next), binary search
clean(raw_title, uploader) -> Cleaned        // artist_candidates, title, title_variants, tags
```

Candidates are ordered by `score` (title 0.45, artist 0.30,
duration 0.25); everything within +-15 s of the known duration is kept, top 5.
Exact matches are accepted within +-3 s. With `tempo_changed` (sped up,
slowed ...) the duration check is replaced by a length-ratio sanity check.

## Pipeline (stops at the first good synced match)

0. user `.lrc` file (always wins), then remembered match, then remembered "no lyrics" (< 14 days)
1. LRCLIB `/api/get` with the metadata as given
2. `/api/get` with cleaned names (at most 4 tries); "A - B" and "A / B" also read as title - artist (4 more)
3. `/api/search` with up to 6 queries (title+artist fields, "artist title", title, 2 title variants, artist list),
   then the title - artist reading, where both names must fit
4. nothing: remembered as "no lyrics" (not when a network error happened)

At most 12 LRCLIB requests per lookup. A 429, 5xx or transport error stops
further requests of that lookup. Requests are spaced at least 500 ms apart, connect timeout 5 s, total timeout 10 s, response cap 2 MB.

## Files (default `%APPDATA%\AirLink\lyrics\`)

```
<artist> - <title>.lrc        user overrides (name matched ignoring case, accents, punctuation)
match-memory.json             per source key: confirmed (id, offset, tempo), no-lyrics (+time), wrong ids, hidden
lrclib-cache/r-<id>.json      LRCLIB records
lrclib-cache/q-<hash>.json    query -> ids (hits kept 30 days, misses 3 days)
*.bad                         copy of a corrupt JSON file (the service starts empty)
```

Source key = `app|title|artist|duration/2s`, lowercased; the neighbouring
2 s buckets are tried too. All JSON is written to a temp file and renamed.
Memory is capped at 5000 keys (unconfirmed ones are dropped first); the cache
at about 4000 files.

## Privacy: what leaves the PC

- **LRCLIB** (`https://lrclib.net`): artist, title, album, duration of the track
  (or your search text), and `User-Agent: AirLink/<version>`. No account, no cookies.
- Nothing about the user or the PC is sent.

## CLI

```
lyrics-cli --clean "Drake - Passionfruit (Official Audio) [HQ]" --uploader xXmusicXx
lyrics-cli --artist CHEK --title "Mariela!?" --duration 253.6 --at 1:30 [--dir PATH]
lyrics-cli --search --artist Chek --title Mariela
```

Tests: `cargo test -p airlink-lyrics --release` (offline). Live check:
`cargo test -p airlink-lyrics --release -- --ignored`.

## Limits

LRCLIB search is not typo tolerant ("Pasionfruit" finds nothing; the artist-list
query helps only when the track is among the artist's first 20 results).
