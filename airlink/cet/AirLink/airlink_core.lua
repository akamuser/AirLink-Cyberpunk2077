-- AirLink CET mod: pure logic (no CET API, no file access), so it can be tested with plain Lua 5.1.
-- Everything here is deterministic: the caller passes the clocks in.
--   * state.json parsing, staleness and position extrapolation
--   * cmd.jsonl line encoding (byte-identical to what serde_json writes for airlink-proto::FileCmd)
--   * game.json encoding, volume normalisation
--   * which lyric line is due, approval view decisions, tune rules
local M = {}

M.STALE_MS = 3000        -- state.json older than this: AirLink is not running (HANDOFF 5b part 2)
M.WALL_GRACE_MS = 1000   -- os.time() has 1 s resolution
M.MISSING_READS = 3      -- consecutive "file not there" reads before the state is dropped
M.NULL = setmetatable({}, { __tostring = function() return "null" end })

-- ---------------------------------------------------------------- JSON writing (flat objects)

local ESC = { ['"'] = '\\"', ['\\'] = '\\\\', ['\n'] = '\\n', ['\r'] = '\\r', ['\t'] = '\\t', ['\b'] = '\\b', ['\f'] = '\\f' }

function M.quote(s)
    s = tostring(s)
    s = s:gsub('[%c"\\]', function(c) return ESC[c] or string.format("\\u%04x", c:byte()) end)
    return '"' .. s .. '"'
end

local enc_table
local function enc_value(v)
    local t = type(v)
    if v == M.NULL then return "null" end
    if t == "string" then return M.quote(v) end
    if t == "boolean" then return v and "true" or "false" end
    if t == "number" then
        if v ~= v or v == math.huge or v == -math.huge then return "0" end
        if v == math.floor(v) and math.abs(v) < 1e15 then return string.format("%.0f", v + 0) end -- %d: 32 bits in some Lua builds
        return string.format("%.14g", v)
    end
    if t == "table" then return enc_table(v) end
    error("cannot encode " .. t)
end

