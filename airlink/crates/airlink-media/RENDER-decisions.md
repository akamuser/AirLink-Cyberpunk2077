# Local audio render (HANDOFF 5b part 3): decisions

Format per entry: decision, evidence, alternatives rejected, confidence.

## Plan (written before the work)

1. `airlink-media/src/render.rs`: WASAPI shared-mode event-driven render on its own thread, pull callback,
   default-device-change handling (IMMNotificationClient plus invalidation errors), clean shutdown, latency report.
   Pure helpers (format conversion) unit-tested offline.
2. `airlink-stream/src/local.rs`: a second `Pipeline` instance, fed by `StreamHandle::push` (fan-out), pulled by the
   render thread. Same jitter buffer, drift controller and resampler as the HTTP path.
3. `airlink-app/src/localaudio.rs`: gate, volume mapping, fade (pure, tested), the runner that owns the Renderer,
   setting `local_audio`, `set_local_audio` command, window control, playout_ms from measured latency.
4. Self-review after each part; tests; HANDOFF status line.

## Part 1: WASAPI render (`render.rs`)

**D1. Request 48 kHz stereo f32 with `AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`; fall back to the mix format with our own conversion.**
Evidence: `capture.rs` already uses the same flags for system loopback; open/close probe on the dev PC opened with
`device_rate 48000, converted false`. The fallback (`Convert`, `pack_*`) is unit-tested offline, but never exercised
on a real device that refuses 48 kHz (none available). Rejected: always using the mix format and resampling ourselves
(more code on the hot path for no benefit); exclusive mode (grabs the device, other apps lose sound).
Confidence: high for the main path, medium for the fallback.

**D2. Event-driven, own thread, pull callback; keep two device periods queued (not the whole buffer).**
Evidence: probe shows 10 ms period, latency 20 ms. A whole-buffer prefill would add latency for no benefit.
Rejected: timer polling (jitter), filling the full buffer (more delay, same safety). Confidence: medium-high; the
number to trust is the one measured with a real device in the game.

**D3. Latency = `GetStreamLatency` + queued frames.** `GetStreamLatency` returned about 0 on the dev PC in shared
event mode, so the figure is mostly the queue (20 ms). The audio engine's own period adds roughly one period more that
WASAPI does not report. The lyrics need +-300 ms, so this is well inside. Rejected: measuring with a loopback tone
(needs sound). Confidence: medium.

