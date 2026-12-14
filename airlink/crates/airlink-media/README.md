# airlink-media

PC media sources for AirLink (HANDOFF 3.4 / 3.6): Windows media sessions (SMTC) and per-app audio capture (WASAPI process loopback). On non-Windows targets everything compiles and returns "unsupported".

## API (all `airlink_media::*`)
- `MediaWatcher::start() -> Result<MediaWatcher, String>`; owns one MTA worker thread. Stops on drop.
  - `sessions() -> Vec<SessionInfo { id, label, status, is_current }>`
  - `now_playing(&Selection) -> Option<NowPlaying>`; `Selection::{Auto, Session(id)}`. Position is estimated at call time. The thumbnail is `Option<Arc<Vec<u8>>>` (max 2 MB) plus `thumbnail_version` for change detection.
  - `events() -> &Receiver<MediaEvent>`: `SessionsChanged`, `TrackChanged`, `PlaybackChanged`, `TimelineChanged`, `Seek`. Bounded queue (256), the newest events are dropped when nobody drains it.
  - `play/pause/toggle/next/previous(&Selection) -> Result<bool, String>` (`Ok(true)` = app accepted).
- `AppCapture::start(CaptureTarget::{Pid(u32), SystemDefault}, on_audio) -> Result<AppCapture, String>`; stops on drop. Callback gets interleaved `f32`, 48000 Hz, 2 ch (fixed).
- `pid_for_session(&SessionInfo)`, `pid_for_exe("spotify.exe")`, `list_processes()`.
- `emit_tone(freq, dbfs, secs)`: quiet test tone on the default device (self tests only).
- Pure logic (unit tested): `Timeline::estimate_ms`, `PositionTracker` (seek detection), `label_for_aumid`, `exe_candidates_for_aumid`, `pick_root_pid`.

## How it works
- WinRT events (sessions/current changed, per session media/playback/timeline changed) only wake the worker. The worker also ticks every 250 ms and re-reads everything, and re-reads media properties at least every 3 s, so a lost event costs at most 250 ms (3 s for metadata with no event).
- Position = `Timeline.Position + (now - LastUpdatedTime)` while playing, clamped to `[0, end - start]`. An age outside 0..12 h (bogus `LastUpdatedTime`) is ignored. A new report whose position differs from the previous report's prediction by more than 1.5 s (same duration) is a `Seek`.
- Capture: `ActivateAudioInterfaceAsync("VAD\Process_Loopback")` with `INCLUDE_TARGET_PROCESS_TREE`, event-driven shared-mode loopback, float32 48 kHz stereo requested. Nothing is muted or rerouted. `SystemDefault` = classic loopback of the default render device (falls back to AUTOCONVERTPCM), game sound is mixed in.
- PID heuristic: AUMID -> exe names (`Spotify.exe` -> spotify.exe, `Chrome` -> chrome.exe, `MSEdge` -> msedge.exe, 16-hex hash -> firefox.exe, known Store apps by name, else `<label>.exe`), then among matching processes the tree root (parent not the same exe) with the most descendants. For browsers the whole browser tree is captured, so audio from every tab of that browser is included, not only the one SMTC reports.

## Observed on this PC (Windows 11 26200)
- Brave (Chromium): AUMID `Brave`, label "Brave". Without page metadata it reports title "A site is playing media", empty artist/album, `EndTime = 0` (no duration), but a 2.4 kB cover. Position advances by estimate from `LastUpdatedTime`. Status `Playing` even when the page produced digital silence; process loopback then delivers continuous zero packets (~100 packets/s).
- Process loopback by child PID of a rendered -50 dBFS 1 kHz tone: peak -50.0 dBFS, dominant 1000 Hz. An unrelated browser tree stays silent.
- Not observable here (no such app running): Spotify (known to update the timeline sparsely), Firefox (hash AUMID), Edge. Heuristics for them come from documentation and are untested.

## Limits
- Process loopback needs Windows 10 2004+. Rendering/capture of exclusive-mode streams is not possible.
- No clock timestamps are passed to `on_audio`; callbacks are paced by WASAPI (~10 ms packets), and stalls are not zero-filled.
- Closing a UWP/Store app's process tree needs a PID the heuristic may not find; then use `CaptureTarget::SystemDefault`.
- WinRT async calls are wrapped with a 4 s timeout; an unresponsive app delays the worker, not the callers.

## Test tool
`media-watch [--seconds N]`, `media-watch --capture <pid|name|system> --seconds N --out f.wav`, `media-watch --selftest`.
