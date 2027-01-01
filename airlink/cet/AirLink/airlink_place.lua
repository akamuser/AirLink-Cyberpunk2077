-- AirLink CET mod: "Place the lyrics" in the menu, for lyrics that have no times. AirLink spreads such lines over
-- the song; here the player puts some of them where they are sung, and AirLink spreads the others between them.
--   * a map of the song's sound (the voice range; it fills while the song plays) with a mark for every line. A
--     mark can be dragged
--   * or: pick a line and press "Starts now" when it is sung
-- state.json: `lyrics.place` = { id, rev, bars, bar_ms, song_ms, at_ms }, missing for timed lyrics and in an older
-- AirLink: then nothing is drawn. The lines are in lines.json: { rev, lines = { { ms, text, mark, placed } }, end },
-- read only while this part of the menu is open and only when `rev` changed. Placed lines are remembered by AirLink.
local core = require("airlink_core")
local clip = require("airlink_search").clip

local M = {}

M.REACTION_MS = 200      -- a key is pressed this long after what was heard
local RETRY_MS = 200     -- lines.json did not fit the state yet: read it again after this
local SENT_MS = 1500     -- a dropped mark stays where it was dropped until AirLink answers, at most this long
local DRAG_PX = 3        -- less is a click
local TEXT_CHARS = 48    -- of a line, so that the menu keeps its width
local MARK_PX = 6        -- a click may be this much farther from a big mark than from a small one

M.cmd = {}
-- line: from 1; ms nil = not placed any more
function M.cmd.place(id, line, ms)
    return core.encode_flat({ "t", "place_line", "place", id, "line", line - 1, "ms", ms and math.floor(ms + 0.5) or core.NULL }) .. "\n"
end
function M.cmd.clear(id) return core.encode_flat({ "t", "place_clear", "place", id }) .. "\n" end

-- lines.json -> { { ms, text, mark, placed } }, or nil when it is not the wanted revision or half-written.
function M.parse_lines(raw, rev, decode)
    local ok, d = pcall(decode, raw or "")
    if not ok or type(d) ~= "table" or d.rev ~= rev or d["end"] ~= rev or type(d.lines) ~= "table" then return nil end
    for _, l in ipairs(d.lines) do
        if type(l) ~= "table" or type(l.ms) ~= "number" or type(l.text) ~= "string" then return nil end
    end
    return d.lines
end

-- What the player hears now, on the scale of the line starts: AirLink's place in the song, plus how much earlier
-- than AirLink's own time the lyrics must come in the game (the "Timing" slider).
function M.heard_ms(place, playing, age_ms, prefs)
    if type(place.at_ms) ~= "number" then return nil end
    local t = place.at_ms - core.lyrics_offset(prefs) + (playing and math.max(0, age_ms) or 0)
    return math.max(0, math.min(place.song_ms, t))
end

-- The line whose mark is meant by a click at x. pos(line) -> x of its mark.
function M.nearest(lines, x, pos)
    local best, dist
    for i, l in ipairs(lines) do
        local d = math.abs(pos(l) - x) - ((l.mark or l.placed) and MARK_PX or 0)
        if not dist or d < dist then best, dist = i, d end
    end
    return best
end

-- A dragged line stays between the placed lines around it.
function M.limits(lines, i, song_ms)
    local lo, hi = 0, song_ms
    for k, l in ipairs(lines) do
        if l.placed and k < i then lo = math.max(lo, l.ms + 100) end
        if l.placed and k > i then hi = math.min(hi, l.ms - 100) end
    end
    return lo, math.max(lo, hi)
end

-- The next line worth placing: a big mark behind i that is not placed yet (or i itself).
function M.next_mark(lines, i)
    for k = i + 1, #lines do
        if lines[k].mark and not lines[k].placed then return k end
    end
    return i
end

local Place = {}
Place.__index = Place

-- read(name) -> file text or nil
function M.new(read, decode) return setmetatable({ read = read, decode = decode, sel = 1, next_try = 0 }, Place) end

