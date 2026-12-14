# AirLink.exe (companion app): decision log

Written 2026-12-14. Spec: `HANDOFF.md` sections 3.1, 3.3, 5, 5a. Each decision: what, evidence, alternatives rejected, confidence.
After each part there is a short strict self-review and what it changed.

## Plan (before the work)
1. `airlink-proto` (types) and live access changes (`Access::edit_config`), password in the window.
2. Lifetime helper (`lifetime.rs`), shutdown gate, `--game-pid`, `--follow-game`.
3. Companion pieces: settings file, single instance, log file, tray, pipe server, firewall check, binaries.
4. Launcher and docs.
5. Added while working (user request): bridge heartbeat and auto-close.

---

## Part 1: password and access from the window

**Decision:** `Access` already reads its configuration under a lock on every request, including the Digest check (`server.rs` calls `access.password()` per request), so a changed password applies to the very next RTSP request with no restart. The only missing piece was a setter; added `Access::edit_config(|cfg| ...)` (changes, normalizes an empty password to none, saves atomically) and `Access::set_scrub_password` (keeps the password out of `airlink-config.json`).
**Evidence:** `access.rs` (`config`/`password` take the mutex, `decide`, `ask_user`); `server.rs::check_password`; unit test `live_edit_changes_password_and_mode_and_scrubs_the_file`; `control::tests::password_applies_live...`.
**Alternatives rejected:** restart the receiver on change (drops a playing session, slower); a second copy of the password in the server (two sources of truth).
**Confidence:** high.

