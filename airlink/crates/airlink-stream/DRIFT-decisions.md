# Clock-drift compensation: decisions

## Plan (written before coding)

* Problem: the sender clock (44.1 kHz nominal, up to about +-200 ppm off) and the 48 kHz clock thread
  differ, so the jitter buffer fills or drains slowly until it underruns or drops.
* New `drift.rs`: pure controller (no threads, no clock). Input: jitter fill in frames per 10 ms tick
  plus the tick length; output: a ratio correction in ppm.
  Smoothed fill (two cascaded one-pole filters) -> clamped error -> PI -> clamp +-500 ppm -> slew limit.
* `resample.rs`: `Resampler::set_ppm`. The phase accumulator becomes integer phase + fractional part;
  the output is a linear blend of two neighbouring polyphase rows. With ppm 0 the output is bit-identical
  to the old code (except one extra input frame of lookahead).
* `pipeline.rs`: the push / resample / jitter / pull logic moves out of `server.rs` (`Audio` struct) into a
  `Pipeline` that has no threads and no wall clock, so tests drive it in simulated time. The clock thread
  only calls `Pipeline::pull`.
* 48 kHz input also goes through the (identity at 0 ppm) resampler, so PC capture sources get compensation.
* Reset: flush, set_active, resampler (re)creation, underrun/rebuffer, more than 2 s without a push.
* Stats: new `StreamStats::drift_ppm` (Default = 0); shown in `stream-test` stats line.
* Tests: simulated 3 h at +-200 ppm, bursty arrival, flush resets, continuity of a tone, resampler ratio.

## Decisions

