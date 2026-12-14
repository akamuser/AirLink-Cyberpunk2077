-- AirLink (CET edition): lyrics HUD, menu, approval pop-up and car-radio glue for AirLink.exe.
-- AirLink.exe talks to this mod through three files in this folder (HANDOFF 5b part 2):
--   state.json (AirLink -> here), cmd.jsonl (here -> AirLink), game.json (here -> AirLink).
-- Rules: no CET/game error may escape (every callback is pcall-wrapped, errors logged once), and every
-- ImGui Begin gets its End.

local core = require("airlink_core")
-- The station-list entry is optional: if the module fails to load, the hotkey still works.
local radio_ok, radio = pcall(require, "airlink_radio")
if not radio_ok then print("[AirLink] airlink_radio failed to load: " .. tostring(radio)) radio = nil end
-- Lyrics as the game's own subtitles; optional, the ImGui overlay is the fallback.
local subs_ok, subs = pcall(require, "airlink_subs")
if not subs_ok then print("[AirLink] airlink_subs failed to load: " .. tostring(subs)) subs = nil end

-- CET provides the rxi `json` global (scripts/json/json.lua, used by RadioExt without a require).
-- Fall back to the bundled copy so the mod also works if that ever changes.
-- CET's mod sandbox has no `_G` (2026-12-14: `rawget(_G, ...)` crashed the mod on load), so read the
-- global directly, guarded in case a strict environment errors on unknown globals.
local JSON = nil
do
    local ok, g = pcall(function() return json end)
    if ok then JSON = g end
end
if type(JSON) ~= "table" or type(JSON.decode) ~= "function" then
    JSON = require("airlink_json")
end

local FILE_STATE, FILE_CMD, FILE_GAME, FILE_PREFS = "state.json", "cmd.jsonl", "game.json", "prefs.json"
local READ_EVERY_MS, GAME_EVERY_MS, VEHICLE_EVERY_MS = 100, 500, 250

-- Game settings vars (same ones RadioExt reads): group "/audio/volume", names below, integers 0..100.
local AUTO_DELAY_MS = 1200   -- after getting in: let the game start its own radio first
local GRACE_MS = 4000        -- after tuning: a vanilla radio that comes back on is ours to switch off again
local VOL_GROUP, VOL_MASTER, VOL_CAR_RADIO, VOL_POCKET_RADIO = "/audio/volume", "MasterVolume", "CarRadioVolume", "RadioportVolume"
local HANDOVER_MS = 2500     -- after getting out: how long the game gets to hand the radio to the pocket radio
local POCKET_GRACE_MS = 1500 -- after tuning on foot: the pocket radio's own events are not read as the player's choice
local POCKET_AUTO_MS = 600   -- after the pocket radio is switched on: let it finish starting before opening on AirLink

local AL = {
    clock = 0,                 -- local monotonic ms (sum of onUpdate deltas)
    model = core.new_model(function(t) return JSON.decode(t) end),
    game = { in_vehicle = false, tuned = false, pocket = false, radio_volume = 100, master_volume = 100 },
    prefs = { hide_lyrics = false, hud_y = 0.74, hud_scale = 1.0,
              subtitles = "game",          -- game | overlay | off
              lyrics_offset_ms = core.LYRICS_OFFSET_DEFAULT, -- game lyrics timing, negative = earlier
              start_on_airlink = true,     -- tune AirLink on every vehicle entry
              last_airlink = false,        -- AirLink was the last station the player used
              custom_icon = true },        -- use the archive's logo when it is installed
    timers = {},                -- { at = ms, fn = function } (one-shot delays, run from onUpdate)
    auto_pending = false, auto_after = 0, auto_suppressed = false,
    pk = { on = nil, station = nil },   -- last seen pocket radio state (on foot)
    pk_after = nil, pk_suppressed = false, pk_seen = false,   -- pocket auto-connect timer, a vanilla pick, "our station index was seen"
    handover_until = nil,               -- got out of a tuned vehicle: waiting for the pocket radio to take over
    sub_failed = false,         -- the native subtitle path raised: lyrics go to the overlay
    overlay = false,
    show_menu = false,
    dismissed = false,         -- the user closed the menu window with its X while the overlay was open
    next_read = 0, next_game = 0, next_vehicle = 0,
    last_game_json = nil,
    notice = nil, notice_until = 0,
    tune_since = 0, veh_radio_off_seen = false,
    prefs_dirty = false,
    ui = { password = "", name = "", name_loaded = false },
    no_pivot = false, w = {}, paused_ok = true,
}

-- ---------------------------------------------------------------- safety helpers

local logged = {}
local function log_once(key, err)
    key = tostring(key) .. ":" .. tostring(err)
    if logged[key] then return end
    logged[key] = true
    print("[AirLink] " .. tostring(key))
end

local function guard(name, fn)
    return function(...)
        local ok, err = pcall(fn, ...)
        if not ok then log_once(name, err) end
    end
end

local function try(name, fn, ...)
    local ok, a, b = pcall(fn, ...)
    if not ok then log_once(name, a) return nil end
    return a, b
end

