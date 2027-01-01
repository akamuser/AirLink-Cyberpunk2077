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
eq(core.cur_line(idle, { hide_lyrics = false }), nil, "idle: no line")

check(core.parse_state("", decode) == nil, "empty text rejected")
check(core.parse_state('{"v":1,"t_ms":5,"tr', decode) == nil, "truncated json rejected")
check(core.parse_state("[1,2]", decode) == nil, "non-object rejected")
check(core.parse_state('{"v":2,"t_ms":5}', decode) == nil, "future version rejected")
check(core.parse_state('{"v":1}', decode) == nil, "missing t_ms rejected")

-- ------------------------------------------------------------ commands: byte-identical to serde_json output
local want = {}
for line in readf(fx .. "cmds.jsonl"):gmatch("[^\n]+") do want[#want + 1] = line .. "\n" end
local C = core.cmd
local P = require("airlink_place")
local got = {
    C.answer(3, "once"), C.answer(4, "always"), C.answer(5, "deny"), C.answer(6, "block"),
    C.resync(), P.cmd.place(1800000000123, 3, 61499.6), P.cmd.place(1800000000123, 1, nil), P.cmd.clear(1800000000123),
    C.wrong_lyrics(), C.set_mode("allowlist"), C.set_password('p"w\\x'), C.set_password(nil),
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

-- ------------------------------------------------------------ which line is shown
local prefs = { hide_lyrics = false }
eq(core.cur_line(playing, prefs), 'Current line \\ with "escapes"', "current line")
eq(core.cur_line(playing, { hide_lyrics = true }), nil, "hidden by the user")
local noshow = core.parse_state(raw:gsub('"shown":true', '"shown":false'), decode)
eq(core.cur_line(noshow, prefs), nil, "not shown by the display gate")
local off = core.parse_state(raw:gsub('"lyrics_enabled":true', '"lyrics_enabled":false'), decode)
eq(core.cur_line(off, prefs), nil, "lyrics disabled in settings")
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
            ["/language"] = { Subtitles = true, OnScreen = true },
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
        if group == "/language" then return { GetValue = function() return { value = (world.lang or {})[name] or "en-us" } end } end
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
CRUID = function(n) return setmetatable({ cruid = n }, { __tostring = function(id) return "CRUID(" .. id.cruid .. "ull)" end }) end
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
    TextColored = function(r, g, b, a, t) if ui.throw_in_text then error("text boom") end ui.texts[#ui.texts + 1] = t; end,
    Text = function(t) ui.texts[#ui.texts + 1] = t end, TextWrapped = function(t) ui.texts[#ui.texts + 1] = t end,
    Separator = function() end, SameLine = function() end, NewLine = function() end,
    Button = function(label) ui.buttons[#ui.buttons + 1] = label; return ui.clicks[label] == true end,
    Checkbox = function(label, v) ui.checks[label] = v; if ui.clicks[label] then return not v, true end return v, false end,
    InputFloat = function(label, v) ui.floats[label] = v; local x = ui.typed and ui.typed[label]; if x then return x, true end return v, false end,
    SetNextItemWidth = function() end, GetFontSize = function() return 18 end, RadioButton = function(label, active) ui.radios[label] = active; return ui.clicks[label] == true end,
    CollapsingHeader = function() return true end,
    SliderInt = function(label, v) local x = ui.sliders and ui.sliders[label]; if x ~= nil then return x, true end return v, false end,
    IsItemHovered = function() return ui.hover == true end, SetTooltip = function(t) ui.tip = t end,
    -- as CET 1.39 has them (sol_imgui.h): numbers and a draw list object, positions as two numbers
    GetCursorScreenPos = function() return 100, 200 end, GetMousePos = function() return ui.mouse or 0, 210 end,
    InvisibleButton = function(id, w, h) assert(type(id) == "string" and w > 0 and h > 0); ui.map_w = w; return false end,
    IsItemActive = function() return ui.held == true end,
    GetWindowDrawList = function() return "drawlist" end,
    GetColorU32 = function(r, g, b, a) assert(r and g and b and a); return math.floor(r * 100) * 1000 + math.floor(g * 100) end,
    ImDrawListAddRectFilled = function(dl, xa, ya, xb, yb, col)
        if ui.no_draw then error("no draw") end
        assert(dl == "drawlist" and xb >= xa and yb >= ya and math.floor(col) == col)
        ui.rects[#ui.rects + 1] = { xa, ya, xb, yb, col }
    end, Dummy = function() ui.dummies = (ui.dummies or 0) + 1 end, GetFrameHeight = function() return 20 end,
    InputText = function(label, s) ui.inputs[label] = s; local x = ui.typed and ui.typed[label]; if x then return x, ui.enter == true end return s, false end,
    ColorEdit3 = function(l, c) local x = ui.colors and ui.colors[l]; return x or c, x ~= nil end,
}
function GetDisplayResolution() return 2560, 1440 end  -- CET's global
local function reset_ui() ui.begins, ui.ends, ui.texts, ui.buttons, ui.radios, ui.inputs, ui.dummies = 0, 0, {}, {}, {}, {}, 0; ui.checks, ui.floats, ui.rects, ui.tip = {}, {}, {}, nil end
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
-- The flow below looks at the lines on the game's subtitle panel; they stay up.
tmpwrite("prefs.json", '{"start_on_airlink":false,"line_hide":false}')
-- the newest line on the panel, or nil
local function lyric_up()
    local order = {}
    for _, c in ipairs(world.sub_calls) do
        if c.key == "Show" then order[#order + 1] = c.line
        elseif c.key == "Hide" then
            for _, id in ipairs(c.ids) do
                for i = #order, 1, -1 do if order[i].id == id then table.remove(order, i) end end
            end
        end
    end
    return order[#order] and order[#order].text
end
local CURRENT = 'Current line \\ with "escapes"'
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

-- AirLink running: lyrics
keepalive = true
tmpwrite("state.json", raw)
tick(3)
eq(lyric_up(), nil, "no lyrics while AirLink is not tuned (radio off)")
-- tuned in a vehicle: lyrics on
world.vehicle = veh; tick(6); press("airlink_tune"); tick(3)
eq(lyric_up(), CURRENT, "the current line is up")
reset_ui(); events.onDraw(); check(not has_text(CURRENT), "nothing is drawn over the game for it")
-- song paused: lyrics off
tmpwrite("state.json", (raw:gsub('"playing":true', '"playing":false'):gsub('"seq":42', '"seq":43'))); keepalive = false; tick(2)
eq(lyric_up(), nil, "no lyrics while the song is paused")
keepalive = true; tmpwrite("state.json", raw); tick(2)
-- state.json is opened once and kept open: an open costs about 1 ms on the game's main thread
do
    local opens, stub = 0, io.open
    io.open = function(n, m) if n:find("state%.json") then opens = opens + 1 end return stub(n, m) end
    tick(100)
    eq(opens, 0, "state.json stays open")
    local function lyric(t, seq) return (raw:gsub("Current line", t):gsub('"seq":42', '"seq":' .. seq)) end
    keepalive = false
    tmpwrite("state.json", lyric("Changed line", 2001) .. "     "); tick(2)
    check((lyric_up() or ""):find("^Changed line"), "a change is read through the open file")
    tmpwrite("state.json", (lyric("Torn line", 2002):gsub("}%s*$", ',"end":2001}'))); tick(2)
    check((lyric_up() or ""):find("^Changed line"), "a half-written state is not used")
    tmpwrite("state.json", (lyric("Whole line", 2003):gsub("}%s*$", ',"end":2003}'))); tick(2)
    check((lyric_up() or ""):find("^Whole line"), "a whole one is")
    tmpwrite("state.json", (" "):rep(1500)); tick(5)
    eq(lyric_up(), nil, "a blank file: AirLink stopped")
    opens = 0; tick(60)
    check(opens >= 1 and opens <= 4, "a quiet file is opened again now and then", opens)
    keepalive = true; tmpwrite("state.json", raw); tick(3)
    eq(lyric_up(), CURRENT, "and AirLink is back")
    io.open = stub
end
-- radio off again (player's choice), out of the vehicle: back to the legacy flow below
press("airlink_tune"); tick(2)
eq(lyric_up(), nil, "no lyrics after the radio is switched off")
world.vehicle = nil; tick(6); tmpremove("cmd.jsonl")
reset_ui(); events.onDraw()
eq(ui.begins, ui.ends, "Begin/End balanced (approval)")
check(has_text("Bob's iPad wants to stream"), "approval pop-up shown")
check(has_text("9 s left") or has_text("8 s left") or has_text("7 s left"), "approval seconds shown")

-- lyrics hidden by hotkey, persisted
press("airlink_hide_lyrics"); tick(2)
eq(lyric_up(), nil, "lyrics hidden after the hotkey")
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
eq(ui.inputs["##alsearch"], nil, "search: an AirLink without it draws nothing")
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
check(not has_text("no sound is arriving"), "menu: no sound warning while the sound arrives (or an older AirLink)")
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":48'):gsub('"settings":{', '"settings":{"receiver":true,"phone_no_audio":true,"shared_port":false,')))
tick(2); reset_ui(); events.onDraw()
check(has_text("no sound is arriving") and has_text("One port for sound"), "menu: says when the iPhone's sound does not arrive, and what to try")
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

-- ------------------------------------------------------------ search lyrics (airlink_search.lua)
do
    local S = require("airlink_search")
    -- The same lines as in airlink-proto's file_cmds_parse test.
    eq(S.cmd.search('The "Artist" \231\177\179'), '{"t":"search_lyrics","text":"The \\"Artist\\" \231\177\179"}\n', "search: search line")
    eq(S.cmd.pick(3, "lrclib:42"), '{"t":"pick_lyrics","search":3,"id":"lrclib:42"}\n', "search: pick line")
    eq(S.cmd.auto(), '{"t":"auto_lyrics"}\n', "search: back line")
    eq(S.clip("abc", 3), "abc", "clip: fits")
    eq(S.clip("\231\177\179\195\169x", 2), "\231\177\179\195\169...", "clip: whole UTF-8 characters")
    eq(S.prefill({ artist = "", title = " T " }), "T", "prefill: no artist")
    check(#S.prefill({ artist = "A", title = ("\231\177\179"):rep(400) }) < 512, "prefill: fits the input buffer")
    eq(S.rows({ hits = "junk" })[1], nil, "rows: junk ignored")
    eq(S.status({ state = "failed" }, {}), "Could not reach the lyrics service. Try again later.", "status: failed")
    check(S.status({ state = "done" }, {}):find("Nothing found"), "status: nothing found")
    check(S.status({ state = "done" }, { { usable = false } }):find("without timing"), "status: only plain text")
    -- the field: follows the song, but not over the player's typing
    local f = S.new()
    f:follow({ title = "One", artist = "A" }); eq(f.text, "A One", "field: prefilled")
    f:follow({ title = "Two", artist = "A" }); eq(f.text, "A Two", "field: next song")
    f:edit("mine"); f:follow({ title = "Three", artist = "A" }); eq(f.text, "mine", "field: typed text stays")
    eq(f:start({ state = "busy" }), nil, "field: one search at a time")
    eq(f:start(nil), S.cmd.search("mine"), "field: search")
    f:follow({ title = "Three", artist = "A" }); eq(f.text, "mine", "field: stays after the search")
    f:follow({ title = "Four", artist = "A" }); eq(f.text, "A Four", "field: searched, so the next song fills it")
    f:edit("  "); eq(f:start(nil), nil, "field: nothing typed, nothing sent")
    f:follow({ title = "Five", artist = "A" }); eq(f.text, "A Five", "field: emptied, so the next song fills it")

    -- in the menu
    local n = 500
    local function show(picked, extra)
        n = n + 1
        tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":' .. n):gsub('"lyrics":{', '"lyrics":{"picked":' .. picked .. ","):gsub("^{", function() return "{" .. (extra or "") end)))
        keepalive = false; tick(2); reset_ui(); events.onDraw()
        eq(ui.begins, ui.ends, "search: Begin/End balanced")
    end
    local function sent() local s = tmpread("cmd.jsonl"); tmpremove("cmd.jsonl"); return s end
    local function button(b) for _, x in ipairs(ui.buttons) do if x == b then return true end end return false end
    ImGuiInputTextFlags = { EnterReturnsTrue = 32 }
    show("false")
    eq(ui.inputs["##alsearch"], 'The Artist Song "Quoted" \195\169\228\184\173', "search: field prefilled with the playing song")
    check(has_text("Type a song and press Search.") and not button("Back to automatic lyrics"), "search: idle")
    ui.typed = { ["##alsearch"] = "x \\ y" }
    events.onDraw(); eq(sent(), nil, "search: typing sends nothing")
    ui.enter = true; events.onDraw(); ui.typed, ui.enter = nil, nil
    eq(sent(), '{"t":"search_lyrics","text":"x \\\\ y"}\n', "search: Enter searches")
    ui.clicks["Search"] = true; events.onDraw()
    eq(sent(), '{"t":"search_lyrics","text":"x \\\\ y"}\n', "search: the button searches")
    show("false", '"search":{"id":3,"state":"busy","hits":[]},')
    check(has_text("Searching...") and sent() == nil, "search: busy, no second search"); ui.clicks = {}
    local hits = '{"id":"lrclib:7","title":"A##B \\"q\\"","artist":"X","album":"100%% hits","duration_ms":61000,"timed":true,"in_use":%s},'
        .. '{"id":"lrclib:8","title":"C","artist":"Y","album":"","timed":false,"in_use":false},'
        .. '{"id":"lrclib:9","title":"D","artist":"Z","album":"","duration_ms":61000,"timed":false,"estimated":true,"in_use":false}'
    local row = 'A#B "q" - X (1:01, timed)##lrclib:7'
    local found = '"search":{"id":3,"state":"done","hits":[' .. hits .. "]},"
    show("false", found:format("false"))
    eq(ui.radios[row], false, "search: a timed result is a row to click, not in use")
    check(has_text("C - Y (--:--, text only)"), "search: a text-only result cannot be clicked")
    eq(ui.radios["C - Y (--:--, text only)"], nil, "search: ... it is no button")
    local text_row = "D - Z (1:01, estimated timing)##lrclib:9"
    eq(ui.radios[text_row], false, "search: text whose length fits is a row to click")
    ui.clicks[text_row] = true; events.onDraw(); ui.clicks = {}
    eq(sent(), '{"t":"pick_lyrics","search":3,"id":"lrclib:9"}\n', "search: ... and is picked like any other")
    check(S.status({ state = "done" }, S.rows({ hits = { { id = "x", estimated = true } } })):find("Click"), "status: only text, but usable")
    ui.clicks[row] = true; events.onDraw()
    eq(sent(), '{"t":"pick_lyrics","search":3,"id":"lrclib:7"}\n', "search: a click picks by search number and id")
    show("false", found:format("true"))
    eq(sent(), '{"t":"pick_lyrics","search":3,"id":"lrclib:7"}\n', "search: the automatic match can be made a pick")
    show("true", found:format("true"))
    eq(ui.radios[row], true, "search: the result in use is marked")
    eq(sent(), nil, "search: the pick in use is not sent again"); ui.clicks = {}
    check(button("Back to automatic lyrics"), "search: way back shown")
    show("true", '"search":{"id":4,"state":"busy","hits":[]},')
    eq(ui.dummies, 3, "search: the menu keeps its height while searching again")
    ui.clicks["Back to automatic lyrics"] = true; events.onDraw(); ui.clicks = {}
    eq(sent(), '{"t":"auto_lyrics"}\n', "search: back to automatic")
    check(not has_text("Synced"), "menu: no status line for real times")
    show('true,"estimated":true')
    check(has_text("Synced"), "menu: estimated times, so AirLink's status line is shown")
    show("true", '"search":"junk",')
    check(has_text("Type a song and press Search."), "search: junk is no search")
    -- a CET without the flag: the second result is "changed", not Enter
    ImGuiInputTextFlags = nil
    ui.typed, ui.enter = { ["##alsearch"] = "z" }, true; events.onDraw(); ui.typed, ui.enter = nil, nil
    eq(sent(), nil, "search: no Enter flag, typing does not search")
    keepalive = true
end

-- ------------------------------------------------------------ place the lyrics (airlink_place.lua)
do
    local lines = { { ms = 10000, mark = true }, { ms = 20000 }, { ms = 21000, mark = true }, { ms = 50000, placed = true }, { ms = 80000, mark = true } }
    local at = function(l) return l.ms / 1000 end
    eq(P.nearest(lines, 11, at), 1, "place: the nearest mark")
    eq(P.nearest(lines, 20.2, at), 3, "place: a big mark wins over a small one next to it")
    eq(P.nearest({}, 5, at), nil, "place: no lines")
    eq(table.concat({ P.limits(lines, 1, 100000) }, "-"), "0-49900", "place: a drag stays before the placed line behind it")
    eq(table.concat({ P.limits(lines, 5, 100000) }, "-"), "50100-100000", "place: ... and behind the one before it")
    eq(table.concat({ P.limits(lines, 4, 100000) }, "-"), "0-100000", "place: a placed line does not limit itself")
    eq(P.next_mark(lines, 1), 3, "place: next verse"); eq(P.next_mark(lines, 5), 5, "place: the last one stays")
    local pl = { at_ms = 30000, song_ms = 100000 }
    eq(P.heard_ms(pl, true, 500, { lyrics_offset_ms = -1000 }), 31500, "place: what is heard now, with the player's timing")
    eq(P.heard_ms(pl, false, 500, { lyrics_offset_ms = 0 }), 30000, "place: paused")
    eq(P.heard_ms({ at_ms = 99900, song_ms = 100000 }, true, 500, {}), 100000, "place: not behind the end")
    eq(P.heard_ms({ song_ms = 1 }, true, 0, {}), nil, "place: position unknown")
    for _, bad in ipairs({ "", "{", '{"rev":4,"lines":[],"end":4}', '{"rev":5,"lines":[],"end":4}', '{"rev":5,"end":5}', '{"rev":5,"lines":[{"ms":"x","text":"a"}],"end":5}' }) do
        eq(P.parse_lines(bad, 5, decode), nil, "place: not usable: " .. bad)
    end

    -- in the menu: a song of 200 s, the map is 540 px wide and starts at x = 100
    keepalive = false
    local n = 700
    local function file(rev, placed)
        tmpwrite("lines.json", ('{"rev":%d,"lines":[{"ms":20000,"text":"first","mark":true,"placed":%s},{"ms":40000,"text":"second","mark":false,"placed":false},{"ms":100000,"text":"%s","mark":true,"placed":false}],"end":%d}')
            :format(rev, placed or "false", ("third "):rep(20), rev))
    end
    local function show(rev, id, bars)
        n = n + 1
        local place = ('"lyrics":{"estimated":true,"place":{"id":%d,"rev":%d,"bars":"%s","bar_ms":50000,"song_ms":200000,"at_ms":60000},'):format(id or 9, rev, bars or "-0f8")
        tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":' .. n):gsub('"lyrics":{', place)))
        tick(2); reset_ui(); events.onDraw()
        eq(ui.begins, ui.ends, "place: Begin/End balanced")
    end
    local function sent() local s = tmpread("cmd.jsonl"); tmpremove("cmd.jsonl"); return s end
    local function button(b) for _, x in ipairs(ui.buttons) do if x == b then return true end end return false end
    local function frame() reset_ui(); events.onDraw() end
    show(5); check(has_text("Loading the lines...") and #ui.rects == 0, "place: lines.json is not there yet")
    file(4); tick(3); frame(); check(has_text("Loading the lines..."), "place: an older lines.json is not used")
    file(5); tick(3); frame()
    check(has_text("1/3  0:20  first") and button("Starts now") and not button("Undo all lines"), "place: the first line is picked")
    eq(ui.map_w, 540, "place: map width")
    -- 1 background, 3 of 4 bars, the picked line (2), a small and a big mark, now
    eq(#ui.rects, 9, "place: map drawn")
    local b0, bf = ui.rects[2], ui.rects[3]
    check(b0[1] == 235 and bf[1] == 370 and bf[2] < b0[2] and bf[4] == b0[4], "place: bars stand where they were heard, louder is taller")
    -- drag the third line (x = 100 + 270) 54 px = 20 s to the left
    ui.mouse, ui.held = 372, true; frame(); check(has_text("3/3"), "place: a click picks the line")
    check(#ui.texts > 0 and not has_text(("third "):rep(9)), "place: a long line is cut")
    ui.held = false; frame(); eq(sent(), nil, "place: a click alone moves nothing")
    ui.held = true; frame(); ui.mouse = 318; frame()
    eq(ui.tip:sub(1, 5), "1:20 ", "place: the new time is shown while dragging"); eq(sent(), nil, "place: nothing sent yet")
    ui.held = false; frame()
    eq(sent(), '{"t":"place_line","place":9,"line":2,"ms":80000}\n', "place: dropped")
    frame(); check(ui.rects[#ui.rects - 2][1] == 315, "place: it stays there until AirLink answers", ui.rects[#ui.rects - 2][1])
    ui.held = true; ui.mouse = 316; frame(); ui.mouse = 5000; frame(); ui.held = false; frame(); ui.mouse = nil
    eq(sent(), '{"t":"place_line","place":9,"line":2,"ms":200000}\n', "place: not over the end")
    -- the buttons
    ui.clicks["<##line"] = true; frame(); frame(); frame(); ui.clicks = {}; frame()
    check(has_text("1/3"), "place: back to the first line")
    show(5); local age_lyrics = 60000 + 1000 - P.REACTION_MS
    ui.clicks["Starts now"] = true; frame(); ui.clicks = {}
    local ms = tonumber((sent() or ""):match('"line":0,"ms":(%d+)}'))
    check(ms and ms >= age_lyrics and ms <= age_lyrics + 300, "place: starts now = what is heard now", ms)
    frame(); check(has_text("3/3"), "place: then the next verse is picked")
    file(6, "true"); show(6)
    ui.clicks["<##line"] = true; frame(); frame(); ui.clicks = {}; frame()
    check(button("Undo this line") and button("Undo all lines"), "place: a placed line can be taken back")
    ui.clicks["Undo this line"] = true; frame(); ui.clicks = {}
    eq(sent(), '{"t":"place_line","place":9,"line":0,"ms":null}\n', "place: undo one")
    ui.clicks["Undo all lines"] = true; frame(); ui.clicks = {}
    eq(sent(), '{"t":"place_clear","place":9}\n', "place: undo all")
    -- another song
    show(8, 8); check(has_text("Loading the lines..."), "place: another song: its lines are not here yet")
    file(8); tick(3); frame(); check(has_text("1/3"), "place: ... and now they are")
    -- a CET that cannot draw it
    ui.no_draw = true; frame(); ui.no_draw = nil
    check(button("Starts now") and ui.begins == ui.ends, "place: without the map the buttons still work")
    tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":800'))); tick(2); frame()
    check(not button("Starts now"), "place: timed lyrics have nothing to place")
    -- exactly what AirLink writes (gen_fixtures)
    tmpwrite("lines.json", readf(fx .. "lines_place.json")); tmpwrite("state.json", (readf(fx .. "state_place.json"):gsub('"seq":42', '"seq":801'):gsub('"end":42', '"end":801')))
    tick(3); frame()
    check(has_text('1/2  0:14  one "two"') and button("Undo all lines") and #ui.rects > 5, "place: AirLink's own files are understood")
    ui.clicks["Undo all lines"] = true; frame(); ui.clicks = {}
    eq(sent(), '{"t":"place_clear","place":1800000000123}\n', "place: ... and answered with their number")
    tmpremove("lines.json"); keepalive = true
end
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

-- paused game hides the lyrics
world.paused = true; tick(1); eq(lyric_up(), nil, "lyrics hidden while paused"); world.paused = nil

-- tuned again for the stale/fresh checks
world.vehicle = veh; tick(6); press("airlink_tune"); tick(3); tmpremove("cmd.jsonl")
-- stale state: AirLink went away
keepalive = false
tick(40)
reset_ui(); events.onDraw(); eq(ui.begins, 0, "stale state: nothing drawn")
press("airlink_next"); eq(tmpread("cmd.jsonl"), nil, "stale state: no command queued")
-- fresh again
tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":99'))); tick(2); keepalive = true
eq(lyric_up(), CURRENT, "lyrics back when AirLink returns")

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
        tmpwrite("prefs.json", prefs_json or '{"start_on_airlink":false,"last_airlink":false,"subtitles":"off"}')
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
        load_mod(nil, nil, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"off"}')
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
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"off"}')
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
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"off","custom_icon":false}')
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
        check(not has_text("Current line"), lab .. ": nothing is drawn over the game")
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
        world.vehicle = nil; tick(10)
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(has_text("Dialogue subtitles are off in the game settings"), lab .. ": on foot: the same switch")
        world.subs_radio, world.subs_cinematic = nil, nil
        events.onShutdown()
        -- a failing subtitle call: said in the menu, nothing drawn instead, tried again after a while
        load_mod(nil, nil, GAME)
        world.sub_calls = {}; world.sub_error = true; raw = saved_raw
        world.vehicle = veh; keepalive = true; tick(6); press("airlink_tune"); tick(6)
        reset_ui(); events.onDraw(); check(not has_text("Current line"), lab .. ": a failure: nothing is drawn over the game")
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(has_text("do not take the lyrics"), lab .. ": ...the menu says so")
        local np = #prints
        tick(70)
        eq(#prints, np, lab .. ": the failure is logged once, also when the next try fails")
        world.sub_error = nil; tick(60)
        eq(keys():sub(1, 4), "Show", lab .. ": the next try works: the line goes up")
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(not has_text("do not take the lyrics"), lab .. ": ...and the menu says nothing any more")
        press("airlink_tune"); tick(3)
        -- the removed "Overlay" choice: such a prefs.json gets the game's subtitles
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"overlay"}')
        world.sub_calls = {}; world.vehicle = veh; keepalive = true; tick(6); press("airlink_tune"); tick(6)
        eq(keys(), "Show", lab .. ": a saved overlay choice becomes the game's subtitles")
        events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
        check(not has_text("Current line"), lab .. ": ...nothing is drawn over the game")
        check(ui.radios["Subtitles##sub"] == true and ui.radios["Off##sub"] == false and ui.radios["Overlay##sub"] == nil, lab .. ": menu: Subtitles or Off, no Overlay")
        eq(decode(tmpread("prefs.json")).subtitles, "game", lab .. ": ...and is saved as such")
        load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"off"}')
        world.sub_calls = {}; world.vehicle = veh; keepalive = true; tick(6); press("airlink_tune"); tick(6)
        eq(#calls(), 0, lab .. ": off sends nothing")
        reset_ui(); events.onDraw(); check(not has_text("Current line"), lab .. ": off draws nothing")
        raw = saved_raw
        world.vehicle = nil; tick(2); events.onShutdown(); keepalive = false
    end

    -- ================================================================ the singer's name and colours (airlink_singer.lua)
    do
        local singer = require("airlink_singer")
        local subs = require("airlink_subs")
        local lab = "singer"
        local ARTIST = "\227\131\128\227\131\149\227\131\136 \"P\\unk\"" -- Japanese, quotes, a backslash
        -- names
        eq(singer.clean_name("  V \n Vee "), "V   Vee", lab .. ": name trimmed, control characters become spaces")
        eq(singer.clean_name(" \t "), nil, lab .. ": blank name = no custom name")
        eq(singer.clean_name(5), nil, lab .. ": name of a wrong type")
        eq(singer.clean_name(("\227\131\128"):rep(50)), ("\227\131\128"):rep(32), lab .. ": long names are cut between characters")
        eq(singer.artist_key("  Daft PUNK "), "daft punk", lab .. ": case and outer spaces do not count")
        eq(singer.artist_key(" \208\154\208\152\208\157\208\158 "), "\208\154\208\152\208\157\208\158", lab .. ": Cyrillic is kept as it is")
        eq(singer.artist_key("  "), nil, lab .. ": no artist, no key")
        eq(singer.artist_key(nil), nil, lab .. ": nil artist")
        -- storage: round trip through prefs.json, damaged data
        local look = { name = 'He said "\\o/"', name_color = { 1, 2, 3 }, text_color = { 255, 0, 128 } }
        local text = core.encode_flat({ "singer", { all = {}, artists = { [singer.artist_key(ARTIST)] = look } } })
        local back = singer.load(decode(text).singer)
        local got = singer.get(back, singer.artist_key(" " .. ARTIST:upper()))
        eq(got.name, look.name, lab .. ": quotes and backslashes survive prefs.json")
        eq(table.concat(got.name_color, ",") .. "/" .. table.concat(got.text_color, ","), "1,2,3/255,0,128", lab .. ": colours survive prefs.json")
        eq(next(back.all), nil, lab .. ": the general look stays empty")
        for _, bad in ipairs({ "x", 5, { all = 1, artists = "x" }, { artists = { a = 1, [2] = {}, [" "] = {} } },
            { all = { name = {}, name_color = { 1, 2 }, text_color = { 1, "x", 0 / 0 } } } }) do
            local s = singer.load(bad)
            check(next(s.all) == nil and next(s.artists) == nil, lab .. ": damaged settings load as defaults")
        end
        eq(singer.load({ all = { name_color = { -5, 300, 1.6 } } }).all.name_color[2], 255, lab .. ": colours are clamped")
        -- our ids
        local base = subs.last_id
        subs.last_id = subs.ID_BASE + 2
        check(subs.is_own_id("CRUID(7700000002ull)"), lab .. ": our id")
        check(not subs.is_own_id("CRUID(7700000003ull)"), lab .. ": an id we have not used yet")
        check(not subs.is_own_id("CRUID(1427883216518344704ull)") and not subs.is_own_id(nil), lab .. ": the game's ids")
        subs.last_id = base

        -- the game's side: line widgets as in subtitles.inkwidget, SetLineData as in the 2.51 scripts
        local RED, BLUE = "MainColors.SubtitleRed", "MainColors.SubtitleBlue"
        local broken = {} -- widget method name -> true: it raises
        local function widget(style)
            local function m(name, fn) return function(...) if broken[name] then error(name .. " boom") end return fn(...) end end
            return { bound = style,
                UnbindProperty = m("Unbind", function(w, p) assert(p == "tintColor"); w.bound = nil end),
                BindProperty = m("Bind", function(w, p, s) assert(p == "tintColor"); if broken.refuse then return false end w.bound = s; return true end),
                SetTintColor = m("Tint", function(w, r, g, b, a) assert(a == 255); w.tint = r .. "," .. g .. "," .. b end) }
        end
        local function look_of(c)
            return (c.speakerNameWidget.w.bound or c.speakerNameWidget.w.tint) .. " " .. (c.subtitleWidget.w.bound or c.subtitleWidget.w.tint)
        end
        local PLAIN = RED .. " " .. BLUE
        local function controller() return { speakerNameWidget = { w = widget(RED) }, subtitleWidget = { w = widget(BLUE) } } end
        local function show(line, c)
            c = c or controller()
            E.base["SubtitleLineLogicController::SetLineData"] = function(self, l) self.lineData = l end
            invoke("SubtitleLineLogicController", "SetLineData", true, c, line)
            return c
        end
        IsDefined = function(c) return c ~= nil and not c.gone end
        local npc_id = CRUID("1427883216518344704")
        local function npc() return { id = npc_id, text = "Wake up, samurai.", speakerName = "Johnny" } end
        local function own_line() return world.sub_calls[#world.sub_calls].line end
        local function start(singer_json, before)
            broken = {}
            load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false,"subtitles":"game","singer":' .. singer_json .. "}")
            inkWidgetRef.Get = function(ref) return ref.w end
            if before then before() end
            world.sub_calls = {}; world.sub_error = nil; world.vehicle = veh
            keepalive = true; tick(8); press("airlink_tune"); tick(4)
        end
        local function menu(clicks) -- one frame with the overlay open
            ui.clicks = clicks or {}
            events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
            ui.clicks = {}
        end
        local ALL_RG = '{"all":{"name_color":[1,2,3],"text_color":[4,5,6]}}'

        start("{}")
        eq(#E.after["SubtitleLineLogicController::SetLineData"], 1, lab .. ": one hook")
        eq(own_line().speakerName, "The Artist", lab .. ": default name is the artist")
        eq(look_of(show(own_line())), PLAIN, lab .. ": default colours: our line is not touched")

        start(ALL_RG)
        local mine = show(own_line())
        eq(look_of(mine), "1,2,3 4,5,6", lab .. ": our line gets the chosen colours")
        eq(look_of(show(npc())), PLAIN, lab .. ": an NPC line on screen next to it is not touched")
        eq(look_of(mine), "1,2,3 4,5,6", lab .. ": ...and ours keeps its colours")
        show(npc(), mine)
        eq(look_of(mine), PLAIN, lab .. ": an NPC line reusing our widget gets the game's colours back")
        mine = show(own_line()); broken = { refuse = true }; show(npc(), mine); broken = {}
        eq(look_of(mine), "255,113,103 94,246,255", lab .. ": ...as fixed colours if the game refuses the style")
        -- live change, with an NPC line on screen
        local there, johnny = show(own_line()), show(npc())
        menu({ ["Neon##sg"] = true }); tick(1)
        eq(look_of(there), "252,238,10 94,246,255", lab .. ": a preset recolours the line on screen at once")
        eq(look_of(johnny), PLAIN, lab .. ": ...but not the NPC's")
        local gone = show(own_line()); gone.gone = true
        menu({ ["Reset##sg"] = true }); tick(1)
        eq(look_of(there), PLAIN, lab .. ": reset gives the line on screen the game's colours back")
        eq(look_of(gone), "252,238,10 94,246,255", lab .. ": a widget the game removed is left alone")
        eq(look_of(show(own_line())), PLAIN, lab .. ": after the reset new lines are not touched")
        ui.colors = { ["Lyrics colour##sg"] = { 1, 0.5, 0 } }; menu(); ui.colors = nil; tick(1)
        eq(look_of(there), RED .. " 255,128,0", lab .. ": the picker changes only its own colour")
        menu({ ["Game's own##sgtext_color"] = true }); tick(1)
        eq(look_of(there), PLAIN, lab .. ": one colour back to the game's")

        -- per artist: overrides the general look, saved, reset
        start('{"all":{"name":"Everyone","name_color":[1,2,3]}}')
        eq(own_line().speakerName, "Everyone", lab .. ": general name")
        menu({ ["Only The Artist##sg"] = true, ["Chrome##sg"] = true })
        tick(1); check(not (tmpread("prefs.json") or ""):find('"the artist"', 1, true), lab .. ": not saved while the player is still busy")
        tick(7)
        local saved = decode(tmpread("prefs.json")).singer
        eq(saved.artists["the artist"].text_color[1], 255, lab .. ": the artist's look is saved")
        eq(saved.artists["the artist"].name, "Everyone", lab .. ": ...starting from what was shown")
        eq(saved.all.name_color[1], 1, lab .. ": ...and the general look stays")
        mine = show(own_line())
        eq(look_of(mine), "160,175,190 255,255,255", lab .. ": the artist's look wins")
        menu(); eq(ui.radios["Only The Artist##sg"], true, lab .. ": the menu opens on the artist's own look")
        menu({ ["Reset (same as all singers)##sg"] = true }); tick(8)
        eq(look_of(mine), "1,2,3 " .. BLUE, lab .. ": reset: the general look again")
        eq(next(decode(tmpread("prefs.json")).singer.artists), nil, lab .. ": ...and the entry is gone from prefs.json")

        -- typing a name: used once the player rests; one hide + one show, no loop
        local n = #world.sub_calls
        for _, t in ipairs({ "J", "Jo", "Joh", "Johnny " }) do ui.typed = { ["##sgname"] = t }; menu(); tick(1) end
        eq(#world.sub_calls, n, lab .. ": nothing is re-sent while typing")
        tick(20)
        eq(#world.sub_calls, n + 2, lab .. ": the line is re-sent once")
        eq(world.sub_calls[n + 1].key .. "," .. world.sub_calls[n + 2].key, "Hide,Show", lab .. ": the old line goes, the new one comes")
        eq(own_line().speakerName, "Johnny", lab .. ": with the new name")
        ui.typed = { ["##sgname"] = "" }; menu(); ui.typed = nil; tick(8)
        eq(own_line().speakerName, "The Artist", lab .. ": an empty name is the artist again")

        -- a failing widget call: game colours, subtitles go on, said in the menu, retried on the next choice
        start(ALL_RG)
        broken = { Tint = true }
        mine = show(own_line())
        eq(look_of(mine), PLAIN, lab .. ": a failing tint is undone")
        eq(mine.lineData, own_line(), lab .. ": an error in the hook does not reach the game")
        broken = {}
        eq(look_of(show(own_line())), PLAIN, lab .. ": no more tries after a failure")
        menu(); check(has_text("did not take the colours"), lab .. ": the menu says so")
        check(not has_text("do not take the lyrics"), lab .. ": the subtitles go on")
        menu({ ["Neon##sg"] = true }); tick(1)
        eq(look_of(show(own_line())), "252,238,10 94,246,255", lab .. ": a new choice tries again")
        -- a controller the hook cannot read
        E.after["SubtitleLineLogicController::SetLineData"][1](nil)
        E.after["SubtitleLineLogicController::SetLineData"][1](setmetatable({}, { __index = function() error("gone") end }))
        eq(look_of(show(own_line())), "252,238,10 94,246,255", lab .. ": an unreadable controller changes nothing")

        -- the method is missing in this game build: CET only logs it, the hook never fires
        start(ALL_RG)
        local shows = #world.sub_calls
        menu(); check(not has_text("did not take the colours"), lab .. ": not reported too early")
        tick(40); menu()
        check(has_text("did not take the colours"), lab .. ": hook never fires: the menu says so")
        eq(#world.sub_calls, shows + 1, lab .. ": ...and the subtitles just go on (the line went after its 3 s)")
        world.subs_cinematic = false; tick(6); menu()
        check(not has_text("did not take the colours"), lab .. ": not blamed when the game's subtitles are off")
        world.subs_cinematic = nil
        local t = singer.new_tint({ install = function() error("no such class") end }, subs.is_own_id, function() end)
        t:set_look({ name_color = { 1, 2, 3 } })
        check(not t.seen and not t.failed, lab .. ": an install error is survived")

        start(ALL_RG); mine = show(own_line()); events.onShutdown()
        eq(look_of(mine), PLAIN, lab .. ": shutdown (CET reload) leaves no painted widget")

        -- the same custom name for two artists: the new song still starts from an empty panel
        start('{"all":{"name":"DJ"}}')
        local saved_raw = raw
        n = #world.sub_calls
        raw = raw:gsub("The Artist", "Other Artist"):gsub("Current line", "New song"); tmpwrite("state.json", (raw:gsub('"seq":42', '"seq":7001'))); tick(3)
        eq(world.sub_calls[n + 1].key .. "," .. world.sub_calls[n + 2].key, "Hide,Show", lab .. ": new artist: the last song's line goes")
        raw = saved_raw

        world.vehicle = nil; tick(2); events.onShutdown(); keepalive = false
        IsDefined = nil
    end

    -- ================================================================ fonts for other scripts (airlink_fonts.lua)
    do
        local fonts = require("airlink_fonts")
        local lab = "fonts"
        local T = {
            ja = "\229\164\156\227\129\174\232\161\151\227\129\167\230\173\140\227\129\134", ja_mixed = "Night City \227\129\167\230\173\140\227\129\134, baby", kana = "\227\130\171\227\131\169\227\130\170\227\130\177", ko = "\235\176\164\236\157\152 \235\143\132\236\139\156 tonight",
            zh_cn = "\230\136\145\228\187\172\229\156\168\232\191\153\233\135\140\229\148\177\230\173\140", zh_tw = "\230\136\145\229\128\145\229\156\168\233\128\153\232\163\161\229\148\177\230\173\140", han = "\229\164\167\230\181\183", ru = "\208\157\208\190\209\135\208\189\208\190\208\185 \208\179\208\190\209\128\208\190\208\180", uk = "\208\135\209\151 \210\145\208\176\208\189\208\190\208\186",
            el = "\206\151 \207\128\207\140\206\187\206\183 \207\132\206\183 \206\189\207\141\207\135\207\132\206\177", vi = "Th\195\160nh ph\225\187\145 v\225\187\129 \196\145\195\170m", pl = "Za\197\188\195\179\197\130\196\135 g\196\153\197\155l\196\133 ja\197\186\197\132", tr = "\197\158ehirde gece \196\177\197\159\196\177\196\159\196\177",
            ar = "\217\133\216\175\217\138\217\134\216\169 \216\167\217\132\217\132\217\138\217\132", fa = "\217\190\217\134\216\172\216\177\217\135 \218\175\217\132", th = "\224\185\128\224\184\161\224\184\183\224\184\173\224\184\135\224\184\129\224\184\165\224\184\178\224\184\135\224\184\132\224\184\183\224\184\153", he = "\215\162\215\153\215\168 \215\148\215\156\215\153\215\156\215\148", hi = "\224\164\182\224\164\185\224\164\176",
            fr = "C\226\128\153est d\195\169j\195\160 l\226\128\153\195\169t\195\169\226\128\166 \226\128\156oui\226\128\157", emoji = "Baby \240\159\152\128", wide_space = "Oh\227\128\128baby", sr = "\208\130\208\190\209\128\209\146\208\181",
        }
        local function pick(text, base) return fonts.new_picker():pick(text, base or "latin") end
        for text, want in pairs({ ja = "ja", ja_mixed = "ja", kana = "ja", ko = "ko", zh_cn = "zh_cn", zh_tw = "zh_tw", han = "ja",
            ru = "ru", uk = "ru", el = "arial", vi = "arial", ar = "ar", fa = "arial", th = "th", he = "arial", sr = "arial" }) do
            eq(pick(T[text]), want, lab .. ": " .. text)
        end
        for _, text in ipairs({ "pl", "tr", "fr", "hi", "emoji", "wide_space" }) do
            eq(pick(T[text]), nil, lab .. ": " .. text .. ": the game's font is as good as any")
        end
        eq(pick("Plain ~ line"), nil, lab .. ": ASCII")
        eq(pick(""), nil, lab .. ": empty")
        eq(pick("\255\227\129 cut"), nil, lab .. ": broken UTF-8 is survived")
        -- the game itself runs in another language
        eq(pick(T.ja, "ja"), nil, lab .. ": Japanese lyrics in a Japanese game: nothing to do")
        eq(pick(T.pl, "ja"), "arial", lab .. ": Polish lyrics in a Japanese game")
        eq(pick(T.ru, "ko"), "ru", lab .. ": Russian lyrics in a Korean game")
        -- characters that Chinese and Japanese share: like the lines before
        local p = fonts.new_picker()
        p:pick(T.zh_cn, "latin"); eq(p:pick(T.han, "latin"), "zh_cn", lab .. ": shared characters in a Chinese song")
        eq(p:pick("Hey", "latin"), nil, lab .. ": an English line in it")
        eq(p:pick(T.kana, "latin", true), "ja", lab .. ": a name")
        eq(p:pick(T.han, "latin"), "zh_cn", lab .. ": ...does not change the song's look")
        p:pick(T.kana, "latin"); p:pick(T.kana, "latin")
        eq(p:pick(T.han, "latin"), "ja", lab .. ": the next song is Japanese")
        -- Arabic letters are joined before the line is sent
        local A = require("airlink_arabic")
        eq(A.join("\217\130\217\132\216\168\217\138"), "\239\187\151\239\187\160\239\186\146\239\187\178", lab .. ": joined: a word: start, middle, end")
        eq(A.join("\216\179\217\132\216\167\217\133"), "\239\186\179\239\187\188\239\187\161", lab .. ": joined: lam and alef are one shape, and nothing joins an alef from the left")
        eq(A.join("\217\136\217\132\216\167 \217\138\216\183\217\129\217\138"), "\239\187\173\239\187\187 \239\187\179\239\187\132\239\187\148\239\187\178", lab .. ": joined: a space keeps words apart")
        eq(A.join("\216\185\217\138\216\175\216\140 OK 5"), "\239\187\139\239\187\180\239\186\170\216\140 OK 5", lab .. ": joined: comma, Latin and digits stay")
        eq(A.join("\217\133\217\142\216\177\217\146\216\173\217\142\216\168\217\139\216\167"), "\239\187\163\239\186\174\239\186\163\239\186\146\239\186\142", lab .. ": joined: vowel marks are left out and do not break a word")
        eq(A.join("\216\167\217\148\217\134\216\167"), "\239\186\131\239\187\167\239\186\142", lab .. ": joined: alef and hamza as two characters")
        eq(A.join("\216\168\217\128\217\128\216\168"), "\239\186\145\217\128\217\128\239\186\144", lab .. ": joined: the stretch mark joins")
        eq(A.join("\217\133\219\140\226\128\140\216\174\217\136\216\167\217\133"), "\239\187\163\239\175\189\239\186\167\239\187\174\239\186\141\239\187\161", lab .. ": joined: Persian: the invisible separator keeps letters apart")
        eq(A.join("\217\190\217\134\216\172\216\177\217\135 \218\175\217\132"), "\239\173\152\239\187\168\239\186\160\239\186\174\239\187\169 \239\174\148\239\187\158", lab .. ": joined: Persian letters")
        eq(A.join("\219\129\219\146 \217\185\218\190"), "\239\174\168\239\174\175 \239\173\168\239\174\171", lab .. ": joined: Urdu letters")
        eq(A.join("\216\175\218\181\219\149 \216\175\219\142\217\133"), "\239\186\169\239\187\159\239\187\170 \239\186\169\239\175\190\239\187\162", lab .. ": joined: Kurdish letters")
        eq(A.join("\215\169\215\129\214\184\215\156\215\149\214\185\215\157"), "\215\169\215\156\215\149\215\157", lab .. ": joined: Hebrew: only the points go")
        eq(A.join("Plain \227\129\130 \208\150"), "Plain \227\129\130 \208\150", lab .. ": joined: other scripts are left alone")
        eq(A.join("\217"), "\217", lab .. ": joined: a cut letter is survived")
        local all = {}
        for cp = 0x620, 0x6FF do all[#all + 1] = string.char(0xC0 + math.floor(cp / 64), 0x80 + cp % 64) end
        local letters, drawn = table.concat(all) .. " " .. table.concat(all, " "), true
        for ch in A.join(letters):gmatch("\239[\128-\191][\128-\191]") do
            drawn = drawn and fonts.can_draw("arial", 0xF000 + (ch:byte(2) - 128) * 64 + ch:byte(3) - 128)
        end
        check(drawn, lab .. ": joined: Arial has every shape")
        eq(A.screen("\217\130\217\132\216\168\217\138\216\159"), "\216\159\239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: a question mark is at the left end")
        eq(A.screen("\217\130\217\132\216\168\217\138 (OK) 15"), "15 (OK) \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: Latin, numbers and brackets keep their own order")
        eq(A.screen("My \217\130\217\132\216\168\217\138, baby"), "My \239\187\178\239\186\146\239\187\160\239\187\151, baby", lab .. ": order: an Arabic word in an English line")
        eq(A.screen("\215\169\215\156\215\149\215\157"), "\215\157\215\149\215\156\215\169", lab .. ": order: Hebrew")
        eq(A.screen("Plain (line)"), "Plain (line)", lab .. ": order: a line without such letters is left alone")
        eq(A.screen("\217\130\217\132\216\168\217\138 50%"), "%50 \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: a percent sign after an Arabic letter")
        eq(A.screen("\215\169\215\156\215\149\215\157 50%"), "50% \215\157\215\149\215\156\215\169", lab .. ": order: ...after a Hebrew letter it stays with its number")
        eq(A.screen("\215\169\215\156\215\149\215\157 $5"), "$5 \215\157\215\149\215\156\215\169", lab .. ": order: a currency sign")
        eq(A.screen("\215\169\215\156\215\149\215\157 2020-2021"), "2020-2021 \215\157\215\149\215\156\215\169", lab .. ": order: a range after Hebrew")
        eq(A.screen("\217\130\217\132\216\168\217\138 2020-2021"), "2021-2020 \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: ...after Arabic the parts change places")
        eq(A.screen("50% \217\130\217\132\216\168\217\138"), "\239\187\178\239\186\146\239\187\160\239\187\151 50%", lab .. ": order: a number in front")
        eq(A.screen("\217\130\217\132\216\168\217\138 \217\161/\217\162"), "\217\161/\217\162 \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: Arabic digits with a slash")
        eq(A.screen("\217\130\217\132\216\168\217\138 R&B, don't"), "R&B, don't \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: signs in Latin words")
        eq(A.screen("\240\159\142\181 \217\130\217\132\216\168\217\138\216\159"), "\216\159\239\187\178\239\186\146\239\187\160\239\187\151 \240\159\142\181", lab .. ": order: an emoji in front does not make it an English line")
        eq(A.screen("\217\130\217\132\216\168\217\138 \240\159\142\181 baby"), "baby \240\159\142\181 \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: an emoji between two directions")
        eq(A.screen("\226\153\170 \217\130\217\132\216\168\217\138 \226\153\170"), "\226\153\170 \239\187\178\239\186\146\239\187\160\239\187\151 \226\153\170", lab .. ": order: notes")
        eq(A.screen("\217\130\217\132\216\168\217\138 (baby love \217\130\217\132\216\168\217\138) ok"), "ok (\239\187\178\239\186\146\239\187\160\239\187\151 baby love) \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: brackets with several words")
        eq(A.screen("\217\130\217\132\216\168\217\138 \240\159\145\141\240\159\143\189"), "\240\159\145\141\240\159\143\189 \239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: a skin tone stays behind its emoji")
        eq(A.screen("\239\187\151\239\187\160\239\186\146\239\187\178"), "\239\187\178\239\186\146\239\187\160\239\187\151", lab .. ": order: text that comes with joined shapes is put in order too")
        for _, cp in ipairs({ "\214\144", "\219\191", "\239\172\157", "\239\183\191", "\239\185\176", "\239\187\188" }) do check(A.needed(cp), lab .. ": needed: the ends of the ranges") end
        for _, cp in ipairs({ "\214\143", "\214\128", "\220\128", "\239\172\156", "\239\184\143", "\239\185\175", "\239\187\189", "\239\187\191" }) do check(not A.needed(cp), lab .. ": needed: not next to them (Armenian)") end
        eq(A.join("\217\134\219\130 \217\134\219\129\217\148"), "\239\187\167\239\174\165 \239\187\167\239\174\165", lab .. ": joined: Urdu heh goal with hamza, as one character and as two")
        eq(A.join("\216\178\217\137\217\134\216\168"), "\239\186\175\239\175\168\239\187\168\239\186\144", lab .. ": joined: alef maksura inside a word")
        local rows = {}
        for r in (A.screen(("\216\168 "):rep(70)) .. "\n"):gmatch("(.-)\n") do rows[#rows + 1] = #r end
        eq(table.concat(rows, ","), ("87,"):rep(3) .. (4 * 4 - 1), lab .. ": order: a long line gets rows")
        check(A.screen(("\216\167 "):rep(40)):find("\n") == nil, lab .. ": order: narrow letters: more of them fit")
        eq(select(2, A.screen(("\215\169"):rep(5) .. (" " .. ("M"):rep(5)):rep(5)):gsub("\n", "")), 1, lab .. ": order: wide letters: fewer")
        eq(A.screen(("\216\167"):rep(150)):find("\n"), nil, lab .. ": order: a very long word is not cut")
        -- a row in the middle of English words knows the words before it
        local mixed = A.screen("\216\168 " .. ("baby "):rep(12) .. "15 love")
        check(mixed:find("\n") and mixed:find("15 love", 1, true), lab .. ": order: the rows are cut after the directions are known")
        -- no invisible character reaches the game
        do
            local lang, asked, errors = "en-us", 0, 0
            local F = fonts.new({ language = function() asked = asked + 1 return lang end }, function() errors = errors + 1 end)
            local function u(cp) -- UTF-8
                if cp < 0x800 then return string.char(0xC0 + math.floor(cp / 64), 0x80 + cp % 64) end
                return string.char(0xE0 + math.floor(cp / 4096), 0x80 + math.floor(cp / 64) % 64, 0x80 + cp % 64)
            end
            local beh, all_of_them, left = "\216\168", "", {}
            for _, r in ipairs({ { 0xAD, 0xAD }, { 0x61C, 0x61C }, { 0xFE00, 0xFE0F }, { 0x200B, 0x200F }, { 0x202A, 0x202E }, { 0x2060, 0x2064 }, { 0x2066, 0x2069 }, { 0xFEFF, 0xFEFF } }) do
                for cp = r[1], r[2] do
                    all_of_them = all_of_them .. u(cp)
                    if F:text("a" .. u(cp) .. "b", "line") ~= "ab" then left[#left + 1] = ("%X"):format(cp) end
                    if F:text(u(cp) .. beh .. " a" .. u(cp), "line") ~= (cp == 0x200D and "a \239\186\144" or "a \239\186\143") then left[#left + 1] = ("%X (Arabic)"):format(cp) end
                end
            end
            eq(table.concat(left, " "), "", lab .. ": invisible: every one is taken out")
            eq(F:text(all_of_them, "line"), "", lab .. ": invisible: a line of nothing else is empty")
            eq(F:text("\216\168\226\128\140\216\168", "line"), "\239\186\143\239\186\143", lab .. ": invisible: ZWNJ still keeps letters apart")
            eq(F:text("\216\168\226\128\141", "line"), "\239\186\145", lab .. ": invisible: ZWJ still joins")
            for _, near in ipairs({ 0xAC, 0xAE, 0x61B, 0x61D, 0xFDFF, 0xFE10, 0x200A, 0x2010, 0x2029, 0x202F, 0x205F, 0x2065, 0x206A, 0xFEFC }) do
                eq(F:text(u(near), "line"), u(near), lab .. ": invisible: the character next to them stays")
            end
            for name, t in pairs(T) do
                if name ~= "ar" and name ~= "fa" and name ~= "he" then eq(F:text(t, "line"), t, lab .. ": invisible: unchanged: " .. name) end
            end
            eq(F:text(nil, "line"), nil, lab .. ": invisible: no line")
            asked = 0; F:text("Plain line", "line"); eq(asked, 0, lab .. ": invisible: nothing to do for ASCII")
            F:text(T.fr, "line"); local once = asked; F:text(T.fr, "line"); eq(asked, once, lab .. ": invisible: the work is done once per line")
            lang = "ar-ar"
            local raw_line = "\226\128\143" .. T.ar
            eq(F:text(raw_line, "line"), raw_line, lab .. ": invisible: an all-Arabic game gets the text as it is")
            eq(errors, 0, lab .. ": invisible: no error")
        end
        -- every family has the letters it is there for
        check(fonts.can_draw("ja", 0x3042) and not fonts.can_draw("latin", 0x3042), lab .. ": hiragana A: in Mgen+, not in Raj")
        check(fonts.can_draw("latin", 0x142) and not fonts.can_draw("latin", 0x416), lab .. ": Raj has Polish, not Cyrillic")

        -- the whole way: hook, widgets, back to normal
        local calls, broken
        local function text_widget(color)
            local w = { size = 52 }
            local function call(name) if broken[name] then error(name .. " boom") end calls[#calls + 1] = name end
            function w:SetFontFamily(path, style) call("family"); self.family, self.style = path:match("([%w_]+)%.inkfontfamily$"), style end
            function w:UnbindProperty(prop) call("unbind " .. prop) if prop == "tintColor" then self.free = true end end
            function w:BindProperty(prop, st) call("bind " .. prop) if prop == "tintColor" then self.free, self.tint = nil, nil end return true end
            function w:SetTintColor(cr, cg, cb) call("tint"); self.tint = cr .. "," .. cg .. "," .. cb end
            function w:GetFontSize() return self.size end
            function w:SetFontSize(n) call("size"); self.size = n end
            return w
        end
        IsDefined = function() return true end
        local function show(line, c)
            c = c or { subtitleWidget = { w = text_widget() }, speakerNameWidget = { w = text_widget() } }
            E.base["SubtitleLineLogicController::SetLineData"] = function(self, l) self.lineData = l end
            invoke("SubtitleLineLogicController", "SetLineData", true, c, line)
            return c
        end
        local function look(c) return tostring(c.speakerNameWidget.w.family) .. " " .. tostring(c.subtitleWidget.w.family) end
        local full_raw, saved_raw, seq = raw, raw, 8000
        local function song(line, artist)
            seq = seq + 1
            raw = saved_raw:gsub('Current line \\\\ with \\"escapes\\"', (line:gsub("%%", "%%%%"))):gsub("The Artist", artist or "The Artist"):gsub('"seq":42', '"seq":' .. seq)
            tmpwrite("state.json", raw); tick(3)
            for i = #world.sub_calls, 1, -1 do if world.sub_calls[i].line then return world.sub_calls[i].line end end
        end
        local function start(more)
            calls, broken = {}, {}
            load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false' .. (more or "") .. "}")
            inkWidgetRef.Get = function(ref) return ref.w end
            world.sub_calls = {}; world.vehicle = veh; keepalive = false; raw = saved_raw; tmpwrite("state.json", raw); tick(8); press("airlink_tune"); tick(4)
        end
        local npc = { id = CRUID("1427883216518344704"), text = T.ja, speakerName = T.ru }

        start()
        local c = show(song("Plain line"))
        eq(look(c) .. #calls, "nil nil0", lab .. ": an English line: no widget call at all")
        local mine = song(T.ja, "\229\164\156")
        eq(mine.text, T.ja, lab .. ": the text reaches the game unchanged")
        c = show(mine)
        eq(look(c), "mgenplus mgenplus", lab .. ": line and singer in Japanese")
        eq(c.subtitleWidget.w.style, "Semi-Bold", lab .. ": in the subtitles' style")
        eq(look(show(npc)), "nil nil", lab .. ": a character's line is never touched")
        calls = {}; show(npc, c)
        eq(look(c), "raj raj", lab .. ": a character's line in our old widget: the game's font again")
        eq(table.concat(calls, ","), "family,family", lab .. ": ...and nothing else")
        c = show(song(T.ru, "The Artist")); eq(look(c), "nil raj_rus", lab .. ": only the line needs it")
        c = show(song("Plain line", T.ko)); eq(look(c), "nanum_square nil", lab .. ": only the name needs it")
        -- Arial has another style, Thai another size, Arabic joined letters
        c = show(song(T.el)); eq(c.subtitleWidget.w.family .. c.subtitleWidget.w.style, "arialBold", lab .. ": Greek")
        calls = {}; show(npc, c); eq(table.concat(calls, ","), "family,bind fontStyle", lab .. ": Greek undone: the style follows the game again")
        c = show(song(T.th)); eq(c.subtitleWidget.w.family .. c.subtitleWidget.w.size, "th_sarabun_new62", lab .. ": Thai")
        local joined = "\239\187\158\239\187\180\239\187\160\239\187\159\239\186\141 \239\186\148\239\187\168\239\187\179\239\186\170\239\187\163"
        c = song(T.ar, T.ar); eq(c.text, joined, lab .. ": Arabic is sent joined and in the order of the screen"); eq(c.speakerName, joined, lab .. ": ...the singer too")
        c = show(c); eq(c.subtitleWidget.w.family, "arial", lab .. ": Arabic")
        local fa = show(song(T.fa)).subtitleWidget.w; eq(fa.family, "arial", lab .. ": Persian")
        show(npc, c); eq(c.subtitleWidget.w.family, "raj", lab .. ": Arabic undone")
        -- invisible characters, the whole way
        c = song("Oh\226\128\139 baby\239\187\191", "The\226\128\142 Artist"); eq(c.text .. "|" .. c.speakerName, "Oh baby|The Artist", lab .. ": invisible characters are not sent")
        world.sub_calls = {}; c = song("\226\128\142\226\128\172"); eq(c, nil, lab .. ": a line of only invisible characters is not shown")
        check(#world.sub_calls > 0, lab .. ": ...and the line before it goes")
        -- a failing call
        broken = { family = true }; local np = #prints
        c = show(song(T.ja)); show(song(T.kana))
        eq(#prints, np + 1, lab .. ": a failing font call is logged once")
        broken = {}; eq(look(show(song(T.ja .. "!"))), "nil mgenplus", lab .. ": ...and the next line tries again")
        c = show(song(T.ja)); events.onShutdown()
        eq(look(c), "nil raj", lab .. ": shutdown (CET reload) leaves no changed widget")

        -- together with the singer's colours
        start(',"singer":{"all":{"text_color":[4,5,6]}}')
        c = show(song(T.ja))
        eq(look(c) .. c.subtitleWidget.w.tint, "nil mgenplus4,5,6", lab .. ": font and colour")
        ui.clicks = { ["Reset##sg"] = true }; events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose(); ui.clicks = {}; tick(1)
        eq(look(c) .. tostring(c.subtitleWidget.w.tint), "nil mgenplusnil", lab .. ": resetting the colours keeps the font")
        broken = { tint = true }
        ui.clicks = { ["Neon##sg"] = true }; events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose(); ui.clicks = {}; tick(1)
        eq(look(show(song(T.ko))), "nil nanum_square", lab .. ": a failing colour does not cost the font")
        broken = {}; events.onShutdown()

        -- the game in Japanese: back to its font, not to Raj
        world.lang = { Subtitles = "jp-jp", OnScreen = "jp-jp" }
        start(); calls = {}
        c = show(song(T.ja)); eq(#calls, 0, lab .. ": Japanese game, Japanese line: no call")
        c = show(song(T.ru)); eq(look(c), "nil raj_rus", lab .. ": Japanese game, Russian line")
        show(npc, c); eq(look(c), "nil mgenplus", lab .. ": ...back to the Japanese font")
        world.lang = nil; events.onShutdown()

        -- an Arabic game joins the letters itself, in its own font
        world.lang = { Subtitles = "ar-ar", OnScreen = "ar-ar" }
        start(); calls = {}
        c = song(T.ar); eq(c.text, T.ar, lab .. ": Arabic game: the text as it is")
        show(c); eq(#calls, 0, lab .. ": Arabic game, Arabic line: no call")
        events.onShutdown()
        world.lang = { Subtitles = "ar-ar", OnScreen = "en-us" }
        start(); eq(song(T.ar).text, joined, lab .. ": only the subtitles in Arabic: joined")
        world.lang = nil; events.onShutdown()

        -- the menu's hint about CET's own font
        start()
        local covered, calc = false, ImGui.CalcTextSize
        ImGui.CalcTextSize = function(t) local _, n = t:gsub("[^\128-\191]", ""); return n * ((covered and t:find("[\128-\255]")) and 16 or 8), 16 end
        local function hint() events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose() return has_text("font > language") end
        song("x"); check(hint() and has_text('"Japanese"'), lab .. ": hint: a title with a Han character")
        saved_raw = saved_raw:gsub("\228\184\173", "")
        song("x"); check(not hint(), lab .. ": no hint for a Latin song")
        song("x", T.ja); check(hint() and has_text('"Japanese"'), lab .. ": hint: CET shows question marks")
        covered = true; song("x", T.ko); check(not hint(), lab .. ": no hint when CET has the letters")
        covered = false; song("x", T.el); check(not hint(), lab .. ": no hint when CET has no setting for it")
        song("x", "A"); check(not hint(), lab .. ": the hint goes with the song")
        ImGui.CalcTextSize = calc
        raw = full_raw; world.vehicle = nil; tick(2); events.onShutdown()
        IsDefined = nil
    end

    -- ================================================================ "Hide each line after"
    do
        local subs = require("airlink_subs")
        local lab = "hide"
        local log_ = {}
        local d = subs.new({ make = function(t) return t end, show = function(l) log_[#log_ + 1] = "+" .. l end,
            hide = function(list) log_[#log_ + 1] = "-" .. table.concat(list, "-") end })
        local function step(now, text, key, max_ms, kind) d:age(now, max_ms == nil and 3000 or max_ms); d:set(text, "X", kind or "X", nil, key) end
        local function log() local t = table.concat(log_, " "); log_ = {}; return t end
        step(0, "a", 1); step(2900, "a", 1); eq(log(), "+a", lab .. ": still up before 3 s")
        step(3000, "a", 1); step(3100, "a", 1); step(60000, "a", 1); eq(log(), "-a", lab .. ": gone after 3 s, and it stays away")
        step(60100, nil); step(61000, "a", 1); eq(log(), "", lab .. ": ...also after a pause")
        step(61100, "a", 1, nil, "Y"); eq(log(), "+a", lab .. ": the same line in another song is new")
        step(61200, "b", 2, nil, "Y"); step(64100, "b", 2, nil, "Y"); eq(log(), "+b -a", lab .. ": two lines, each its own time, oldest first")
        step(64200, "b", 2, nil, "Y"); eq(log(), "-b", lab .. ": the second one")
        step(64300, "a", 1, nil, "Y"); step(64400, "b", 2, nil, "Y"); eq(log(), "+a +b", lab .. ": seeking back shows them again")
        step(90000, "b", 2, nil, "Y"); eq(log(), "-a-b", lab .. ": both due: one call, oldest first")
        step(90100, "c", 3); step(92000, nil); step(92100, "c", 3); step(95000, "c", 3); eq(log(), "+c -c +c", lab .. ": a pause before the end: back for its time")
        step(95100, "c", 3); eq(log(), "-c", lab .. ": ...and then gone")
        step(95200, "d", 4, false); step(999999, "d", 4, false); eq(log(), "+d", lab .. ": switched off: it stays")
        step(1000000, "d", 4, 1000); eq(log(), "-d", lab .. ": switched on: at once")

        -- the setting
        eq(core.line_hide_s(2.5), 2.5, lab .. ": decimals"); eq(core.line_hide_s(2.2999999523), 2.3, lab .. ": rounded to one")
        eq(core.line_hide_s(0), 1, lab .. ": lower limit"); eq(core.line_hide_s(1 / 0), 30, lab .. ": upper limit")
        for _, junk in ipairs({ "x", {}, true, 0 / 0 }) do eq(core.line_hide_s(junk), nil, lab .. ": junk") end
        eq(core.line_hide_ms({ line_hide = true, line_hide_s = 2.5 }), 2500, lab .. ": in ms")
        eq(core.line_hide_ms({ line_hide = false, line_hide_s = 2.5 }), nil, lab .. ": off")

        local function start(more)
            load_mod(nil, nil, '{"start_on_airlink":false,"last_airlink":false' .. more .. "}")
            world.sub_calls = {}; world.vehicle = veh; keepalive = true; tick(8); press("airlink_tune"); tick(3)
        end
        local function keys() local t = {} for i, k in ipairs(world.sub_calls) do t[i] = k.key end return table.concat(t, ",") end
        local function menu(clicks, typed)
            ui.clicks, ui.typed = clicks or {}, typed
            events.onOverlayOpen(); reset_ui(); events.onDraw(); events.onOverlayClose()
            ui.clicks, ui.typed = {}, nil
        end
        local function saved() return decode(tmpread("prefs.json")) end
        start("") -- an old prefs.json
        tick(24); eq(keys(), "Show", lab .. ": default 3 s: still up"); tick(8); eq(keys(), "Show,Hide", lab .. ": default 3 s: gone")
        tick(50); eq(keys(), "Show,Hide", lab .. ": the current line does not come back")
        menu(); eq(ui.checks["Hide each line after"], true, lab .. ": menu: on"); eq(ui.floats["seconds"], 3, lab .. ": menu: 3 seconds")
        -- typing "12": nothing is saved half-way, the field keeps what is typed
        menu(nil, { seconds = 0.2 }); menu(); eq(ui.floats["seconds"], 0.2, lab .. ": the field keeps the typed number")
        menu(nil, { seconds = 12 }); tick(1); eq(saved().line_hide_s, 3, lab .. ": not saved while typing")
        tick(8); eq(saved().line_hide_s, 12, lab .. ": saved after a rest")
        menu(nil, { seconds = 500 }); tick(8); menu(); eq(ui.floats["seconds"], 30, lab .. ": too long: the limit")
        menu(nil, { seconds = 0 / 0 }); tick(8); eq(saved().line_hide_s, 30, lab .. ": not a number: the old value stays")
        menu({ ["Hide each line after"] = true }); tick(1); eq(saved().line_hide, false, lab .. ": switched off and saved")
        menu(); eq(ui.floats["seconds"], nil, lab .. ": menu: no number while it is off")
        local keep = tmpread("prefs.json"); events.onShutdown()
        load_mod(nil, nil, keep); tick(3); menu({ ["Hide each line after"] = true }); menu()
        eq(ui.floats["seconds"], 30, lab .. ": loaded again"); events.onShutdown()
        start(',"line_hide":false'); tick(100); eq(keys(), "Show", lab .. ": off: the line stays")
        menu({ ["Hide each line after"] = true }); tick(1); eq(keys(), "Show,Hide", lab .. ": switched on: the line on screen goes at once"); events.onShutdown()
        start(',"line_hide":5,"line_hide_s":"junk"'); menu(); eq(ui.floats["seconds"], 3, lab .. ": damaged settings: the default"); events.onShutdown()
        start(',"line_hide_s":1.5'); tick(14); eq(keys(), "Show,Hide", lab .. ": a saved 1.5 s"); events.onShutdown()
        world.vehicle = nil; tick(2); keepalive = false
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
        local NOAUTO = '{"start_on_airlink":false,"last_airlink":false,"subtitles":"off"}'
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
            foot_start(lab, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"off"}', false, 2)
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
            load_mod(sc_before, sc_after, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"off"}')
            world.vehicle = nil; keepalive = false; tick(40); tmpremove("cmd.jsonl")
            pk().m_station = 2; pk():TurnOn(true); tick(30)
            check(not pocket_tuned() and cmds() == nil, lab .. ": AirLink.exe down: nothing, no command")
            keepalive = true; tick(12)
            check(pocket_tuned(), lab .. ": connects when AirLink.exe appears")
            events.onShutdown()
            -- last station was AirLink with the setting off
            foot_start(lab, '{"start_on_airlink":false,"last_airlink":true,"subtitles":"off"}', false, 2)
            pk().m_station = 2; pk():TurnOn(true); tick(20)
            check(pocket_tuned(), lab .. ": last station AirLink: opens on AirLink")
            events.onShutdown()
            -- both off
            foot_start(lab, NOAUTO, false, 2)
            pk().m_station = 2; pk():TurnOn(true); tick(25)
            check(not pocket_tuned(), lab .. ": both off: pocket radio stays vanilla")
            -- loading a save with the pocket radio already on
            foot_start(lab, '{"start_on_airlink":true,"last_airlink":false,"subtitles":"off"}', true, 2)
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
eq(core.cmd.set_shared_port(true), '{"t":"set_shared_port","on":true}\n', "one port line")

-- game lyrics offset (prefs.lyrics_offset_ms)
do
    eq(core.lyrics_offset({}), -1000, "offset: default -1000 ms")
    eq(core.lyrics_offset({ lyrics_offset_ms = -5000 }), -3000, "offset: clamped low")
    eq(core.lyrics_offset({ lyrics_offset_ms = 400 }), 0, "offset: clamped high (never later)")
    eq(core.lyrics_offset({ lyrics_offset_ms = -249.6 }), -250, "offset: whole ms")
    local st = { track = { playing = true }, settings = {}, lyrics = { shown = true, cur = "A", next = "B", cur_ms = 1, next_ms = 2, next_in_ms = 1500 } }
    eq((core.sub_line(st, { lyrics_offset_ms = 0 }, 1100)), "A", "subtitle: offset 0 is only the 350 ms lead")
    eq((core.sub_line(st, { lyrics_offset_ms = 0 }, 1150)), "B", "subtitle: offset 0, 350 ms lead")
    st.track.playing = false
    eq((core.sub_line(st, {}, 5000)), "A", "subtitle: paused, no advance")
end

eq(ENGINE_CRASHES or 0, 0, "no settings read of a group/var the game does not have (2.51 would crash)")
print = nil
io.stdout:write(string.format("%d passed, %d failed\n", passed, failed))
os.exit(failed == 0 and 0 or 1)