**Decision:** The speaker password changes the mDNS TXT record (`pw=true/false`), so the advertisement **must** be re-published. `Controller` withdraws (goodbye) and publishes again on a worker thread, coalescing repeated changes. A name change takes the same path (HANDOFF 3.2 asks for goodbye then re-register).
**Evidence:** real run on this machine with the Windows backend: `raop-browse` (DnsServiceBrowse) showed `pw=false`, after `set password` over the pipe `pw=true`, after clearing `pw=false` again; the log shows withdraw + advertise each time. mdns-sd backend takes the same path (`Advert::withdraw` then `advertise`).
**Alternatives rejected:** leave the record alone (iOS would not ask for a password, or would ask when none is needed; the TXT flag is what makes iOS show the prompt); update the TXT in place (`DnsServiceRegister` has no update call, `DnsModifyServiceRegistration` is not wrapped and mdns-sd needs a new `register` anyway).
**Confidence:** high for the Windows backend (tested), medium for mdns-sd (same code path, not run to avoid opening UDP 5353 on the user's machine).

**Decision:** Where the password lives. The companion stores mode, password, name, follow, lyrics, `playout_ms` and ports in `settings.json`; `airlink-config.json` keeps the allow/block lists (and strategy, hold time), written by `Access`. `settings.json` wins at start. The access config is saved without the password while the companion runs. `airlink-debug` has no settings file and keeps using `airlink-config.json` for password and mode exactly as before; the window's password editor works there too (same `Controller`).
**Evidence:** `control::tests::password_applies_live_and_goes_to_settings_not_the_access_file`, `without_a_settings_file_the_access_config_keeps_the_password`; headless run printed no password in either log.
**Alternatives rejected:** one merged file (would mean moving the list editor and `AccessConfig` into settings and breaking `airlink-debug`); copy the password into both (two secrets on disk that drift apart).
**Confidence:** medium. Consequence: after the companion has saved a password, `airlink-debug` (which reads `airlink-config.json`) does not see it; documented in HANDOFF 3.1.

**Decision:** The password is never logged (not even its length). `Settings` implements `Debug` by hand (`<set>`), `set` over the pipe logs the key only, the access log lines never include it.
**Evidence:** test `debug_never_shows_the_password`; grep of the logs of the headless runs for the test password: 0 hits.
**Confidence:** high. Known exception: the developer tool `airlink-pipe-test` echoes what you typed, including `set password ...`, on its own console.

**Self-review of part 1 (fixes made):**
- A corrupt `settings.json` would have been overwritten by defaults on the next change, losing the live password. Now a read-modify-write that hits a corrupt file seeds mode, password and name from the live state (a `.bad` copy is kept). Test `a_corrupt_settings_file_does_not_lose_the_live_password`.
- `airlink-latency` wrote `{playout_ms}` only and would have erased the other keys: it now reads, changes, writes; unknown keys are preserved (`flatten`).
- The password buffer in the window is only filled from the live value, hidden unless "Show" is ticked.
- File writes on the UI thread are small and atomic; the mDNS work (up to ~1 s) is on a worker thread.

---

## Part 2: tied to the game

**Decision:** `lifetime.rs`: `watch_pid` opens the process with `SYNCHRONIZE` and waits on its handle plus a cancel event with `WaitForMultipleObjects` on a thread; `JobObject::kill_on_close` and `assign_pid` for the bridge; `run_with_deadline` for the 2 s rule.
**Evidence:** tests with a hidden child (`ping.exe -n N`, `CREATE_NO_WINDOW`, `cmd /c timeout` cannot be used: `timeout` refuses to run without a console input): watch fires after the child exits, cancel stops it, a dead pid is reported, and closing the job handle kills the child.
**Alternatives rejected:** polling `GetExitCodeProcess` (latency and CPU); `WaitForSingleObject` on the process only (cannot be cancelled); `RegisterWaitForSingleObject` (callback lifetime rules for no gain).
**Confidence:** high.

**Decision:** One `ExitGate` for every trigger (game ended, bridge lost, tray Quit, Ctrl+C, `--run-secs`): first request wins, the clean path (withdraw mDNS first, stop IPC, stop engine) runs on its own thread, and the process exits when it finishes or after 2 s.
**Evidence:** `runtime::tests` (clean exit, stalled clean path still exits at the deadline, runs once); headless runs: clean after 0.00 s; `quit_request_shuts_down_cleanly_within_two_seconds`.
**Alternatives rejected:** `process::exit` from each trigger (skips the mDNS goodbye: phones keep listing a dead speaker for minutes).
**Confidence:** high.

**Decision:** `--follow-game` polls `airlink_media::pid_for_exe("Cyberpunk2077.exe")` every second, then behaves like `--game-pid`; `--follow-timeout-secs N` (default never) exits if the game does not appear. `--game-pid` with a pid that does not exist exits at once.
**Evidence:** `runtime::tests::follow_game_*`; real binary runs (timeout 2 s: exit after ~2 s; `--game-pid` of a 3 s child: exit when it ended).
**Confidence:** high. Open: an elevated game may refuse `OpenProcess` from a normal AirLink; then only the bridge heartbeat and the job object (HANDOFF 3.1) apply (the failure is logged).

**Decision:** The bridge DLL must also use a Job Object with `KILL_ON_JOB_CLOSE` (documented in HANDOFF 3.1). It is the only mechanism that survives a hard crash of the game that also kills the watcher's parent chain.
**Alternatives rejected:** relying on the process watch alone.
**Confidence:** high.

**Self-review of part 2:** the watch thread closes both handles itself and `cancel` checks `done` first, so a cancel after exit cannot touch a closed handle; the callback runs outside any lock; `ExitGate::request` never blocks the caller (it was first written to run the clean path inline from the pipe thread; moved to its own thread).

---

## Part 3: the companion app

**Decision:** Crate name and file name. `[[bin]] name = "airlink"` (the requested build command is `--bin airlink`; cargo's `--bin` is case-sensitive). That yields `airlink.exe`. `AirLink.bat` copies it to `airlink\dist\AirLink.exe` and starts that, so the process and the file really are called `AirLink.exe` (NTFS is case-insensitive but keeps the case it was created with).
**Evidence:** cargo naming rules; `tasklist /fi "imagename eq AirLink.exe"` is case-insensitive, so the running check works for both.
**Alternatives rejected:** `name = "AirLink"` (breaks the build command; also changes every `--bin` reference); renaming inside `target\` (cargo's incremental state and hard links get confused).
**Confidence:** medium (cosmetic).

**Decision:** No console in release: `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`. Logs: `%APPDATA%\AirLink\logs\airlink-<UTC date>.log`, newest five kept (`runtime::rotate_logs`), panics are logged too.
**Evidence:** `runtime::tests::rotation_keeps_the_newest_five`; Rust's std ignores a missing stderr, so `eprintln!` inside dependencies does not panic.
**Confidence:** high.

**Decision:** One instance via the named mutex `Local\AirLink-Companion-Single-Instance`; a second start connects to the pipe, sends `{"t":"show"}`, exits.
**Evidence:** `runtime::tests::single_instance_second_acquire_is_refused`; real run: second start logged "asking it to show its window", the first logged `client #2 connected/disconnected`.
**Alternatives rejected:** a named event (second mechanism to maintain); `Global\` mutex (blocks other logon sessions).
**Confidence:** high.

**Decision:** Tray: `Shell_NotifyIconW` called directly through the `windows` crate (already a dependency, same version as `airlink-raop`/`airlink-media`), on a dedicated thread with its own message loop.
**Why not `tray-icon`:** it has no balloon/notification API (needed for approval requests), and it brings `muda` and image decoding; the direct code is about 300 lines and adds nothing to the binary. Licence of the `windows` crate: MIT OR Apache-2.0 (same as the rest of the tree).
**Evidence:** `shell.rs`; `cargo tree` shows no new crate for it; the tray thread is independent of egui, so approvals still pop a balloon and bring the window up while the window is hidden (a hidden egui window does not run its update loop).
**Alternatives rejected:** `tray-icon` + `notify-rust` (two crates, still two message loops); doing the tray on the egui thread (stops working when the window is hidden).
**Confidence:** medium: it compiles and the helper functions are tested, but I may not show a tray icon on the user's screen, so it is untested visually.

**Decision:** Window: closing hides it (`CancelClose` + `Visible(false)`); the tray shows it with `ShowWindow` + `SetForegroundWindow` on the window found by title and process id. Linked to the game, the window starts hidden; the first ever start and `--show` show it.
**Confidence:** medium (visual check needed). Risk: hidden eframe windows do not repaint; showing through Win32 produces a normal WM_PAINT, which is why the tray does not use egui commands.

**Decision:** Settings: one `settings.json` (serde_json), keys `receiver_name`, `password`, `mode`, `follow`, `lyrics_enabled`, `playout_ms`, `port`, `stream_port`, `version`; unknown keys preserved. Migration (version 0 to 1): mode and password imported from `airlink-config.json` once; lists untouched; the old `{ "playout_ms": N }` file loads as is. The window's follow and playout changes are saved by a 1 s sync thread (no UI changes needed); other changes save at once.
**Evidence:** `settings::tests`, `companion_headless::migration_ipc_commands_and_bridge_loss_shutdown`.
**Alternatives rejected:** TOML (not used elsewhere); editing the file from three places (read-modify-write under one lock in `Controller::update_settings`, so `airlink-latency` writes are not lost).
**Confidence:** high.

**Decision:** Protocol types in the new crate `airlink-proto` (serde and serde_json only, no OS dependency): `ServerMsg` and `ClientMsg` enums tagged by `t`, exactly the names and fields of HANDOFF section 5.
**Evidence:** `airlink-proto` tests parse the HANDOFF examples verbatim.
**Confidence:** high.

**Decision:** Pipe server: overlapped I/O (a pending synchronous read would block a write on the same handle: classic deadlock), a reader per client plus a writer thread behind a bounded queue (256 lines; an overflowing client is dropped), lines capped at 64 KiB, at most 8 clients, bad-line limit of 20 per client. Security: `D:P(A;;GA;;;<current user SID>)`, `PIPE_REJECT_REMOTE_CLIENTS`, `FILE_FLAG_FIRST_PIPE_INSTANCE`.
**Evidence:** `pipe::tests` (descriptor has exactly one ACE for the user's SID, duplicate pipe name refused, reads and writes in parallel, EOF, stop), `ipc::tests`.
**Alternatives rejected:** `interprocess`/tokio (large, async runtime for one pipe); `PIPE_NOWAIT` (deprecated).
**Confidence:** high for behavior; medium for the ACL (verified as a string and by connecting as the same user; connecting as another user was not tested).

**Decision:** Firewall: read only. The inbound rules and the Private profile switch are read from the registry (`...\SharedAccess\Parameters\FirewallPolicy`), readable without admin and independent of the display language (unlike `netsh` output). If no allow rule matches the exe or the TCP port on the Private profile (or a block rule matches), the window and a tray balloon show the exact `New-NetFirewallRule` command and the Windows Security path. Nothing is changed.
**Evidence:** `firewall::tests` (rule parsing: profiles, protocol, ports and ranges, block beats allow, disabled and outbound ignored); the real registry read works on this machine without admin.
**Alternatives rejected:** adding rules at first start (needs admin; the user ruled out silent changes); COM `INetFwPolicy2` (more code for the same data); `netsh` (localized output, spawns a process).
**Confidence:** medium: group-policy rules, third-party firewalls and a different active profile are not seen, so the text says "may be blocking".

**Decision:** `airlink-pipe-test`: connects, prints every line, sends commands given with `--send` or typed on stdin; `--ping` makes it a fake bridge.
**Confidence:** high.

**Self-review of part 3 (fixes made):**
- Tray: `TrackPopupMenu` runs a nested message loop while the thread-local state is borrowed; the timer handler used `borrow_mut` and would have panicked inside an `extern "system"` function. All handlers now use `try_borrow(_mut)`.
- Pipe: a client that connects and leaves before `ConnectNamedPipe` is looked at gives `ERROR_NO_DATA`; that is now skipped instead of logged as an accept failure.
- Pipe `close()` is cooperative (reads poll every 100 ms): handles stay open as long as another thread holds the `Arc`; the tests had to ask the reader thread to stop to simulate a real disconnect.
- Lists and covers are bounded (500 entries, two cover files); the publisher drops closed approvals.
- Passwords: see part 1.
- Shutdown race: `closed` is set before the advertisement is taken, and a late `republish` thread sees it and returns; pump and sync threads stop on the shared flag.
- Known leftover: the access config and the settings file are written from several threads, each atomically (temp file and rename) but not coordinated with each other; they hold different keys.

---

## Part 5: bridge heartbeat and auto-close (user request during the work)

**Decision:** The bridge sends `{"t":"ping"}` about every 1 s (optionally `{"t":"hello","ver":1,"pid":N}` first); AirLink answers `{"t":"pong"}`. A client that pings or says hello is the bridge; other clients never affect AirLink's life. `BridgeMonitor` is a pure state machine with an injected clock: status NotYet, Connected(pid), Lost; `should_exit` once lost for the reconnect period. Constants `SILENCE` and `RECONNECT` are 3 s each (tests pass shorter ones). `--no-bridge-exit` disables the exit and keeps the status. It never fires before a bridge connected once; `--game-pid` / `--follow-game` stay as the other mechanism; both go through the same gate.
**Evidence:** `bridge::tests` (7), `ipc::tests` with a fake bridge on the real pipe under a unique name: disconnect leads to shutdown after the grace period, a reconnect inside it cancels it, silence while still connected triggers it, `--no-bridge-exit` keeps it alive, and one test with the real 3 s constants (not before 2.5 s, between 2.9 and 4.5 s); `companion_headless` end to end; real binary run: bridge lost, `shutdown: clean after 0.00 s`.
**Alternatives rejected:** the pipe disconnect alone as the signal (a frozen game keeps the pipe open); a heartbeat from AirLink to the bridge (the bridge is the one that knows the game is alive); counting any client as a bridge (a debug client closing would kill AirLink).
**Confidence:** high. Note the total time after the bridge falls silent is up to 6 s (3 s silence + 3 s reconnect); after a pipe disconnect it is 3 s.

**Self-review:** the monitor takes its timestamps when messages are read, not when they arrive on the wire; a stalled reader thread would count as silence, which is the safe direction. The watcher polls every 50 ms and fires once.
