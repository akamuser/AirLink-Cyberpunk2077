-- AirLink CET mod: lyrics as the game's own subtitles.
--
-- The game shows dialogue subtitles through the UIGameData blackboard: a `scnDialogLineData` is put into
-- an array, wrapped in a Variant and written to `UIGameData.ShowDialogLine`; `UIGameData.HideDialogLine`
-- (an array of line ids) removes it. The subtitle HUD controller draws it with the game's font, position and the
-- player's subtitle settings. The field list of scnDialogLineData (id, text, type, speaker, speakerName,
-- duration, isPersistent) and the line types (2.51: Regular=1, Radio=5, OwnerlessRegular=9, AlwaysCinematicNoSpeaker=10, ...) are from the
-- RED4ext.SDK reflection dump (scn/DialogLineData.hpp, scn/DialogLineType.hpp). CET's
-- `ToVariant(value, "array:scnDialogLineData")` is CET's own Lua API (src/reverse/RTTIMapper.cpp).
-- Checked against the 2.51 decompiled scripts (DECISIONS.md sections 13..15):
--  * The lyrics are `OwnerlessRegular` lines everywhere (car and foot), with the artist as speakerName: the
--    game's dialogue look, red speaker name + blue text, like a character talking. IsMainDialogLine always
--    accepts OwnerlessRegular (no speaker object needed); the game's "Cinematic" (dialogue) subtitles setting
--    decides whether they are drawn. (The user chose this look over the radio style, 2026-12-14.)
--  * HideDialogLine takes `array<CRUID>` (line ids), not line data. The game has no timer of its own that
--    removes a line: a line that is not hidden stays up. RemoveLine(id) only looks at the OLDEST line on the
--    panel (a game quirk), so lines are hidden oldest first, all in one call.
--  * At most MAX_LINES lines are up: a new line pushes the oldest one out.
-- If the call raises, init.lua falls back to the ImGui overlay automatically; if it silently draws nothing
-- (settings off), the menu says which game setting is off.
local M = {}

M.LINE_TYPE = "OwnerlessRegular"         -- dialogue look: red speaker name, blue text
M.MAX_LINES = 2                          -- lines on screen at once; the oldest goes first
M.DURATION = 8                           -- only the Kiroshi animation reads it; we hide lines ourselves
M.ID_BASE = 7700000000                   -- our CRUIDs, far from the game's hashed ids

-- ---------------------------------------------------------------- game backend (all raises are caught by the caller)

function M.native_backend()
    local B = { next_id = M.ID_BASE }

    local function bb()
        return Game.GetBlackboardSystem():Get(GetAllBlackboardDefs().UIGameData)
    end

    function B.make(text, speaker, kind, obj)
        B.next_id = B.next_id + 1
        local d = scnDialogLineData.new()
        local id = B.next_id
        local ok_id = pcall(function() d.id = CRUID(id) end)
        if not ok_id then pcall(function() d.id = id end) end
        d.text = text
        d.speakerName = speaker
        d.duration = M.DURATION
        d.isPersistent = false
        local ok_t = pcall(function() d.type = Enum.new("scnDialogLineType", M.LINE_TYPE) end)
        if not ok_t then d.type = M.LINE_TYPE end
        return d
    end

    local function variant(list)
        local ok, v = pcall(ToVariant, list, "array:scnDialogLineData")
        if ok and v ~= nil then return v end
        return ToVariant(list[1]) -- some builds take the struct itself
    end

    function B.show(d)
        bb():SetVariant(GetAllBlackboardDefs().UIGameData.ShowDialogLine, variant({ d }), true)
    end

    -- list: lines, oldest first. One blackboard write for all of them (a delayed listener may only see
    -- the last write of a frame).
    function B.hide(list)
        local ids = {}
        for i, d in ipairs(list) do ids[i] = d.id end
        local ok = pcall(function()
            bb():SetVariant(GetAllBlackboardDefs().UIGameData.HideDialogLine, ToVariant(ids, "array:CRUID"), true)
        end)
        if not ok then
            -- by data: removes every line without an owner (or with this speaker); last resort
            bb():SetVariant(GetAllBlackboardDefs().UIGameData.HideDialogLineByData, variant(list), true)
        end
    end

    return B
end

-- ---------------------------------------------------------------- driver (pure: backend injected, unit tested)

-- backend: make(text, speaker, kind, obj) -> line, show(line), hide({line, ...}). Any of them may raise.
function M.new(backend)
    local S = { lines = {}, speaker = nil, kind = nil, shown = 0, hidden = 0 }

    local function hide(list)
        if #list == 0 then return end
        S.hidden = S.hidden + #list
        pcall(backend.hide, list)
    end

    -- Hide every line that is up. Never raises.
    function S:clear()
        local list = {}
        for i, e in ipairs(self.lines) do list[i] = e.line end
        self.lines, self.speaker, self.kind = {}, nil, nil
        hide(list)
    end

    -- The newest line's text, or nil.
    function S:current()
        local e = self.lines[#self.lines]
        return e and e.text or nil
    end

    -- Show `text` (nil or blank = hide everything). key tells lines apart (two equal lines in a row have
    -- different keys); defaults to the text. A new key adds a line under the previous one and pushes the
    -- oldest out past MAX_LINES. A new speaker (song) or kind (got in/out) starts from an empty panel.
    -- Returns true, or false + error when the game call raised (the caller switches to the overlay).
    -- kind: "radio" (in a vehicle, obj = the vehicle) or nil / "foot".
    function S:set(text, speaker, kind, obj, key)
        if type(text) ~= "string" or text:match("^%s*$") then text = nil end
        if text == nil then self:clear() return true end
        speaker = (type(speaker) == "string" and speaker ~= "") and speaker or "AirLink"
        if key == nil then key = text end
        if #self.lines > 0 and (speaker ~= self.speaker or kind ~= self.kind) then self:clear() end
        local last = self.lines[#self.lines]
        if last and last.key == key then return true end
        local ok, err = pcall(function()
            local l = backend.make(text, speaker, kind, obj)
            backend.show(l)
            self.lines[#self.lines + 1] = { line = l, key = key, text = text }
        end)
        if not ok then return false, err end
        self.speaker, self.kind = speaker, kind
        self.shown = self.shown + 1
        local old = {}
        while #self.lines > M.MAX_LINES do old[#old + 1] = table.remove(self.lines, 1).line end
        hide(old)
        return true
    end

    return S
end

return M