**D4. Device changes: IMMNotificationClient (default render, console role) plus a 2 s poll of the default endpoint id,
plus any WASAPI error closes and re-opens.** A stream on the default endpoint does NOT move by itself when the user
changes the default device, so the notification (and the poll as safety net) is required. While no device is open the
thread keeps calling `fill` at wall-clock pace and discards, so the jitter buffer does not pile up or stall.
Rejected: only error-driven re-open (never fires on a default change). Confidence: high on design, untested with a real
device switch (cannot be done without touching the user's audio).

**D5. The fill callback runs on our render thread (not inside a COM callback), wrapped in `catch_unwind`. A panic
silences the buffer and ends the thread, flagged `failed`.** Final stage of packing replaces NaN/inf with 0 and clamps
to +-1, so a bad volume can never reach the device as noise or a full-scale spike.

**D6. Shutdown: stop event plus bounded join (3 s).** A thread stuck in a driver call is left to finish (it owns all
it uses). Probe test opens and closes twice in a row.

**D7. MMCSS "Pro Audio" for the thread, best effort.**

## Part 2: feeding the render thread (`airlink-stream/src/local.rs`)

**D8. A "local output" mode inside `airlink-stream`: `StreamHandle::open_local(target_ms) -> LocalSource`, a SECOND
`Pipeline` instance fed by the same `push`/`flush`/`set_active`, pulled by the render thread.**
Why not reuse `Pipeline` as a library from the app: `Pipeline` is `pub(crate)`, and making the resampler, jitter and
drift internals public would widen the API for one user; the stream crate already owns the fan-out point (the AirPlay
sink calls `StreamHandle::push`), the phone-volume atomic and the `active` flag, so the local mode reuses all three with
no change in `airlink-app/src/airplay.rs`.
Why a second pipeline and not "the render thread pulls the one pipeline and tees to HTTP": the 10 ms clock thread and the
sound card are two clocks; one pipeline can have only one consumer (a pull removes the audio). With two instances the HTTP
stream is unaffected by the card (device lost, not opened, `local_audio=never`) and each drift controller tracks its own
consumer clock. Cost: the resampler runs twice (about 0.1% of a core). Rejected: tee from the render callback (HTTP would
stall without a device), sharing one jitter buffer (double consumption).
Evidence: `local_pull_is_bit_exact_with_the_stream_pipeline` (44.1 and 48 kHz input, 6 s, equal drift, i16 equal);
`local_is_independent_inactive_flush_and_detach`. Confidence: high.

**D9. Local jitter target 100 ms, buffer cap max(4 x target, 400 ms).** The HTTP side keeps 150 ms for the player's
benefit. A small cap matters: when the device is missing the callback still drains at real-time pace (D4), and an
overrun drops the oldest audio, so delay can never grow beyond the cap. Confidence: medium (100 ms may need raising on a
bad Wi-Fi; one constant in `localaudio.rs`).

**D10. The render thread takes the pipeline mutex in `pull`.** It is held for a microsecond-scale drain; the only other
holder is the AirPlay thread pushing 352-frame packets (resample, tens of microseconds). A lock-free ring would remove
that wait but would put the drift controller on the wrong side of it. Our thread is not the OS audio callback (event
driven, 10 ms period), so a 50 us wait is harmless. Mutex poisoning is ignored (`lock()` helper) so a panicking pusher
cannot silence the output. Confidence: high.

## Part 3: gating, volume, fade, playout (`airlink-app/src/localaudio.rs`)

**D11. Gate and volume live in pure functions (`target_gain`, `game_volume`) fed by the *fresh* game state.** `auto`: fresh state
gates on `in_vehicle && tuned`; never seen or stale (no update for 5 s) plays always. Volume `radio/100 * master/100`,
0..100 inputs (as the Lua mod writes them), clamped; NaN counts as 1 (coordinator correction: an unreadable slider must not
silence the radio). Rejected: a perceptual (dB) curve for the volume (the spec says product; unknown how the game maps its slider;
revisit by ear). Confidence: high for logic, medium for the volume feel.

**D12. Freshness = `game.json` modification time, not "last read ok".** An old file lying around after the game quit would
otherwise look fresh forever. Consequence for Lua: rewrite the file at least every 2 s (noted in HANDOFF). A `tuned` command also
refreshes, and an unchanged old file no longer overwrites a newer `tuned`. Rejected: a `t_ms` field inside the file (a format change
for the other agent). Confidence: medium-high; the risk is a Lua mod that writes only on change.

**D13. Fade: per-sample linear slew, full scale in 300 ms, in the render callback; the control thread only writes an atomic target.**
Tests: 1 -> 0 -> 1 -> 0.3 -> NaN -> 0.7 over 441-frame buffers, largest step <= the sine's own step + 2e-4. A closed gate still pulls the
pipeline (test: buffer does not grow, no underrun, fade-in starts quiet and reaches full level without a click).

**D14. `playout_ms` = render latency + 100 ms local jitter target, applied only while the output is open and the user has not set it;
never saved to settings.json (the sync thread recognises our own value).** The task says "about the render latency"; the jitter buffer
is real delay between the song clock and the speaker, so it is added. Reverts to 0 when the output closes. Rejected: ignoring the buffer
(about 100 ms error, within the 300 ms budget but needless). Confidence: medium.

**D15. The stream object is required for local audio; a busy HTTP port now falls back to port 0** instead of dropping the stream. In the CET
edition the HTTP port is irrelevant.

### Self-review (strict)
- Thread safety: render callback touches the local pipeline mutex (poison-tolerant) and one atomic; control thread owns the `Renderer`;
  shared mode is an atomic; info is a mutex read by the window only. No lock is held across a call into WASAPI.
- Blocking in the callback: only the pipeline mutex (microseconds). `fill` is never called under a lock of ours.
- Device loss: error or default-device change closes and re-opens; no device means real-time discard. NOT tested with a real device
  switch (would touch the user's audio). Fallback mix-format path tested only offline.
- NaN/inf: volume (NaN -> 1, clamped), fader target (NaN -> 0 gain), pack stage (NaN -> 0 sample). Tested.
- Shutdown races: gate closure takes the runner and stops it (joins up to 4 s, renderer join up to 3 s); `Runner::drop` stops too; a
  panicking callback marks the renderer failed, the control thread retries twice then leaves it. A renderer stuck in a driver call is left.
- Known gaps: latency figure is an estimate (D3); `local_audio` change from the window applies within 100 ms but a re-enable fades in from 0.
