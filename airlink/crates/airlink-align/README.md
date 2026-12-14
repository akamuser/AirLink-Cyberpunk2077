# airlink-align

Lyrics aligner (HANDOFF 3.6): listens to the audio and measures how synced
lyrics must be shifted (and maybe time-stretched) to match what is heard.
Pure Rust, no dependencies, no `unsafe`.

```text
shown lyric time = LRC time x tempo + offset      (+ playoutDelay, added by the caller)
```

Offset > 0 means the audio is later than the LRC (silent / longer intro).
The clock is the audio position given to `push_audio` (source position if known,
else samples since `reset`). `lyric_time(lrc_ms)` maps LRC -> that clock,
`song_to_lrc(song_ms)` is the inverse; both include a running glide.

## API (synchronous, allocation-light)

```rust
let mut al = Aligner::new(&lines /* &[(i64 ms, String)], "" = instrumental */, AlignOptions {
    tempo_hint: false,                 // search tempo 0.75..1.35 (also automatic when
    expected_duration_ms: Some(..),    //   audio/lyrics duration ratio is not 1.0 +- 2 %)
    lyrics_duration_ms: Some(..), ..Default::default() });
al.push_audio(&f32_interleaved, 44100, 2, Some(source_pos_ms)); // or push_audio_i16
let e = al.estimate();   // Estimate { offset_ms, target_offset_ms, tempo, confidence,
                         //   state: Guessing{from_silence} | Synced | Unsure | Instrumental,
                         //   reason, audio_start_ms, position_ms }
al.on_seek(new_pos_ms); al.on_pause(true); al.reset();
al.score_candidates(&[&a, &b]) -> Vec<(index, offset_ms, tempo, confidence)>
al.debug_curves() -> DebugCurves { measured, expected, correlation, .. }
```

`push_audio` does the cheap front end (about 0.1 % of a core) and, unless
`defer_analysis` is set, the correlation. The correlation costs 0.3 - 4 ms per
call at most (tempo search: up to ~25 ms). Audio thread users should set
`defer_analysis: true` and call `analyze()` from a worker (same `&mut`, so
wrap in a mutex or run both on the worker).

## Algorithm

1. Front end: M=(L+R)/2, S=(L-R)/2, 4th-order low-pass, linear resample to 16 kHz,
   20 ms Hann frames every 10 ms, 512-point FFT (M and S packed in one complex FFT).
   Per 50 ms bin: loudness, centre-band (200-4000 Hz) energy `pm*coh^2` with
   `coh=(|M|^2-|S|^2)/(|M|^2+|S|^2)`, centre fraction, centre spectral flux.
2. Voice curve 0..1: the three cues z-scored against the track so far, averaged,
   7-bin smoothed (350 ms). No single cue works for every mix (see weaknesses).
3. Audio start: 4 bins (200 ms) above -60 dBFS and within 35 dB of the running max;
   re-picked if a much louder real start follows within 10 s. First guess = start.
4. Expected curve: LRC line on from its stamp to the next, capped 6 s; blank lines off.
5. Search offset (+-15 s; widened to +-45 s after the deadline) with a combined score
   `z(edge) + z(pearson)`: *edge* = mean rise of the voice curve at the line
   starts (the reliable part of an LRC), *pearson* = block correlation. Evaluated
   with prefix sums, O(lines) per point. Offset refined on the edges (+-25 ms steps).
   Confidence = min(peak height above noise, margin over the second peak outside
   the main lobe and +-0.5 s). Lock needs conf >= 0.6 and >= 8 line starts in the window.
6. Tempo (only when asked / duration ratio): 61 factors in 1 % steps (coarse lags), 1.0
   unless another beats it by a margin, then 0.1 % edge refinement; refined again while tracking.
7. Tracking, every 10 s: last 20 s must still show the line-start rises seen at lock,
   otherwise Unsure(LostSync) and a wider re-search on recent audio; last 45 s: drift
   > 150 ms glides over 1 s (never jumps; first lock / re-lock snap).
8. Safety valve: not locked at max(60 s, first line + 40 s) of audio -> `Unsure`
   (`Reason` is log friendly: "aligner: low confidence"). Lyrics without text -> `Instrumental`.
9. Seeks: a source-position jump > 2 s counts as a seek; offset kept, local window restarts.
   Pause: pushed audio ignored.

## Test set (`airlink/tests/aligner/`, git-ignored)

