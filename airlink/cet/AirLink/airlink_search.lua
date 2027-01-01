-- AirLink CET mod: "Search lyrics" in the menu. The player types a song, AirLink searches LRCLIB, and a click
-- ties one result to the playing song (AirLink remembers it). "Back to automatic lyrics" undoes that.
-- state.json: `lyrics.picked` (missing = an AirLink without this feature: nothing is drawn) and `search`
-- (only after a search, until the song changes). A result can be picked when it is `timed`, or `estimated`: only
-- text, but AirLink can guess the line times (missing in an older AirLink = no). Drawn only while the CET overlay is open.
local core = require("airlink_core")

local M = {}

local INPUT_BYTES = 512                 -- ImGui buffer; AirLink itself uses the first 200 characters
local TITLE_CHARS, ARTIST_CHARS = 32, 20 -- of a result row, so that the window keeps its width

M.cmd = {}
function M.cmd.search(text) return core.encode_flat({ "t", "search_lyrics", "text", text }) .. "\n" end
function M.cmd.pick(search, id) return core.encode_flat({ "t", "pick_lyrics", "search", search, "id", id }) .. "\n" end
function M.cmd.auto() return core.encode_flat({ "t", "auto_lyrics" }) .. "\n" end

-- The first `max` characters of a UTF-8 text, marked when something was cut off.
function M.clip(s, max)
    local i, n = 1, 0
    while i <= #s do
        if n == max then return s:sub(1, i - 1) .. "..." end
        local b = s:byte(i)
        i, n = i + (b < 0x80 and 1 or b < 0xE0 and 2 or b < 0xF0 and 3 or 4), n + 1
    end
    return s
end

local function text_of(v) return type(v) == "string" and v or "" end

function M.prefill(track)
    local t = (text_of(track.artist) .. " " .. text_of(track.title)):gsub("^%s+", ""):gsub("%s+$", "")
    return #t < INPUT_BYTES and t or M.clip(t, 100)
end

-- What to draw for state.json's `search`.
function M.rows(search)
    local rows = {}
    for _, h in ipairs(type(search.hits) == "table" and search.hits or {}) do
        if type(h) == "table" and type(h.id) == "string" then
            local usable = h.timed == true or h.estimated == true
            local kind = h.timed and "timed" or usable and "estimated timing" or "text only"
            local label = ("%s - %s (%s, %s)"):format(M.clip(text_of(h.title), TITLE_CHARS), M.clip(text_of(h.artist), ARTIST_CHARS),
                core.fmt_time(h.duration_ms), kind):gsub("##+", "#")
            if usable then label = label .. "##" .. h.id end -- "##" starts the invisible part of an ImGui label
            rows[#rows + 1] = { id = h.id, label = label, usable = usable, in_use = h.in_use == true,
                album = text_of(h.album) }
        end
    end
    return rows
end

function M.status(search, rows)
    if not search then return "Type a song and press Search." end
    if search.state == "busy" then return "Searching..." end
    if search.state == "failed" then return "Could not reach the lyrics service. Try again later." end
    if #rows == 0 then return "Nothing found. Check the spelling, or try only the title." end
    for _, r in ipairs(rows) do
        if r.usable then return "Click the right one. AirLink remembers it for this song." end
    end
    return "Found only text without timing. It cannot be shown line by line."
end

local Search = {}
Search.__index = Search

function M.new() return setmetatable({ text = "", typed = false, rows = {} }, Search) end

-- A new song fills the field, unless the player typed something that was not searched yet.
function Search:follow(track)
    if track.title == self.title and track.artist == self.artist then return end
    self.title, self.artist = track.title, track.artist
    if not self.typed then self.text = M.prefill(track) end
end

function Search:edit(text)
    if text == self.text then return end
    self.text, self.typed = text, text:find("%S") ~= nil
end

-- The command line for the text in the field, or nil when there is nothing to do.
function Search:start(search)
    if not self.text:find("%S") or (search and search.state == "busy") then return nil end
    self.typed = false
    return M.cmd.search(self.text)
end

-- One row per result; the rows are rebuilt only for a new state.json.
function Search:results(search)
    if self.src ~= search then
        self.src = search
        -- While searching the old rows stay as empty space, so that the menu does not jump.
        if search and search.state ~= "busy" then self.rows = M.rows(search) end
        if not search then self.rows = {} end
    end
    return self.rows
end

local function grey(t) ImGui.TextColored(0.7, 0.7, 0.75, 1, t) end

-- Right after the "Wrong lyrics" button. s: the state with a track. send(line): appends a command.
function Search:draw(s, send)
    local picked, search = s.lyrics.picked, s.search
    if type(picked) ~= "boolean" then return end
    if picked then
        ImGui.SameLine()
        if ImGui.Button("Back to automatic lyrics") then send(M.cmd.auto()) end
        if ImGui.IsItemHovered() then ImGui.SetTooltip("You picked the lyrics of this song. This drops your pick.") end
    end
    if s.lyrics.estimated == true and type(s.lyrics.status) == "string" then grey(s.lyrics.status) end
    self:follow(s.track)
    if not ImGui.CollapsingHeader("Search lyrics") then return end
    if s.settings.lyrics_enabled == false then grey("Lyrics are turned off in AirLink.") return end

    -- With this flag the second result means "Enter was pressed", without it "the text changed".
    local enter_flag = ImGuiInputTextFlags and ImGuiInputTextFlags.EnterReturnsTrue
    local text, entered = ImGui.InputText("##alsearch", self.text, INPUT_BYTES, enter_flag or 0)
    self:edit(text or self.text)
    ImGui.SameLine()
    if ImGui.Button("Search") or (enter_flag and entered) then
        local line = self:start(search)
        if line then send(line) end
    end

    local rows = self:results(search)
    grey(M.status(search, rows))
    if search and search.state == "busy" then
        for _ = 1, #rows do ImGui.Dummy(1, ImGui.GetFrameHeight()) end
        return
    end
    for _, r in ipairs(rows) do
        if not r.usable then
            grey(r.label)
        elseif ImGui.RadioButton(r.label, r.in_use) and not (r.in_use and picked) then
            send(M.cmd.pick(search.id, r.id))
        end
        if r.album ~= "" and ImGui.IsItemHovered() then ImGui.SetTooltip("Album: " .. r.album) end
    end
end

return M
