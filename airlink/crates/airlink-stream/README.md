# airlink-stream

Serves PCM from the AirPlay receiver as an endless WAV on `http://127.0.0.1:<port>/airlink`
(48 kHz, s16le, stereo) and as endless MP3 on `/airlink.mp3` (`mp3_kbps`, default 192, 0 = off)
for the RadioExt stream station. std threads; the MP3 encoder is the pure-Rust `audio2mp3-core`.

## API

```rust
let h = StreamServer::start(StreamConfig { port: 7099, ..Default::default() })?; // StreamHandle (Clone + Send + Sync)
h.push(&samples, 44100, 2);   // interleaved s16; resampled to 48 kHz with state kept across calls
h.set_gain_db(-12.0);         // -144 = mute; 20 ms ramp; saturating output
h.set_active(false);          // silence, pushed audio discarded (station not tuned)
h.flush();                    // drop buffered audio (FLUSH / seek)
h.stats();                    // clients, buffer_ms, playing, underruns, overruns, dropped_ms, slow_clients_dropped, drift_ppm
h.local_url();                // http://127.0.0.1:<port>/airlink
```

Adapter for the RAOP crate: `impl PcmSink for Sink { fn pcm(&mut self, s: &[i16]) { self.0.push(s, 44100, 2) } }`.

Defaults: port 0 (auto), path `/airlink`, `target_ms` 300, `max_buffer_ms` 4000, 4 clients,
1 s per-client queue, 5 s read/write timeouts, WAV size fields `0xFFFFFFFF`.

## How it behaves

A clock thread emits 480 frames every 10 ms from a jitter buffer. Underrun: silence is sent
(counted) and playback restarts after `target_ms` is buffered again. Overrun (> `max_buffer_ms`):
oldest audio is dropped (counted). Each client gets the WAV header and then only audio from the moment
it connected; a client whose queue fills up is disconnected. Responses: 404 other path, 405 other method
(`GET`/`HEAD` only), 503 when full, 403 for a bad `Host` (must be `127.0.0.1`/`localhost`, port must match)
or any `Origin` header, 431 for heads over 8 KB, 400 for malformed requests.

## Clock drift

The phone's clock (44.1 kHz nominal) and the PC's 48 kHz clock differ by up to about +-200 ppm, so a
fixed-ratio resampler would slowly fill or drain the jitter buffer (a gap or a skip about once an hour).
Instead the resampler ratio is steered so the buffer fill stays at `target_ms`:

* `Pipeline` (`pipeline.rs`) owns push, resample, jitter buffer and pull without threads or wall clock; the
  clock thread calls `pull` every 10 ms. All tests drive it in simulated time (3 hours in seconds).
* `Drift` (`drift.rs`): fill -> two 8 s one-pole filters (ignore packet bursts) -> error against the target
  (clamped to +-30 ms) -> PI (`Kp` 10 ppm/ms, `Ki` 0.1 ppm/(ms*s), natural frequency 0.01 rad/s) -> clamp
  +-500 ppm -> slew limit 20 ppm/s (0.03 cent/s, inaudible).
* `Resampler::set_ppm`: the phase advances by a fractional step and two neighbouring filter rows are blended
  (64+ rows, so the blend is accurate); no samples are dropped or repeated, and output is continuous.
  Input at 48 kHz also goes through it (identity at 0 ppm, bit-exact) so PC capture sources are compensated too.
* The controller resets on flush, `set_active`, a rate change, an underrun and after 2 s without audio.
* `StreamStats::drift_ppm` is the current correction (positive = sender fast); `stream-test` prints it.
  Not wired into the `airlink-rx` / app health lines yet (other crates).

See `DRIFT-decisions.md` for the reasoning and test evidence.

## Latency budget

AirPlay sender lead (~1.75 s unless the receiver holds packets to their play time) + `target_ms`
(300 ms) + player prebuffer (VLC/FMOD, ~0.5 to 2 s). Measure the total end to end for `playoutDelay`.

## Test in VLC

```
cargo run -p airlink-stream --release --bin stream-test -- --port 7099
vlc http://127.0.0.1:7099/airlink
```
The tool logs `beep at T` once per second (T = source time); compare with when you hear the beep.
`--wav file.wav` (44.1 kHz s16 stereo) loops a file instead; also `--target-ms`, `--gain-db`, `--seconds`.

## Known limits

* No MP3/other codec fallback; only needed if FMOD rejects the endless WAV (HANDOFF 2.2). If it does,
  try `StreamConfig::endless_size = 0x7FFFFFFF` first.
* Only 1 or 2 channel input; sample rates whose reduced ratio to 48 kHz has numerator <= 4800 (all common rates).
* Gain is applied as audio leaves the buffer (so the change is heard at once, not delayed by the buffer).
* Rate changes reset the resampler (a tiny discontinuity once).
* A sender more than about 500 ppm off, or heavy network jitter (more than the buffer, 300 ms by default), is beyond what
  drift compensation can fix; underruns are still counted and the buffer rebuffers.
