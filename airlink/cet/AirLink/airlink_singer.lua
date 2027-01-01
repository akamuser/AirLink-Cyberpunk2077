-- AirLink CET mod: the singer in the lyrics (name shown, name colour, lyrics colour), for everyone or per artist.
--
-- The game's subtitle line has no colour field, so the colours are set on the widgets of our own lines, right
-- after the game filled them (evidence: DECISIONS.md, "The singer's name and colours"):
--   * SubtitleLineLogicController::SetLineData keeps the line in `lineData`; its id tells our lines from the
--     game's. A line that is not ours is never touched.
--   * The tint of the two texts is bound to the game's style (MainColors.SubtitleRed / SubtitleBlue). Painting
--     unbinds it and sets a tint; un-painting binds it again, which is exactly the game's own state.
--   * The game makes a new widget for every line. Should it ever give a painted one to another line, that same
--     SetLineData call un-paints it (`sweep`).
-- The same hook gives our lines a font that has their letters (airlink_fonts.lua), with or without colours.
-- If painting fails, or the hook never fires, the subtitles stay in the game's colours and the menu says so.
local field = require("airlink_radio").field
local M = {}

M.NAME_MAX = 32          -- characters
M.REST_MS = 500          -- a typed name is used, and edits are saved, once the player rests this long
M.UNSEEN_MS = 3000       -- lines were sent for this long and the hook saw none: it does not work in this game build
M.ALL = ""               -- scope of the general look; any other scope is an artist_key

-- The two painted texts: colour key in a look, widget field, the game's style colour and what it looks like.
local PARTS = {
    name_color = { field = "speakerNameWidget", style = "MainColors.SubtitleRed", game = { 255, 113, 103 } },
    text_color = { field = "subtitleWidget", style = "MainColors.SubtitleBlue", game = { 94, 246, 255 } },
}

M.PRESETS = {
    { "Neon", name_color = { 252, 238, 10 }, text_color = { 94, 246, 255 } },
    { "Netrunner", name_color = { 57, 255, 122 }, text_color = { 190, 255, 210 } },
    { "Lizzie's", name_color = { 255, 79, 216 }, text_color = { 255, 200, 242 } },
    { "Samurai", name_color = { 255, 60, 50 }, text_color = { 255, 214, 120 } },
    { "Chrome", name_color = { 160, 175, 190 }, text_color = { 255, 255, 255 } },
}

-- ---------------------------------------------------------------- looks and storage (pure)
-- look = { name, name_color, text_color }: nil = the artist / the game's colour; colours are { r, g, b }, 0..255.
-- store = { all = look, artists = { [artist_key] = look } }; an artist's look replaces the general one as a whole.