### 1. Steer the resampler ratio (fractional step), no sample drop or duplicate
* **Decision:** `Resampler::set_ppm`; phase = integer row + fractional part, output blends two neighbouring polyphase rows.
* **Evidence:** `resample::tests::continuous_while_ppm_changes` (tone, ppm flipped +-500 every 10 ms: no step above the tone's own 1309);
  `ppm_changes_output_count_and_keeps_tone` (output count follows the ppm to within 3 frames over 20 s, amplitude kept);
  `chunked_equals_oneshot` and `frequency_and_amplitude_preserved` still pass (ppm 0 is the old arithmetic).
* **Alternatives rejected:** dropping or duplicating a frame now and then (audible click about every 0.1 s at 200 ppm unless smoothed, which is what
  resampling is anyway); a second resampler stage (extra filter, latency, CPU); changing the clock thread's tick length (the stream must stay at exactly 48 kHz real time).
* **Confidence:** high.

### 2. 48 kHz input also goes through the resampler; tables have at least 64 rows
* **Decision:** `Resampler::new(48000, 48000)` is a valid, identity-at-0-ppm resampler (cutoff 1.0, rows oversampled to 64 so the blend is accurate).
  `Pipeline::push` always resamples. 
* **Evidence:** `identity_at_48k_is_exact` (bit-exact output, 24 frames of lookahead withheld); `real_audio_path_is_continuous` for 48 kHz at +-200 ppm; the existing integration tests (48 kHz input) pass.
* **Alternatives rejected:** bypass at 48 kHz (PC capture sources would stay uncompensated; switching from bypass to the filter later would jump by the 24-frame filter delay = a click);
  a linear-interpolation resampler just for the 48 kHz case (HF droop that varies with the drift phase).
* **Confidence:** medium-high. Cost: 0.5 ms more latency and about 100 MFLOP/s for 48 kHz input.

### 3. Controller: smoothed fill, PI, +-500 ppm clamp, 20 ppm/s slew limit
* **Decision:** two cascaded 8 s one-pole filters on the fill (sampled every 10 ms tick), error vs `target_ms` clamped to +-30 ms, `Kp` 10 ppm/ms, `Ki` 0.1 ppm/(ms*s),
  output clamp +-500 ppm, integrator clamped to the same range, slew 20 ppm/s. Reasoning is in the `drift.rs` header (the buffer is an integrator: 1 ppm = 0.001 ms/s,
  so wn = 0.01 rad/s, zeta = 0.5).
* **Evidence:** `pipeline::tests::three_hours_fast_sender` / `three_hours_slow_sender`: 3 h simulated at +200 / -200 ppm, 0 underruns, 0 overruns, fill within +-20 ms of the target
  after 30 min of settling, ppm ends within 15 of the true offset. `bursty_arrival_does_not_oscillate`: 1 h at +100 ppm with 120 ms clumps (peak-to-peak ppm < 10 after settling),
  random 0..120 ms lateness per packet and 60 ms clumps + 60 ms lateness (peak-to-peak < 50 ppm, a slow wander of under 0.1 cent), zero drift stays within +-6 ppm.
  `drift::tests::clamped_and_slew_limited` (limits and anti-windup).
* **Alternatives rejected:** first tuning attempt Kp 40 / Ki 0.4 / 2 s filters: in the 200 ms-clump run the ppm wandered by 170 ppm because packet-count beats in the clump
  grid leaked through Kp (found in simulation); lowering Kp and lengthening the filters fixed it at the price of a slower start (a few minutes to settle, harmless: the start-up fill error stays under 10 ms).
  P-only control (leaves a standing error proportional to the drift, 200 ppm / 10 ppm per ms = 20 ms); a rate-based estimator (noisier); a fixed table of ppm (the clocks are not known).
* **Confidence:** medium-high. The model is an ideal resampler and a synthetic sender; the real RAOP receiver and Wi-Fi jitter are not tested here. A real phone over hours is the open check.

### 4. Reset policy
* **Decision:** reset to 0 ppm and forget history on `flush`, `set_active` change, resampler (re)creation by a rate change (flush), an underrun (rebuffer), and after 2 s without a push.
  The estimator primes with the first fill it sees after (re)starting to play, so there is no start-up transient from an empty filter.
* **Evidence:** `flush_and_deactivate_reset`, `long_gap_resets_controller`, `drift::tests::reset_clears`. A first version of the 3 h test failed with ppm stuck at 0.2: the simulation
  fed the jitter buffer directly, so the idle detector (correctly) fired; the model now marks pushes.
* **Alternatives rejected:** keeping the integrator across a pause (the sender may be a different device with a different offset: AirPlay session change); resetting on every overrun
  (a single drop is not a clock change).
* **Confidence:** medium. A new session keeps the old ppm until its first rebuffer or 2 s of silence, which is almost always the case in practice; a new phone connecting without a flush would start from the old correction and re-converge.

### 5. Structure: `Pipeline` out of `server.rs`, `Drift` pure
* **Decision:** `pipeline.rs` has no threads and no clock; `server.rs` only locks it and calls `pull` per tick. Public API unchanged except the new `StreamStats::drift_ppm` field (default 0)
  and `Resampler::set_ppm` / `ppm`.
* **Evidence:** all tests above run 3 simulated hours in seconds (lib tests about 15 s in a debug build, most of it the two 3 h runs and the 1 h bursty runs).
* **Alternatives rejected:** a fake clock inside the clock thread (threads and sleeps in tests); `StreamConfig` knobs for Kp/Ki (nothing a user should tune).
* **Confidence:** high. Adding a field to `StreamStats` breaks anyone who constructs it with a struct literal (nobody in the workspace does; `cargo check --workspace --all-targets` is green).

### Not done
* The health lines of `airlink-rx` and `airlink-app` do not print `drift_ppm` yet (other crates, other agent). `stream-test` does.

## Self-review of the diff (strict reviewer pass)

* **Panics:** `Drift` has no indexing; the resampler's new `dot()` reads `buf[start+1 .. start+1+TAPS)` only after the loop condition `pos + HALF + 1 < buf.len()`;
  `Pipeline::pull` subtracts nothing unchecked; `before - pending.len()` is test code. `Resampler::new` oversampling multiplies `l` only after the `MAX_L` check, so the table is at most 4800 * 48 floats.
* **NaN / inf:** `set_ppm` maps non-finite to 0 and clamps to 5000; `Drift::update` ignores non-finite or zero `dt` and the fill is an integer converted to f64; output and integrator are clamped
  each tick, so a finite state stays finite (`degenerate_input_is_ignored`, `set_ppm_sanitises`). The phase accumulator re-derives from an integer row plus a fraction in [0,1) every output, so rounding does not accumulate over hours;
  it also guards `t < 0` and `t >= l` after the floor-divide.
* **Unbounded state:** nothing grows: the resampler drains its history every call, the jitter buffer is capped by `max_buffer_ms`, `frames_since_push` saturates.
* **Start-up:** the filters start at the first playing fill (not 0), so no big initial error; the first tick of playing sees `was_playing == false` and skips the update.
* **After a long pause:** after 2 s idle the controller and resampler ppm are reset, then the underrun also resets; the buffer rebuffers to the target; ppm starts again from 0.
* **Fixes made in review:** (a) the doc comment on `drift_ppm` had the sign reversed (positive means the sender is fast); (b) the drift test's unwinding check was too slow for a clamped integrator
  at a 2 ms error, now uses a realistic 10 ms error; (c) the unused `MAX_PUSH_FRAMES` constant moved to `pipeline.rs`; (d) the lib.rs doc said "0.001 semitone", corrected to 0.03 cent per second;
  (e) the first Kp/Ki/tau tuning was replaced (see decision 3).
* **Left as is:** a sender more than about 500 ppm off, or jitter larger than the buffer, still ends in an underrun (counted, rebuffers); that is outside what a +-500 ppm clamp should hide.