-- Keeps self.lines in step with the state. now: ms on the local clock.
function Place:follow(place, now)
    if self.id ~= place.id then self.id, self.sel, self.lines, self.rev, self.drag, self.sent = place.id, 1, nil, nil, nil, nil end
    if self.rev ~= place.rev and now >= self.next_try then
        local lines = M.parse_lines(self.read("lines.json"), place.rev, self.decode)
        if lines then
            self.lines, self.rev, self.sent = lines, place.rev, nil
            self.sel = math.max(1, math.min(self.sel, #lines))
        else
            self.next_try = now + RETRY_MS
        end
    end
    if self.sent and now >= self.sent.till then self.sent = nil end
    return self.lines and #self.lines > 0 and self.lines or nil
end

local function grey(t) ImGui.TextColored(0.7, 0.7, 0.75, 1, t) end

local COLORS = { back = { 0.05, 0.06, 0.09, 0.9 }, bar = { 0.2, 0.55, 0.62, 1 }, line = { 0.6, 0.6, 0.65, 0.9 },
    mark = { 0.95, 0.95, 1, 1 }, placed = { 0.99, 0.85, 0.2, 1 }, sel = { 1, 0.35, 0.3, 1 }, now = { 1, 1, 1, 1 } }

-- The map. Returns the line and the time a mark was dropped at.
function Place:map(place, lines, heard, now)
    local fs = ImGui.GetFontSize()
    local w, h = math.floor(fs * 30), math.floor(fs * 5)
    local x0, y0 = ImGui.GetCursorScreenPos()
    ImGui.InvisibleButton("##almap", w, h) -- takes the mouse, so that the window does not move instead
    local active, hovered = ImGui.IsItemActive(), ImGui.IsItemHovered()
    local mx = ImGui.GetMousePos()
    local song = math.max(1, place.song_ms)
    local function x_of(ms) return x0 + ms / song * w end

    local drop, at
    local d = self.drag
    if active and not d then
        d = { line = M.nearest(lines, mx, function(l) return x_of(l.ms) end), from = mx }
        self.drag, self.sel = d, d.line
        d.off = x_of(lines[d.line].ms) - mx
    end
    if d then
        if math.abs(mx - d.from) >= DRAG_PX then d.moved = true end
        if d.moved and active then
            local lo, hi = M.limits(lines, d.line, song)
            d.ms = math.max(lo, math.min(hi, (mx + d.off - x0) / w * song))
        end
        if not active then
            self.drag = nil
            if d.ms then
                drop, at = d.line, d.ms
                self.sent = { line = d.line, ms = d.ms, till = now + SENT_MS }
            end
        end
    end
    local held = (d and d.ms and d) or self.sent

    local dl = ImGui.GetWindowDrawList()
    local c = {}
    for k, v in pairs(COLORS) do c[k] = ImGui.GetColorU32(v[1], v[2], v[3], v[4]) end
    local function rect(xa, ya, xb, yb, col) ImGui.ImDrawListAddRectFilled(dl, xa, ya, xb, yb, col) end
    rect(x0, y0, x0 + w, y0 + h, c.back)
    local foot = y0 + h - math.floor(fs * 0.9) -- the marks stand below the bars
    local bw, tall = (tonumber(place.bar_ms) or 500) / song * w, foot - y0 - 2
    for i = 1, #place.bars do
        local v = tonumber(place.bars:sub(i, i), 16)
        if v then
            local xa = x0 + (i - 1) * bw
            rect(xa, foot - 1 - tall * (v + 1) / 16, math.min(x0 + w, xa + math.max(1, bw)), foot, c.bar)
        end
    end
    for i, l in ipairs(lines) do
        local moved = held and held.line == i
        local x = x_of(moved and held.ms or l.ms)
        if i == self.sel then
            rect(x - 1, y0, x + 1, y0 + h, c.sel); rect(x - 4, foot, x + 4, y0 + h, c.sel)
        elseif l.placed or moved then
            rect(x - 1, y0, x + 1, y0 + h, c.placed); rect(x - 3, foot, x + 3, y0 + h, c.placed)
        elseif l.mark then
            rect(x - 2, foot + 2, x + 2, y0 + h, c.mark)
        else
            rect(x, foot + math.floor(fs * 0.45), x + 1, y0 + h, c.line)
        end
    end
    if heard then rect(x_of(heard), y0, x_of(heard) + 2, foot, c.now) end

    if d and d.ms then
        ImGui.SetTooltip(core.fmt_time(d.ms) .. "  " .. lines[d.line].text)
    elseif hovered then
        local l = lines[M.nearest(lines, mx, function(v) return x_of(v.ms) end)]
        ImGui.SetTooltip(core.fmt_time(l.ms) .. "  " .. l.text .. (l.placed and "  (placed by you)" or ""))
    end
    return drop, at
end

-- s: the state with a track. age_ms: since it was read. send(line): appends a command. try: init.lua's.
function Place:draw(s, now, age_ms, prefs, send, try)
    local place = s.lyrics.place
    if type(place) ~= "table" or type(place.id) ~= "number" or type(place.bars) ~= "string" or type(place.song_ms) ~= "number" then return end
    if not ImGui.CollapsingHeader("Place the lyrics") then return end
    local lines = self:follow(place, now)
    if not lines then grey("Loading the lines...") return end
    grey("Drag a mark to where that line is sung, or press \"Starts now\" when you hear it.")
    grey("Three or more lines over the whole song work best. The others follow.")
    local heard = M.heard_ms(place, s.track.playing, age_ms, prefs)

    -- If the map cannot be drawn, the buttons still work.
    local line, at = try("sound map", self.map, self, place, lines, heard, now)
    if line then send(M.cmd.place(place.id, line, at)) end

    if ImGui.Button("<##line") then self.sel = math.max(1, self.sel - 1) end
    ImGui.SameLine()
    if ImGui.Button(">##line") then self.sel = math.min(#lines, self.sel + 1) end
    ImGui.SameLine()
    local l = lines[self.sel]
    ImGui.Text(("%d/%d  %s  %s"):format(self.sel, #lines, core.fmt_time(l.ms), clip(l.text, TEXT_CHARS)))
    if heard then
        if ImGui.Button("Starts now") then
            send(M.cmd.place(place.id, self.sel, math.max(0, heard - M.REACTION_MS)))
            self.sel = M.next_mark(lines, self.sel)
        end
        if ImGui.IsItemHovered() then ImGui.SetTooltip("The red line is sung right now. Then the next verse is picked.") end
        ImGui.SameLine()
    end
    if l.placed then
        if ImGui.Button("Undo this line") then send(M.cmd.place(place.id, self.sel, nil)) end
        ImGui.SameLine()
    end
    local any = false
    for _, v in ipairs(lines) do any = any or v.placed end
    if any then
        if ImGui.Button("Undo all lines") then send(M.cmd.clear(place.id)); self.sel = 1 end
    else
        ImGui.NewLine()
    end
end

return M