-- The first n characters of a UTF-8 text.
function M.cut(s, n)
    local out = {}
    for ch in s:gmatch("[^\128-\191][\128-\191]*") do
        if #out == n then break end
        out[#out + 1] = ch
    end
    return table.concat(out)
end

local function trim(s) return (s:gsub("^%s+", ""):gsub("%s+$", "")) end

function M.clean_name(s)
    if type(s) ~= "string" then return nil end
    s = trim(M.cut(trim((s:gsub("%c", " "))), M.NAME_MAX))
    return s ~= "" and s or nil
end

-- What artists are matched by: outer spaces and the case of A-Z do not count. Lua 5.1 cannot change the case
-- of other letters, so those must match exactly.
function M.artist_key(artist)
    if type(artist) ~= "string" then return nil end
    local k = trim(artist):lower()
    return k ~= "" and k or nil
end

local function rgb(v)
    if type(v) ~= "table" then return nil end
    local out = {}
    for i = 1, 3 do
        local x = v[i]
        if type(x) ~= "number" or x ~= x then return nil end
        out[i] = math.floor(math.max(0, math.min(255, x)) + 0.5)
    end
    return out
end

local function clean_look(t)
    if type(t) ~= "table" then return {} end
    return { name = M.clean_name(t.name), name_color = rgb(t.name_color), text_color = rgb(t.text_color) }
end

-- A valid store from whatever prefs.json held.
function M.load(saved)
    saved = type(saved) == "table" and saved or {}
    local store = { all = clean_look(saved.all), artists = {} }
    for artist, look in pairs(type(saved.artists) == "table" and saved.artists or {}) do
        local key = M.artist_key(artist)
        if key and type(look) == "table" then store.artists[key] = clean_look(look) end
    end
    return store
end

function M.get(store, scope) return store.artists[scope] or store.all end

-- ---------------------------------------------------------------- game backend (all raises are caught by the caller)

function M.native_backend()
    local B = {}

    local function widget(ctrl, part)
        local w = inkWidgetRef.Get(field(ctrl, PARTS[part].field))
        if w == nil then error("no widget: " .. PARTS[part].field) end
        return w
    end

    function B.install(on_line) ObserveAfter("SubtitleLineLogicController", "SetLineData", on_line) end

    -- The id of the line the controller shows now, as text (a CRUID does not fit a Lua number), or nil.
    function B.line_id(ctrl)
        local d = field(ctrl, "lineData")
        return d ~= nil and tostring(d.id) or nil
    end

    function B.alive(ctrl) return IsDefined(ctrl) end

    -- Four numbers: only one SetTintColor overload takes them. (CET does not check struct types, so passing a
    -- colour struct could pick the wrong overload.)
    function B.paint(ctrl, part, c)
        local w = widget(ctrl, part)
        w:UnbindProperty("tintColor")
        w:SetTintColor(c[1], c[2], c[3], 255)
    end

    function B.unpaint(ctrl, part)
        local w, p = widget(ctrl, part), PARTS[part]
        if w:BindProperty("tintColor", p.style) == false then
            w:SetTintColor(p.game[1], p.game[2], p.game[3], 255) -- a fixed colour, but the game's
        end
    end

    return B
end

-- ---------------------------------------------------------------- painting our lines (backend injected, unit tested)

-- backend: install(fn(ctrl)), line_id(ctrl), alive(ctrl), paint(ctrl, part, rgb), unpaint(ctrl, part).
-- is_own(id): did AirLink send the line with this id? fonts: airlink_fonts.lua `new`, optional.
function M.new_tint(backend, is_own, log, fonts)
    -- lines: our lines whose widget still exists, { ctrl, id, painted = { [part] = true }, undress = function or nil }
    local T = { lines = {}, look = {}, seen = false, failed = false }

    local function unpaint(l)
        for part in pairs(l.painted) do
            local ok, err = pcall(backend.unpaint, l.ctrl, part)
            if not ok then log("singer colours: back to the game's", err) end
        end
        l.painted = {}
    end

    local function fail(err)
        T.failed = true
        log("singer colours", err)
        for _, l in ipairs(T.lines) do unpaint(l) end
    end

    local function paint(l)
        if T.failed then return end
        for part in pairs(PARTS) do
            local c = T.look[part]
            if c then
                l.painted[part] = true -- first: a half-done paint is undone too
                backend.paint(l.ctrl, part, c)
            elseif l.painted[part] then
                backend.unpaint(l.ctrl, part)
                l.painted[part] = nil
            end
        end
    end

    -- The widget looks like the game's again.
    local function restore(l)
        unpaint(l)
        if l.undress then l.undress() end
    end

    -- Forget lines whose widget is gone; give a widget that now shows another line its game look back.
    local function sweep()
        for i = #T.lines, 1, -1 do
            local l = T.lines[i]
            if not backend.alive(l.ctrl) then
                table.remove(T.lines, i)
            elseif backend.line_id(l.ctrl) ~= l.id then
                table.remove(T.lines, i)
                restore(l)
            end
        end
    end

    -- The game filled a subtitle line (any line, also an NPC's). Never raises.
    local function on_line(ctrl)
        local ok, err = pcall(function()
            sweep()
            local id = backend.line_id(ctrl)
            if id == nil or not is_own(id) then return end
            T.seen = true
            local l = { ctrl = ctrl, id = id, painted = {}, undress = fonts and fonts:dress(ctrl) }
            T.lines[#T.lines + 1] = l
            paint(l)
        end)
        if not ok then fail(err) end
    end

    -- Use this look from now on, also for the lines on screen. A new look retries after a failure.
    function T:set_look(look)
        if look == self.look then return end
        self.look, self.failed = look, false
        local ok, err = pcall(function()
            sweep()
            for _, l in ipairs(self.lines) do paint(l) end
        end)
        if not ok then fail(err) end
    end

    -- The mod stops: nothing of ours stays on a widget.
    function T:release()
        pcall(sweep)
        for _, l in ipairs(self.lines) do restore(l) end
        self.lines = {}
    end

    local ok, err = pcall(backend.install, on_line)
    if not ok then log("singer hook", err) end
    return T
end

-- ---------------------------------------------------------------- the mod's singer: current look, edits, menu section

-- saved: the "singer" value of prefs.json. S.store is what to save there.
function M.new(saved, tint)
    local S = { store = M.load(saved), look = {}, now = 0, tint = tint,
                artist = nil, stale = true,     -- the artist `look` belongs to; stale: look it up again
                only = nil,                     -- menu scope: only this artist (nil = follows the look in use)
                name_text = "", name_scope = nil, pending = nil, save_at = nil, unseen_since = nil }

    local function edited()
        S.stale, S.save_at = true, S.now + M.REST_MS
    end

    function S:set(scope, key, value)
        local old = M.get(self.store, scope)
        local look = { name = old.name, name_color = old.name_color, text_color = old.text_color }
        look[key] = value
        if scope == M.ALL then self.store.all = look else self.store.artists[scope] = look end
        edited()
    end

    -- The general look back to the game's; an artist back to the general look.
    function S:reset(scope)
        if scope == M.ALL then self.store.all = {} else self.store.artists[scope] = nil end
        self.pending, self.name_scope = nil, nil
        edited()
    end

    -- Every frame. track: the song or nil; shown: game subtitle lines sent so far. True = save the prefs now.
    function S:tick(now, track, shown)
        self.now = now
        if self.pending and now >= self.pending.at then
            local p = self.pending
            self.pending = nil
            self:set(p.scope, "name", M.clean_name(p.text))
        end
        local artist = track and track.artist
        if artist ~= self.artist then self.artist, self.only, self.stale = artist, nil, true end
        if self.stale then
            self.look, self.stale = M.get(self.store, M.artist_key(artist) or M.ALL), false
            self.tint:set_look(self.look)
        end
        if shown > 0 and not self.unseen_since then self.unseen_since = now end
        if self.save_at and now >= self.save_at then self.save_at = nil return true end
        return false
    end

    -- Colours are wanted but the game's subtitles do not take them.
    function S:colors_broken()
        if not (self.look.name_color or self.look.text_color) then return false end
        return self.tint.failed
            or not self.tint.seen and self.unseen_since ~= nil and self.now - self.unseen_since > M.UNSEEN_MS
    end

    local function colored(c, text) ImGui.TextColored(c[1] / 255, c[2] / 255, c[3] / 255, 1, text) end
    local function grey(text) ImGui.TextColored(0.7, 0.7, 0.75, 1, text) end

    local function draw_color(scope, look, part, label)
        local c = look[part] or PARTS[part].game
        local col, used = ImGui.ColorEdit3(label .. "##sg", { c[1] / 255, c[2] / 255, c[3] / 255 },
            (ImGuiColorEditFlags and ImGuiColorEditFlags.NoInputs) or 0)
        if used then S:set(scope, part, rgb({ col[1] * 255, col[2] * 255, col[3] * 255 })) end
        ImGui.SameLine()
        if not look[part] then
            grey("(the game's own)")
        elseif ImGui.Button("Game's own##sg" .. part) then
            S:set(scope, part, nil)
        end
    end

    -- The menu section. who: the name without a custom one; native: the lyrics go to the game's subtitles now.
    function S:draw(who, native)
        if not ImGui.CollapsingHeader("Singer") then return end
        local key = M.artist_key(self.artist)
        local own = key ~= nil and self.store.artists[key] ~= nil
        local only = key ~= nil and self.only
        if key and self.only == nil then only = own end
        if ImGui.RadioButton("All singers##sg", not only) then self.only, only = false, false end
        if key then
            ImGui.SameLine()
            if ImGui.RadioButton("Only " .. M.cut(self.artist, M.NAME_MAX) .. "##sg", only) then self.only, only = true, true end
        end
        local scope = only and key or M.ALL
        if own and not only then grey("This artist has its own settings, so nothing changes for this song.") end

        if self.name_scope ~= scope then
            self.name_scope, self.name_text = scope, M.get(self.store, scope).name or ""
        end
        ImGui.Text("Name (empty = the artist)")
        local text = ImGui.InputText("##sgname", self.name_text, M.NAME_MAX * 4 + 1) or self.name_text
        if text ~= self.name_text then
            self.name_text = text
            self.pending = { scope = scope, text = text, at = self.now + M.REST_MS }
        end

        draw_color(scope, M.get(self.store, scope), "name_color", "Name colour")
        draw_color(scope, M.get(self.store, scope), "text_color", "Lyrics colour")
        for i, p in ipairs(M.PRESETS) do
            if i > 1 then ImGui.SameLine() end
            if ImGui.Button(p[1] .. "##sg") then
                self:set(scope, "name_color", p.name_color)
                self:set(scope, "text_color", p.text_color)
            end
        end
        if only then
            if own and ImGui.Button("Reset (same as all singers)##sg") then self:reset(scope) end
        elseif next(self.store.all) and ImGui.Button("Reset##sg") then
            self:reset(scope)
        end

        local look = M.get(self.store, scope)
        grey("Preview:")
        colored(look.name_color or PARTS.name_color.game, look.name or who)
        ImGui.SameLine()
        colored(look.text_color or PARTS.text_color.game, "This is how the lyrics look")
        if native and self:colors_broken() then
            ImGui.TextColored(1, 0.8, 0.4, 1, "The game did not take the colours: subtitles keep the game's own.")
        end
    end

    return S
end

return M
