-- Plain-Lua (5.1) tests for the AirLink CET mod. Run:  lua airlink/cet/tests/run.lua
-- No game needed: the CET API (registerForEvent, registerInput, ImGui, Game) is stubbed.
local here = (arg and arg[0] or "run.lua"):gsub("\\", "/"):match("^(.*)/[^/]*$") or "."
local mod = here .. "/../AirLink/"
local fx = here .. "/fixtures/"
package.path = mod .. "?.lua;" .. package.path

local passed, failed = 0, 0
local function check(cond, name, extra)
    if cond then passed = passed + 1 else failed = failed + 1; io.stdout:write("FAIL: " .. name .. (extra and (" -> " .. tostring(extra)) or "") .. "\n") end
end
local function eq(a, b, name) check(a == b, name, tostring(a) .. " ~= " .. tostring(b)) end
local function readf(p) local f = assert(io.open(p, "rb")); local s = f:read("*a"); f:close(); return s end
local real_open = io.open

local core = require("airlink_core")
local jsonlib = require("airlink_json")
local decode = jsonlib.decode

-- ------------------------------------------------------------ JSON shapes produced by airlink-proto (Rust)
local playing = core.parse_state(readf(fx .. "state_playing.json"), decode)
check(playing ~= nil, "playing fixture parses")
eq(playing.track.title, 'Song "Quoted" \195\169\228\184\173', "title with quotes and UTF-8")
eq(playing.track.playing, true, "track.playing")
eq(playing.track.position_ms, 61500, "position_ms")
eq(playing.lyrics.cur, 'Current line \\ with "escapes"', "lyrics.cur escapes")
eq(playing.lyrics.shown, true, "lyrics.shown")
eq(playing.approvals[1].id, 7, "approval id")
eq(playing.approvals[1].seconds_left, 9, "approval seconds_left")
eq(playing.settings.mode, "ask", "settings.mode")
eq(playing.settings.password_set, true, "settings.password_set")
eq(playing.bridge_status, "connected", "bridge_status")

