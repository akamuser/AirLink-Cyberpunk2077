# AirLink CET mod: decisions

Format: decision, evidence, alternatives rejected, confidence. "Installed" = files under
`D:\SteamLibrary\steamapps\common\Cyberpunk 2077\bin\x64\plugins\cyber_engine_tweaks\` (read only).
Wiki = https://wiki.redmodding.org/cyber-engine-tweaks/ (the scripting pages are marked "Deprecated"
there; they still describe the API this CET 1.39 build uses).

## 1. JSON: use CET's `json` global, bundled rxi copy as fallback
- Evidence: `scripts\json\json.lua` + LICENSE (rxi, MIT, 0.1.2) ships in the CET folder; installed
  RadioExt calls `json.encode` / `json.decode` with no require or definition
  (`mods\radioExt\modules\utils\config.lua`).
- `init.lua` reads the `json` global (inside pcall; CET's sandbox has no `_G`, which crashed the mod on 2026-12-14) if it has `decode`, else `require("airlink_json")` (an unmodified copy of rxi's file, licence header kept). The tests always use the bundled copy.
- Rejected: bundling only (diverges from the shared lib, no gain); relying on the global only (breaks if CET stops providing it).
- Confidence: high that the global exists (it is used in production by RadioExt); the fallback covers the rest.

## 2. Hotkeys: `registerInput`, not `registerHotkey`
- Evidence: Wiki `cet-functions-deprecated/hotkeys-deprecated/registerhotkey-deprecated.md`: a hotkey
  "won't fire while the player holds down a game keybind (e.g. W)" and recommends inputs;
  `.../registerinput-deprecated.md`: inputs get press and release, callback runs twice unless you check the argument.
- All actions run on press only (`down == true`). Must be called at root level of init.lua (done).
- Rejected: `registerHotkey` (silent while driving, which is the main use). Confidence: high.
- CET cannot preassign keys, so the README tells players to bind F7 (or any key) in the Bindings tab.

## 3. HUD visible without the overlay: draw in `onDraw`, NoInputs window
- Evidence: Wiki `events-deprecated/ondraw-deprecated.md` ("every frame"; its sprint example draws a
  notification window while the overlay is closed, no overlay-open check); ImGui only gets input while the overlay is open.
- The lyrics window is `NoTitleBar|NoResize|NoMove|NoScrollbar|NoCollapse|NoSavedSettings|NoInputs|NoFocusOnAppearing|NoNav|AlwaysAutoResize` with bg alpha 0.30, anchored bottom-centre at 74 % of the screen height (user-adjustable 30..95 %), above the vanilla subtitles.
- Confidence: medium-high. Not verified in game (see "check in game" in the report).

## 4. Menu: pinned by hotkey, clickable only with the overlay open
- Reason: a window cannot take mouse clicks while the overlay is closed, so a "menu without the overlay" can only be read-only.
  Design: window visible when the overlay is open (convention; closing its X hides it until the overlay is opened again) or when pinned by "AirLink menu". Without the overlay it is drawn with `NoInputs` and read-only; every action also has its own input binding.
- Rejected: a menu driven only by hotkeys (no discoverability), a custom cursor (needs game-side hooks, out of scope for a CET-only edition).
- Confidence: medium (the input rule is from CET behaviour known from other mods, not from a doc page).

## 5. Atomic writes: not possible from Lua, so one write call
- Evidence: Windows `rename()` fails when the destination exists
  (https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/rename-wrename), so temp+`os.rename` cannot replace `game.json`; removing first would add a window where it is missing.
- `game.json` is rewritten in a single `f:write` of ~80 bytes; AirLink keeps the last good value on a bad or missing read (HANDOFF 5b part 2). `state.json` is only read, never written, by Lua.
- Files are opened in binary modes (`"ab"`, `"wb"`): in text mode Windows would write `\r\n`. A trailing `\r` would still parse (the Rust side trims), but exact `\n` is what the spec asks for.
- Confidence: high.

## 6. game.json volumes are 0..100, not 0..1
- The task text said "normalise to 0..1". The Rust contract (`airlink-proto::GameState`, `fileipc.rs`) is 0..100 and clamps there, so 0..1 would arrive as 1 % volume. Kept 0..100 (the game vars are integers 0..100). One place to change: `core.encode_game`.
- Paths: `Game.GetSettingsSystem():GetVar("/audio/volume", "MasterVolume"):GetValue()` and `"CarRadioVolume"` (also `RadioportVolume` for the on-foot pocket radio, not used). Evidence: installed RadioExt `modules\utils\audioEngine.lua` reads `/audio/volume/CarRadioVolume` and `/audio/volume/RadioportVolume` with `GameSettings.Get`, which splits the path into group + name and calls `GetVar(group, name):GetValue()` (`modules\utils\GameSettings.lua`). `MasterVolume` follows the same group (game settings tree "/audio/volume"); not found in an installed mod, so confidence medium (high for CarRadioVolume).

## 7. In-vehicle and vanilla radio
- `Game.GetMountedVehicle(Game.GetPlayer())` (RadioExt uses the global form `GetMountedVehicle(GetPlayer())`, `modules\vehicle\radioManagerV.lua`). Null results are falsy. Confidence: high.
- Radio off: `vehicle:ToggleRadioReceiver(false)` (RadioExt `observersV.lua` line ~175). `vehicle:IsRadioReceiverActive()` is used to notice the player switching the vanilla radio on again; it is only trusted after it has once returned false while tuned, so a wrong answer cannot untune at once. The API name `IsRadioReceiverActive` comes from the task text and redscript, not from an installed mod: confidence medium; all calls are pcall-wrapped.
- Rejected: hooking `VehicleComponent::OnRadioToggleEvent` with `Override` (RadioExt does; a second Override on the same function from another mod is fragile). Left for later as the handoff says.

## 8. Pause detection
- `Game.GetSystemRequestsHandler():IsGamePaused()` hides the HUD in the pause menu. Not seen in an installed mod: confidence low. Wrapped; on the first error the check is disabled for the session. Harmless if wrong.

## 9. ImGui calls
- Used: `Begin`, `End`, `SetNextWindowPos` (with pivot, fallback by measured width if that overload is missing), `SetNextWindowBgAlpha`, `SetWindowFontScale`, `CalcTextSize`, `TextColored`, `Text`, `TextWrapped`, `Button`, `Checkbox`, `RadioButton`, `SliderFloat`, `InputText`, `SameLine`, `NewLine`, `Separator`, `SetCursorPosX`, `GetWindowWidth`, `GetDisplaySize`. Wiki sprint example confirms Begin/Text; the rest are standard CET ImGui bindings. Return shapes (`Checkbox` -> value, pressed; `SliderFloat` -> value, used; `InputText` -> text, changed) are handled defensively. Medium confidence; every window body runs under pcall and `End` always runs, so a wrong call is logged once and cannot unbalance ImGui.

## 10. Staleness and timing
- `state.json` is read every 100 ms from `onUpdate` (delta accumulated, not wall time). AirLink counts as gone when no new `seq`/`t_ms` arrived for 3 s (local clock), or `t_ms` is older than 4 s by `os.time()` (1 s resolution, hence the extra second); the second rule catches a file left behind by a crash. 3 reads in a row with no file drop the state at once.
- Position is extrapolated from the local receive time (the song clock itself is AirLink's; Lua only shows it in the menu). The lyric lines come already chosen by AirLink.
- Commands are not queued while AirLink looks dead (a file nobody reads would replay old answers later). `tuned` still goes into `game.json`.

## 11. "AirLink" in the game's vehicle-radio list (`airlink_radio.lua`)
- Decision: add a real station record and wrap the list/selection functions; keep the hotkey (both drive the same `set_tuned`). Pocket radio: done in section 13.
- Evidence (installed RadioExt, read only, `mods\radioExt\`; licence in `init.lua` lines 1-8: no re-upload, credit or ask before using its code, no competing fork). Nothing is copied; the technique and function names are what is taken from it, with credit here:
  - Station record: `modules\radioStation.lua` `setupRecord` (lines 57-81): `TweakDB:CloneRecord("RadioStation.X", "RadioStation.Pop")`, `SetFlat` for `.displayName`, `.icon` (a `UIIcon.*` record), `.index`, then `CName.add(name)`. Index = vanilla count + n (`modules\radioManager.lua` 157-171, `RadioStationDataProvider.GetStationsCount()`).
  - List: `modules\vehicle\observersV.lua` 54-88: `Override("VehiclesManagerDataHelper", "GetRadioStations;GameObject", ...)`; items are `RadioListItemData.new({ record = TweakDBInterface.GetRadioStationRecord(name) })`; index 1 is "No Station"; sorted by the number in the localized display name (`GetLocalizedText(record:DisplayName())`, first or last word, unknown = 0).
  - Selection: 140-162: `Override("VehicleRadioPopupGameController", "Activate", ...)`, item via `this.selectedItem:GetStationData().record`; for its own station it does not call `wrapped`, otherwise it turns its radio off and calls `wrapped()`.
  - "Playing" UI: 218-233 `ObserveAfter(VehicleRadioPopupGameController, SetupData)` sets `this.startupIndex` / `this.currentRadioId`; 236-248 `ObserveAfter(RadioStationListItemController, UpdateEquializer)` uses `this.equilizerIcon:SetVisible` / `this.codeTLicon`; 251-260 `SetTrackName` uses `this.trackName:SetText`.
  - Off / cycle: 165-196 `OnRadioToggleEvent` (Override), 263-266 `VehicleObject::NextRadioReceiverStation` (Observe). Leaving the vehicle: AirLink's own `settle_tuned` (poll), not RadioExt's `PocketRadio::HandleVehicleUnmounted`.
- Frequency 108.0 (sort key only; the name shown is just "AirLink"): vanilla stations are 87.9..107.5 (99.9 Impulse), RadioExt's template is 69.9, so 108.0 collides with none and sorts last. Because the shown name has no number, RadioExt's own re-sort (unknown number = 0) puts AirLink right after "No Station" when RadioExt's list override is the outer one; cosmetic only. Our own insertion keeps the order the game (or RadioExt, if inner) returned and only inserts before the first higher number.
- Record `RadioStation.AirLinkCET` (RadioExt would call a folder named "AirLink" `RadioStation.AirLink_custom`; the user's RadioExt folder `radios\AirLink` is a leftover template). Index = vanilla count + 100: beyond RadioExt's count + 0..n, and the game never sees it because `Activate` is not forwarded. Icon `UIIcon.RadioHipHop`: the vanilla record RadioExt uses for its "default" icon.
- Matching a picked row uses `record:Index()`, not the name (names can be localized).
- Coexistence: RadioExt's CET part returns from `onInit` when its RED4ext part is missing (`init.lua` 35-38), so on this PC it installs no hooks at all. If it does run, both of its overrides (`GetRadioStations`, `Activate`) always call `wrapped` for things that are not theirs, and so do ours, so the order is irrelevant if CET chains overrides. The tests run both registration orders with a stand-in of RadioExt's two overrides. Our other hooks are `Observe`/`ObserveAfter` (stack without conflict). RadioExt's `UpdateEquializer` observer would hide the equalizer on our row while one of ITS stations plays (we are not tuned then anyway).
- Failure handling: every hook is installed alone under pcall and every callback body runs under pcall; `Activate` falls back to `wrapped()` when our code errors (so vanilla selection can never be blocked by a bug). A missing function is logged once and listed in the menu.
- Radio toggle key while tuned: observer before (un-tune) and after (switch the vanilla radio off again, since vanilla would turn it on). Rejected: a second `Override` of `OnRadioToggleEvent` (RadioExt overrides it too).
- Rejected alternatives: a station via redscript/RED4ext (not available on 2.51, the reason for the CET-only edition); a custom ink atlas icon (the task says vanilla `UIIcon`); setting `VehicleComponent.radioState` / the `VehRadioState` blackboard as RadioExt does (it would make the game believe a vanilla radio plays; our poll uses `IsRadioReceiverActive`); the pocket radio (needs `PocketRadio` overrides and AirLink gates on `in_vehicle`, not cheap).
- Confidence: `GetRadioStations;GameObject`, `Activate`, `SetupData`, `UpdateEquializer`, `SetTrackName`, `OnRadioToggleEvent`, `NextRadioReceiverStation`, the TweakDB calls and `record:Index()`: high that they exist and work on the 2.x builds RadioExt targets (it uses them in production), medium on 2.51 (not run in game; RadioExt's CET part is not running here). `PrevRadioReceiverStation`: name guessed by symmetry, low (a miss is only logged). "Observe before + ObserveAfter swallows the toggle key": medium-low. Override chaining order in CET: medium (tests cover both orders). Whether the row's TweakDB `displayName` string shows as "AirLink": medium-high (RadioExt does the same with a plain string).

## 12. Update 2026-12-14: native subtitles, auto-connect, "playing" state, 404.0 name, custom icon
Sources: RadioExt (read only, same licence note as section 11; ideas credited, nothing copied): `modules/vehicle/observersV.lua` (`QuickSlotsManager::SendRadioEvent` override, `PocketRadio::HandleVehicleRadioStationChanged` override, `EnteringEvents::OnEnter` re-assert, `TryShowVehicleRadioNotification` HUD widget, blackboard writes), `modules/radioStation.lua` `setupRecord` (custom UIIcon: clone `UIIcon.ICEMinor`, flats `atlasResourcePath` / `atlasPartName`).

**Subtitles (native).**
- Path: `Game.GetBlackboardSystem():Get(GetAllBlackboardDefs().UIGameData):SetVariant(UIGameData.ShowDialogLine, ToVariant({line}, "array:scnDialogLineData"), true)`; `HideDialogLine` with the same line data hides it. A line is a `scnDialogLineData`: `id` (CRUID), `text`, `type`, `speakerName`, `duration`, `isPersistent`, `speaker`. Field names and the `scnDialogLineType` values (Regular 1, Radio 5, OwnerlessRegular 10, ...) are from the RED4ext.SDK reflection dump (`include/RED4ext/Scripting/Natives/Generated/scn/DialogLineData.hpp`, `DialogLineType.hpp`, github.com/WopsS/RED4ext.SDK). `ToVariant(value, "type name")` with a Lua table is CET's own API (`src/reverse/RTTIMapper.cpp`, github.com/maximegmd/CyberEngineTweaks). The names `UIGameData.ShowDialogLine/HideDialogLine` and "array of lines" come from the task text and from memory of the game's subtitle controller; **no game scripts or example mod were readable offline, so the blackboard path is unverified.** The game's "radio song subtitles" feature could not be found either (searches found nothing), so the generic dialogue-line path is used. Type `OwnerlessRegular` (a line with no speaker object); one constant (`airlink_subs.lua` `LINE_TYPE`) to change if the game filters it.
- Behaviour: the line is sent when the lyric `cur` changes (hide old, show new), hidden when it ends (gate closes, blank, paused, out of the game, shutdown). Speaker = artist, else "AirLink". Duration 60 s is only a safety expiry.
- Setting `subtitles` = game / overlay / off (default game, `prefs.json`). Any error from the native call sets a flag and the ImGui HUD takes over for the session (logged once); picking "Game" again in the menu retries. A call that raises nothing but draws nothing cannot be detected: the user switches to Overlay.
- Rejected: hooking `SubtitlesGameController` directly (needs the widget instance), injecting through redscript (not available).

**Auto-connect.** Entering a vehicle (also loading a save inside one) arms a pending connect that fires 1.2 s later if "Start on AirLink" (default on) or "last station was AirLink" is set and AirLink.exe is alive; if not alive it retries on every 250 ms poll, silently. A player choice (vanilla station, radio key, next/prev key, hotkey off, switching the vanilla radio on later) clears `last_airlink` and blocks auto-connect for the rest of that ride. Leaving the vehicle or quitting is not a choice, so `last_airlink` survives (`prefs.json`). For 4 s after tuning, a vanilla radio that comes back on (the game's own vehicle start-up) is switched off again instead of being read as the player's choice.

**"Playing" state (equalizer).** Following RadioExt: selecting (or auto-selecting) AirLink calls `GetPlayer():GetQuickSlotsManager():SendRadioEvent(true, true, ourIndex)`. Our `Override` of `QuickSlotsManager::SendRadioEvent` catches our index and does not call the game: like RadioExt it queues `VehicleRadioEvent{toggle=false,setStation=false,station=-1}` to the vehicle, i.e. the vehicle receiver goes OFF. That is the evidence for "no vanilla audio": our index (vanilla count + 100) names no vanilla station and the game never receives it, and the receiver is explicitly disabled (RadioExt does the same for its custom indexes). Then, as RadioExt does (`VehicleComponent.radioState = true`, blackboard `VehRadioState` true, `VehRadioStationName` = name, queue `VehicleRadioSongChanged`), the game is told the radio is on with our station; repeated at 150 ms and 600 ms. So the list row (our `UpdateEquializer` observer, kept), the HUD widget (ObserveAfter `VehicleSummonWidgetGameController::TryShowVehicleRadioNotification`, after RadioExt) and the equalizer show it. Un-tuning from the list lets the game's own `Activate` run for the vanilla pick; the other un-tune paths clear the blackboard flag and `radioState`. For the radio key, the game flips its own state (radioState is true, so it turns off), we only clear the blackboard flag, then switch the vanilla radio off again only if it is still active.
- `PocketRadio::HandleVehicleRadioStationChanged` is overridden: while AirLink is tuned, or about to be (Start on AirLink / last station, in a vehicle, not suppressed), the event is not passed on, so entering a vehicle cannot jump back to a vanilla station. RadioExt rewrites the event's index instead; skipping avoids handing the pocket radio an index it cannot play. Whether the engine's event also changes the vehicle radio itself is unknown.
- Self-toggle protection stays for every call of ours that can raise `OnRadioToggleEvent` (ToggleRadioReceiver(false), the vehicle disable event): 1 s window in which the list hooks ignore the event. Tests make the stub raise the observers on both paths and assert no un-tune loop.
- Not done: `VehicleObject::GetCurrentRadioIndex` / `WasRadioReceiverPlaying` overrides (on-foot hand-over), pocket radio audio. If RadioExt's own CET part ever runs and is the outer `SendRadioEvent` override, it would treat our index (>= its first custom index) as its own station; not tested against a real RadioExt.

**Name and sort.** Station name "404.0 AirLink", sort frequency 404.0 (last). Vanilla names carry the number as a word ("99.9 Impulse"); the game's list and RadioExt's parser read the first or last word, comma allowed (`observersV.lua` GetRadioStations; our `parse_fm`). Replaces section 11's "108.0, name without number".

**Custom icon.** Contract with the art tool: inkatlas `base\gameplay\gui\airlink\airlink_icon.inkatlas`, part `airlink`. Lua creates `UIIcon.AirLinkStation` (clone `UIIcon.ICEMinor`, set `atlasResourcePath`, `atlasPartName`, checked with `GetUIIconRecord`), and points the station's `.icon` at it. Detection: `Game.GetResourceDepot():ResourceExists(atlas)` is tried (guess, unverified); `false` means vanilla `UIIcon.RadioHipHop`; an error or non-boolean counts as "unknown" and uses the custom icon (the installer ships both). A failing record creation keeps the vanilla icon and the station. `prefs.custom_icon` (menu checkbox) switches live by re-setting the flat.

## 13. Update 2026-12-14 (Part 4d): pocket radio, game 2.51 scripts, Radio subtitles
Sources: RadioExt (read only, same licence note; ideas credited, nothing copied): `modules\vehicle\observersV.lua` (`QuickSlotsManager::SendRadioEvent` override lines 91-113: for a custom index it queues a `VehicleRadioEvent` on the player when not mounted, "goes to PocketRadio::HandleVehicleRadioEvent"; `VehicleObject::WasRadioReceiverPlaying` / `GetCurrentRadioIndex` overrides 116-137 "used by PocketRadio when exiting a car"; `PocketRadio::HandleVehicleRadioStationChanged` 199-206 rewrites `evt.radioIndex`; `PocketRadio::IsActive` 209; observers `PocketRadio::TurnOn` 287-300 / `TurnOff` 302-310 / `HandleVehicleUnmounted` 346-357; its cycle handler 269-284) and `modules\utils\audioEngine.lua` 9-20 (`/audio/volume/RadioportVolume` on foot, `CarRadioVolume` mounted). RadioExt has no separate "pocket radio module": the pocket radio is handled inside `observersV.lua`. The physical-radio code (`observersP.lua`, class `Radio`/`RadioControllerPS`) is a different thing (world radios) and was not used.
The 2.51 scripts used below are the orchestrator's decompile of `final.redscripts` (`scripts251/all.reds`, line numbers refer to it; "verified" = read there).

**Verified in the 2.51 scripts**
- `PocketRadio` L256519: fields `m_station m_selectedStation m_toggledStation m_isOn m_settings`; `TurnOn(playSFX: Bool)` L256609 (private, sets `m_isOn` unless `ShouldIgnoreEvents()`), `TurnOff(playSFX: Bool)` L256649 (sets `m_isOn=false` and `m_station=-1`), `HandleVehicleRadioEvent(VehicleRadioEvent)` L256828 (`if evt.setStation || !evt.toggle`: sets `m_station = m_selectedStation = evt.station`, `TurnOn(false)` when station != -1 else `TurnOff(false)`; **`toggle` alone does not switch it on, the station does**), `HandleRadioToggleEvent` L256845 (radio key on foot: cycles or toggles; a resume calls `TurnOn(true)` with the remembered `m_toggledStation`), `HandleVehicleRadioStationChanged(VehicleRadioStationChanged)` L256874 (only when `evt.isActive`: `m_station = evt.radioIndex`, `TurnOn(false)`), `HandleVehicleUnmounted(vehicle)` L256889 (only when "sync to car radio" is on: `WasRadioReceiverPlaying()` -> `m_station = GetCurrentRadioIndex()` and `TurnOn(true)`, else `TurnOff(true)`; with sync off the pocket radio is left alone), `HandleVehicleMounted` L256883. The player forwards `OnVehicleRadioEvent`, `OnVehicleRadioStationChanged`, `OnRadioToggleEvent` to it (L55480-55488); `PlayerPuppet.GetPocketRadio()` L48857.
- **The game stops the pocket radio by itself** through `HandleRestriction` (status effects `InDaClub`, `BlockFastTravel`, `VehicleScene`, `VehicleBlockPocketRadio`, `PhoneCall`, `PhoneNoTexting`, `PhoneNoCalling`, `FastForward`; L256743 `OnStatusEffectApplied`) -> `TurnOff(true)`, and in the metro (`MetroRide`) `TurnOff(false)`. It comes back with `HandleRestrictionStateChanged` -> `TurnOn(true)` with the remembered `m_selectedStation` (our index), so AirLink resumes by itself through the TurnOn observer. Combat is not among the restrictions in 2.51.
- Volume: `PocketRadio.IsMutedByVolumeSetting` L256576 reads `/audio/volume` `RadioportVolume` (ConfigVarInt); `VehicleRadioPopupGameController.GetVolumeSettingVarName` L437634 returns `CarRadioVolume` with a vehicle, `RadioportVolume` on foot. So the pocket radio's own slider is `RadioportVolume`: **high confidence**.
- The station list is the same popup on foot: `TrySpawnPocketRadioPopup` L397976 calls `SpawnVehicleRadioPopup` (`vehicles_radio.inkwidget`), so `VehicleRadioPopupGameController` (L437613) and `VehiclesManagerDataHelper.GetRadioStations` (L434579) serve both. `Activate` L437831: `m_record.Index() == -1` is "No Station" -> `SendRadioEvent(false,false,-1)`; otherwise `SendRadioEvent(true,true,record.Index())`. `QuickSlotsManager.SendRadioEvent` L251921 maps the UI index (`GetRadioStationByUIIndex`), queues the `VehicleRadioEvent` on the vehicle if `m_IsPlayerInCar` and **always on the player** (the pocket radio). `UpdateEquializer` L437923 compares `m_currentRadioStationId` with `m_stationData.m_record.Index()`.
- Unknown index is silent: `TurnOn` does `AudioSwitch("radio_port_station", GetStationNameByIndex(m_station))`, and the name lookup for an index outside the enum falls to `station_none` (L213511, the `switch` default returns `n"station_none"`): **verified for the script side; the engine side of `AudioSwitch` was not seen**.
- `VehicleObject.NextRadioReceiverStation` is `native` (L72385) and **`PrevRadioReceiverStation` does not exist in 2.51** (RadioExt's list had it; our hook for it is removed). CET observers on native functions may not fire, so the cycle-key hook stays guarded but the poll (vanilla receiver active again while tuned = the player chose another station) is the real detector. `WasRadioReceiverPlaying` L72441 and `GetCurrentRadioIndex` L72443 are native too: whether an `Override` of them reaches the engine's own call from `HandleVehicleUnmounted` (a script call into a native function) is **medium** confidence; hence the poll hand-over below does not depend on them.

**Design**
- Select on foot: the existing `Activate` hook (`host.select()`) now works without a vehicle; `QuickSlotsManager::SendRadioEvent` override, for our index: in a vehicle as before, on foot it queues `VehicleRadioEvent{toggle,setStation,station=our index}` on the player (RadioExt's way), which `HandleVehicleRadioEvent` turns into `m_station = our index` + `TurnOn`. The index names no vanilla station, so the vanilla pocket music is silent. If the engine ignores the event (not seen in the scripts), 300 ms later `engage_pocket` sets `selectedStation`/`station` and calls `TurnOn(true)` directly (as RadioExt's cycle handler does).
- Following the pocket radio: `ObserveAfter PocketRadio::TurnOn` and `TurnOff` call `pocket_sync(isOn, station)`; the 250 ms poll calls it too (so a missing observer still works). Rules: AirLink tuned on foot and pocket off -> un-tune (not a user choice: `last_airlink` stays); another station after our index was seen -> un-tune as a user choice (and no auto-connect for this stretch); our station on while not tuned (the radio key resumed it) -> tune again passively. Everything is ignored for 1 s after our own call (self-toggle window, as in the vehicle) and 1.5 s after tuning; "never un-tune on our own actions". A passive un-tune (the game already did the change) never calls the pocket radio again.
- Vehicle to foot: poll sees `in_vehicle` fall while tuned: `game.pocket` false, a 2.5 s hand-over window. `core.settle` decides: pocket radio on -> confirm (`pocket = true`; if its station is not ours, `engage_pocket` puts it on our index); off after the window, or no pocket API -> un-tune quietly. The `WasRadioReceiverPlaying` / `GetCurrentRadioIndex` overrides (RadioExt's) make the game itself hand our index over when it can. Foot to vehicle: the vehicle logic again (`engage`: receiver off, blackboard declared), no new command, the pocket flag drops.
- `PocketRadio::HandleVehicleRadioStationChanged` (revisited): 4c skipped it while tuned; now it is passed on with `evt.radioIndex` rewritten to our index (what RadioExt does), because the pocket radio can hold our station now and the event only matters when `isActive` (it is false while our car receiver is off). Scripts verified: L256874.
- Auto-connect on foot: pocket switched on (or a save loaded with it on) and "Start on AirLink" or last station AirLink -> after 0.6 s `set_tuned(true)`; quiet retry until AirLink.exe is alive; a vanilla pick on the pocket radio (user choice) blocks it until the next vehicle enter/exit; leaving a vehicle carries the vehicle's own suppression over.
- `game.json`: new field `pocket` (bool, `tuned && !in_vehicle`, confirmed). Chosen over redefining `tuned`/`in_vehicle` because old files keep their meaning (serde default false), the Rust gate stays one readable line `tuned && (in_vehicle || pocket)`, and logs show which route plays. `radio_volume` is redefined as "the volume of the radio in use" (CarRadioVolume in a vehicle, RadioportVolume on foot): the Lua side already reads the game's settings, so no second field and no Rust change for the volume.
- Hotkey on foot: works when the pocket radio is on; off switches the pocket radio off.

**Field names (`m_` prefix).** The 2.51 scripts name fields `m_selectedItem`, `m_isOn`, ... RadioExt (works in production) reads them without the prefix, and which spelling CET's lookup takes is not known here. `airlink_radio.lua` `M.field` / `M.set_field` try the plain name then `m_` + name (each under pcall; writes go to the spelling that reads back non-nil). Used for every script field (`selectedItem`, `record`, `stationData`, `equilizerIcon`, `codeTLicon`, `dataSource`, `startupIndex`, `currentRadioId`, `trackName`, `Player`, `PlayerVehicleID`, `radioState`, `rootWidget`, `subText`, `radioStationName`, `isOn`, `station`, `selectedStation`). Native struct/class fields (`VehicleRadioEvent`, `VehicleRadioStationChanged.radioIndex`, `scnDialogLineData`) have no prefix. The tests give some stub objects only `m_` names (pocket radio, popup, list controller) and others only plain names.

**Subtitles (2.51 scripts).** The subtitle controller (L293926..) draws a `ShowDialogLine` line only if `ShouldDisplayLine`; `ShowDialogLines` L294111 skips `Radio` lines unless `m_isRadioSubtitleEnabled`, the game's own "Radio" switch (`ConfigVarBool` "Radio", `UpdateRadioSubsVisibilitySetting` L294251; group `/accessibility/subtitles`, from the 2.51 `r6\config\settings\options.json`; unreadable = "unknown", never "off"). **A `GetVar` on a group that does not exist is a fatal engine assert in 2.51** ("Could not find group '' in in game config system"): the first build guessed `/interface/subtitles` and crashed the game at load. Every settings read must use a (group, var) pair from options.json; the test stub now errors on any other pair. `IsMainDialogLine` L294460: a Radio line whose `speaker` is the player's current vehicle is main; `OwnerlessRegular` is always main and follows the dialogue ("Cinematic") setting. The ambient controller (L464265) draws Radio lines only for a non-vehicle, non-player speaker in range, so there is no way to show a pocket-radio Radio line without a world speaker. So: in a vehicle `type = Radio`, `speaker = the mounted vehicle`, `speakerName = artist`; on foot `OwnerlessRegular` (unchanged). A change of context re-sends the line. The menu says "Radio subtitles are off in the game settings" (or "Dialogue subtitles...") when the var reads false; "game" mode does not fall back to the overlay silently (only on an error); "overlay" is always selectable.

**Confidence.** High: the script-side facts above (read), `RadioportVolume`, `SendRadioEvent` mapping. Medium: that CET `Override` of `QuickSlotsManager::SendRadioEvent` still sees the call from the (script) popup `Activate` (it did for RadioExt on earlier builds); `TurnOn`/`TurnOff` observers on private script functions; overriding native `WasRadioReceiverPlaying`/`GetCurrentRadioIndex`; that the engine's `AudioSwitch` with `station_none` is silent. Low: that the pocket radio's own track/station-name UI copes with an index outside the station list (`GetStationName` L256952 uses `GetRadioStationLocalizedName(m_station)`: may show an empty name for AirLink on the pocket HUD). Not tested in game.

## 14. Update 2026-12-14: subtitle fixes (2 lines, hide by id, radio style on foot, only while playing)

What the user saw in game: lines piled up, lyrics went on after the radio was switched off, the on-foot
speaker name was red (a person talking) while in a vehicle it was blue (radio), and lines came in late.

Script facts (2.51 decompile, `BaseSubtitlesGameController`, around L294000..294480 and L455894):
- `OnHideDialogLine` reads `FromVariant<[CRUID]>`: line ids. We sent `array<scnDialogLineData>`, so no line
  was ever removed. There is no script timer that removes a line (`duration` only drives the Kiroshi
  animation), so every line stayed up.
- `RemoveLine(id)` only compares the FIRST entry of `m_lineMap` (an `if`, not a loop): hides work oldest
  first. We hide all our ids in one `HideDialogLine` write, oldest first. A delayed listener may only see
  the last write of a frame, so one write per frame.
- `HideDialogLineByData` removes every line without an owner (or with the same speaker): last resort only.
- `SetLineData`: a `Radio` line uses `m_radioSpeaker`/`m_radioSubtitle` (radio style, blue); every other
  type except `AlwaysCinematicNoSpeaker`/`GlobalTVAlwaysVisible` uses `m_speakerNameWidget` (red name).
  `AlwaysCinematicNoSpeaker` (=10) uses the radio subtitle widget with no speaker and `ShouldDisplayLine`
  always shows it. A `Radio` line on foot is never shown (`IsMainDialogLine` wants the player's vehicle).

Decisions:
- In a vehicle: `Radio` + vehicle speaker (unchanged). On foot: `AlwaysCinematicNoSpeaker`. The game draws
  that type whatever the settings say, so the mod applies the "Radio" switch itself: one setting for both.
- At most `MAX_LINES` = 2 lines; a new line pushes the oldest out. A new song (speaker) or getting in/out
  (kind) clears the panel first.
- Lyrics only while `tuned and (in_vehicle or pocket) and track.playing` (`core.lyrics_audible`), for the
  game subtitles and the overlay alike. Radio off, another station, the song paused: everything hidden.
- Faster: AirLink.exe now also writes `lyrics.cur_ms`, `lyrics.next_ms` (LRC starts: line identities, so a
  repeated lyric line counts as a new line) and `lyrics.next_in_ms` (ms from the write until `next` starts,
  song time scaled by the tempo, only while playing). The writer ignores `next_in_ms` when deciding to
  write (it counts down like the position; the 1 s keep-alive refreshes it). The mod switches to `next` on
  its own clock `SUB_LEAD_MS` = 250 ms early (covers the delayed listener and the async widget spawn)
  instead of waiting for the next state.json read.

## 15. Update 2026-12-14: dialogue look, faster audio start, lyrics 0.1 s earlier

- **Look.** The user wants the singer to look like a character talking: red name, blue text (the game's
  dialogue line). All lyric lines are now `OwnerlessRegular` with the artist as `speakerName`, in a vehicle
  and on foot (replaces the section 14 split: `Radio` in a vehicle, `AlwaysCinematicNoSpeaker` on foot).
  The switch that matters is the game's dialogue subtitles ("Cinematic" in `/accessibility/subtitles`);
  the "Radio" switch no longer does. Getting in/out keeps the lines (same look, no re-send).
- **Audio start (~0.7 s felt).** It was the sum of: file IPC poll 100 ms, local-audio control loop 100 ms,
  a 300 ms gain fade and a 100 ms jitter target. Now: poll 10 ms (`fileipc::TICK`, `game.json` every 20 ms),
  control loop 10 ms, fade 10 ms (441 samples at 44.1 kHz / 480 at 48 kHz: still click-free), jitter
  target 40 ms. Not 10 ms for the jitter buffer: AirPlay packets are 352 frames (8 ms) and arrive in
  Wi-Fi bursts, so a 10 ms target would underrun and crackle. The lyric clock follows by itself
  (`playout_ms` = render latency + `LOCAL_TARGET_MS`).
- **Lyrics.** `SUB_LEAD_MS` 250 -> 350 (felt 0.1 s late).

## 16. Update 2026-12-14: AirLink inside the game process, game lyrics offset

- **AirLink.asi now IS AirLink.** It links `airlink-app` headless (no egui, no tray) and starts the whole
  companion (`Companion::start`) on its own thread inside Cyberpunk2077.exe. There is no AirLink.exe in the
  game folder and no fallback to one (the user asked for one self-contained method). The installer deletes
  the old `plugins\AirLink\` folder. The exit callback only logs: nothing may end the game process.
  `exit_on_bridge_loss` is off. The DLL still pings its own pipe so the bridge status stays "connected".
- If an AirLink started by hand already holds the single-instance mutex, nothing starts inside the game;
  the heartbeat then goes to that one.
- **Firewall:** the listening process is now the game, so the installer adds (one UAC prompt) an inbound
  allow rule "AirLink (Cyberpunk 2077)" for Cyberpunk2077.exe, profiles Private and Public (the user's
  Wi-Fi is a Public network), **RemoteAddress LocalSubnet** only. Uninstall removes it.
- Risk accepted: a crash in AirLink code now takes the game down with it (Rust panics stay in their thread).
- **Game lyrics offset:** the user saw the in-game lyrics about 1 s behind AirLink's own view. No cause was
  found on the path (state.json written on change, read every 100 ms, no script delay in the subtitle
  controller beyond the async spawn and the "intro" animation). So `prefs.lyrics_offset_ms` (default
  -1000, -3000..0, menu slider "Lyrics timing") moves the next line earlier on the Lua clock: subtitles at
  `SUB_LEAD_MS - offset`, the overlay at `-offset` (`core.hud_now`).
- Test hooks (env, tests only): `AIRLINK_INPROC_TEST`, `AIRLINK_DATA_DIR`, `AIRLINK_INSTANCE`, `AIRLINK_PIPE`.

## 17. Update 2026-12-14: music source in the menu, no firewall prompt by default, cleaner menu, mod zip

- **Music from: PC (browser / apps) | iPhone (AirPlay)** in the CET menu (`set_follow` file command, state.json
  `settings.follow` and `settings.receiver`). New installs default to **PC** (`Settings::default().follow`).
- **The AirPlay receiver starts only when the source is not PC** (`Companion::start_receiver`, once): with PC
  music nothing listens on the network, so Windows Firewall never prompts. It starts when the player picks
  the iPhone (the prompt then answers a choice they made). Inbound connections cannot be avoided for AirPlay
  (the iPhone connects to the PC); bypassing the firewall is not an option.
- PC source: the radio switch (`tuned` command) plays / pauses the PC app via SMTC.
- Menu cleanup (the user's screenshot): removed the bridge line, the source/status lines, Re-sync (button and
  binding), Hide lyrics button (the hotkey stays), "Lyrics go to...", the Tuned checkbox, Custom icon, the icon
  name, pocket-radio and "list entry: installed" lines. Height/size only for the overlay. iPhone settings in
  a collapsing header, only with the iPhone source.
- `make-release.ps1` also builds `AirLink-vX-mod.zip`: only `bin\` and `archive\`, forward-slash entries,
  unzip into the game folder (Nexus / mod-manager layout).

## 18. Update 2026-12-14: music-folder source

- `Follow::Folder` ("folder"): `airlink-app/src/folder.rs` decodes local files with symphonia 0.6 (MPL-2.0;
  mp3, flac, aac/m4a incl. ALAC, ogg vorbis, wav; ID3 tags) and **acts like a phone**: it drives
  `EngineEvents` (session `CONN_ID`, metadata from tags or `Artist - Title` file names, cover, `progress`,
  PCM). So the engine, lyrics lookup, local output with the game volume, gating and subtitles need no new
  code; the engine treats Folder like AirPlay when choosing the source.
- Real-time pacing: 20 ms blocks, at most 80 ms ahead of the wall clock; `progress` = pushed position - 80 ms.
  Songs follow each other on the same clock; the sink is reopened only when the sample rate changes.
- Plays only while the source is the folder **and** the radio is tuned (the `tuned` command), like the PC
  source's play/pause. Menu Prev/Play/Next go to the folder when it is the source. Broken files are skipped.
- Settings: `music_folder` (None = `%USERPROFILE%\Music`), `shuffle`; commands `set_music_folder`,
  `set_shuffle`; state.json `settings.music_folder`, `folder_note`, `shuffle`. No network receiver for it.

## 19. Update 2026-12-14: access buttons, iPhone pause

- state.json `settings.mode` is now `ask` / `allowlist` / `open` (`fileipc::wire_mode`); it was the Rust name
  (`Ask`, `AllowListOnly`, `Open`), so no Access button in the menu looked selected. The menu also accepts
  either spelling (`core.access_mode`).
- iPhone pause (log of 2026-12-14 17:48:59): iOS sent `caps=2` and 18 ms later a second copy with `caps=1`,
  then kept the stream open with digital silence, so the song timer and lyrics ran on. Now a `caps=1` within
  1 s of `caps=2` (same track) is ignored as that copy, and 4 s of digital silence counts as paused even with
  `caps=1` (frozen where the silence began; 2 s without `caps` as before).

## 20. Update 2026-12-14: volume boost and auto level; public release prep

- `localaudio::Leveler` runs in the render callback before the game-volume fader: the user's boost
  (-12..+12 dB, slewed at 60 dB/s), optional auto level (3 s RMS window towards -16 dBFS, at most +-9 dB,
  3 dB/s, held below -50 dBFS so silence is not pumped up), then a peak limiter (0.95, instant attack, 150 ms
  release). Settings `boost_db`, `auto_level`; commands `set_boost`, `set_auto_level`. Only AirLink's own
  output (iPhone, music folder); PC apps play through Windows.
- The CET slider sends `set_boost` once it rests for 150 ms, not every frame.
- Public release: the user's name and the iPhone's real MAC were removed from examples and tests; release
  binaries are built with `--remap-path-prefix` (no local paths); `tools/export-public.ps1` copies the
  public files into a separate folder for a clean public repository (this repo stays private).

## 21. Update 2026-12-31: The singer's name and colours (`airlink_singer.lua`)

The user wants to change the singer's name and the subtitle colours. `scnDialogLineData` has no colour field,
so the colours go on the widgets of our own lines.

**Evidence, scripts** (own decompile of the installed `final.redscripts` of 2.51; line numbers of that file):
- `SubtitleLineLogicController.SetLineData` L455928 fills a line of the main subtitles (dialogue and ours). First
  it keeps the data: `m_lineData = lineData`, so the controller itself says which line it shows. For
  `OwnerlessRegular` (the last `else`) it writes `m_speakerNameWidget` and `m_subtitleWidget`, then `SetText` and
  the library animation "intro". It sets a state only for `Narrator` lines and never a tint.
- It is called right after the widget is spawned (`OnLineSpawned` L294362) or for an id that is already on
  screen (`SpawnDialogLine` L294344). So "after SetLineData" is before the line is drawn for the first time.
- No pooling in the scripts: `CreateLine` L454881 spawns a new "Line" for every new id, `OnHideLine` removes the
  widget (`RemoveChild`). Whether the engine recycles widgets below that is not visible, hence the sweep below.
- Overhead chatter uses another class (`ChatterLineLogicController` L464433) with its own `SetLineData`: not hooked.
- Text size and background: `SetupSettings` L455914 only sets font sizes and opacities, on any line. Not touched.

**Evidence, widgets** (`base\gameplay\gui\widgets\subtitles\subtitles.inkwidget` and `subtitles_animations.inkanim`,
read with WolvenKit):
- `speakerNameWidget` -> text "speakerName", `tintColor` bound to `MainColors.SubtitleRed` (1.37, 0.44, 0.40);
  `subtitleWidget` -> "subtitle", bound to `MainColors.SubtitleBlue` (0.37, 0.96, 1.0). The same in all four variants.
- "intro" animates only transparency and translation, so nothing writes the colour later.
- The file stores the script fields without `m_` (`lineData`, `speakerNameWidget`): the names CET sees.
  `airlink_radio.lua` `field` still tries both.

**Evidence, CET 1.39 source** (tag v1.39.0):
- `Observe` / `ObserveAfter` on a missing class or method does NOT raise: it logs and returns
  (`FunctionOverride::Override`). So "missing" is detected by the hook never firing.
- `self` in an observer is a `WeakReference`: keeping it does not keep the widget alive; `IsDefined` says if it is
  gone. References have no usable `==`, so "is this the same widget?" cannot be asked directly.
- `CRUID` prints as `CRUID(123ull)`; ids are compared as text because 64 bits do not fit a Lua number.
- Struct arguments are not type-checked (`ClassConverter::ToRED`): `SetTintColor(HDRColor)` could run the `Color`
  overload with the wrong memory. The four-number overload is the only one with four arguments, so that is used.
- `ImGui.ColorEdit3(label, {r, g, b}, flags)` -> `{r, g, b}, changed` (0..1), with a picker pop-up. No sliders needed.

**Design**
- One `ObserveAfter` on `SetLineData`. The id of the controller's own `lineData` must be one AirLink issued
  (`airlink_subs.lua` `is_own_id`: between `ID_BASE` and the last id used). Any other line: read the id, return.
- Paint = `UnbindProperty("tintColor")` + `SetTintColor`. Un-paint = `BindProperty` to the game's style again, which
  is the original state, not a copied colour. With default colours our lines are not touched at all.
- Our lines are remembered while their widget exists. On every `SetLineData` (after it) and every change, a
  remembered controller whose `lineData.id` is not the remembered id any more is un-painted. So a recycled widget
  loses our colours in the same call that gives it an NPC's line.
- An error un-paints everything and stops painting until the next choice in the menu; the subtitles go on. The
  menu says so, also when the hook saw nothing for 3 s after the first line (not when the game's subtitles are off).
- Name: goes into `speakerName`. A typed name counts after 0.5 s of rest, because a new name re-sends the line
  (one hide, one show). The artist is passed to the subtitle driver too, so a new song still clears the panel
  when all singers have the same custom name.
- "No name" is not offered: with an empty `speakerName` the game asks the (missing) speaker object for one, and
  it keeps the name widget and its background visible, i.e. an empty dark box in front of the lyrics.
- Storage: `prefs.json` "singer" = `{ all, artists }`, colours 0..255. `encode_flat` now accepts nested tables as
  values. An artist's look replaces the general one as a whole; it starts as a copy of what was shown.
- Artist match: outer spaces and A-Z case are ignored. Lua 5.1 cannot change the case of other letters, so for
  example Cyrillic names must match exactly.
- Overlay: uses the lyrics colour, the next line dimmer. No name there (it never had one, and it is one centred line).

**Not proven without the game:** that `UnbindProperty` / `BindProperty` act at once from CET (the game's scripts use
`BindProperty` this way everywhere, `UnbindProperty` nowhere), and that the hook fires in the user's game build.

**Check in the game** (menu > Singer, dialogue subtitles on, a song with lyrics):
1. Press a preset: the line on screen changes at once and every new line has the colours. Problem: the line stays
   red / blue, flashes red / blue first, or the menu says "The game did not take the colours".
2. Let an NPC talk (or a phone call) while lyrics are up, and again after the song: the NPC's line must be
   red / blue with their own name. Problem: any other colour there. Then press Reset and report it.
3. Press Reset: the lyrics are red / blue again, exactly like an NPC's line.
4. Type a name: about half a second later the line comes back once with the new name. Problem: it blinks again
   and again, or an old line stays.
5. "Only <artist>": other artists keep the general look; restart the game and it is still there.
6. Change text size and background in the game's subtitle settings: the lyrics follow.

## 22. Update 2026-12-31: Search lyrics and pick them (`airlink_search.lua`)

- **Wire:** commands `search_lyrics {text}`, `pick_lyrics {search, id}`, `auto_lyrics`; state.json `lyrics.picked`
  (its presence tells the Lua mod that AirLink has the feature) and `search {id, state, hits}`, only after a search
  and only until the song changes. A pick names the search number and the record id, so a click on an older list,
  or on one from the song before, does nothing. No lyric texts in the file.
- **One text field, LRCLIB `q=`:** checked live with artist and title mixed: the right song was among the 20 answers
  each time, also with "(feat. ...)" and "- Remastered 2011" in the text, but in a poor order and with many copies.
  So AirLink drops copies of the same lyrics and sorts: timed first, then names against the typed text (70 %) and
  length against the playing song (30 %); 8 results. LRCLIB does not correct typing errors. One request per
  search, same rate limit as the lookups.
- **Text-only records** are listed last and cannot be clicked: there is no line timing to show them with.
- **Memory:** `match-memory.json` entries get `picked` next to `confirmed`. It marks the player's choice and holds what
  it replaced (the automatic match with its timing, whether the picked lyrics were marked wrong), so "Back to
  automatic lyrics" restores exactly that. Old files load (no `picked` = automatic). A pick wins over automatic
  matches and over the user's `.lrc` file, is never re-checked on LRCLIB, and only its timing is updated.
- **Other sources:** a pick counts for the same title + artist + length (about 2 to 4 s) from any app. Names are compared
  as reported (case and spaces ignored), not cleaned: "Song (Official Video)" by an uploader is not taken for "Song",
  because a guess there could tie lyrics to another version. Without an artist or a length it stays with its source.
- **ImGui:** results are `RadioButton`s (already used in this menu; the active one is the result in use). `EnterReturnsTrue`
  is used only if the CET build has it; without it the second result of `InputText` means "changed". `Dummy` keeps
  the height of the list during a new search. All names exist in the installed CET (ImGui 1.91.1); not run in the game.

## 23. Update 2026-12-31: CPU profile, and the stutter it found (`state.json`)
- Measured with a sampling profiler on a release build (simulated iPhone, a song with lyrics, file IPC active, no game):
  all AirLink threads together use about 3.5 % of one CPU core. The Lua work of a normal frame is about 7 us, plus
  about 7 us of drawing with the menu closed and 31 us with it open (plain Lua with stubs, without the game's own calls).
- **`state.json`:** the first open after a rewrite took 12 ms (median; up to 69 ms), later ones 0.03 to 0.1 ms. The likely
  cause is the virus scanner checking a changed file on its first open. That open was Lua's, on the game thread, about
  once a second. AirLink now reads the temp file itself before the rename: Lua's open is 0.12 ms, worst 3.9 ms. The state
  arrives about 12 ms later instead. Do not remove that read: it looks useless and is not.
- **`game.json`:** AirLink no longer reads it again (50 times a second) while its time and size are unchanged; it still reads
  it every 0.5 s in case two writes share a time stamp.
- Left alone on purpose: the resampling for the HTTP stream also runs without a listener (about 0.4 % of a core). Skipping
  it would change how a stream client starts, for a gain nobody can notice.

## 24. Update 2026-12-31: the shared files stay open (measured in the real game)
- Ten minutes of the real game (test.3, AirLink the only CET mod): AirLink's threads 7.2 % of one core, 0.9 % of the game's CPU
  time. File work of the Lua side was about 1.3 % of the main thread: roughly 1 ms per `io.open`, because CET changes the
  folder and checks the path around every open, plus the filter drivers and the virus scanner. One wait was about 78 ms.
- **`state.json`** is now rewritten in place (one write call, filled up with spaces, never shorter) instead of temp file +
  rename, and Lua opens it once and keeps it open (`read_state`, unbuffered). `end` repeats `seq` as the last field: different
  numbers mean half-written, and the last good state stays. A file that does not change for 2 s is opened again.
  On shutdown AirLink blanks the file, because it cannot delete it while Lua has it open; blank = not running.
- **`cmd.jsonl`, `game.json`:** AirLink keeps its handles open too (no delete sharing, so they never point to a deleted
  file). `game.json` is rewritten once a second instead of twice when nothing changed; changes still go out at once.
- The pre-read of section 23 is gone with the temp file.

## 25. Update 2026-12-31: lyrics that run sooner, other scripts, line time, phone let go on quit
- **Length rule (user decision):** lyrics run without the audio check when both lengths are known, differ by less than 3 s,
  and title and artist fit (spaces in the artist ignored: "fayewebster"). Only title and length: still waits for the audio.
  "No voice heard" hides them, a confident aligner takes over. Text-only lyrics then run with estimated times
  (`airlink-lyrics/src/estimate.rs`; a line is typically about 8 s off, 63 songs measured), are never `synced` and never
  saved automatically. Timed lyrics always win. Trusted (±2 s, equal names) is unchanged. `SEARCH_RULES` goes up whenever
  the lookup learns to find more, so remembered "no lyrics" songs are tried again.
- **Scripts:** the subtitle font (Raj) has no Japanese, Korean, Chinese, Cyrillic, Arabic, Thai or Greek. `airlink_fonts.lua` gives
  our line the game font that lacks the fewest of its characters; coverage is in `airlink_glyphs.lua`, made by
  `cet/gen_glyphs.py` (run it again if a game update changes the fonts). The base language comes from `/language`
  `Subtitles` (lyric) and `OnScreen` (name). No game font has Hindi. CET's own menu font is CET's setting: only a hint.
- **"Hide each line after"** (default on, 3 s, 1 to 30): `age` in `airlink_subs.lua`; the time starts when the line is sent. An
  expired line stays down until the song reaches another line.
- **Overlay** is no longer a choice, only the automatic fallback when the game's subtitles fail (gone since section 27).
- **Quit:** the sign is the game's window being gone for 200 ms (`window.rs`), because CET's `onShutdown` and
  `DLL_PROCESS_DETACH` come after our threads and Winsock are dead (error 10093, measured). Order: stop listening, close
  all RTSP connections (FIN, since section 26 a reset), stop audio, mDNS goodbye. A process that just ends gives the phone only a single reset. A new
  window restarts the receiver. DACP `device-prevent-playback` rejected: it leaves the speaker selected and greyed out
  (OwnTone source), and shairport-sync does not use it. Not yet checked with the real game and an iPhone.

## 26. Update 2026-12-31: the phone keeps the speaker; artists written as one word
- **Phone:** in the real game the iPhone kept the speaker for over a minute after RTSP was closed and mDNS withdrawn. With the
  phone test (iOS 27) it also ignored DACP `device-prevent-playback` (answered 200), `device-busy` (400), a disconnected
  jack and an orderly end (FIN) of the connection, so AirLink sends no DACP any more. It now ends the connection with a
  **reset**: of an AirPlay 2 receiver it is known that this makes an iPhone end the session at once
  (mikebrady/shairport-sync#2363), and the FIN left our side half open for as long as the game's process lived. No other
  AirPlay 1 receiver was found that can make an iPhone let go.
- **Result with the iPhone (iOS 27, 2026-12-31): nothing works.** It also kept the speaker after a reset with the mDNS goodbye
  (seen on the network, TTL 0), a reset with the receiver still there and refusing, DACP `getspeakers`/`setspeakers` (400), and
  30 s of silence. It never connected again by itself, not after DACP `pause` + `play` (both 200) either. Afterwards pause and
  play on the phone gave no sound from the phone: the user has to pick "iPhone". The reset stays, because it really closes
  the connection. Do not try these again; AirPlay 2 is the only lead left.
- **Artist written as one word** ("fayewebster"): LRCLIB finds whole words only, and "A Stranger" is a title of many songs. When
  nothing was found, up to five searches try where the space could be.

## 27. Update 2026-12-31: the lyrics overlay is gone (user decision)
- AirLink's own drawn lyrics (ImGui) looked bad. Lyrics are the game's subtitles or nothing. When a subtitle call raises, the
  menu says so and the mod tries again after 5 s (before: never again until the player clicked). It was not seen to fail in the game.
- Still drawn with ImGui: the menu and the question whether a new phone may connect.

## 28. Update 2027-01-01: singer following removed, lyrics without times are placed by hand (user decision)
- **Singer following** (test.6 to test.8, never released) was a small network that listened for the singer. It **failed in the game** (test.8, "T.O.S" by Bed): 13 of 30 lines were gone after 55 s of a 5 minute song, the
  first three within a second, and singing was a coin toss for the network. `follow.rs`, `voice.bin` and `lyrics/heard/` are gone, so
  the network trained on Creative Commons songs is not in the mod either. Before a line is placed, the spread of section 25 applies.
- **Any line can be placed, not only the first.** Typical error of a line, 79 songs with known times: nothing placed 8.9 s, only the
  first line 8.4 s, first and last 4.9 s, three lines over the text 2.3 s, six 1.0 s, every verse start 0.8 s.
- **Menu "Place the lyrics"** (`airlink_place.lua`, only for lyrics without times): sound map with a mark for every line, big at verse
  starts and every 8 lines. Drag a mark, or "Starts now" while the line is sung (takes off 200 ms reaction, adds the player's
  "Timing" offset, so the line comes back at the moment it was pressed), then the next verse is picked. The rest is spread between
  the placed lines (`estimate.rs`). A placed line that contradicts a new one is dropped.
- **Sound map** (`soundmap.rs`): 200-4000 Hz of the stereo centre per 0.5 s. A sung moment is louder than one without singing in 92 %
  of the cases, against 82 % for the whole sound. AirPlay sends a song only as it plays, so the map fills during the first play. It is
  scaled to the song's own 8th to 98th percentile: loud songs are a solid wall on a fixed 30 dB range.
- **Kept per song** in `lyrics/placed/` (numbers and times of the lines, with the id of the lyrics) and `lyrics/soundmap/` (500 songs).
- **Files:** `state.json` carries `lyrics.place` (map, place in the song, `rev`); the text is in `lines.json`, written only when a line
  moved and read by Lua only while the menu part is open.
- `%d` of plain Lua 5.1 on Windows cuts numbers to 32 bits; `encode_flat` uses `%.0f`.
- Tried in the game by the user (test.9) and kept for 0.2.2. Lyrics show in the game only while the AirLink station is on, the menu part works without it.

## 29. Update 2027-01-01: Arabic, Persian, Urdu and Hebrew lyrics are sent ready for the screen
- **What the engine does** (measured in an English game): for a normal, left-to-right text widget it draws the characters in the order they
  are sent, from left to right. It does not join Arabic letters and does not put right-to-left text in order. Unicode's invisible direction
  characters (LRM, LRO, RLE, PDF) are drawn as boxes, because the game's Arial has pictures for them. It has two ways to draw text
  (`KerningOnly`, `FullShaping`, names in the exe); only the second can use the joining rules of a font, and scripts cannot choose it.
- **Four ways of sending a line were compared in the game.** Right every time: joined letters, already in the order of the screen, no direction
  characters, no language on the widget. Every recorded line was one row high and as wide as its text in Arial.
- **The widget's language is not set** (`SetLanguage`, `UpdateLanguageResources`). With Arabic set the engine orders the text itself, but now
  and then a line was squeezed into a narrow column, or ended outside the screen and only its faded background was visible.
- **Joining** (`M.join` in `airlink_arabic.lua`): Unicode has the joined shapes as characters (Presentation Forms, U+FB50 to U+FEFC). Arial has all
  of them, `ara_es_nawar` none, so such a line is in Arial. Checked against Windows' own text engine with the game's Arial: same picture.
- **Order** (`M.screen`): the rules of Unicode UAX 9 without nested directions, with those for numbers (W2 to W7) and brackets (N0). A western
  number after an Arabic letter counts as Arabic, after a Hebrew letter it does not, so "50%" and "2020-2021" look different in the two.
  Emoji have no direction; a skin tone stays behind its emoji. Checked against Windows' ICU with random lines (Arabic, Hebrew, Latin, all
  three kinds of digits, signs, brackets, notes, emoji, lines of several rows): no difference.
- **Rows:** a line wider than 20 times the font size gets its own rows (`M.ROW`, widths of Arial Bold in `WIDTHS`). The engine would break it too,
  but in the wrong order: the end of the line on top. It wraps at 1300 px while a left weapon is out, else at 1600, and the biggest subtitles have
  size 62. Counting characters was not enough: 58 Arabic letters and spaces are up to 1660 px there. The rows are cut after the directions are known.
- **Text that already has the joined shapes** is only put in order. So no text may go through `F:text` twice; only `update_subtitles` calls it.
- **Invisible characters** (U+00AD, U+061C, U+200B to U+200F, U+202A to U+202E, U+2060 to U+2064, U+2066 to U+2069, U+FE00 to U+FE0F, U+FEFF) are
  taken out of every line and singer name (`F:text` in `airlink_fonts.lua`), because LRCLIB lyrics sometimes have them. ZWNJ and ZWJ do their job in the joining first.
- None of this when the game itself is all in Arabic: the text is sent as it is.
- **Left out:** vowel marks and Hebrew points (the engine would not place them over their letter). Kurdish yeh, lam and reh with a small v have
  no joined shapes: shown without the v. Letters of other languages without joined shapes in Unicode (some of Pashto and Sindhi) stay unjoined.