-- ---------------------------------------------------------------- files (relative to this mod's folder)

local function read_file(name)
    local f = io.open(name, "rb")
    if not f then return nil end
    local s = f:read("*a")
    f:close()
    return s
end

-- Binary modes ("ab"/"wb"): Windows text mode would turn "\n" into "\r\n" in the file.
local function append_line(name, line)
    local f = io.open(name, "ab")
    if not f then return false end
    f:write(line)
    f:close()
    return true
end

-- Windows rename() refuses to replace an existing file, so a temp+rename "atomic" write is not possible
-- from Lua. One write call of the whole (tiny) file; AirLink keeps the last good value on a bad read.
local function write_file(name, text)
    local f = io.open(name, "wb")
    if not f then return false end
    f:write(text)
    f:close()
    return true
end

local function wall_ms() return os.time() * 1000 end

local function state() return AL.model:get(AL.clock, wall_ms()) end

local function say(text, secs)
    AL.notice, AL.notice_until = text, AL.clock + (secs or 4) * 1000
end

-- Send one command. Not sent while AirLink is not running (a dead file would replay stale commands later).
local function send(line, what)
    if not line then return false end
    if not state() then say("AirLink is not running") return false end
    local ok = try("cmd", append_line, FILE_CMD, line)
    if not ok then log_once("cmd.jsonl", "cannot write " .. FILE_CMD) end
    return ok and true or false
end

-- ---------------------------------------------------------------- prefs

local function load_prefs()
    local raw = read_file(FILE_PREFS)
    if not raw then return end
    local ok, p = pcall(JSON.decode, raw)
    if not ok or type(p) ~= "table" then return end
    if type(p.hide_lyrics) == "boolean" then AL.prefs.hide_lyrics = p.hide_lyrics end
    if type(p.hud_y) == "number" then AL.prefs.hud_y = math.max(0.3, math.min(0.95, p.hud_y)) end
    if type(p.hud_scale) == "number" then AL.prefs.hud_scale = math.max(0.6, math.min(2.5, p.hud_scale)) end
    if core.SUB_MODES[p.subtitles] then AL.prefs.subtitles = p.subtitles end
    if type(p.lyrics_offset_ms) == "number" then AL.prefs.lyrics_offset_ms = core.lyrics_offset(p) end
    for _, k in ipairs({ "start_on_airlink", "last_airlink", "custom_icon" }) do
        if type(p[k]) == "boolean" then AL.prefs[k] = p[k] end
    end
end

local function save_prefs()
    write_file(FILE_PREFS, core.encode_flat({
        "hide_lyrics", AL.prefs.hide_lyrics, "hud_y", AL.prefs.hud_y, "hud_scale", AL.prefs.hud_scale,
        "subtitles", AL.prefs.subtitles, "start_on_airlink", AL.prefs.start_on_airlink,
        "last_airlink", AL.prefs.last_airlink, "custom_icon", AL.prefs.custom_icon,
        "lyrics_offset_ms", AL.prefs.lyrics_offset_ms }))
    AL.prefs_dirty = false
end

-- ---------------------------------------------------------------- game queries (all guarded)

local function player()
    return Game.GetPlayer()
end

local function mounted_vehicle()
    local p = player()
    if not p then return nil end
    return Game.GetMountedVehicle(p)
end

local function read_volume(name)
    local sys = Game.GetSettingsSystem()
    local var = sys and sys:GetVar(VOL_GROUP, name)
    if not var then return nil end
    return var:GetValue()
end

-- The game's own dialogue subtitles switch ("Cinematic" in Settings > Accessibility > Subtitles)
-- decides whether our lines (OwnerlessRegular, the dialogue look) are drawn, in a vehicle and on foot.
-- Group and var names are taken from the 2.51 r6\config\settings\options.json. WARNING: GetVar on a group that
-- does not exist is not nil in 2.51, it is a fatal engine assert ("Could not find group '' in in game config
-- system") that crashes the game. Only ever read groups/vars listed in options.json.
local SUB_GROUP = "/accessibility/subtitles"
local function subtitle_setting_off()
    local sys = Game.GetSettingsSystem()
    local var = sys and sys:GetVar(SUB_GROUP, "Cinematic")
    if not var then return nil end
    local v = var:GetValue()
    if type(v) ~= "boolean" then return nil end
    return not v
end

local function game_paused()
    if not AL.paused_ok then return false end
    local ok, r = pcall(function() return Game.GetSystemRequestsHandler():IsGamePaused() end)
    if not ok then AL.paused_ok = false return false end
    return r == true
end

-- ---------------------------------------------------------------- game.json

local function write_game(force)
    local text = core.encode_game(AL.game)
    if not force and text == AL.last_game_json then return end
    AL.last_game_json = text
    try("game.json", write_file, FILE_GAME, text)
end

-- ---------------------------------------------------------------- tuning

-- Switching the vanilla radio off raises the game's radio-toggle event. That one is ours, not the
-- player's: the list hooks must not read it as "radio off" (2026-12-14: picking AirLink tuned it
-- straight back out, so AirLink stayed silent). RadioExt never toggles the radio when its station
-- is picked; we do, so we mark our own toggles for a moment.
local SELF_TOGGLE_MS = 1000
local function vanilla_radio_off(veh)
    AL.self_toggle_until = AL.clock + SELF_TOGGLE_MS
    pcall(function() veh:ToggleRadioReceiver(false) end)
end

local function vanilla_radio_active(veh)
    local ok, r = pcall(function() return veh:IsRadioReceiverActive() end)
    if ok then return r end
    return nil
end

local function later(ms, fn) AL.timers[#AL.timers + 1] = { at = AL.clock + ms, fn = fn } end

local function set_pref(key, value)
    if AL.prefs[key] == value then return end
    AL.prefs[key], AL.prefs_dirty = value, true
end

-- on: tune / un-tune. user: the player chose it (a vanilla pick, the radio key, the hotkey): remembered
-- ("last station") and no auto-connect for the rest of this ride. Leaving the vehicle is not a choice.
-- soft: the game is about to handle the radio key itself (see airlink_radio.lua).
-- passive: the game already did what the player asked (picked from its list, switched the pocket radio itself):
-- AirLink only follows, it does not touch the radio again.
local function set_tuned(on, user, soft, passive)
    on = on and true or false
    if AL.game.tuned == on then return end
    local veh = try("vehicle", mounted_vehicle)
    local foot = not veh
    AL.game.tuned = on
    AL.game.pocket = on and foot
    write_game(true) -- tell AirLink at once (it also gets the command below)
    AL.pk_after = nil
    if on then
        AL.tune_since, AL.veh_radio_off_seen, AL.pk_seen = AL.clock, false, false
        set_pref("last_airlink", true)
        if veh then
            if AL.radio and AL.radio.engage then
                try("engage", AL.radio.engage, veh)
            else
                vanilla_radio_off(veh)
            end
        elseif not passive and AL.radio and AL.radio.engage_pocket then
            try("engage pocket", AL.radio.engage_pocket)
        end
    else
        AL.handover_until = nil
        if user then set_pref("last_airlink", false); AL.auto_suppressed = true end
        if veh and AL.radio and AL.radio.disengage then
            try("disengage", AL.radio.disengage, veh, soft)
        elseif foot and not passive and AL.radio and AL.radio.disengage_pocket then
            try("disengage pocket", AL.radio.disengage_pocket)
        end
    end
    -- Not sent while AirLink is down; game.json carries `tuned` as well (newest of the two wins).
    if state() then try("cmd", append_line, FILE_CMD, core.cmd.tuned(on)) end
end

local function toggle_tune()
    local pk_on = AL.game.in_vehicle and nil or (AL.radio and AL.radio.pocket_state and AL.radio.pocket_state())
    local want, why = core.toggle_tuned(AL.game.tuned, AL.game.in_vehicle, pk_on)
    if want == nil then say(why) return end
    if want and not state() then say("AirLink is not running") return end
    set_tuned(want, not want)
    say(want and "Tuned to AirLink" or "AirLink radio off", 2)
end

-- Called by the station list (airlink_radio.lua): the player picked AirLink / another station.
local function list_select()
    if AL.game.tuned then return true end
    if not state() then say("AirLink is not running") return false end
    set_tuned(true)
    say("Tuned to AirLink", 2)
    return true
end

-- The game's own list / keys changed the radio: AirLink only follows (passive).
local function list_untune(soft)
    if AL.game.tuned then set_tuned(false, true, soft, true) end
end

-- AirLink should stay selected: tuned, or about to be tuned automatically.
local function keep_airlink()
    return AL.game.tuned or (AL.game.in_vehicle and (AL.prefs.start_on_airlink or AL.prefs.last_airlink) and not AL.auto_suppressed)
end

local function install_radio_list()
    if not radio then return end
    AL.radio = try("radio install", radio.install, {
        is_tuned = function() return AL.game.tuned end,
        select = function() return list_select() end,
        untune = list_untune,
        vanilla_off = function() local v = mounted_vehicle() if v then vanilla_radio_off(v) end end,
        vanilla_active = function() local v = mounted_vehicle() if v then return vanilla_radio_active(v) end return nil end,
        self_toggle = function() return AL.clock < (AL.self_toggle_until or 0) end,
        mark_self_toggle = function() AL.self_toggle_until = AL.clock + SELF_TOGGLE_MS end,
        later = later,
        keep_airlink = keep_airlink,
        pocket_changed = function(on, station) AL.pocket_sync(on, station) end,
        use_custom_icon = function() return AL.prefs.custom_icon end,
        track_text = function()
            local s = state()
            local t = s and s.track
            if not t then return "" end
            return (t.title ~= "" and t.title or "(untitled)") .. (t.artist ~= "" and (" - " .. t.artist) or "")
        end,
        log = log_once,
    })
end

-- ---------------------------------------------------------------- periodic work

-- ---------------------------------------------------------------- pocket radio (on foot)

local function pocket_state()
    if not (AL.radio and AL.radio.pocket_state) then return nil end
    return AL.radio.pocket_state()
end

local function airlink_index() return AL.radio and AL.radio.index end

-- Reconcile AirLink with the pocket radio. Called by the TurnOn / TurnOff observers and by the poll with what
-- the game says now. Our own actions are ignored (self-toggle window, grace after tuning): never un-tune on our own.
function AL.pocket_sync(on, st)
    if on == nil then return end
    local prev_on, prev_st = AL.pk.on, AL.pk.station
    AL.pk.on, AL.pk.station = on, st
    if AL.game.in_vehicle or AL.handover_until then return end
    local idx = airlink_index()
    if AL.game.tuned and AL.game.pocket then
        if on and idx ~= nil and st == idx then AL.pk_seen = true end
        if AL.clock < (AL.self_toggle_until or 0) or AL.clock - AL.tune_since < POCKET_GRACE_MS then return end
        if not on then
            set_tuned(false, false, false, true)              -- the pocket radio stopped (player or game): not a choice
        elseif AL.pk_seen and st ~= idx then
            AL.pk_suppressed = true                           -- another station was picked on the pocket radio
            set_tuned(false, true, false, true)
        end
        return
    end
    if AL.game.tuned or AL.clock < (AL.self_toggle_until or 0) then return end
    if not on then AL.pk_after = nil return end
    if idx ~= nil and st == idx then
        -- the game resumed our station (the radio key after it was switched off with AirLink on): follow it
        if state() then set_tuned(true, false, false, true) end
    elseif not prev_on then
        if AL.pk_after == nil then AL.pk_after = AL.clock + POCKET_AUTO_MS end   -- just switched on: open on AirLink?
    elseif prev_st ~= nil and prev_st ~= st then
        AL.pk_suppressed = true                               -- the player picked a vanilla station: respected
        AL.pk_after = nil
        set_pref("last_airlink", false)
    end
end

local function poll_pocket(now)
    local on, st = pocket_state()
    AL.pocket_sync(on, st)
    if AL.pk_after and core.pocket_auto_due({
        on_foot = not AL.game.in_vehicle, pocket_on = on == true, tuned = AL.game.tuned, suppressed = AL.pk_suppressed,
        wanted = AL.prefs.start_on_airlink or AL.prefs.last_airlink, alive = state() ~= nil,
        now = now, after = AL.pk_after }) then
        AL.pk_after = nil
        set_tuned(true)
        say("Tuned to AirLink", 2)
    end
end

-- Getting out of a tuned vehicle: the game hands the radio to the pocket radio (HandleVehicleUnmounted).
local function poll_handover(now)
    if not AL.handover_until then return end
    local on, st = pocket_state()
    local act = core.settle({ tuned = AL.game.tuned, in_vehicle = false, pocket = false, handover = true,
        pocket_on = on, expired = now >= AL.handover_until })
    if act == "confirm" then
        AL.handover_until = nil
        AL.game.pocket = true
        AL.tune_since, AL.pk_seen = now, st == airlink_index()
        AL.pk.on, AL.pk.station = on, st
        write_game(true)
        if st ~= airlink_index() and AL.radio and AL.radio.engage_pocket then try("engage pocket", AL.radio.engage_pocket) end
    elseif act == "drop" then
        AL.handover_until = nil
        set_tuned(false, false, false, true)
    end
end

local function poll_game(now)
    local was = AL.game.in_vehicle
    local veh = try("vehicle", mounted_vehicle)
    AL.game.in_vehicle = veh ~= nil and veh ~= false
    -- the volume of the radio in use: the car radio's slider in a vehicle, the pocket radio's ("Radioport") on foot
    local rv = try("volume", read_volume, AL.game.in_vehicle and VOL_CAR_RADIO or VOL_POCKET_RADIO)
    local mv = try("volume", read_volume, VOL_MASTER)
    AL.sub_setting_off = try("subtitle setting", subtitle_setting_off)
    AL.game.radio_volume = core.norm_volume(rv, AL.game.radio_volume)
    AL.game.master_volume = core.norm_volume(mv, AL.game.master_volume)

    if AL.game.in_vehicle and not was then
        -- getting in: back to the vehicle logic
        AL.handover_until, AL.pk_after, AL.pk_suppressed = nil, nil, false
        AL.pk.on, AL.pk.station = nil, nil
        AL.auto_pending, AL.auto_after, AL.auto_suppressed = true, now + AUTO_DELAY_MS, false
        if AL.game.tuned then
            AL.game.pocket = false
            AL.tune_since, AL.veh_radio_off_seen = now, false
            write_game(true)
            if AL.radio and AL.radio.engage then try("engage", AL.radio.engage, veh) else vanilla_radio_off(veh) end
        end
    elseif was and not AL.game.in_vehicle then
        -- getting out: AirLink goes on with the pocket radio if the game hands the station over to it
        AL.auto_pending = false
        AL.pk_after, AL.pk_suppressed = nil, AL.auto_suppressed
        AL.pk.on, AL.pk.station = pocket_state()
        if AL.game.tuned then
            AL.game.pocket = false
            AL.handover_until = now + HANDOVER_MS
        end
    elseif not AL.game.in_vehicle then
        AL.auto_pending = false
    end

    if not AL.game.in_vehicle and AL.game.tuned and not AL.game.pocket and not AL.handover_until then
        set_tuned(false, false, false, true) -- tuned on foot without a pocket hand-over (e.g. the pocket radio is not there)
    end

    if AL.game.tuned and veh then
        local active = vanilla_radio_active(veh)
        if active == false then
            AL.veh_radio_off_seen = true
        elseif active == true and now - AL.tune_since < GRACE_MS then
            -- the game restarted its vanilla radio right after we tuned (vehicle start-up): put it back off
            vanilla_radio_off(veh)
        elseif active == true and AL.veh_radio_off_seen and now - AL.tune_since > GRACE_MS then
            -- The player switched the vanilla radio on while tuned to AirLink: they chose another station.
            set_tuned(false, true)
        end
    end

    if not AL.game.in_vehicle then
        poll_handover(now)
        if not AL.handover_until then try("pocket", poll_pocket, now) end
    end

    -- Automatic connect: retried quietly every poll until AirLink.exe is there.
    if AL.auto_pending and core.auto_tune_due({
        in_vehicle = AL.game.in_vehicle, tuned = AL.game.tuned, suppressed = AL.auto_suppressed,
        wanted = AL.prefs.start_on_airlink or AL.prefs.last_airlink, alive = state() ~= nil,
        now = now, after = AL.auto_after }) then
        AL.auto_pending = false
        set_tuned(true)
        say("Tuned to AirLink", 2)
    elseif AL.game.tuned then
        AL.auto_pending = false
    end
    return was ~= AL.game.in_vehicle
end

-- ---------------------------------------------------------------- lyrics as the game's subtitles

-- Lyrics only while AirLink is what the player hears: tuned (car radio or pocket radio) and the song playing.
local function lyrics_audible(s)
    return core.lyrics_audible({ tuned = AL.game.tuned, in_vehicle = AL.game.in_vehicle, pocket = AL.game.pocket,
        playing = s ~= nil and s.track ~= nil and s.track.playing == true })
end

local function sub_route() return core.subtitle_route(AL.prefs.subtitles, AL.sub_failed or not subs) end

local function update_subtitles()
    if not subs then return end
    if not AL.sub then AL.sub = subs.new(subs.native_backend()) end
    local text, who, key = nil, nil, nil
    if sub_route() == "native" then
        local s = state()
        if s and lyrics_audible(s) and try("player", player) and not game_paused() then
            text, key = core.sub_line(s, AL.prefs, AL.clock - AL.model.recv_local)
            who = core.speaker_name(s.track)
        end
    end
    local ok, err = AL.sub:set(text, who, nil, nil, key)
    if not ok then
        AL.sub_failed = true
        log_once("native subtitles", err)
        AL.sub:clear()
    end
end

local function run_timers(now)
    local keep = {}
    for _, t in ipairs(AL.timers) do
        if now >= t.at then try("timer", t.fn) else keep[#keep + 1] = t end
    end
    AL.timers = keep
end

local function on_update(delta)
    AL.clock = AL.clock + (tonumber(delta) or 0) * 1000
    local now = AL.clock
    if #AL.timers > 0 then run_timers(now) end

    if now >= AL.next_read then
        AL.next_read = now + READ_EVERY_MS
        AL.model:feed(read_file(FILE_STATE), now)
    end
    if now >= AL.next_vehicle then
        AL.next_vehicle = now + VEHICLE_EVERY_MS
        poll_game(now)
    end
    if now >= AL.next_game then
        AL.next_game = now + GAME_EVERY_MS
        write_game(true)          -- about twice a second
    elseif AL.last_game_json == nil then
        write_game(true)          -- set_tuned asked for an immediate write
    else
        write_game(false)         -- only if something changed (e.g. got out of the vehicle)
    end
    try("subtitles", update_subtitles)
    -- The boost slider sends once it rests for a moment (not every frame while dragging).
    if AL.ui.boost_pending and now - (AL.ui.boost_at or 0) >= 150 then
        if state() then send(core.cmd.set_boost(AL.ui.boost_pending)) end
        AL.ui.boost_pending = nil
    end
    if AL.prefs_dirty and now > 0 then save_prefs() end
end

-- ---------------------------------------------------------------- actions (menu buttons and hotkeys)

local function act(name)
    local fn = core.cmd[name]
    if fn then send(fn()) end
end

local function toggle_play()
    local s = state()
    local playing = s and s.track and s.track.playing
    send(playing and core.cmd.pause() or core.cmd.play())
end

local function answer(id, what)
    if send(core.cmd.answer(id, what)) then AL.model:mark_answered(id) end
end

local function answer_first(what)
    local p = AL.model:pending(AL.clock)
    if p and state() then answer(p.id, what) end
end

local function toggle_hide_lyrics()
    AL.prefs.hide_lyrics = not AL.prefs.hide_lyrics
    AL.prefs_dirty = true
    say(AL.prefs.hide_lyrics and "Lyrics hidden" or "Lyrics shown", 2)
end

-- ---------------------------------------------------------------- ImGui helpers

local function flags(...)
    local sum = 0
    for _, name in ipairs({ ... }) do
        local v = ImGuiWindowFlags and ImGuiWindowFlags[name]
        if type(v) == "number" then sum = sum + v end -- distinct bits, so + is an OR
    end
    return sum
end

local function cond_always() return (ImGuiCond and ImGuiCond.Always) or 1 end

-- Begin ... body ... End, End always runs.
local function window(title, closable, wflags, body)
    local a, b
    if closable then a, b = ImGui.Begin(title, true, wflags) else a, b = ImGui.Begin(title, wflags) end
    local open, shown = a, b
    if b == nil then open, shown = true, a end -- single return value: just "shown"
    if shown then
        local ok, err = pcall(body)
        if not ok then log_once("draw " .. title, err) end
    end
    ImGui.End()
    return open
end

-- Position a window by one of its points (pivot 0..1). `wkey` names the window whose last measured
-- width is used if this CET build has no pivot overload.
local function place(wkey, x, y, px, py)
    if AL.no_pivot then
        ImGui.SetNextWindowPos(x - px * (AL.w[wkey] or 0), y, cond_always())
        return
    end
    local ok = pcall(ImGui.SetNextWindowPos, x, y, cond_always(), px, py)
    if not ok then AL.no_pivot = true; log_once("pivot", "SetNextWindowPos pivot not available, centring by measured width") end
end

-- CET has no ImGui.GetDisplaySize (2026-12-14: "attempt to call field 'GetDisplaySize' (a nil value)").
-- It provides the global GetDisplayResolution(); keep ImGui's as a fallback for other builds.
local function display_size()
    local ok, w, h = pcall(function() return GetDisplayResolution() end)
    if not (ok and type(w) == "number" and type(h) == "number") then
        ok, w, h = pcall(function() return ImGui.GetDisplaySize() end)
    end
    if not (ok and type(w) == "number" and type(h) == "number" and w > 0 and h > 0) then return 1920, 1080 end
    return w, h
end

-- ---------------------------------------------------------------- HUD lyrics line

local function draw_hud()
    if sub_route() ~= "overlay" then return end
    local s = state()
    if not lyrics_audible(s) then return end
    local cur, nxt = core.hud_now(s, AL.prefs, AL.clock - AL.model.recv_local)
    if not cur then return end
    if not try("player", player) then return end -- main menu / loading
    if game_paused() then return end

    local dw, dh = display_size()
    local scale = AL.prefs.hud_scale
    local cs, ns = 1.7 * scale, 1.15 * scale
    local max_w = dw * 0.56
    local function m_cur(t) return (ImGui.CalcTextSize(t)) * cs end
    local function m_nxt(t) return (ImGui.CalcTextSize(t)) * ns end
    local l1 = core.wrap_text(cur, max_w, m_cur, 2)
    local l2 = nxt and core.wrap_text(nxt, max_w, m_nxt, 1) or {}
    if #l1 == 0 then return end
    local widest, pad = 0, 14
    for _, t in ipairs(l1) do widest = math.max(widest, m_cur(t)) end
    for _, t in ipairs(l2) do widest = math.max(widest, m_nxt(t)) end

    place("hud", dw * 0.5, dh * AL.prefs.hud_y, 0.5, 1.0)
    ImGui.SetNextWindowBgAlpha(0.30)
    local f = flags("NoTitleBar", "NoResize", "NoMove", "NoScrollbar", "NoCollapse", "NoSavedSettings",
        "NoInputs", "NoFocusOnAppearing", "NoNav", "AlwaysAutoResize")
    window("##AirLinkHud", nil, f, function()
        AL.w.hud = ImGui.GetWindowWidth()
        local function line(t, sc, m, r, g, b, a)
            ImGui.SetWindowFontScale(sc)
            ImGui.SetCursorPosX(pad + (widest - m(t)) / 2)
            ImGui.TextColored(r, g, b, a, t)
        end
        for _, t in ipairs(l1) do line(t, cs, m_cur, 1, 1, 1, 1) end
        for _, t in ipairs(l2) do line(t, ns, m_nxt, 0.78, 0.78, 0.82, 0.65) end
        ImGui.SetWindowFontScale(1.0)
    end)
end

-- ---------------------------------------------------------------- approval pop-up

local function draw_approval()
    local s = state()
    if not s then return end
    local p = AL.model:pending(AL.clock)
    if not p then return end
    local dw, dh = display_size()
    place("approval", dw * 0.5, dh * 0.16, 0.5, 0.0)
    ImGui.SetNextWindowBgAlpha(0.85)
    local f = flags("NoTitleBar", "NoResize", "NoMove", "NoScrollbar", "NoCollapse", "NoSavedSettings",
        "NoFocusOnAppearing", "NoNav", "AlwaysAutoResize")
    if not AL.overlay then f = f + flags("NoInputs") end
    window("##AirLinkApproval", nil, f, function()
        AL.w.approval = ImGui.GetWindowWidth()
        ImGui.Text(p.label .. " wants to stream")
        ImGui.Text(string.format("%d s left", p.seconds_left))
        if AL.overlay then
            if ImGui.Button("Allow once") then answer(p.id, "once") end
            ImGui.SameLine()
            if ImGui.Button("Always") then answer(p.id, "always") end
            ImGui.SameLine()
            if ImGui.Button("Deny") then answer(p.id, "deny") end
            ImGui.SameLine()
            if ImGui.Button("Block") then answer(p.id, "block") end
        else
            ImGui.TextColored(0.7, 0.7, 0.75, 1, "Use the AirLink Allow / Deny hotkeys (CET Bindings),")
            ImGui.TextColored(0.7, 0.7, 0.75, 1, "or open the CET overlay to click.")
        end
    end)
end

-- ---------------------------------------------------------------- menu

local SOURCES = { { "pc", "PC apps" }, { "folder", "Music folder" }, { "airplay", "iPhone" } }
local SOURCE_NAMES = { pc = "PC (browser / apps)", folder = "Music folder", airplay = "iPhone (AirPlay)" }

local function grey(t) ImGui.TextColored(0.7, 0.7, 0.75, 1, t) end
local function warn(t) ImGui.TextColored(1, 0.8, 0.4, 1, t) end

-- iPhone-only settings: who may connect, password, the name the phone shows.
local function draw_iphone_settings(st, interactive)
    if not interactive then
        ImGui.Text("Access: " .. tostring(core.access_mode(st.mode)) .. ", password " .. (st.password_set and "set" or "not set"))
        return
    end
    local mode = core.access_mode(st.mode)
    for _, m in ipairs({ { "ask", "Ask" }, { "allowlist", "Allow list" }, { "open", "Open" } }) do
        if ImGui.RadioButton(m[2], mode == m[1]) and mode ~= m[1] then send(core.cmd.set_mode(m[1])) end
        ImGui.SameLine()
    end
    ImGui.NewLine()
    ImGui.Text("Password: " .. (st.password_set and "set" or "not set"))
    AL.ui.password = ImGui.InputText("##alpw", AL.ui.password, 64, (ImGuiInputTextFlags and ImGuiInputTextFlags.Password) or 0) or AL.ui.password
    ImGui.SameLine()
    if ImGui.Button("Set password") and AL.ui.password ~= "" then
        send(core.cmd.set_password(AL.ui.password)); AL.ui.password = ""
    end
    ImGui.SameLine()
    if ImGui.Button("Clear") then send(core.cmd.set_password(nil)); AL.ui.password = "" end
    if not AL.ui.name_loaded and st.receiver_name ~= "" then AL.ui.name, AL.ui.name_loaded = st.receiver_name, true end
    ImGui.Text("Name on the iPhone")
    AL.ui.name = ImGui.InputText("##alname", AL.ui.name, 64) or AL.ui.name
    ImGui.SameLine()
    if ImGui.Button("Apply") then send(core.cmd.set_name(AL.ui.name)) end
end

local function draw_menu_body(s, interactive)
    if not s then
        ImGui.TextColored(1, 0.6, 0.4, 1, "AirLink is not running.")
        ImGui.TextWrapped("AirLink runs inside the game from bin\\x64\\plugins\\AirLink.asi. Check that it is installed; see AirLink-asi.log next to it.")
        return
    end
    local st = s.settings
    local follow = core.source_of(st)

    -- Music source
    ImGui.Text("Music from")
    if interactive then
        for _, m in ipairs(SOURCES) do
            if ImGui.RadioButton(m[2] .. "##src", follow == m[1]) and follow ~= m[1] then send(core.cmd.set_follow(m[1])) end
            ImGui.SameLine()
        end
        ImGui.NewLine()
    else
        ImGui.Text(SOURCE_NAMES[follow])
    end
    if follow == "pc" then
        grey("Play music in any app or browser on this PC. The radio")
        grey("on / off plays and pauses it.")
    elseif follow == "folder" then
        grey("AirLink plays the songs in this folder while the radio is on.")
        if interactive then
            if not AL.ui.folder_loaded and (st.music_folder or "") ~= "" then
                AL.ui.folder, AL.ui.folder_loaded = st.music_folder, true
            end
            AL.ui.folder = ImGui.InputText("##alfolder", AL.ui.folder or "", 260) or AL.ui.folder
            ImGui.SameLine()
            if ImGui.Button("Use") then send(core.cmd.set_music_folder(AL.ui.folder)) end
            if ImGui.IsItemHovered() then ImGui.SetTooltip("Empty = your Music folder. Sub-folders are included.") end
            local v, pressed = ImGui.Checkbox("Shuffle", st.shuffle == true)
            if pressed then send(core.cmd.set_shuffle(v)) end
        else
            ImGui.Text(tostring(st.music_folder or ""))
        end
        if (st.folder_note or "") ~= "" then
            local bad = not st.folder_note:match("^%d+ song")
            if bad then warn(st.folder_note) else grey(st.folder_note) end
        end
    else
        if st.receiver then
            grey("On the iPhone: Control Center > AirPlay > " .. tostring(st.receiver_name))
        else
            grey("Starting the AirPlay receiver...")
        end
        if interactive then
            if ImGui.CollapsingHeader("iPhone settings") then draw_iphone_settings(st, interactive) end
        else
            draw_iphone_settings(st, interactive)
        end
    end

    -- Now playing
    ImGui.Separator()
    local t = s.track
    if t then
        ImGui.Text((t.title ~= "" and t.title or "(untitled)") .. (t.artist ~= "" and (" - " .. t.artist) or ""))
        local pos = AL.model:position(AL.clock)
        if pos then ImGui.Text(core.fmt_time(pos) .. " / " .. core.fmt_time(t.duration_ms) .. (t.playing and "" or "  (paused)")) end
        if interactive then
            if ImGui.Button("Prev") then act("prev") end
            ImGui.SameLine()
            if ImGui.Button(t.playing and "Pause" or "Play") then toggle_play() end
            ImGui.SameLine()
            if ImGui.Button("Next") then act("next") end
        end
    else
        grey("Nothing playing")
    end

    -- Volume (AirLink's own output: iPhone and music folder; PC apps play through Windows)
    if follow ~= "pc" then
        ImGui.Separator()
        if interactive then
            local shown = AL.ui.boost_pending or math.floor((tonumber(st.boost_db) or 0) + 0.5)
            local v, changed = ImGui.SliderInt("Volume boost (dB)", shown, core.BOOST_MIN, core.BOOST_MAX)
            if changed and v ~= shown then AL.ui.boost_pending, AL.ui.boost_at = v, AL.clock end
            if ImGui.IsItemHovered() then ImGui.SetTooltip("Louder or quieter than the game's radio volume. A limiter stops distortion.") end
            local on, pressed = ImGui.Checkbox("Auto level (even out quiet and loud songs)", st.auto_level == true)
            if pressed then send(core.cmd.set_auto_level(on)) end
        else
            ImGui.Text(string.format("Volume boost: %+d dB%s", math.floor((tonumber(st.boost_db) or 0) + 0.5),
                st.auto_level and ", auto level" or ""))
        end
    end

    -- Lyrics
    ImGui.Separator()
    if interactive then
        ImGui.Text("Lyrics")
        for _, m in ipairs({ { "game", "Subtitles" }, { "overlay", "Overlay" }, { "off", "Off" } }) do
            if ImGui.RadioButton(m[2] .. "##sub", AL.prefs.subtitles == m[1]) and AL.prefs.subtitles ~= m[1] then
                set_pref("subtitles", m[1]); AL.sub_failed = false -- a manual choice retries the native path
            end
            ImGui.SameLine()
        end
        ImGui.NewLine()
    else
        ImGui.Text("Lyrics: " .. AL.prefs.subtitles)
    end
    if AL.prefs.hide_lyrics then warn("Hidden with the hotkey") end
    if AL.prefs.subtitles == "game" and AL.sub_failed then
        warn("Game subtitles failed: using the overlay")
    elseif AL.prefs.subtitles == "game" and AL.sub_setting_off == true then
        warn("Dialogue subtitles are off in the game settings")
        ImGui.Text("(Settings > Accessibility > Subtitles). Or pick Overlay.")
    end
    if interactive and AL.prefs.subtitles ~= "off" then
        local o, ochanged = ImGui.SliderInt("Timing (ms)", AL.prefs.lyrics_offset_ms,
            core.LYRICS_OFFSET_MIN, core.LYRICS_OFFSET_MAX)
        if ochanged then AL.prefs.lyrics_offset_ms = core.lyrics_offset({ lyrics_offset_ms = o }); AL.prefs_dirty = true end
        if ImGui.IsItemHovered() then ImGui.SetTooltip("Negative = lyrics earlier. Default -1000.") end
        if sub_route() == "overlay" then
            local v, changed = ImGui.SliderFloat("Height", AL.prefs.hud_y, 0.3, 0.95, "%.2f")
            if changed then AL.prefs.hud_y = v; AL.prefs_dirty = true end
            v, changed = ImGui.SliderFloat("Size", AL.prefs.hud_scale, 0.6, 2.5, "%.2f")
            if changed then AL.prefs.hud_scale = v; AL.prefs_dirty = true end
        end
        if t and ImGui.Button("Wrong lyrics") then act("wrong_lyrics") end
    end

    -- Radio
    ImGui.Separator()
    if interactive then
        local v, pressed = ImGui.Checkbox("Start on AirLink in vehicles", AL.prefs.start_on_airlink)
        if pressed then set_pref("start_on_airlink", v) end
    end
    if not AL.radio then
        warn("Radio list entry: not available (use the Tune hotkey)")
    elseif #AL.radio.failed > 0 then
        warn("Radio list entry: partly missing (" .. table.concat(AL.radio.failed, ", ") .. ")")
    end

    if AL.notice and AL.clock < AL.notice_until then
        ImGui.Separator()
        ImGui.TextColored(1, 0.85, 0.4, 1, AL.notice)
    end
    if not interactive then
        ImGui.Separator()
        grey("Open the CET overlay to change these.")
    end
end

local function draw_menu()
    if not (AL.show_menu or (AL.overlay and not AL.dismissed)) then return end
    local interactive = AL.overlay
    local f = flags("AlwaysAutoResize", "NoSavedSettings")
    if not interactive then f = f + flags("NoInputs", "NoFocusOnAppearing", "NoNav", "NoMove") end
    local dw = display_size()
    if not interactive then place("menu", dw - 40, 60, 1, 0) end
    local open = window("AirLink", interactive and true or nil, f, function()
        AL.w.menu = ImGui.GetWindowWidth()
        draw_menu_body(state(), interactive)
    end)
    if interactive and open == false then AL.show_menu, AL.dismissed = false, true end
end

local function on_draw()
    if not AL.ready then return end
    try("hud", draw_hud)
    try("approval", draw_approval)
    try("menu", draw_menu)
end

-- ---------------------------------------------------------------- registration

registerForEvent("onInit", guard("onInit", function()
    load_prefs()
    install_radio_list()
    -- Start from a clean slate: not tuned, and tell AirLink.
    write_game(true)
    AL.ready = true
end))

registerForEvent("onUpdate", guard("onUpdate", on_update))
registerForEvent("onDraw", guard("onDraw", on_draw))
registerForEvent("onOverlayOpen", guard("onOverlayOpen", function() AL.overlay, AL.dismissed = true, false end))
registerForEvent("onOverlayClose", guard("onOverlayClose", function() AL.overlay = false end))
registerForEvent("onShutdown", guard("onShutdown", function()
    AL.game.in_vehicle, AL.game.tuned, AL.game.pocket = false, false, false
    if AL.sub then AL.sub:clear() end
    write_game(true)
    if state() then append_line(FILE_CMD, core.cmd.tuned(false)) end
end))

-- registerInput (not registerHotkey): a hotkey does not fire while a game key such as W is held.
-- The callback gets true on press and false on release; every action here runs on press only.
local function input(slug, label, fn)
    registerInput(slug, label, guard(slug, function(down) if down then fn() end end))
end

input("airlink_menu", "AirLink menu", function()
    AL.show_menu = not AL.show_menu
    AL.dismissed = false
end)
input("airlink_tune", "Tune AirLink radio", toggle_tune)
input("airlink_allow", "AirLink: allow request (once)", function() answer_first("once") end)
input("airlink_deny", "AirLink: deny request", function() answer_first("deny") end)
input("airlink_playpause", "AirLink: play / pause", toggle_play)
input("airlink_next", "AirLink: next track", function() act("next") end)
input("airlink_prev", "AirLink: previous track", function() act("prev") end)
input("airlink_hide_lyrics", "AirLink: show / hide lyrics", toggle_hide_lyrics)