local idle = core.parse_state(readf(fx .. "state_idle.json"), decode)
check(idle ~= nil, "idle fixture parses (track null, cur null)")
eq(idle.track, nil, "idle: no track")
eq(#idle.approvals, 0, "idle: no approvals")
eq(core.hud_lines(idle, { hide_lyrics = false }), nil, "idle: no HUD line")

check(core.parse_state("", decode) == nil, "empty text rejected")
check(core.parse_state('{"v":1,"t_ms":5,"tr', decode) == nil, "truncated json rejected")
check(core.parse_state("[1,2]", decode) == nil, "non-object rejected")
check(core.parse_state('{"v":2,"t_ms":5}', decode) == nil, "future version rejected")
check(core.parse_state('{"v":1}', decode) == nil, "missing t_ms rejected")

-- ------------------------------------------------------------ commands: byte-identical to serde_json output
local want = {}
for line in readf(fx .. "cmds.jsonl"):gmatch("[^\n]+") do want[#want + 1] = line .. "\n" end
local C = core.cmd
local got = {
    C.answer(3, "once"), C.answer(4, "always"), C.answer(5, "deny"), C.answer(6, "block"),
    C.resync(), C.wrong_lyrics(), C.set_mode("allowlist"), C.set_password('p"w\\x'), C.set_password(nil),
    C.set_name('Night "City"'), C.tuned(true), C.tuned(false), C.pause(), C.play(), C.next(), C.prev(),
}
eq(#got, #want, "command count")
for i = 1, #want do eq(got[i], want[i], "cmd line " .. i) end
check(C.answer(1, "maybe") == nil, "bad answer refused")
check(C.set_mode("wide") == nil, "bad mode refused")
check(C.set_name("   ") == nil, "blank name refused")
eq(C.set_password(""), '{"t":"set_password","password":null}\n', "empty password clears")
eq(C.set_name("  Trim me "), '{"t":"set_name","name":"Trim me"}\n', "name trimmed")
-- Control characters and non-ASCII
eq(core.quote("a\nb\1\"\\"), '"a\\nb\\u0001\\"\\\\"', "quote control chars")
eq(core.quote("\195\169"), '"\195\169"', "quote keeps UTF-8")

-- game.json
eq(core.encode_game({ in_vehicle = true, tuned = true, radio_volume = 55, master_volume = 80 }),
    '{"in_vehicle":true,"tuned":true,"pocket":false,"radio_volume":55,"master_volume":80}', "game.json encoding")
eq(core.encode_game({ in_vehicle = false, tuned = true, pocket = true, radio_volume = 30, master_volume = 90 }),
    '{"in_vehicle":false,"tuned":true,"pocket":true,"radio_volume":30,"master_volume":90}', "game.json encoding: pocket radio")
eq(core.norm_volume(150, 0), 100, "volume clamps high")
eq(core.norm_volume(-3, 0), 0, "volume clamps low")
eq(core.norm_volume(nil, 42), 42, "volume default")
eq(core.norm_volume(0 / 0, 7), 7, "volume NaN default")
eq(core.norm_volume(12.5, 0), 12.5, "volume fraction kept")
eq(core.encode_game({}), '{"in_vehicle":false,"tuned":false,"pocket":false,"radio_volume":100,"master_volume":100}', "game.json defaults")

-- ------------------------------------------------------------ model: staleness, extrapolation, approvals
local raw = readf(fx .. "state_playing.json")
local m = core.new_model(decode)
check(m:get(0, nil) == nil, "no state before first read")
check(m:feed(raw, 1000), "first feed accepted")
check(m:get(1000, 1800000000000) ~= nil, "alive right after feed")
eq(m:position(1000), 61500, "position at receive")
eq(m:position(3500), 64000, "position extrapolated +2.5 s while playing")
check(not m:feed(raw, 1100), "identical text is not a new state")
check(m:get(1000 + 2999, nil) ~= nil, "alive at 2.999 s")
check(m:get(1000 + 3001, nil) == nil, "stale after 3 s without a new write")
check(m:get(1000, 1800000000000 + 4001) == nil, "stale by wall clock (old file left by a crash)")
check(m:get(1000, 1800000000000 + 3500) ~= nil, "wall clock within grace")
check(not m:feed('{"v":1,"t_ms":1,"se', 5000), "half-written file ignored")
check(m:get(1500, nil) ~= nil, "last good state kept after a bad read")
local raw2 = raw:gsub('"seq":42', '"seq":43'):gsub('"playing":true', '"playing":false')
check(m:feed(raw2, 9000), "new seq accepted")
eq(m:position(12000), 61500, "paused: position not extrapolated")
local raw3 = raw:gsub('"seq":42', '"seq":44'):gsub('"position_ms":61500', '"position_ms":199000')
m:feed(raw3, 20000)
eq(m:position(30000), 200000, "position clamped to duration")
-- missing file: dropped after 3 misses
m:feed(nil, 20100); m:feed(nil, 20200)
check(m.state ~= nil, "2 misses keep the state")
m:feed(nil, 20300)
check(m.state == nil, "3 misses drop the state")
-- approvals
local m2 = core.new_model(decode)
m2:feed(raw, 0)
local p = m2:pending(0)
eq(p.id, 7, "pending id"); eq(p.seconds_left, 9, "pending seconds at 0")
eq(m2:pending(2500).seconds_left, 7, "countdown advances")
eq(m2:pending(20000).seconds_left, 0, "countdown floors at 0")
m2:mark_answered(7)
eq(m2:pending(0), nil, "answered approval hidden")
m2:feed(raw:gsub('"seq":42', '"seq":50'):gsub('"approvals":%[.-%]', '"approvals":[]'), 100)
check(next(m2.answered) == nil, "answered ids forgotten once they leave the list")

-- ------------------------------------------------------------ HUD decisions and wrapping
local prefs = { hide_lyrics = false }
local c, n = core.hud_lines(playing, prefs)
eq(c, 'Current line \\ with "escapes"', "hud cur"); eq(n, "Next line", "hud next")
eq(core.hud_lines(playing, { hide_lyrics = true }), nil, "hidden by the user")
local noshow = core.parse_state(raw:gsub('"shown":true', '"shown":false'), decode)
eq(core.hud_lines(noshow, prefs), nil, "not shown by the display gate")
local off = core.parse_state(raw:gsub('"lyrics_enabled":true', '"lyrics_enabled":false'), decode)
eq(core.hud_lines(off, prefs), nil, "lyrics disabled in settings")
local measure = function(t) return #t * 10 end
local lines = core.wrap_text("one two three four five six", 100, measure, 2)
eq(#lines, 2, "wrap to 2 lines"); eq(lines[1], "one two", "wrap line 1"); eq(lines[2], "three...", "wrap cut with ellipsis")
eq(table.concat(core.wrap_text("short", 100, measure, 2), "|"), "short", "no wrap needed")
eq(#core.wrap_text("   ", 100, measure, 2), 0, "blank text")
eq(core.wrap_text("aaaaaaaaaaaaaaaaaaaa", 100, measure, 1)[1]:sub(-3), "...", "single long word is cut")
eq(core.fmt_time(61500), "1:01", "fmt_time"); eq(core.fmt_time(nil), "--:--", "fmt_time nil")

-- tune rules
eq(core.toggle_tuned(false, false), nil, "cannot tune outside a vehicle")
eq(core.toggle_tuned(false, true), true, "tune in a vehicle")
eq(core.toggle_tuned(true, true), false, "toggle off")
eq(core.settle_tuned(true, false), false, "leaving the vehicle un-tunes")
eq(core.settle_tuned(true, true), true, "staying keeps tuned")
eq(core.toggle_tuned(false, false, true), true, "tune on foot when the pocket radio is on")
eq(core.toggle_tuned(false, false, false), nil, "not on foot with the pocket radio off")
eq(core.toggle_tuned(true, false, true), false, "toggle off on foot")
local function st(t) t.tuned = true; return core.settle(t) end
eq(core.settle({ tuned = false }), "keep", "settle: not tuned")
eq(st({ in_vehicle = true }), "keep", "settle: in a vehicle")
eq(st({ pocket = true }), "keep", "settle: on the pocket radio")
eq(st({}), "drop", "settle: on foot, no hand-over: un-tune")
eq(st({ handover = true, pocket_on = true }), "confirm", "settle: hand-over done, pocket radio on")
eq(st({ handover = true, pocket_on = false }), "wait", "settle: hand-over pending")
eq(st({ handover = true, pocket_on = false, expired = true }), "drop", "settle: hand-over never came")
eq(st({ handover = true, pocket_on = nil }), "drop", "settle: no pocket radio API")
local pa = { on_foot = true, pocket_on = true, tuned = false, suppressed = false, wanted = true, alive = true, now = 10, after = 5 }
eq(core.pocket_auto_due(pa), true, "pocket auto: due")
pa.pocket_on = false; eq(core.pocket_auto_due(pa), false, "pocket auto: not while the pocket radio is off")
pa.pocket_on = true; pa.suppressed = true; eq(core.pocket_auto_due(pa), false, "pocket auto: not after a vanilla pick")
pa.suppressed = false; pa.alive = false; eq(core.pocket_auto_due(pa), false, "pocket auto: not while AirLink is down")
pa.alive = true; pa.on_foot = false; eq(core.pocket_auto_due(pa), false, "pocket auto: not in a vehicle")

-- subtitles + auto-connect rules
eq(core.subtitle_route("game", false), "native", "route: game")
eq(core.subtitle_route("game", true), "overlay", "route: game fails over to the overlay")
eq(core.subtitle_route("overlay", false), "overlay", "route: overlay")
eq(core.subtitle_route("off", true), "off", "route: off")
eq(core.speaker_name({ artist = "Band" }), "Band", "speaker: artist")
eq(core.speaker_name({ artist = "  " }), "AirLink", "speaker: blank artist")
eq(core.speaker_name(nil), "AirLink", "speaker: no track")
local due = { in_vehicle = true, tuned = false, suppressed = false, wanted = true, alive = true, now = 10, after = 5 }
eq(core.auto_tune_due(due), true, "auto: due")
due.alive = false; eq(core.auto_tune_due(due), false, "auto: not while AirLink is down")
due.alive = true; due.suppressed = true; eq(core.auto_tune_due(due), false, "auto: not after the player's choice")
due.suppressed = false; due.now = 4; eq(core.auto_tune_due(due), false, "auto: not before the delay")
do
    local subs = require("airlink_subs")
    local log_ = {}
    local be = { make = function(t, s) return { text = t, who = s } end,
                 show = function(l) log_[#log_ + 1] = "show:" .. l.text .. "/" .. l.who end,
                 hide = function(list) local t = {} for i, l in ipairs(list) do t[i] = l.text end log_[#log_ + 1] = "hide:" .. table.concat(t, "+") end }
    local d = subs.new(be)
    eq(subs.MAX_LINES, 2, "driver: two lines at most")
    check(d:set("a", "X"), "driver: set")
    d:set("a", "X"); d:set("b", "X")
    eq(table.concat(log_, " "), "show:a/X show:b/X", "driver: a new line goes under the last one, nothing hidden yet")
    d:set("c", "X")
    eq(table.concat(log_, " "), "show:a/X show:b/X show:c/X hide:a", "driver: the third line pushes the oldest out")
    d:set("c", "X", nil, nil, 1); d:set("c", "X", nil, nil, 2)
    eq(log_[#log_ - 1], "show:c/X", "driver: an equal line with a new key is a new line")
    log_ = {}; d:set(nil)
    eq(table.concat(log_, " "), "hide:c+c", "driver: hide everything in one call, oldest first")
    d:set("a", "X"); d:set("a", "Y")
    eq(table.concat(log_, " "), "hide:c+c show:a/X hide:a show:a/Y", "driver: a new speaker (song) starts from an empty panel")
    d:set("a", "Y", "radio")
    eq(log_[#log_], "show:a/Y", "driver: a new kind (got in) re-sends the line")
    be.show = function() error("nope") end
    local ok, err = d:set("c", "X")
    eq(ok, false, "driver: reports a failing game call")
    check(tostring(err):find("nope"), "driver: error text kept")
    eq(d:set("   ", "X"), true, "driver: blank text is just a hide")
end

-- ------------------------------------------------------------ whole init.lua with a stubbed CET
local tmp = (os.getenv("TEMP") or os.getenv("TMP") or "/tmp"):gsub("\\", "/") .. "/airlink_cet_test_" .. os.time() .. "_" .. math.random(1, 99999)
os.execute('mkdir "' .. tmp:gsub("/", "\\") .. '" 2>nul || mkdir -p "' .. tmp .. '"')
io.open = function(name, mode)  -- the mod opens relative names: the real CET resolves them in the mod folder
    if not name:find("[/\\]") then name = tmp .. "/" .. name end
    return real_open(name, mode)
end
local function tmpread(name) local f = real_open(tmp .. "/" .. name, "rb"); if not f then return nil end local s = f:read("*a"); f:close(); return s end
local function tmpwrite(name, s) local f = assert(real_open(tmp .. "/" .. name, "wb")); f:write(s); f:close() end
local function tmpremove(name) os.remove(tmp .. "/" .. name) end

local events, inputs, prints = {}, {}, {}
print = (function(orig) return function(...) local t = {} for i = 1, select("#", ...) do t[#t + 1] = tostring((select(i, ...))) end prints[#prints + 1] = table.concat(t, " ") end end)(print)
function registerForEvent(name, fn) events[name] = fn end
function registerInput(slug, label, fn) inputs[slug] = { label = label, fn = fn } end
os.time = function() return 1800000000 end

local bbs = { bools = {}, names = {} }
local veh = { radio_active = true, off_calls = 0, comp = { radioState = false } }
veh.bb = { SetBool = function(_, k, v) bbs.bools[k] = v end, SetName = function(_, k, v) bbs.names[k] = v end }
function veh:GetBlackboard() return self.bb end
function veh:GetVehicleComponent() return self.comp end
function veh:ToggleRadioReceiver(on) if on == false then self.radio_active = false; self.off_calls = self.off_calls + 1 end end
function veh:IsRadioReceiverActive() return self.radio_active end
local world; world = { player = { GetQuickSlotsManager = function() return world.qsm end }, vehicle = nil, master = 80, car = 55, port = 35, break_player = false }
Game = {
    GetPlayer = function() if world.break_player then error("boom: player") end return world.player end,
    GetMountedVehicle = function() return world.vehicle end,
    GetSettingsSystem = function() return { GetVar = function(_, group, name)
        -- Like 2.51: a group or var that is not in r6\config\settings\options.json is a fatal engine assert
        -- (the game crashes), not nil. Only these real (group, var) pairs may be read.
        local known = {
            ["/audio/volume"] = { MasterVolume = true, CarRadioVolume = true, RadioportVolume = true },
            ["/accessibility/subtitles"] = { Radio = true, Cinematic = true },
        }
        if not (known[group] and known[group][name]) then
            ENGINE_CRASHES = (ENGINE_CRASHES or 0) + 1
            error(("ENGINE CRASH: Could not find group/var %s %s in in game config system"):format(tostring(group), tostring(name)))
        end
        if group == "/accessibility/subtitles" then
            local sv = ({ Radio = world.subs_radio, Cinematic = world.subs_cinematic })[name]
            if sv == nil then return nil end
            return { GetValue = function() return sv end }
        end
        local v = ({ MasterVolume = world.master, CarRadioVolume = world.car, RadioportVolume = world.port })[name]
        if v == nil then return nil end
        return { GetValue = function() return v end }
    end } end,
    GetSystemRequestsHandler = function() return { IsGamePaused = function() return world.paused == true end } end,
    GetUISystem = function() return { QueueEvent = function() world.ui_events = (world.ui_events or 0) + 1 end } end,
    GetBlackboardSystem = function() return { Get = function() return { SetVariant = function(_, key, v)
        if world.sub_error then error("subtitle boom") end
        world.sub_calls[#world.sub_calls + 1] = { key = key, line = v.line, ids = v.ids }
    end } end } end,
}
world.sub_calls = {}
GetAllBlackboardDefs = function() return {
    Vehicle = { VehRadioState = "VehRadioState", VehRadioStationName = "VehRadioStationName" },
    UIGameData = { ShowDialogLine = "Show", HideDialogLine = "Hide", HideDialogLineByData = "HideByData" } } end
VehicleRadioSongChanged = { new = function() return {} end }
VehicleRadioEvent = { new = function(t) return t end }
scnDialogLineData = { new = function() return {} end }
CRUID = function(n) return { cruid = n } end
Enum = { new = function(_, v) return v end }
-- As 2.51 reads them: ShowDialogLine / HideDialogLineByData take array<scnDialogLineData>, HideDialogLine array<CRUID>.
ToVariant = function(v, ty)
    if type(v) == "table" and ty == "array:scnDialogLineData" then return { line = v[1], lines = v } end
    if type(v) == "table" and ty == "array:CRUID" then
        for _, id in ipairs(v) do if type(id) ~= "table" or id.cruid == nil then error("not a CRUID") end end
        return { ids = v }
    end
    error("bad ToVariant")
end

local ui = { begins = 0, ends = 0, texts = {}, buttons = {}, throw_in_text = false, clicks = {} }
ImGuiWindowFlags = setmetatable({}, { __index = function() return 0 end })
ImGuiCond = { Always = 1 }
ImGui = {
    Begin = function(title, a, b) ui.begins = ui.begins + 1; ui.last_title = title; return true end,
    End = function() ui.ends = ui.ends + 1 end,
    CalcTextSize = function(t) return #t * 8, 16 end,
    SetNextWindowPos = function() end, SetNextWindowBgAlpha = function() end,
    SetWindowFontScale = function() end, SetCursorPosX = function() end, GetWindowWidth = function() return 500 end,
    TextColored = function(r, g, b, a, t) if ui.throw_in_text then error("text boom") end ui.texts[#ui.texts + 1] = t end,
    Text = function(t) ui.texts[#ui.texts + 1] = t end, TextWrapped = function(t) ui.texts[#ui.texts + 1] = t end,
    Separator = function() end, SameLine = function() end, NewLine = function() end,
    Button = function(label) ui.buttons[#ui.buttons + 1] = label; return ui.clicks[label] == true end,
    Checkbox = function(label, v) return v, false end, RadioButton = function(label, active) ui.radios[label] = active; return ui.clicks[label] == true end,
    CollapsingHeader = function() return true end,
    SliderFloat = function(_, v) return v, false end, SliderInt = function(label, v) local x = ui.sliders and ui.sliders[label]; if x ~= nil then return x, true end return v, false end,
    IsItemHovered = function() return false end, SetTooltip = function() end, InputText = function(_, s) return s, false end,
}
function GetDisplayResolution() return 2560, 1440 end  -- CET's global
local function reset_ui() ui.begins, ui.ends, ui.texts, ui.buttons, ui.radios = 0, 0, {}, {}, {} end
local function has_text(sub) for _, t in ipairs(ui.texts) do if t:find(sub, 1, true) then return true end end return false end

-- Run init.lua the way CET does: in a sandbox env that has no `_G` (the real crash of 2026-12-14).
do
    local env = setmetatable({}, {
        __index = function(_, k) if k == "_G" then return nil end return _G[k] end,
        __newindex = function(_, k, v) _G[k] = v end,
    })
    local chunk = assert(loadfile(mod .. "init.lua"))
    setfenv(chunk, env)
    chunk()
end
for _, ev in ipairs({ "onInit", "onUpdate", "onDraw", "onOverlayOpen", "onOverlayClose", "onShutdown" }) do check(events[ev], "registered " .. ev) end
eq(inputs.airlink_menu.label, "AirLink menu", "menu input name")
eq(inputs.airlink_tune.label, "Tune AirLink radio", "tune input name")
tmpwrite("prefs.json", '{"start_on_airlink":false,"subtitles":"overlay"}') -- legacy flow below: hotkey, overlay HUD
events.onInit()
check(not tmpread("game.json"):find('"in_vehicle":true'), "game.json written on init")

local keepalive, kseq = false, 1000  -- AirLink rewrites state.json every second (new seq)
local function tick(n, dt)
    for i = 1, n do
        if keepalive and i % 5 == 1 then kseq = kseq + 1; tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":' .. kseq))) end
        events.onUpdate(dt or 0.1)
    end
end
local function press(slug) inputs[slug].fn(true); inputs[slug].fn(false) end

-- AirLink not running: nothing on screen, commands not queued
tick(5)
reset_ui(); events.onDraw(); eq(ui.begins, 0, "nothing drawn without AirLink")
press("airlink_next")
eq(tmpread("cmd.jsonl"), nil, "no command queued while AirLink is not running")

-- AirLink running: HUD
keepalive = true
tmpwrite("state.json", raw)
tick(3)
reset_ui(); events.onDraw()
check(not has_text("Next line"), "no lyrics while AirLink is not tuned (radio off)")
-- tuned in a vehicle: lyrics on
world.vehicle = veh; tick(6); press("airlink_tune"); tick(3)
reset_ui(); events.onDraw()
check(has_text('Current line \\ with "escapes"'), "HUD shows the current line")
check(has_text("Next line"), "HUD shows the next line")
-- song paused: lyrics off
tmpwrite("state.json", (raw:gsub('"playing":true', '"playing":false'):gsub('"seq":42', '"seq":43'))); keepalive = false; tick(2)
reset_ui(); events.onDraw(); check(not has_text("Next line"), "no lyrics while the song is paused")
keepalive = true; tmpwrite("state.json", raw); tick(2)
-- radio off again (player's choice), out of the vehicle: back to the legacy flow below
press("airlink_tune"); tick(2)
reset_ui(); events.onDraw(); check(not has_text("Next line"), "no lyrics after the radio is switched off")
world.vehicle = nil; tick(6); tmpremove("cmd.jsonl")
reset_ui(); events.onDraw()
eq(ui.begins, ui.ends, "Begin/End balanced (HUD + approval)")
check(has_text("Bob's iPad wants to stream"), "approval pop-up shown")
check(has_text("9 s left") or has_text("8 s left") or has_text("7 s left"), "approval seconds shown")

-- HUD hidden by hotkey, persisted
press("airlink_hide_lyrics"); tick(2)
reset_ui(); events.onDraw(); check(not has_text("Next line"), "HUD hidden after the hotkey")
check((tmpread("prefs.json") or ""):find('"hide_lyrics":true'), "hide choice saved")
press("airlink_hide_lyrics"); tick(1)

-- approval hotkey answers once and hides the pop-up
press("airlink_allow")
eq(tmpread("cmd.jsonl"), '{"t":"answer","id":7,"answer":"once"}\n', "allow hotkey writes the answer line")
reset_ui(); events.onDraw(); check(not has_text("wants to stream"), "pop-up gone after answering")
press("airlink_deny")  -- nothing pending: no new line
eq(tmpread("cmd.jsonl"), '{"t":"answer","id":7,"answer":"once"}\n', "deny with nothing pending writes nothing")
tmpremove("cmd.jsonl")

-- clicking in the pop-up (overlay open)
keepalive = false
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":60'):gsub('"id":7', '"id":8')))
tick(2); events.onOverlayOpen()
ui.clicks["Block"] = true; reset_ui(); events.onDraw(); ui.clicks["Block"] = nil
eq(tmpread("cmd.jsonl"), '{"t":"answer","id":8,"answer":"block"}\n', "Block button writes the answer line")
tmpremove("cmd.jsonl")
keepalive = true

-- menu: overlay open shows it; buttons act
reset_ui(); events.onDraw()
check(has_text("Music from"), "menu shows the music source")
check(has_text("Starting the AirPlay receiver"), "menu: iPhone source (older state without follow = AirPlay), receiver not up yet")
check(not has_text("Game bridge") and not has_text("Icon:") and not has_text("Status:"), "menu: no debug lines")
check(has_text('Song "Quoted" \195\169\228\184\173 - The Artist'), "menu shows now playing")
check(has_text("Lyrics"), "menu shows the lyrics section")
for _, x in ipairs(ui.buttons) do check(x ~= "Re-sync" and x ~= "Hide lyrics", "menu: dropped button " .. x .. " is gone") end
for _, b in ipairs({ "Wrong lyrics", "Prev", "Pause", "Next", "Set password", "Clear", "Apply" }) do
    local found = false for _, x in ipairs(ui.buttons) do if x == b then found = true end end
    check(found, "menu button " .. b)
end
ui.clicks["Pause"] = true; ui.clicks["Clear"] = true; ui.clicks["PC apps##src"] = true
reset_ui(); events.onDraw()
ui.clicks = {}
eq(tmpread("cmd.jsonl"), '{"t":"set_follow","follow":"pc"}\n{"t":"set_password","password":null}\n{"t":"pause"}\n', "menu buttons append lines (source, password, pause)")
tmpremove("cmd.jsonl")
-- PC source: no iPhone settings, a hint instead
keepalive = false
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":43'):gsub('"settings":{', '"settings":{"follow":"airplay","receiver":true,')))
tick(2); reset_ui(); events.onDraw()
check(has_text("On the iPhone: Control Center > AirPlay > Night City Radio"), "menu: iPhone source says where to pick AirLink")
-- the access mode shows as selected, whatever its spelling
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":47'):gsub('"mode":"ask"', '"mode":"AllowListOnly"')))
tick(2); reset_ui(); events.onDraw()
eq(ui.radios["Allow list"], true, "menu: the access mode in use is selected (AllowListOnly)")
eq(ui.radios["Ask"], false, "menu: the other modes are not")
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":44'):gsub('"settings":{', '"settings":{"follow":"pc",')))
tick(2); reset_ui(); events.onDraw()
check(has_text("Play music in any app or browser"), "menu: PC source explains itself")
local pw = false for _, x in ipairs(ui.buttons) do if x == "Set password" then pw = true end end
check(not pw, "menu: PC source hides the iPhone settings")
ui.clicks["PC apps##src"] = true; reset_ui(); events.onDraw(); ui.clicks = {}
eq(tmpread("cmd.jsonl"), nil, "menu: picking the source already used sends nothing")
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":45'):gsub('"settings":{', '"settings":{"follow":"folder","music_folder":"D:\\\\Songs","folder_note":"12 songs","shuffle":false,')))
tick(2); reset_ui(); events.onDraw()
check(has_text("12 songs") and has_text("plays the songs in this folder"), "menu: folder source shows the folder and the song count")
-- the boost slider sends one command after it rests, not one per frame
tmpremove("cmd.jsonl")
ui.sliders = { ["Volume boost (dB)"] = 5 }
for _ = 1, 3 do reset_ui(); events.onDraw(); tick(1, 0.016) end
eq(tmpread("cmd.jsonl"), nil, "boost: nothing sent while dragging")
ui.sliders = nil
tick(3)
eq(tmpread("cmd.jsonl"), '{"t":"set_boost","db":5}\n', "boost: one command when the slider rests")
tmpremove("cmd.jsonl")
ui.clicks["Use"] = true; reset_ui(); events.onDraw(); ui.clicks = {}
eq(tmpread("cmd.jsonl"), '{"t":"set_music_folder","path":"D:\\\\Songs"}\n', "menu: Use sends the folder (pre-filled from AirLink)")
tmpremove("cmd.jsonl")
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":46'):gsub('"settings":{', '"settings":{"follow":"folder","music_folder":"X","folder_note":"Folder not found: X",')))
tick(2); reset_ui(); events.onDraw()
check(has_text("Folder not found: X"), "menu: a bad folder is shown")
keepalive = true
tmpremove("cmd.jsonl")
events.onOverlayClose()

-- game.json: vehicle, volumes, tune, vanilla radio off
tick(6)
check(tmpread("game.json"):find('"in_vehicle":false'), "on foot")
check(tmpread("game.json"):find('"radio_volume":35'), "on foot: the pocket radio's volume (RadioportVolume) is written", tmpread("game.json"))
press("airlink_tune")
check(tmpread("cmd.jsonl") == nil, "cannot tune on foot (no command)")
world.vehicle = veh
tick(6)
local g = tmpread("game.json")
check(g:find('"in_vehicle":true'), "in vehicle written", g)
check(g:find('"radio_volume":55') and g:find('"master_volume":80'), "volumes written 0..100", g)
press("airlink_tune")
eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":true}\n', "tune hotkey sends tuned:true")
check(veh.off_calls >= 1 and veh.radio_active == false, "vanilla car radio switched off")
check(tmpread("game.json"):find('"tuned":true'), "game.json says tuned immediately")
tick(10)
check(tmpread("game.json"):find('"tuned":true'), "still tuned after a while")
-- player turns the vanilla radio on again: AirLink un-tunes
veh.radio_active = true; tick(10)
check(tmpread("game.json"):find('"tuned":true'), "vanilla radio back on inside the grace time is switched off again, not read as a choice")
eq(veh.radio_active, false, "grace: vanilla radio put back off")
tick(50); veh.radio_active = true; tick(30)
check(tmpread("game.json"):find('"tuned":false'), "vanilla radio on -> untuned")
check((tmpread("cmd.jsonl") or ""):find('{"t":"tuned","on":false}', 1, true), "untune line sent")
tmpremove("cmd.jsonl")
-- tune again, then leave the vehicle
press("airlink_tune"); tick(3)
world.vehicle = nil; tick(4)
check(tmpread("game.json"):find('"tuned":false') and tmpread("game.json"):find('"in_vehicle":false'), "leaving the vehicle un-tunes")
check((tmpread("cmd.jsonl") or ""):find('{"t":"tuned","on":false}', 1, true), "leaving sends tuned:false")
tmpremove("cmd.jsonl")

-- volumes unreadable: last values kept (no crash)
world.port = nil; tick(6)
check(tmpread("game.json"):find('"radio_volume":35'), "unreadable volume keeps the last value"); world.port = 35

-- paused game hides the HUD
world.paused = true; reset_ui(); events.onDraw(); check(not has_text("Next line"), "HUD hidden while paused"); world.paused = nil

-- tuned again for the stale/fresh checks
world.vehicle = veh; tick(6); press("airlink_tune"); tick(3); tmpremove("cmd.jsonl")
-- stale state: AirLink went away
keepalive = false
tick(40)
reset_ui(); events.onDraw(); eq(ui.begins, 0, "stale state: nothing drawn")
press("airlink_next"); eq(tmpread("cmd.jsonl"), nil, "stale state: no command queued")
-- fresh again
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":99'))); tick(2); keepalive = true
reset_ui(); events.onDraw(); check(has_text("Next line"), "HUD back when AirLink returns")

-- the menu hotkey pins a read-only window without the overlay
press("airlink_menu"); reset_ui(); events.onDraw()
check(has_text("Open the CET overlay to change these."), "pinned menu is read-only without the overlay")
check(#ui.buttons == 0, "no buttons without the overlay")
press("airlink_menu")

-- ---- error containment
local before = #prints
world.break_player = true
for _ = 1, 30 do events.onUpdate(0.1) end
reset_ui(); events.onDraw()
check(#prints > before, "error was logged")
check(prints[#prints]:find("%[AirLink%]") ~= nil, "log line carries the prefix", prints[#prints])
local n_logged = #prints
for _ = 1, 30 do events.onUpdate(0.1) end
eq(#prints, n_logged, "the same error is logged only once")
world.break_player = false
ui.throw_in_text = true
reset_ui(); events.onDraw()
eq(ui.begins, ui.ends, "End still called when drawing throws")
ui.throw_in_text = false
keepalive = false
tmpwrite("state.json", "garbage {{{")
tick(5)
local ok_garbage = pcall(events.onUpdate, 0.1)
check(ok_garbage, "garbage state.json does not raise")
IO_OK = true

events.onShutdown()
check(tmpread("game.json"):find('"tuned":false'), "shutdown writes tuned:false")

-- ------------------------------------------------------------ station-list entry (airlink_radio.lua)
do
    local radio = require("airlink_radio")
    -- pure helpers
    eq(radio.parse_fm("99.9 Impulse"), 99.9, "parse_fm leading")
    eq(radio.parse_fm("Impulse 99,9"), 99.9, "parse_fm trailing, comma")
    eq(radio.parse_fm("No Station"), nil, "parse_fm none")
    eq(radio.parse_fm(nil), nil, "parse_fm nil")
    local function fmo(x) return x.fm end
    local ins = radio.insert_sorted({ { fm = nil }, { fm = 89 }, { fm = 99 }, { fm = 110 } }, { fm = 108, me = true }, 108, fmo)
    eq(#ins, 5, "insert_sorted adds one")
    eq(ins[4].me, true, "insert_sorted goes before the first higher fm")
    local ins2 = radio.insert_sorted({ { fm = nil }, { fm = 89 } }, { me = true }, 108, fmo)
    eq(ins2[3].me, true, "insert_sorted appends when nothing is higher")
    eq(#radio.insert_sorted({}, { me = true }, 108, fmo), 1, "insert_sorted into an empty list")

    -- ---- a tiny game engine: classes with base methods, Override chains and observers
    local E
    local function reset_engine()
        E = { over = {}, before = {}, after = {}, base = {}, flats = {}, activate_calls = 0, toggles = 0, queued = {}, player_events = {}, pocket_log = {} }
        -- PocketRadio::HandleVehicleRadioEvent as the engine does it: set the station, then switch on / off
        E.pocket_handle = function(ev)
            if E.pocket_ignores then return end
            local p = world.pocket
            if ev.setStation then p.m_station = ev.station end
            if ev.toggle then p:TurnOn(true) else p:TurnOff(true) end
        end
    end
    local function key(c, f) return c .. "::" .. f end
    local function reg(t, c, f, fn) local k = key(c, f); t[k] = t[k] or {}; table.insert(t[k], fn) end
    local function install_engine_globals()
        Override = function(c, f, fn) assert(type(fn) == "function"); reg(E.over, c, f, fn) end
        Observe = function(c, f, fn) reg(E.before, c, f, fn) end
        ObserveAfter = function(c, f, fn) reg(E.after, c, f, fn) end
        TweakDB = {
            CloneRecord = function(_, name, base)
                if E.fail_icon and name:find("^UIIcon") then error("no such base record") end
                E.flats[name .. ".__base"] = base
            end,
            SetFlat = function(_, path, v) E.flats[path] = v end,
        }
        TweakDBInterface = { GetRadioStationRecord = function(name)
            if E.flats[name .. ".__base"] == nil then return nil end
            return { name = name, Index = function() return E.flats[name .. ".index"] end,
                     DisplayName = function() return E.flats[name .. ".displayName"] end }
        end }
        TweakDBInterface.GetUIIconRecord = function(name)
            if E.flats[name .. ".__base"] == nil then return nil end
            return { name = name }
        end
        CName = { add = function() end }
        -- player quick slots: SendRadioEvent goes through the Override chain; the vehicle event it queues
        -- switches the vehicle receiver off and (worst case) raises the toggle observers, like ToggleRadioReceiver
        world.qsm = { PlayerVehicleID = 1 }
        world.qsm.Player = { QueueEventForEntityID = function(_, id, ev)
            E.queued[#E.queued + 1] = ev
            if ev.toggle == false then
                veh.radio_active = false
                for _, o in ipairs(E.before["VehicleComponent::OnRadioToggleEvent"] or {}) do o({}, {}) end
                for _, o in ipairs(E.after["VehicleComponent::OnRadioToggleEvent"] or {}) do o({}, {}) end
            end
        end }
        world.qsm.Player.QueueEvent = function(_, ev) E.player_events[#E.player_events + 1] = ev; E.pocket_handle(ev) end
        -- the pocket radio: methods run through the Override / observer chains like the game's
        world.pocket = { m_isOn = false, m_station = 2 }  -- ONLY the m_ spelling (2.51 script names)
        function world.pocket:TurnOn(x) return E.invoke("PocketRadio", "TurnOn", true, self, x) end
        function world.pocket:TurnOff(x) return E.invoke("PocketRadio", "TurnOff", true, self, x) end
        world.player.GetPocketRadio = function() return world.pocket end
        world.qsm.SendRadioEvent = function(self, t, st, station) return E.invoke("QuickSlotsManager", "SendRadioEvent", true, self, t, st, station) end
        Game.GetResourceDepot = function() if E.depot == nil then error("no depot") end return { ResourceExists = function() return E.depot end } end
        inkAnimOptions = { new = function() return {} end }
        inkWidgetRef = { SetVisible = function(r, v) r.visible = v end }
        inkTextRef = { SetText = function(r, t) r.text = t end }
        RadioListItemData = { new = function(t) return { record = t.record } end }
        RadioStationDataProvider = { GetStationsCount = function() return 4 end }
        GetLocalizedText = function(x) return tostring(x) end
    end
    local function vrec(idx, name) return { Index = function() return idx end, DisplayName = function() return name end } end
    local vanilla = { vrec(0, "No Station"), vrec(1, "89.3 Radio Vexelstrom"), vrec(2, "99.9 Impulse"), vrec(3, "107.5 Morro Rock") }
    -- invoke(class, fn, isMethod, self, ...): before observers, the Override chain (last registered runs first), base, after observers
    local function invoke(c, f, is_method, self, ...)
        local k = key(c, f)
        local args = { n = select("#", ...), ... }
        local function callargs(...) if is_method then return self, ... end return ... end
        for _, o in ipairs(E.before[k] or {}) do o(callargs(unpack(args, 1, args.n))) end
        local chain = E.over[k] or {}
        local function run(i, ...)
            if i == 0 then return E.base[k](callargs(...)) end
            local n = select("#", ...)
            local a = { ... }
            a[n + 1] = function(...) return run(i - 1, ...) end
            return chain[i](callargs(unpack(a, 1, n + 1)))
        end
        local r = run(#chain, unpack(args, 1, args.n))
        for _, o in ipairs(E.after[k] or {}) do o(callargs(unpack(args, 1, args.n))) end
        return r
    end
    local function install_bases()
        E.base["VehiclesManagerDataHelper::GetRadioStations;GameObject"] = function()
            local t = {}
            for i, r in ipairs(vanilla) do t[i] = { record = r } end
            return t
        end
        E.base["VehicleRadioPopupGameController::Activate"] = function(this)
            E.activate_calls = E.activate_calls + 1
            if world.vehicle then veh.radio_active = true
            else -- on foot the vanilla pick goes to the pocket radio
                world.pocket.m_station = this.m_selectedItem:GetStationData().record:Index()
                world.pocket:TurnOn(true)
            end
        end
        E.base["PocketRadio::TurnOn"] = function(self) self.m_isOn = true; E.pocket_log[#E.pocket_log + 1] = "on" end
        E.base["PocketRadio::TurnOff"] = function(self) self.m_isOn = false; self.m_station = -1; E.pocket_log[#E.pocket_log + 1] = "off" end
        E.base["PocketRadio::HandleRadioToggleEvent"] = function() end
        E.base["VehicleObject::WasRadioReceiverPlaying"] = function() return false end
        E.base["VehicleObject::GetCurrentRadioIndex"] = function() return 2 end
        E.base["VehicleComponent::OnRadioToggleEvent"] = function() E.toggles = E.toggles + 1; veh.radio_active = not veh.radio_active end
        E.base["QuickSlotsManager::SendRadioEvent"] = function(_, t, st, station) E.vanilla_send = station end
        E.base["PocketRadio::HandleVehicleRadioStationChanged"] = function(_, evt) E.pocket_station = evt.radioIndex end
        E.base["VehicleSummonWidgetGameController::TryShowVehicleRadioNotification"] = function() end
        for _, k in ipairs({ "VehicleRadioPopupGameController::SetupData", "VehicleRadioPopupGameController::SetTrackName",
            "RadioStationListItemController::UpdateEquializer", "VehicleObject::NextRadioReceiverStation", "VehicleObject::PrevRadioReceiverStation" }) do
            E.base[k] = function() end
        end
    end
    -- RadioExt stand-in: the same two overrides it really installs (re-sorts by the number in the name, unknown = 0;
    -- Activate handles its own stations by name and otherwise calls wrapped).
    local function install_radioext_standin()
        Override("VehiclesManagerDataHelper", "GetRadioStations;GameObject", function(player, wrapped)
            local st = wrapped(player)
            local no = table.remove(st, 1)
            local sorted = {}
            for _, v in ipairs(st) do sorted[#sorted + 1] = { d = v, fm = radio.parse_fm(GetLocalizedText(v.record:DisplayName())) or 0 } end
            sorted[#sorted + 1] = { d = { record = vrec(4, "69.9 Ext Station") }, fm = 69.9 }
            table.sort(sorted, function(a, b) return a.fm < b.fm end)
            local out = { no }
            for _, v in ipairs(sorted) do out[#out + 1] = v.d end
            return out
        end)
        Override("VehicleRadioPopupGameController", "Activate", function(this, wrapped)
            if this.m_selectedItem:GetStationData().record:DisplayName() == "69.9 Ext Station" then E.ext_activate = (E.ext_activate or 0) + 1 return end
            wrapped()
        end)
        -- the other parts of RadioExt's CET side that touch the pocket radio (observersV.lua)
        Override("QuickSlotsManager", "SendRadioEvent", function(this, toggle, setStation, station, wrapped)
            if station == 4 then E.ext_send = (E.ext_send or 0) + 1 return end -- its own custom index
            wrapped(toggle, setStation, station)
        end)
        Override("PocketRadio", "HandleVehicleRadioStationChanged", function(this, evt, wrapped) wrapped(evt) end)
        Override("PocketRadio", "HandleRadioToggleEvent", function(this, evt, wrapped) wrapped(evt) end)
        Override("VehicleObject", "WasRadioReceiverPlaying", function(this, wrapped) return wrapped() end)
        Override("VehicleObject", "GetCurrentRadioIndex", function(this, wrapped) return wrapped() end)
        ObserveAfter("PocketRadio", "TurnOn", function() E.ext_turnon = (E.ext_turnon or 0) + 1 end)
        ObserveAfter("PocketRadio", "TurnOff", function() E.ext_turnoff = (E.ext_turnoff or 0) + 1 end)
    end

    local function run_init()
        local env = setmetatable({}, { __index = function(_, k) if k == "_G" then return nil end return _G[k] end, __newindex = function(_, k, v) _G[k] = v end })
        local chunk = assert(loadfile(mod .. "init.lua")); setfenv(chunk, env); chunk()
    end
    local function load_mod(before_mod, after_mod, prefs_json)
        tmpwrite("prefs.json", prefs_json or '{"start_on_airlink":false,"last_airlink":false,"subtitles":"overlay"}')
        reset_engine(); E.invoke = invoke; install_engine_globals(); install_bases()
        if before_mod then before_mod() end
        run_init()
        events.onInit()
        if after_mod then after_mod() end
        tmpremove("cmd.jsonl")
    end
    -- Like the real game (seen 2026-12-14): ToggleRadioReceiver(false) raises the radio-toggle event,
    -- so the observers fire. The base handler is not run again (the radio is already off).
    local real_toggle = veh.ToggleRadioReceiver
    veh.ToggleRadioReceiver = function(self, on)
        real_toggle(self, on)
        if E and on == false then
            for _, o in ipairs(E.before["VehicleComponent::OnRadioToggleEvent"] or {}) do o({}, {}) end
            for _, o in ipairs(E.after["VehicleComponent::OnRadioToggleEvent"] or {}) do o({}, {}) end
        end
    end
    local function popup_pick(rec)
        local popup = { m_selectedItem = { GetStationData = function() return { record = rec } end } }
        invoke("VehicleRadioPopupGameController", "Activate", true, popup)
    end
    local function list()
        return invoke("VehiclesManagerDataHelper", "GetRadioStations;GameObject", false, nil, world.player)
    end
    local function airlink_rec() return TweakDBInterface.GetRadioStationRecord("RadioStation.AirLinkCET") end
    local function names(l) local t = {} for _, it in ipairs(l) do t[#t + 1] = GetLocalizedText(it.record:DisplayName()) end return table.concat(t, "|") end
    local function equalizer_for(rec)
        local ctl = { m_stationData = { m_record = rec }, shown = nil }
        ctl.m_equilizerIcon = { SetVisible = function(_, v) ctl.shown = v end }
        ctl.m_codeTLicon = { SetVisible = function() end }
        invoke("RadioStationListItemController", "UpdateEquializer", true, ctl)
        return ctl.shown
    end

    local scenarios = {
        { "alone", nil, nil },
        { "RadioExt loaded first (AirLink outermost)", install_radioext_standin, nil },
        { "RadioExt loaded after (RadioExt outermost)", nil, install_radioext_standin },
    }
    for _, sc in ipairs(scenarios) do
        local label = sc[1]
        keepalive = false
        load_mod(sc[2], sc[3])
        veh.radio_active = true; veh.off_calls = 0
        world.vehicle = veh; world.paused = nil
        keepalive = true; tick(8)
        local ar = airlink_rec()
        check(ar ~= nil, label .. ": station record created")
        eq(E.flats["RadioStation.AirLinkCET.displayName"], "404.0 AirLink", label .. ": display name carries the frequency")
        eq(E.flats["RadioStation.AirLinkCET.icon"], "UIIcon.AirLinkStation", label .. ": custom icon record used (depot cannot say: counts as installed)")
        eq(E.flats["UIIcon.AirLinkStation.atlasResourcePath"], "base\\gameplay\\gui\\airlink\\airlink_icon.inkatlas", label .. ": atlas path")
        eq(E.flats["UIIcon.AirLinkStation.atlasPartName"], "airlink", label .. ": atlas part")
        check((E.flats["RadioStation.AirLinkCET.index"] or 0) >= 4 + 100, label .. ": index beyond vanilla and RadioExt")
        local l = list()
        local n = 0 for _, it in ipairs(l) do if GetLocalizedText(it.record:DisplayName()) == "404.0 AirLink" then n = n + 1 end end
        eq(n, 1, label .. ": exactly one AirLink item in the list")
        eq(l[1].record:DisplayName(), "No Station", label .. ": No Station stays first")
        check(names(l):find("99.9 Impulse", 1, true) and names(l):find("107.5 Morro Rock", 1, true), label .. ": vanilla stations kept", names(l))
        if not sc[2] and not sc[3] then eq(l[#l].record:DisplayName(), "404.0 AirLink", label .. ": sorted last (404.0)") end

        -- select AirLink
        E.activate_calls = 0
        popup_pick(ar)
        eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":true}\n', label .. ": selecting AirLink sends only tuned on (our own radio-off is not read as the player's)")
        eq(E.activate_calls, 0, label .. ": the game's Activate is not run for AirLink")
        eq(veh.radio_active, false, label .. ": vanilla radio switched off")
        eq(E.vanilla_send, nil, label .. ": the game never sees our station index (no vanilla audio)")
        check(#E.queued >= 1, label .. ": a vehicle event was queued"); eq(E.queued[1] and E.queued[1].toggle, false, label .. ": the vehicle receiver got a switch-off event")
        eq(bbs.bools.VehRadioState, true, label .. ": game told the radio is on (blackboard)")
        eq(veh.comp.radioState, true, label .. ": game told the radio is on (component)")
        eq(bbs.names.VehRadioStationName, "404.0 AirLink", label .. ": game told the station name")
        check((world.ui_events or 0) >= 1, label .. ": song-changed event queued")
        check(tmpread("game.json"):find('"tuned":true'), label .. ": game.json tuned")
        tick(80)
        check(tmpread("game.json"):find('"tuned":true'), label .. ": no un-tune loop: still tuned after the self-caused toggle events")
        eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":true}\n', label .. ": no stray tuned-off line")
        -- HUD radio widget shows the station and the track
        local wctl = { rootWidget = { SetVisible = function() end }, PlayAnimation = function() end, subText = {}, radioStationName = {} }
        invoke("VehicleSummonWidgetGameController", "TryShowVehicleRadioNotification", true, wctl)
        eq(wctl.radioStationName.text, "404.0 AirLink", label .. ": HUD radio widget shows the station")
        eq(wctl.subText.text, 'Song "Quoted" \195\169\228\184\173 - The Artist', label .. ": HUD radio widget shows the track")
        -- the engine's station-changed event on vehicle entry does not drag the radio back to a vanilla station
        E.pocket_station = nil
        invoke("PocketRadio", "HandleVehicleRadioStationChanged", true, world.pocket, { radioIndex = 2 })
        eq(E.pocket_station, E.flats["RadioStation.AirLinkCET.index"], label .. ": PocketRadio station-changed event carries AirLink's index while tuned (not the vanilla station)")
        eq(equalizer_for(ar), true, label .. ": AirLink row shows the equalizer while tuned")
        eq(equalizer_for(vanilla[2]), nil, label .. ": other rows untouched")
        -- list opened while tuned: our row is selected, track name shown
        local popup = { startupIndex = 0, currentRadioId = 0, trackText = nil,
            dataSource = { GetArraySize = function() return #l end, GetItem = function(_, i) return l[i + 1] end } }
        popup.trackName = { SetText = function(_, t) popup.trackText = t end, SetVisible = function() end }
        invoke("VehicleRadioPopupGameController", "SetupData", true, popup)
        eq(l[popup.startupIndex + 1].record:DisplayName(), "404.0 AirLink", label .. ": list opens on AirLink")
        invoke("VehicleRadioPopupGameController", "SetTrackName", true, popup)
        eq(popup.trackText, 'Song "Quoted" \195\169\228\184\173 - The Artist', label .. ": track name shown")

        -- pick a vanilla station
        popup_pick(vanilla[3])
        eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":true}\n{"t":"tuned","on":false}\n', label .. ": another station sends tuned off")
        eq(E.activate_calls, 1, label .. ": the game's Activate runs for a vanilla station")
        eq(equalizer_for(ar), false, label .. ": equalizer off after un-tuning")
        tmpremove("cmd.jsonl")

        if sc[2] or sc[3] then
            popup_pick(vrec(4, "69.9 Ext Station"))
            eq(E.ext_activate, 1, label .. ": the RadioExt station is still selectable")
        end

        -- No Station while tuned
        veh.radio_active = true
        popup_pick(ar); tmpremove("cmd.jsonl")
        popup_pick(vanilla[1])
        eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":false}\n', label .. ": No Station un-tunes")
        tmpremove("cmd.jsonl")

        -- toggle key while tuned = radio off, and the vanilla radio stays off
        veh.radio_active = true
        popup_pick(ar); tmpremove("cmd.jsonl")
        tick(12)  -- the player presses the key later, not in the same moment as our own radio-off
        invoke("VehicleComponent", "OnRadioToggleEvent", true, {}, {})
        eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":false}\n', label .. ": radio toggle key un-tunes")
        eq(veh.radio_active, false, label .. ": vanilla radio stays off after the toggle key")
        tmpremove("cmd.jsonl")

        -- station cycling key
        veh.radio_active = true
        popup_pick(ar); tmpremove("cmd.jsonl")
        tick(12)
        invoke("VehicleObject", "NextRadioReceiverStation", true, {})
        eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":false}\n', label .. ": next-station key un-tunes")
        tmpremove("cmd.jsonl")

        -- hotkey stays in sync with the list state
        veh.radio_active = true
        press("airlink_tune")
        eq(equalizer_for(ar), true, label .. ": hotkey tune shows AirLink as playing")
        press("airlink_tune")
        eq(equalizer_for(ar), false, label .. ": hotkey off clears it")
        tmpremove("cmd.jsonl")

        -- leaving the vehicle
        popup_pick(ar); tmpremove("cmd.jsonl")
        world.vehicle = nil; tick(40)
        check(tmpread("game.json"):find('"tuned":false'), label .. ": leaving the vehicle with nothing taking over un-tunes")
        check((tmpread("cmd.jsonl") or ""):find('{"t":"tuned","on":false}', 1, true), label .. ": leaving sends tuned off")
        eq(equalizer_for(ar), false, label .. ": list shows it stopped after leaving")
        tmpremove("cmd.jsonl")

        -- AirLink.exe not running: nothing happens, vanilla radio untouched
        keepalive = false; tick(40)
        world.vehicle = veh; veh.radio_active = true; tick(20) -- the automatic connect waits quietly
        popup_pick(ar)
        eq(tmpread("cmd.jsonl"), nil, label .. ": no command when AirLink is not running")
        eq(veh.radio_active, true, label .. ": vanilla radio untouched when AirLink is not running")
        eq(equalizer_for(ar), false, label .. ": not shown as playing")
        world.vehicle = nil; tick(2)
        events.onShutdown()
        tmpremove("cmd.jsonl")
    end


    -- ================================================================ auto-connect
    local function tuned_json() return tmpread("game.json"):find('"tuned":true') ~= nil end
    do
        local lab = "auto-connect"
        load_mod(nil, nil, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"overlay"}')
        veh.radio_active = true; world.vehicle = nil; keepalive = true; tick(5)
        eq(tuned_json(), false, lab .. ": not tuned on foot")
        world.vehicle = veh; tick(6)
        eq(tuned_json(), false, lab .. ": waits a moment after getting in")
        tick(10)
        eq(tuned_json(), true, lab .. ": tuned by itself on vehicle entry (Start on AirLink is on)")
        eq(veh.radio_active, false, lab .. ": vanilla radio off, no key press needed")
        eq(bbs.bools.VehRadioState, true, lab .. ": shown as playing")
        tick(80)
        eq(tuned_json(), true, lab .. ": stays tuned (no un-tune loop from its own radio-off)")
        -- user picks a vanilla station: stays off for the rest of the ride
        local l = invoke("VehiclesManagerDataHelper", "GetRadioStations;GameObject", false, nil, world.player)
        popup_pick(vanilla[3]); tick(40)
        eq(tuned_json(), false, lab .. ": the player's own choice is respected")
        -- next ride: connects again (Start on AirLink is on)
        world.vehicle = nil; tick(4); world.vehicle = veh; veh.radio_active = true; tick(20)
        eq(tuned_json(), true, lab .. ": next ride connects again")
        -- AirLink.exe not running yet: retry quietly, connect when it appears
        world.vehicle = nil; tick(4); keepalive = false; tick(40); tmpremove("cmd.jsonl")
        world.vehicle = veh; veh.radio_active = true; tick(40)
        eq(tuned_json(), false, lab .. ": nothing happens while AirLink.exe is down")
        eq(tmpread("cmd.jsonl"), nil, lab .. ": no command queued while AirLink.exe is down")
        eq(veh.radio_active, true, lab .. ": vanilla radio untouched meanwhile")
        keepalive = true; tick(10)
        eq(tuned_json(), true, lab .. ": connects as soon as AirLink.exe appears")

        -- "last station" across a relaunch, with Start on AirLink off
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"overlay"}')
        world.vehicle = nil; keepalive = true; tick(4); world.vehicle = veh; veh.radio_active = true; tick(20)
        eq(tuned_json(), false, lab .. ": both off: no auto-connect")
        local sel = invoke("VehiclesManagerDataHelper", "GetRadioStations;GameObject", false, nil, world.player)
        popup_pick(TweakDBInterface.GetRadioStationRecord("RadioStation.AirLinkCET")); tick(10)
        check((tmpread("prefs.json") or ""):find('"last_airlink":true'), lab .. ": last station = AirLink is saved in prefs.json")
        events.onShutdown()
        load_mod(nil, nil, tmpread("prefs.json")) -- relaunch
        world.vehicle = nil; keepalive = true; tick(4); world.vehicle = veh; veh.radio_active = true; tick(20)
        eq(tuned_json(), true, lab .. ": relaunch: AirLink was the last station, so it is tuned again")
        popup_pick(vanilla[2]); tick(10)
        check((tmpread("prefs.json") or ""):find('"last_airlink":false'), lab .. ": choosing a vanilla station is saved")
        events.onShutdown()
        load_mod(nil, nil, tmpread("prefs.json"))
        world.vehicle = nil; keepalive = true; tick(4); world.vehicle = veh; veh.radio_active = true; tick(20)
        eq(tuned_json(), false, lab .. ": relaunch after a vanilla choice: not tuned")
        -- radio key still means "off" and is not fought
        popup_pick(TweakDBInterface.GetRadioStationRecord("RadioStation.AirLinkCET")); tick(50)
        invoke("VehicleComponent", "OnRadioToggleEvent", true, {}, {})
        tick(40)
        eq(tuned_json(), false, lab .. ": radio key un-tunes and it stays off")
        events.onShutdown(); world.vehicle = nil; tick(2)
    end

    -- ================================================================ icon
    do
        local function icon_of() return E.flats["RadioStation.AirLinkCET.icon"] end
        load_mod(function() E.depot = false end)
        eq(icon_of(), "UIIcon.RadioHipHop", "icon: archive not installed (depot says no) -> vanilla icon")
        eq(TweakDBInterface.GetRadioStationRecord("RadioStation.AirLinkCET") ~= nil, true, "icon: station still created")
        load_mod(function() E.depot = true end)
        eq(icon_of(), "UIIcon.AirLinkStation", "icon: archive installed -> custom icon")
        load_mod(function() E.fail_icon = true end)
        eq(icon_of(), "UIIcon.RadioHipHop", "icon: UIIcon record cannot be created -> vanilla icon")
        eq(TweakDBInterface.GetRadioStationRecord("RadioStation.AirLinkCET") ~= nil, true, "icon: station survives a failed icon record")
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"overlay","custom_icon":false}')
        eq(icon_of(), "UIIcon.RadioHipHop", "icon: switched off in prefs -> vanilla icon")
    end

    -- ================================================================ subtitles (the game's own)
    do
        local lab = "subtitles"
        local function calls() return world.sub_calls end
        local function keys() local t = {} for _, c in ipairs(world.sub_calls) do t[#t + 1] = c.key end return table.concat(t, ",") end
        -- the lines on screen, as the game would have them after every Show / Hide (by id) so far
        local function up()
            local order = {}
            for _, c in ipairs(world.sub_calls) do
                if c.key == "Show" then order[#order + 1] = c.line
                elseif c.key == "Hide" then
                    for _, id in ipairs(c.ids) do
                        for i = #order, 1, -1 do if order[i].id == id then table.remove(order, i) end end
                    end
                end
            end
            local t = {} for i, l in ipairs(order) do t[i] = (l.text:gsub(' \\ with "escapes"', "")) end
            return table.concat(t, "|")
        end
        local saved_raw = raw
        local seq = 500
        -- a fresh state.json with this current line; extra: more lyrics fields (line timing)
        local function set_cur(text, extra, playing)
            seq = seq + 1
            raw = saved_raw:gsub("Current line", text):gsub('"seq":42', '"seq":' .. seq)
            if extra then raw = raw:gsub('"next":"Next line",', '"next":"Next line",' .. extra .. ",") end
            if playing == false then raw = raw:gsub('"playing":true', '"playing":false') end
            tmpwrite("state.json", raw)
        end
        local GAME = '{"start_on_airlink":false,"last_airlink":false,"subtitles":"game"}'

        load_mod(nil, nil, GAME)
        world.sub_calls = {}; world.sub_error = nil
        world.vehicle = veh; keepalive = true; raw = saved_raw; tick(10)
        eq(#calls(), 0, lab .. ": nothing while AirLink is not tuned (car radio on another station / off)")
        press("airlink_tune"); tick(4)
        eq(keys(), "Show", lab .. ": tuned: one Show for the first line")
        local first = world.sub_calls[1].line
        eq(first.text, 'Current line \\ with "escapes"', lab .. ": line text")
        eq(first.speakerName, "The Artist", lab .. ": speaker is the artist")
        eq(first.type, "OwnerlessRegular", lab .. ": in a vehicle: a dialogue line (red name, blue text)")
        eq(first.speaker, nil, lab .. ": ...no speaker object needed (IsMainDialogLine accepts OwnerlessRegular)")
        check(first.id and first.id.cruid, lab .. ": line has an id")
        tick(10)
        eq(keys(), "Show", lab .. ": unchanged line is not re-sent")
        reset_ui(); events.onDraw()
        check(not has_text("Current line"), lab .. ": ImGui overlay is not drawn while the game subtitles work")
        keepalive = false
        set_cur("Second line"); tick(3)
        eq(keys(), "Show,Show", lab .. ": the next line goes under the first")
        eq(up(), "Current line|Second line", lab .. ": two lines up")
        set_cur("Third line"); tick(3)
        eq(keys(), "Show,Show,Show,Hide", lab .. ": a third line pushes the oldest out")
        eq(world.sub_calls[4].ids[1], first.id, lab .. ": the hide is by line id (HideDialogLine takes array<CRUID>)")
        eq(up(), "Second line|Third line", lab .. ": still two lines, oldest gone")
        set_cur("Echo", '"cur_ms":9000'); tick(3); set_cur("Echo", '"cur_ms":12000'); tick(3)
        eq(up(), "Echo|Echo", lab .. ": a repeated lyric line (new start time) is shown again")
        -- line timing: the next line is taken on our own clock, a little early
        -- default offset -1000: the next line goes up 350 + 1000 ms early (due at 2000 - 1350 = 650 ms)
        set_cur("Fourth", '"cur_ms":20000,"next_ms":24000,"next_in_ms":2000'); tick(4)
        eq(up(), "Echo|Fourth", lab .. ": before the next line's time: current line only")
        tick(5) -- read on the first tick: now 800 ms old, the next line is due at 2000 ms
        eq(up(), "Fourth|Next line", lab .. ": next line shown " .. core.SUB_LEAD_MS .. " + 1000 ms early, without a new state.json")
        local n_show = #calls()
        set_cur("Next line", '"cur_ms":24000'); tick(3)
        eq(#calls(), n_show, lab .. ": AirLink's own switch to that line is not sent twice")
        -- paused song: lyrics off
        set_cur("Fifth", nil, false); tick(3)
        eq(up(), "", lab .. ": song paused: every line hidden")
        set_cur("Fifth"); tick(3)
        eq(up(), "Fifth", lab .. ": playing again: back")
        -- radio switched off by the player
        press("airlink_tune"); tick(3)
        eq(up(), "", lab .. ": radio off: every line hidden")
        set_cur("Sixth"); tick(10)
        eq(up(), "", lab .. ": radio off: new lines are not shown")
        press("airlink_tune"); tick(4)
        eq(up(), "Sixth", lab .. ": tuned again: lyrics back")
        tmpwrite("state.json", (saved_raw:gsub('"shown":true', '"shown":false'):gsub('"seq":42', '"seq":900'))); tick(3)
        eq(up(), "", lab .. ": hidden when the lyric display gate closes")
        set_cur("Seventh"); tick(3)
        events.onShutdown()
        eq(up(), "", lab .. ": shutdown hides the lines")
        -- on foot, on the pocket radio: the same dialogue line
        load_mod(nil, nil, GAME)
        world.sub_calls = {}; world.vehicle = nil; keepalive = true; raw = saved_raw
        world.pocket.m_isOn, world.pocket.m_station = false, 2
        tick(10)
        eq(#calls(), 0, lab .. ": on foot, pocket radio off: nothing")
        popup_pick(airlink_rec()); tick(6)
        eq(keys(), "Show", lab .. ": on foot on the pocket radio: one Show")
        eq(world.sub_calls[1].line.type, "OwnerlessRegular", lab .. ": on foot: the same dialogue line as in a vehicle")
        eq(world.sub_calls[1].line.speakerName, "The Artist", lab .. ": on foot: the artist is the speaker")
        eq(world.sub_calls[1].line.speaker, nil, lab .. ": on foot: no speaker object")
        -- getting in: same look, the line stays (no re-send)
        world.vehicle = veh; tick(10)
        eq(keys(), "Show", lab .. ": entering a vehicle: the line just stays")
        -- the game's dialogue ("Cinematic") subtitles switch decides for both
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(not has_text("subtitles are off"), lab .. ": no warning while the game setting is on or unknown")
        world.subs_radio = false; tick(6)
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(not has_text("subtitles are off"), lab .. ": the Radio subtitles switch does not matter any more")
        world.subs_cinematic = false; tick(6)
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(has_text("Dialogue subtitles are off in the game settings"), lab .. ": menu says dialogue subtitles are off (in a vehicle)")
        check(has_text("Settings > Accessibility > Subtitles"), lab .. ": ...and where to switch them on")
        check(not has_text("Game subtitles failed"), lab .. ": ...and it does not silently switch to the overlay")
        world.vehicle = nil; tick(10)
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(has_text("Dialogue subtitles are off in the game settings"), lab .. ": on foot: the same switch")
        world.subs_radio, world.subs_cinematic = nil, nil
        events.onShutdown()
        -- native path errors: overlay takes over, once
        load_mod(nil, nil, GAME)
        world.sub_calls = {}; world.sub_error = true; raw = saved_raw
        world.vehicle = veh; keepalive = true; tick(6); press("airlink_tune"); tick(6)
        reset_ui(); events.onDraw()
        check(has_text("Current line"), lab .. ": native error -> overlay shows the lyrics")
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(has_text("Game subtitles failed"), lab .. ": menu says the fallback is active")
        local np = #prints
        tick(20)
        eq(#prints, np, lab .. ": the failure is logged once")
        world.sub_error = nil
        -- overlay mode and off
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"overlay"}')
        world.sub_calls = {}; world.vehicle = veh; keepalive = true; tick(6); press("airlink_tune"); tick(6)
        eq(#calls(), 0, lab .. ": overlay mode sends nothing to the game")
        reset_ui(); events.onDraw(); check(has_text("Current line"), lab .. ": overlay mode draws the HUD")
        press("airlink_tune"); tick(3)
        reset_ui(); events.onDraw(); check(not has_text("Current line"), lab .. ": overlay mode: nothing after the radio is switched off")
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"off"}')
        world.sub_calls = {}; world.vehicle = veh; keepalive = true; tick(6); press("airlink_tune"); tick(6)
        eq(#calls(), 0, lab .. ": off sends nothing")
        reset_ui(); events.onDraw(); check(not has_text("Current line"), lab .. ": off draws nothing")
        raw = saved_raw
        world.vehicle = nil; tick(2); events.onShutdown(); keepalive = false
    end

    -- ================================================================ pocket radio (on foot)
    do
        local sc_before, sc_after
        local IDX = function() return E.flats["RadioStation.AirLinkCET.index"] end
        local function pk() return world.pocket end
        local function game() return tmpread("game.json") or "" end
        local function pocket_tuned() return game():find('"tuned":true,"pocket":true', 1, true) ~= nil end
        local function cmds() return tmpread("cmd.jsonl") end
        local function foot_start(lab, prefs, pocket_on, station)
            load_mod(sc_before, sc_after, prefs)
            world.vehicle = nil; world.paused = nil; veh.radio_active = true; keepalive = true
            pk().m_isOn, pk().m_station = pocket_on or false, station or 2
            tick(8); tmpremove("cmd.jsonl")
        end
        local NOAUTO = '{"start_on_airlink":false,"last_airlink":false,"subtitles":"overlay"}'
        local scs = {
            { "alone", nil, nil },
            { "RadioExt first", install_radioext_standin, nil },
            { "RadioExt after", nil, install_radioext_standin },
        }
        for _, sc in ipairs(scs) do
            sc_before, sc_after = sc[2], sc[3]
            local lab = "pocket (" .. sc[1] .. ")"

            -- select AirLink on the pocket radio (pocket radio was off)
            foot_start(lab, NOAUTO, false, 2)
            local ar = airlink_rec()
            popup_pick(ar)
            eq(cmds(), '{"t":"tuned","on":true}\n', lab .. ": selecting AirLink sends tuned on")
            check(pocket_tuned(), lab .. ": game.json tuned + pocket", game())
            check(game():find('"in_vehicle":false', 1, true), lab .. ": not in a vehicle", game())
            check(game():find('"radio_volume":35', 1, true), lab .. ": pocket radio volume (RadioportVolume) used", game())
            eq(pk().m_isOn, true, lab .. ": pocket radio is on")
            eq(pk().m_station, IDX(), lab .. ": pocket radio holds AirLink's index (no vanilla station, so no vanilla audio)")
            eq(E.vanilla_send, nil, lab .. ": the game's SendRadioEvent never sees our index")
            eq(E.activate_calls, 0, lab .. ": vanilla Activate not run")
            tick(80)
            check(pocket_tuned(), lab .. ": no un-tune loop from our own pocket events")
            eq(cmds(), '{"t":"tuned","on":true}\n', lab .. ": no stray tuned-off line")
            eq(equalizer_for(ar), true, lab .. ": row shows the equalizer on foot too")
            if sc[2] or sc[3] then eq(E.ext_send, nil, lab .. ": RadioExt's own SendRadioEvent override is not hit by our index") end

            -- another station from the list
            popup_pick(vanilla[4])
            eq(cmds(), '{"t":"tuned","on":true}\n{"t":"tuned","on":false}\n', lab .. ": picking another pocket station un-tunes")
            check(game():find('"tuned":false,"pocket":false', 1, true), lab .. ": game.json untuned", game())
            eq(pk().m_station, 3, lab .. ": the game's own pick went through")
            eq(pk().m_isOn, true, lab .. ": pocket radio left on for the vanilla station")
            tick(40)
            check(not pocket_tuned(), lab .. ": stays un-tuned")
            tmpremove("cmd.jsonl")

            -- pocket radio switched off by the player / by the game (observer path)
            popup_pick(ar); tick(25); tmpremove("cmd.jsonl")
            pk():TurnOff(true)
            tick(3)
            eq(cmds(), '{"t":"tuned","on":false}\n', lab .. ": pocket radio off un-tunes")
            check(game():find('"tuned":false', 1, true), lab .. ": game.json untuned after pocket off")
            check((tmpread("prefs.json") or ""):find('"last_airlink":true', 1, true), lab .. ": the pocket radio stopping is not a choice: last station stays AirLink")
            tmpremove("cmd.jsonl")
            -- the radio key brings it back with our station (the game keeps m_toggledStation): AirLink follows
            pk().m_station = IDX(); pk():TurnOn(true); tick(4)
            check(pocket_tuned(), lab .. ": the game resumed AirLink's station: tuned again")
            tmpremove("cmd.jsonl")
            -- stopping by itself, no observer (combat / scene): the poll finds it
            tick(20)
            pk().m_isOn = false; tick(8)
            check(not pocket_tuned() and game():find('"tuned":false', 1, true), lab .. ": pocket radio stopped by the game un-tunes (poll)")
            tmpremove("cmd.jsonl")

            -- cycling to a vanilla station
            pk().m_isOn = true; popup_pick(ar); tick(25); tmpremove("cmd.jsonl")
            pk().m_station = 2; pk():TurnOn(true); tick(3)
            eq(cmds(), '{"t":"tuned","on":false}\n', lab .. ": cycling to a vanilla station un-tunes")
            check((tmpread("prefs.json") or ""):find('"last_airlink":false', 1, true), lab .. ": ...and is remembered as the player's choice")
            tmpremove("cmd.jsonl")

            -- the pocket radio is switched off with the hotkey path: both directions
            pk().m_isOn, pk().m_station = true, 2
            press("airlink_tune")
            check(pocket_tuned(), lab .. ": hotkey tunes the pocket radio when it is on")
            tick(25); E.pocket_log = {}
            press("airlink_tune")
            check(game():find('"tuned":false', 1, true) ~= nil, lab .. ": hotkey off un-tunes")
            eq(E.pocket_log[#E.pocket_log], "off", lab .. ": ...and switches the pocket radio off")
            tmpremove("cmd.jsonl")
            pk().m_isOn = false
            press("airlink_tune")
            check(not pocket_tuned(), lab .. ": hotkey with the pocket radio off: nothing")
            tmpremove("cmd.jsonl")

            -- the game ignores our event (engine side): we switch the pocket radio on ourselves
            E.pocket_ignores = true
            pk().m_isOn, pk().m_station = false, 2
            popup_pick(ar); tick(25)
            eq(pk().m_isOn, true, lab .. ": engine ignored the event: pocket radio switched on directly")
            eq(pk().m_station, IDX(), lab .. ": ...with our station")
            check(pocket_tuned(), lab .. ": and AirLink stays tuned")
            E.pocket_ignores = nil
            popup_pick(vanilla[2]); tmpremove("cmd.jsonl")

            -- car to foot hand-over
            foot_start(lab, NOAUTO, false, 2)
            world.vehicle = veh; tick(8)
            popup_pick(airlink_rec()); tick(10); tmpremove("cmd.jsonl")
            check(game():find('"in_vehicle":true,"tuned":true,"pocket":false', 1, true) ~= nil, lab .. ": tuned in the car", game())
            check(game():find('"radio_volume":55', 1, true) ~= nil, lab .. ": car radio volume in the car", game())
            eq(invoke("VehicleObject", "WasRadioReceiverPlaying", true, veh), true, lab .. ": the car reports its radio as playing")
            eq(invoke("VehicleObject", "GetCurrentRadioIndex", true, veh), IDX(), lab .. ": ...with AirLink's index")
            world.vehicle = nil
            -- what the game does on getting out (HandleVehicleUnmounted, sync to car on)
            pk().m_station = invoke("VehicleObject", "GetCurrentRadioIndex", true, veh); pk():TurnOn(true)
            tick(20)
            check(pocket_tuned(), lab .. ": got out: AirLink goes on with the pocket radio", game())
            eq(cmds(), nil, lab .. ": hand-over sends no tuned off")
            check(game():find('"radio_volume":35', 1, true) ~= nil, lab .. ": pocket volume after getting out", game())
            tick(60)
            check(pocket_tuned(), lab .. ": stays tuned after the hand-over")
            -- getting back in
            world.vehicle = veh; veh.radio_active = true; tick(12)
            check(game():find('"in_vehicle":true,"tuned":true,"pocket":false', 1, true) ~= nil, lab .. ": back in the car: vehicle logic again", game())
            eq(veh.radio_active, false, lab .. ": the car's own radio is off again")
            eq(bbs.names.VehRadioStationName, "404.0 AirLink", lab .. ": the car shows AirLink as the station")
            eq(cmds(), nil, lab .. ": no tuned off/on while changing")
            -- hand-over where the game set a vanilla station: we take the pocket radio over
            world.vehicle = nil; tick(1)
            pk().m_station = 2; pk():TurnOn(true); tick(20)
            check(pocket_tuned(), lab .. ": hand-over with a vanilla index: still tuned", game())
            eq(pk().m_station, IDX(), lab .. ": ...the pocket radio was set to AirLink's index")
            -- hand-over that never comes (pocket radio off)
            world.vehicle = veh; tick(10); world.vehicle = nil; pk().m_isOn = false; tick(40)
            check(not pocket_tuned() and game():find('"tuned":false', 1, true) ~= nil, lab .. ": no hand-over, pocket radio off: un-tuned")
            tmpremove("cmd.jsonl")
            -- PocketRadio::HandleVehicleRadioStationChanged while tuned in the car carries our index
            world.vehicle = veh; tick(10); popup_pick(airlink_rec()); tick(5)
            E.pocket_station = nil
            invoke("PocketRadio", "HandleVehicleRadioStationChanged", true, pk(), { radioIndex = 3 })
            eq(E.pocket_station, IDX(), lab .. ": station-changed event rewritten to AirLink's index and passed on")
            world.vehicle = nil; tick(40); events.onShutdown()

            -- auto-connect on foot
            foot_start(lab, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"overlay"}', false, 2)
            tick(10)
            check(not pocket_tuned(), lab .. ": pocket radio off: no auto-connect")
            pk().m_station = 2; pk():TurnOn(true)
            tick(3)
            check(not pocket_tuned(), lab .. ": waits a moment after switch-on")
            tick(12)
            check(pocket_tuned(), lab .. ": switched on: opens on AirLink (Start on AirLink)", game())
            eq(pk().m_station, IDX(), lab .. ": auto-connect put the pocket radio on AirLink's index")
            tick(60)
            check(pocket_tuned(), lab .. ": auto-connect: no un-tune loop")
            -- a vanilla choice is respected for the stretch
            popup_pick(vanilla[4]); tick(15)
            check(not pocket_tuned(), lab .. ": vanilla pick respected")
            pk():TurnOff(true); tick(3); pk().m_station = 3; pk():TurnOn(true); tick(25)
            check(not pocket_tuned(), lab .. ": off and on again after a vanilla pick: stays vanilla")
            -- AirLink.exe not running yet: quiet retry
            load_mod(sc_before, sc_after, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"overlay"}')
            world.vehicle = nil; keepalive = false; tick(40); tmpremove("cmd.jsonl")
            pk().m_station = 2; pk():TurnOn(true); tick(30)
            check(not pocket_tuned() and cmds() == nil, lab .. ": AirLink.exe down: nothing, no command")
            keepalive = true; tick(12)
            check(pocket_tuned(), lab .. ": connects when AirLink.exe appears")
            events.onShutdown()
            -- last station was AirLink with the setting off
            foot_start(lab, '{"start_on_airlink":false,"last_airlink":true,"subtitles":"overlay"}', false, 2)
            pk().m_station = 2; pk():TurnOn(true); tick(20)
            check(pocket_tuned(), lab .. ": last station AirLink: opens on AirLink")
            events.onShutdown()
            -- both off
            foot_start(lab, NOAUTO, false, 2)
            pk().m_station = 2; pk():TurnOn(true); tick(25)
            check(not pocket_tuned(), lab .. ": both off: pocket radio stays vanilla")
            -- loading a save with the pocket radio already on
            foot_start(lab, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"overlay"}', true, 2)
            tick(20)
            check(pocket_tuned(), lab .. ": save loaded with the pocket radio on: opens on AirLink")
            events.onShutdown()
            -- with the pocket radio on, entering a vehicle hands over to the vehicle auto-connect rules (no crash, still tuned)
            world.vehicle = nil
        end
        sc_before, sc_after = nil, nil
    end

    -- ---- list integration broken (a game build without these functions): hotkey still works, nothing escapes
    reset_engine(); install_engine_globals(); install_bases()
    Override = function() error("no such function") end
    Observe = Override; ObserveAfter = Override
    local nprints = #prints
    run_init()
    local ok_init = pcall(events.onInit)
    check(ok_init, "hooks missing: onInit does not raise")
    check(#prints > nprints, "hooks missing: logged")
    world.vehicle = veh; veh.radio_active = true; keepalive = true; tick(8); tmpremove("cmd.jsonl")
    press("airlink_tune")
    eq(tmpread("cmd.jsonl"), '{"t":"tuned","on":true}\n', "hooks missing: the hotkey still tunes")
    eq(veh.radio_active, false, "hooks missing: hotkey still switches the vanilla radio off")
    reset_ui(); events.onOverlayOpen(); events.onDraw(); events.onOverlayClose()
    check(has_text("Radio list entry: partly missing"), "menu reports the partly missing list entry")
    -- record creation fails (no TweakDB): contained
    TweakDB = nil
    local R = radio.install({ log = function() end })
    eq(R.failed[1], "record", "no TweakDB: install returns a failure marker instead of raising")
    world.vehicle = nil; tick(3); tmpremove("cmd.jsonl"); events.onShutdown()
    keepalive = false
end

-- ------------------------------------------------------------ outputs for the Rust parser check
io.open = real_open
local out = {}
for i = 1, #got do out[#out + 1] = got[i] end
local f = assert(io.open(fx .. "cmds_lua.jsonl", "wb")); f:write(table.concat(out)); f:close()
f = assert(io.open(fx .. "game_lua.json", "wb")); f:write(core.encode_game({ in_vehicle = true, tuned = true, radio_volume = 55, master_volume = 80 })); f:close()
f = assert(io.open(fx .. "game_lua_pocket.json", "wb")); f:write(core.encode_game({ in_vehicle = false, tuned = true, pocket = true, radio_volume = 30, master_volume = 90 })); f:close()
f = assert(io.open(fx .. "game_lua2.json", "wb")); f:write(core.encode_game({})); f:close()

os.execute('rmdir /s /q "' .. tmp:gsub("/", "\\") .. '" 2>nul')
-- music source
eq(core.cmd.set_follow("pc"), '{"t":"set_follow","follow":"pc"}\n', "source: set_follow line")
eq(core.cmd.set_follow("bogus"), nil, "source: bad value rejected")
eq(core.source_of({ follow = "pc" }), "pc", "source: pc")
eq(core.source_of({ follow = "auto" }), "airplay", "source: auto shows as iPhone")
eq(core.source_of({}), "airplay", "source: older AirLink without the field")

-- access mode spelling
eq(core.access_mode("Ask"), "ask", "access: Ask")
eq(core.access_mode("AllowListOnly"), "allowlist", "access: AllowListOnly")
eq(core.access_mode("open"), "open", "access: open")

-- music folder
eq(core.source_of({ follow = "folder" }), "folder", "source: folder")
eq(core.cmd.set_follow("folder"), '{"t":"set_follow","follow":"folder"}\n', "source: folder line")
eq(core.cmd.set_music_folder('  "D:\\My Music"  '), '{"t":"set_music_folder","path":"D:\\\\My Music"}\n', "folder: quotes and spaces trimmed, backslash escaped")
eq(core.cmd.set_music_folder(nil), '{"t":"set_music_folder","path":""}\n', "folder: empty = Music folder")
eq(core.cmd.set_shuffle(true), '{"t":"set_shuffle","on":true}\n', "shuffle line")

-- volume boost
eq(core.cmd.set_boost(4.4), '{"t":"set_boost","db":4}\n', "boost: whole dB")
eq(core.cmd.set_boost(99), '{"t":"set_boost","db":12}\n', "boost: clamped")
eq(core.cmd.set_boost("x"), '{"t":"set_boost","db":0}\n', "boost: garbage = 0")
eq(core.cmd.set_auto_level(true), '{"t":"set_auto_level","on":true}\n', "auto level line")

-- game lyrics offset (prefs.lyrics_offset_ms)
do
    eq(core.lyrics_offset({}), -1000, "offset: default -1000 ms")
    eq(core.lyrics_offset({ lyrics_offset_ms = -5000 }), -3000, "offset: clamped low")
    eq(core.lyrics_offset({ lyrics_offset_ms = 400 }), 0, "offset: clamped high (never later)")
    eq(core.lyrics_offset({ lyrics_offset_ms = -249.6 }), -250, "offset: whole ms")
    local st = { track = { playing = true }, settings = {}, lyrics = { shown = true, cur = "A", next = "B", cur_ms = 1, next_ms = 2, next_in_ms = 1500 } }
    local a, b = core.hud_now(st, { lyrics_offset_ms = -1000 }, 400)
    eq(tostring(a) .. "|" .. tostring(b), "A|B", "overlay: 1100 ms before the next line with -1000: still the current one")
    a, b = core.hud_now(st, { lyrics_offset_ms = -1000 }, 500)
    eq(tostring(a) .. "|" .. tostring(b), "B|nil", "overlay: 1000 ms early with -1000: the next line")
    a = core.hud_now(st, { lyrics_offset_ms = 0 }, 1400)
    eq(a, "A", "overlay: offset 0 waits for the line's time")
    eq((core.sub_line(st, { lyrics_offset_ms = 0 }, 1100)), "A", "subtitle: offset 0 is only the 350 ms lead")
    eq((core.sub_line(st, { lyrics_offset_ms = 0 }, 1150)), "B", "subtitle: offset 0, 350 ms lead")
    st.track.playing = false
    eq((core.hud_now(st, {}, 5000)), "A", "overlay: paused, no advance")
end

eq(ENGINE_CRASHES or 0, 0, "no settings read of a group/var the game does not have (2.51 would crash)")
print = nil
io.stdout:write(string.format("%d passed, %d failed\n", passed, failed))
os.exit(failed == 0 and 0 or 1)