-- A nested value: { x, y, ... } is an array, anything else an object (string keys, sorted).
function enc_table(v)
    local parts, keys = {}, {}
    if #v > 0 then
        for i, x in ipairs(v) do parts[i] = enc_value(x) end
        return "[" .. table.concat(parts, ",") .. "]"
    end
    for k in pairs(v) do keys[#keys + 1] = k end
    table.sort(keys)
    for i, k in ipairs(keys) do parts[i] = M.quote(k) .. ":" .. enc_value(v[k]) end
    return "{" .. table.concat(parts, ",") .. "}"
end

-- list = { "key1", value1, "key2", value2, ... } keeps the key order (serde writes fields in declaration order).
function M.encode_flat(list)
    local parts = {}
    for i = 1, #list, 2 do
        parts[#parts + 1] = M.quote(list[i]) .. ":" .. enc_value(list[i + 1])
    end
    return "{" .. table.concat(parts, ",") .. "}"
end

-- ---------------------------------------------------------------- commands (Lua -> AirLink)

local ANSWERS = { once = true, always = true, deny = true, block = true }
local MODES = { ask = true, allowlist = true, open = true }

-- Each returns one complete line ending in "\n", or nil + reason when the input is invalid.
M.cmd = {}
function M.cmd.answer(id, answer)
    if type(id) ~= "number" or not ANSWERS[answer] then return nil, "bad answer" end
    return M.encode_flat({ "t", "answer", "id", id, "answer", answer }) .. "\n"
end
-- The access mode as the menu compares it: "ask" | "allowlist" | "open". Older AirLink builds sent the
-- Rust names ("Ask", "AllowListOnly", "Open"), so no button looked selected.
function M.access_mode(m)
    m = tostring(m or ""):lower()
    if m == "allowlistonly" or m == "allow-list" then return "allowlist" end
    return m
end
function M.cmd.set_mode(mode)
    if not MODES[mode] then return nil, "bad mode" end
    return M.encode_flat({ "t", "set_mode", "mode", mode }) .. "\n"
end
function M.cmd.set_password(pw) -- nil or "" clears
    if pw == nil or pw == "" then return M.encode_flat({ "t", "set_password", "password", M.NULL }) .. "\n" end
    return M.encode_flat({ "t", "set_password", "password", tostring(pw) }) .. "\n"
end
function M.cmd.set_name(name)
    name = tostring(name or ""):gsub("^%s+", ""):gsub("%s+$", "")
    if name == "" then return nil, "empty name" end
    return M.encode_flat({ "t", "set_name", "name", name }) .. "\n"
end
local SOURCES = { pc = true, airplay = true, folder = true, auto = true }
function M.cmd.set_follow(f)
    if not SOURCES[f] then return nil, "bad source" end
    return M.encode_flat({ "t", "set_follow", "follow", f }) .. "\n"
end
-- The menu's music source: "pc", "folder" or "airplay" ("auto" and older AirLinks without the field count
-- as AirPlay).
function M.source_of(settings)
    local f = settings and settings.follow
    if f == "pc" or f == "folder" then return f end
    return "airplay"
end
function M.cmd.set_music_folder(path) -- "" = the user's Music folder
    path = tostring(path or ""):gsub("^%s+", ""):gsub("%s+$", ""):gsub('^"(.*)"$', "%1")
    return M.encode_flat({ "t", "set_music_folder", "path", path }) .. "\n"
end
M.BOOST_MIN, M.BOOST_MAX = -12, 12
function M.cmd.set_boost(db)
    db = math.floor((tonumber(db) or 0) + 0.5)
    db = math.max(M.BOOST_MIN, math.min(M.BOOST_MAX, db))
    return M.encode_flat({ "t", "set_boost", "db", db }) .. "\n"
end
function M.cmd.set_auto_level(on) return M.encode_flat({ "t", "set_auto_level", "on", on and true or false }) .. "\n" end
function M.cmd.set_shared_port(on) return M.encode_flat({ "t", "set_shared_port", "on", on and true or false }) .. "\n" end
function M.cmd.set_shuffle(on) return M.encode_flat({ "t", "set_shuffle", "on", on and true or false }) .. "\n" end
function M.cmd.tuned(on) return M.encode_flat({ "t", "tuned", "on", on and true or false }) .. "\n" end
for _, k in ipairs({ "resync", "wrong_lyrics", "pause", "play", "next", "prev" }) do
    M.cmd[k] = function() return M.encode_flat({ "t", k }) .. "\n" end
end

-- ---------------------------------------------------------------- game.json (Lua -> AirLink)

-- The Rust side expects 0..100 (it clamps there), the game's own var values are 0..100 integers.
function M.norm_volume(v, default)
    v = tonumber(v)
    if not v or v ~= v then return default end
    if v < 0 then v = 0 elseif v > 100 then v = 100 end
    return v
end

function M.encode_game(g)
    return M.encode_flat({
        "in_vehicle", g.in_vehicle and true or false,
        "tuned", g.tuned and true or false,
        "pocket", g.pocket and true or false,
        "radio_volume", M.norm_volume(g.radio_volume, 100),
        "master_volume", M.norm_volume(g.master_volume, 100),
    })
end

-- ---------------------------------------------------------------- state.json (AirLink -> Lua)

local function tbl(v) if type(v) == "table" then return v end return {} end

-- Returns a normalised table or nil + reason. `decode` is a JSON decoder (rxi json.decode).
function M.parse_state(text, decode)
    if type(text) ~= "string" or text == "" then return nil, "empty" end
    local ok, s = pcall(decode, text)
    if not ok or type(s) ~= "table" then return nil, "bad json" end
    if type(s.t_ms) ~= "number" then return nil, "no t_ms" end
    if type(s.v) == "number" and s.v > 1 then return nil, "unsupported version" end
    if s["end"] ~= nil and s["end"] ~= s.seq then return nil, "half-written" end -- rewritten in place while we read
    local out = {
        v = s.v or 1, t_ms = s.t_ms, seq = tonumber(s.seq) or 0,
        track = nil,
        lyrics = tbl(s.lyrics), approvals = {}, settings = tbl(s.settings),
        bridge = type(s.bridge) == "string" and s.bridge or "",
        bridge_status = type(s.bridge_status) == "string" and s.bridge_status or "",
    }
    if type(s.track) == "table" then out.track = s.track end
    if type(s.search) == "table" then out.search = s.search end -- airlink_search.lua
    for _, a in ipairs(tbl(s.approvals)) do
        if type(a) == "table" and type(a.id) == "number" then
            out.approvals[#out.approvals + 1] = { id = a.id, label = tostring(a.label or "?"), seconds_left = tonumber(a.seconds_left) or 0 }
        end
    end
    return out
end

local Model = {}
Model.__index = Model

function M.new_model(decode)
    return setmetatable({ decode = decode, state = nil, raw = nil, recv_local = 0, misses = 0, answered = {} }, Model)
end

-- raw: file text, or nil when the file could not be opened. now_local: ms on a local monotonic clock.
-- Returns true when a new state was accepted.
function Model:feed(raw, now_local)
    if raw == nil then
        self.misses = self.misses + 1
        if self.misses >= M.MISSING_READS then self.state, self.raw = nil, nil end
        return false
    end
    self.misses = 0
    if raw == self.raw then return false end
    local s = M.parse_state(raw, self.decode)
    if not s then return false end -- half-written or garbage: keep the last good state
    self.raw = raw
    local old = self.state
    if not old or old.seq ~= s.seq or old.t_ms ~= s.t_ms then self.recv_local = now_local end
    self.state = s
    local ids = {}
    for _, a in ipairs(s.approvals) do ids[a.id] = true end
    for id in pairs(self.answered) do if not ids[id] then self.answered[id] = nil end end
    return true
end

-- The state while AirLink looks alive, else nil.
function Model:get(now_local, wall_ms)
    local s = self.state
    if not s then return nil end
    if now_local - self.recv_local > M.STALE_MS then return nil end
    if wall_ms and wall_ms - s.t_ms > M.STALE_MS + M.WALL_GRACE_MS then return nil end
    return s
end

-- Song position in ms (extrapolated while playing), or nil.
function Model:position(now_local)
    local s = self.state
    local t = s and s.track
    if not t or type(t.position_ms) ~= "number" then return nil end
    local p = t.position_ms
    if t.playing then p = p + math.max(0, now_local - self.recv_local) end
    if type(t.duration_ms) == "number" and t.duration_ms > 0 and p > t.duration_ms then p = t.duration_ms end
    return p
end

-- First approval that was not answered locally, with the countdown advanced to now.
function Model:pending(now_local)
    local s = self.state
    if not s then return nil end
    for _, a in ipairs(s.approvals) do
        if not self.answered[a.id] then
            local left = a.seconds_left - math.floor(math.max(0, now_local - self.recv_local) / 1000)
            if left < 0 then left = 0 end
            return { id = a.id, label = a.label, seconds_left = left }
        end
    end
    return nil
end

function Model:mark_answered(id) self.answered[id] = true end

-- ---------------------------------------------------------------- lyric lines

-- The current line, or nil when no lyrics are to be shown.
function M.cur_line(state, prefs)
    if not state or prefs.hide_lyrics then return nil end
    local l = state.lyrics
    if not l.shown or state.settings.lyrics_enabled == false then return nil end
    if type(l.cur) ~= "string" or l.cur:match("^%s*$") then return nil end
    return l.cur
end

-- How early a subtitle line is sent before its time: covers the game's delayed blackboard listener and the
-- asynchronous widget spawn, so the line is up when it is sung.
M.SUB_LEAD_MS = 350

-- The player's offset for the lyrics in the game (prefs.lyrics_offset_ms): negative = earlier. The default
-- -1000 makes the game lyrics match AirLink's own lyrics view (they were about 1 s late in the game).
M.LYRICS_OFFSET_DEFAULT, M.LYRICS_OFFSET_MIN, M.LYRICS_OFFSET_MAX = -1000, -3000, 0

function M.lyrics_offset(prefs)
    local v = prefs and tonumber(prefs.lyrics_offset_ms)
    if not v then return M.LYRICS_OFFSET_DEFAULT end
    return math.max(M.LYRICS_OFFSET_MIN, math.min(M.LYRICS_OFFSET_MAX, math.floor(v + 0.5)))
end

-- Is the next line due, lead_ms before it starts? age_ms: ms since this state was read.
local function next_due(state, age_ms, lead_ms)
    local l = state.lyrics
    local nxt = l.next
    return type(nxt) == "string" and not nxt:match("^%s*$") and type(l.next_in_ms) == "number"
        and type(l.next_ms) == "number" and type(age_ms) == "number"
        and state.track and state.track.playing and age_ms >= l.next_in_ms - lead_ms
end

-- The subtitle line to show now: text, key (nil when there is none). age_ms: ms since this state was read.
-- When AirLink says when the next line starts (lyrics.next_in_ms), the next line is taken on our own
-- clock, SUB_LEAD_MS plus the player's offset early, instead of waiting for the next state.json.
-- key tells equal lines apart.
function M.sub_line(state, prefs, age_ms)
    if not state or prefs.hide_lyrics then return nil end
    local l = state.lyrics
    if not l.shown or state.settings.lyrics_enabled == false then return nil end
    if next_due(state, age_ms, M.SUB_LEAD_MS - M.lyrics_offset(prefs)) then
        return l.next, l.next_ms
    end
    local cur = M.cur_line(state, prefs)
    if not cur then return nil end
    return cur, (type(l.cur_ms) == "number") and l.cur_ms or cur
end

-- "Hide each line after": seconds, one decimal.
M.LINE_HIDE_DEFAULT, M.LINE_HIDE_MIN, M.LINE_HIDE_MAX = 3, 1, 30

-- A usable number of seconds, or nil.
function M.line_hide_s(v)
    v = tonumber(v)
    if not v or v ~= v then return nil end
    return math.floor(math.max(M.LINE_HIDE_MIN, math.min(M.LINE_HIDE_MAX, v)) * 10 + 0.5) / 10
end

-- How long a lyric line stays up at most, in ms; nil: until the next line.
function M.line_hide_ms(prefs) return prefs.line_hide and prefs.line_hide_s * 1000 or nil end

-- Should lyrics be on screen at all? Only while AirLink is what the player hears: tuned, in a vehicle or on
-- the pocket radio, and the song is playing. c = { tuned, in_vehicle, pocket, playing }
function M.lyrics_audible(c)
    return c.tuned == true and (c.in_vehicle == true or c.pocket == true) and c.playing == true
end

function M.fmt_time(ms)
    if type(ms) ~= "number" or ms < 0 then return "--:--" end
    local s = math.floor(ms / 1000)
    return string.format("%d:%02d", math.floor(s / 60), s % 60)
end

-- ---------------------------------------------------------------- tuning rules

-- Result of the tune toggle: new_tuned (boolean) or nil + reason when it is not allowed.
-- pocket_on: the on-foot pocket radio is switched on (nil/false: it is not).
function M.toggle_tuned(tuned, in_vehicle, pocket_on)
    if tuned then return false end
    if not in_vehicle and not pocket_on then return nil, "Get in a vehicle or switch on the pocket radio first" end
    return true
end

-- What to do with a tuned AirLink after the vehicle / pocket state was read.
--   c = { tuned, in_vehicle, pocket (AirLink is confirmed on the pocket radio), handover (we just got out
--         of the vehicle and wait for the game to hand the radio to the pocket radio), expired (the wait is over),
--         pocket_on (true / false / nil = cannot tell) }
-- Returns "keep" (nothing to do), "wait" (hand-over in progress), "confirm" (the pocket radio took it over: AirLink is now
-- on the pocket radio) or "drop" (un-tune: nothing is playing it any more).
function M.settle(c)
    if not c.tuned then return "keep" end
    if c.in_vehicle or c.pocket then return "keep" end
    if not c.handover then return "drop" end
    if c.pocket_on == true then return "confirm" end
    if c.pocket_on == nil then return "drop" end
    return c.expired and "drop" or "wait"
end

-- Old name, kept for the vehicle-only rule: leaving the vehicle un-tunes.
function M.settle_tuned(tuned, in_vehicle)
    return tuned and in_vehicle and true or false
end

-- ---------------------------------------------------------------- subtitles and auto-connect

-- The speaker shown with a subtitle line: the artist, else "AirLink".
function M.speaker_name(track)
    local a = track and track.artist
    if type(a) == "string" and not a:match("^%s*$") then return a end
    return "AirLink"
end

-- Should AirLink be tuned automatically right now? c = { in_vehicle, tuned, suppressed, wanted, alive, now, after }
function M.auto_tune_due(c)
    return c.in_vehicle and not c.tuned and not c.suppressed and c.wanted and c.alive and c.now >= c.after or false
end

-- The pocket radio was switched on (or the game loaded with it on): should it open on AirLink?
-- c = { on_foot, pocket_on, tuned, suppressed, wanted, alive, now, after }
function M.pocket_auto_due(c)
    return c.on_foot and c.pocket_on and not c.tuned and not c.suppressed and c.wanted and c.alive and c.now >= c.after or false
end

return M