`<case>/audio.wav` (16-bit PCM), `lyrics.lrc`, `truth.json`
`{ "offset_ms", "tempo", "note", "expect": "synced"|"not_confident", "tempo_hint",
"expected_duration_ms"?, "lyrics_duration_ms"?, "offset_end_ms"?+"edit_at_ms"? (radio edit),
"source_pos_start_ms"? (feeds AirPlay positions too), "true_candidate" }`,
optional `decoy.lrc` (other lyrics for the candidate test).

```
cargo run --release -p airlink-align --bin align-gen [out_dir [seed_shift]]   # synthetic cases
cargo run --release -p airlink-align --bin align-test [--trace] [case_dir ...]  # from airlink/
cargo run --release -p airlink-align --example features <case_dir>             # feature diagnostics
```

## Latest results (352-frame chunks, offset error = mean over lyric lines, ms)

```
case                   ok  errLock errFinal  lock_s  afterV  conf   state  offset tempo  wrong_s    xRT  maxms  candidates
basic                PASS       13       13      48      36  0.64  Synced      13 1.000      0.0   1011    0.3  0 (1.00/0.00) ok 
instrumental         PASS        -     2000       -       -  0.00  Unsure       0 1.000      0.0    830    2.7  - aligner: low confidence
long_intro12         PASS       83       83      60      36  0.74  Synced   11917 1.000      0.0    940    2.0  0 (1.00/0.04) ok 
long_intro27         PASS       71       71      80      41  1.00  Synced   26929 1.000      0.0    944    0.9  0 (0.00/0.00) ok 
quiet                PASS       55       55      51      35  0.61  Synced    3945 1.000      0.0    998    1.1  0 (1.00/0.00) ok 
radio_edit           PASS       52       12      50      35  1.00  Synced  -17012 1.000      0.0    975    0.9  0 (0.13/0.00) ok 
rate48k              PASS       13       13      50      35  0.90  Synced    3187 1.000      0.0    907    0.5  0 (1.00/0.00) ok 
real_chek+pos        FAIL        -    44240       -       -  0.00  Unsure   44500 1.000      0.0    802    2.6  - aligner: low confidence
real_chek-nopos      FAIL        -    44240       -       -  0.00  Unsure    9850 1.000      0.0    892    1.1  - aligner: low confidence
silent_intro5        PASS       23       23      63      46  0.76  Synced    4977 1.000      0.0   1010    0.3  0 (1.00/0.05) ok 
slow_0.85            PASS       42       46      70      55  0.71  Synced     981 1.176      0.0    776   11.6  0 (0.85/0.16) ok 
speedup_1.15         PASS       45       19      60      48  0.64  Synced    2016 0.869      0.0    838    4.3  0 (0.84/0.00) ok 
speedup_dur          PASS       74       74      55      41  0.69  Synced    3343 0.871      0.0    854    4.0  0 (0.89/0.00) ok 
spoken_intro         PASS        3        3      55      35  0.78  Synced    8003 1.000      0.0    940    0.3  0 (1.00/0.00) ok 
trimmed_intro        PASS       88       88      38      34  0.65  Synced   -8088 1.000      0.0   1002    0.2  0 (1.00/0.00) ok 
wrong_lyrics         PASS        -     2000       -       -  0.00  Unsure       0 1.000      0.0    846    1.4  1 (0.00/1.00) ok aligner: low confidence
wrong_lyrics_tempo   PASS        -     2500       -       -  0.00  Unsure       0 1.000      0.0    120   86.0  1 (0.00/0.94) ok aligner: low confidence

summary: 12/14 synced-expected cases within 150 ms (86%), 3/3 negative cases never confident; 2391 s of audio
```

Synthetic cases were used while tuning; a second set with other seeds
(`align-gen <dir> 1000`) gave 12/12. `real_chek` is a hard real-world case.

## Known weaknesses

- Locking needs about 8 line starts, so ~35 s after the first sung line (goal in
  HANDOFF: 20-30 s). Before that the silence guess is shown as `Guessing`.
- Real dense mixes: on the CHEK recording (everything centre-panned, wall of sound)
  the aligner stays `Unsure`; the true offset is the top edge peak but not clearly
  above the competitors. Unsure is the safe outcome, but it is not a success.
- A cut (radio edit) is noticed after ~30 s and re-locked after ~100 s (needs
  6 new line starts); between that `Unsure`. Only one (offset, tempo) is modelled.
- The +-15 s window assumes the stream starts at the song start; for a mid-song
  join without source positions the +-45 s widening only helps after the deadline.
- `score_candidates` searches +-15 s around the silence guess and uses all history
  (up to 2 min); it does not handle edits/cuts or offsets beyond 15 s.
- Vocal lines that are not sung (spoken word, rap with no pitch) still work only if
  they stand out in the centre; heavy vocal effects/ducking reduce contrast.
