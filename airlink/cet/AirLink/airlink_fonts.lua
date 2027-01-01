-- AirLink CET mod: lyrics and names in scripts that the game's current font cannot draw.
--
-- Every font of the game holds one script: with English as the game language, subtitles use "Raj", which has no
-- Japanese, Korean, Chinese, Cyrillic, Arabic, Thai or Greek letters at all, so such a line stays empty. The fonts
-- for the other game languages are in basegame_1_engine.archive, so they are there on every installation.
-- Right after the game filled one of our lines (airlink_singer.lua has the hook), each of its two texts gets the
-- family that can draw most of it; a text the game's own font can draw is left alone. airlink_glyphs.lua says
-- which characters a font has. Paths, sizes and the font per language are the game's own table, cp_2077.inktypography.
-- Right-to-left text is joined and put in order in airlink_arabic.lua before the line is sent.
local field = require("airlink_radio").field
local GLYPHS = require("airlink_glyphs")
local arabic_ok, arabic_letters = pcall(require, "airlink_arabic")
local M = {}

local STYLE = "Semi-Bold" -- the subtitles' style; every family below has it, except Arial
local STYLE_BINDING = "MainColors.HeaderFontWeight"

-- cet: the name of the script in CET's own font setting. han: has the characters Chinese and Japanese share.
local DIR = "base\\gameplay\\gui\\fonts\\"
M.FAMILIES = {
    latin = { path = DIR .. "raj\\raj.inkfontfamily" },
    ja = { path = DIR .. "foreign\\japanese\\mgenplus\\mgenplus.inkfontfamily", cet = "Japanese", han = true },
    ko = { path = DIR .. "foreign\\korean\\nanum_square\\nanum_square.inkfontfamily", cet = "Korean" },
    zh_cn = { path = DIR .. "foreign\\chinese\\jing_xi_heig\\jing_xi_heig.inkfontfamily", cet = "ChineseSimplifiedCommon", han = true },
    zh_tw = { path = DIR .. "foreign\\chinese_traditional\\jing_xi_heig_b5\\jing_xi_heig_b5.inkfontfamily", cet = "ChineseFull", han = true },
    ru = { path = DIR .. "foreign\\russian\\raj_rus.inkfontfamily", cet = "Cyrillic" },
    -- The Thai font is drawn small: the game makes it bigger too.
    th = { path = DIR .. "foreign\\thai\\th_sarabun_new\\th_sarabun_new.inkfontfamily", cet = "Thai", scale = 1.1, grow = 5 },
    ar = { path = DIR .. "foreign\\arabic\\ara_es_nawar\\ara_es_nawar.inkfontfamily", cet = "Arabic" },
    -- Greek, Vietnamese, Hebrew, Persian and all other Latin and Cyrillic letters.
    arial = { path = DIR .. "arial\\arial.inkfontfamily", style = "Bold" },
}
local ORDER = { "ja", "ko", "zh_cn", "zh_tw", "ru", "th", "ar", "arial", "latin" } -- the first one wins a tie

-- The font the game uses for a language of its settings; every other language: latin.
local BY_LANGUAGE = { ["jp-jp"] = "ja", ["kr-kr"] = "ko", ["zh-cn"] = "zh_cn", ["zh-tw"] = "zh_tw", ["ru-ru"] = "ru",
    ["ua-ua"] = "ru", ["th-th"] = "th", ["ar-ar"] = "ar" }

-- ---------------------------------------------------------------- choosing (pure)

-- The code points above ASCII of a UTF-8 text, without the invisible ones.
local function code_points(text)
    local out = {}
    for ch in text:gmatch("[\194-\244][\128-\191]+") do
        local b = ch:byte(1)
        local cp = b < 0xE0 and b - 0xC0 or b < 0xF0 and b - 0xE0 or b - 0xF0
        for i = 2, #ch do cp = cp * 64 + ch:byte(i) - 128 end
        local invisible = cp == 0xA0 or cp == 0x3000 or cp == 0xFEFF or (cp >= 0x2000 and cp <= 0x200F) or (cp >= 0x202A and cp <= 0x202E) or (cp >= 0xFE00 and cp <= 0xFE0F)
        if not invisible then out[#out + 1] = cp end
    end
    return out
end

function M.can_draw(family, cp)
    local page = GLYPHS[family][math.floor(cp / 256)]
    if not page then return false end
    local at = math.floor(cp % 256 / 4) + 1
    return math.floor(tonumber(page:sub(at, at), 16) / 2 ^ (cp % 4)) % 2 == 1
end

-- Picks a family per text. Chinese and Japanese share most characters: when their fonts fit a line equally well,
-- the one that fitted the lines before it best wins, so a song keeps one look.
function M.new_picker()
    local P, past = {}, {}
    for _, f in ipairs(ORDER) do past[f] = 0 end

    -- base: the family the game uses here. name: a speaker's name, which does not count for later lines.
    -- Returns a family, or nil when the game's own is as good as any other.
    function P:pick(text, base, name)
        local cps = code_points(text)
        if #cps == 0 then return nil end
        local missing = {}
        for _, f in ipairs(ORDER) do
            missing[f] = 0
            for _, cp in ipairs(cps) do if not M.can_draw(f, cp) then missing[f] = missing[f] + 1 end end
            if not name then past[f] = past[f] / 2 + missing[f] end
        end
        local best = base
        for _, f in ipairs(ORDER) do
            local shared = best ~= base and M.FAMILIES[f].han and M.FAMILIES[best].han
            if missing[f] < missing[best] or (shared and missing[f] == missing[best] and past[f] < past[best]) then best = f end
        end
        return best ~= base and best or nil
    end

    return P
end

-- ---------------------------------------------------------------- CET's own menu font

-- CET draws a character its font does not have as "?". Its setting decides which scripts it loads, and a mod must
-- not change that. Returns the value to set there, or nil when nothing is missing or CET has no setting for it.
function M.cet_font_hint(text)
    local family = M.new_picker():pick(text, "latin")
    local cet = family and M.FAMILIES[family].cet
    if not cet then return nil end
    local letters = {}
    for ch in text:gmatch("[\194-\244][\128-\191]+") do
        local cp = code_points(ch)[1]
        if cp and cp > 0xFF and M.can_draw(family, cp) and not M.can_draw("latin", cp) then letters[#letters + 1] = ch end
    end
    local shown = ImGui.CalcTextSize(table.concat(letters))
    return #letters > 0 and shown == ImGui.CalcTextSize(("?"):rep(#letters)) and cet or nil
end

-- ---------------------------------------------------------------- game backend (all raises are caught by the caller)

function M.native_backend()
    local B = {}

    function B.texts(ctrl)
        local d = field(ctrl, "lineData")
        return d.text, d.speakerName
    end

    -- setting: "Subtitles" or "OnScreen". Both are in the group "/language" of r6\config\settings\options.json
    -- (reading one that is not there would crash the game).
    function B.language(setting)
        return Game.GetSettingsSystem():GetVar("/language", setting):GetValue().value
    end

    function B.set(ctrl, part, f)
        local ref = field(ctrl, part)
        local w = inkWidgetRef.Get(ref)
        if f.style then w:UnbindProperty("fontStyle") end
        w:SetFontFamily(f.path, f.style or STYLE)
        -- The game sets its own size again before it fills any line, so this needs no undoing.
        if f.scale then w:SetFontSize(math.floor(w:GetFontSize() * f.scale + f.grow + 0.5)) end
    end

    function B.unset(ctrl, part, f, base)
        local ref = field(ctrl, part)
        local w = inkWidgetRef.Get(ref)
        w:SetFontFamily(base.path, STYLE)
        if f.style then w:BindProperty("fontStyle", STYLE_BINDING) end
    end

    return B
end

-- ---------------------------------------------------------------- dressing our lines (backend injected, unit tested)

-- Invisible characters, some lyrics have them. Arial has pictures for most of them, so the game would draw boxes. U+00AD,
-- U+061C, U+200B, U+200E, U+200F, U+202A to U+202E, U+2060 to U+2064, U+2066 to U+2069, U+FE00 to U+FE0F, U+FEFF. The
-- joiners U+200C and U+200D go last: they still say which Arabic letters join.
local INVISIBLE = { "\194\173", "\216\156", "\239\184[\128-\143]", "\226\128[\139\142\143\170-\174]", "\226\129[\160-\164\166-\169]", "\239\187\191" }
local JOINERS = { "\226\128[\140\141]" }
local function without(text, patterns)
    for _, p in ipairs(patterns) do text = text:gsub(p, "") end
    return text
end

-- backend: texts(ctrl) -> text, name; language(setting) -> "en-us"; set(ctrl, part, family); unset(ctrl, part,
-- family, base).
function M.new(backend, log)
    local F, picker = {}, M.new_picker()

    local function base_for(setting)
        local ok, code = pcall(backend.language, setting)
        return ok and BY_LANGUAGE[code] or "latin"
    end

    -- A text as it has to be sent to the game: no invisible characters, Arabic and Hebrew ready for the screen. Not in
    -- an all-Arabic game, which is made for it. slot: "line" or "name", each remembers its last text: this is asked
    -- every frame.
    local sent = {}
    function F:text(text, slot)
        if type(text) ~= "string" or not text:find("[\128-\255]") then return text end
        local last = sent[slot]
        if not last or last.text ~= text then
            last = { text = text, out = text }
            if base_for("Subtitles") ~= "ar" or base_for("OnScreen") ~= "ar" then
                local out = without(text, INVISIBLE)
                if arabic_ok then
                    local ok, ready = pcall(arabic_letters.screen, out)
                    if ok then out = ready else log("right-to-left lyrics", ready) end
                end
                last.out = without(out, JOINERS)
            end
            sent[slot] = last
        end
        return last.out
    end

    -- ctrl shows one of our lines: give its texts a font that has their letters. Returns the function that puts the
    -- game's font back, or nil when nothing was changed. Never raises.
    function F:dress(ctrl)
        local undo = {}
        local function part(widget, text, setting, name)
            if type(text) ~= "string" or not text:find("[\128-\255]") then return end
            local base = base_for(setting)
            local family = picker:pick(text, base, name)
            if not family then return end
            undo[#undo + 1] = { widget, M.FAMILIES[family], M.FAMILIES[base] } -- first: a half-done change is undone too
            backend.set(ctrl, widget, M.FAMILIES[family])
        end
        local ok, err = pcall(function()
            local text, name = backend.texts(ctrl)
            part("subtitleWidget", text, "Subtitles", false)
            part("speakerNameWidget", name, "OnScreen", true)
        end)
        if not ok then log("lyrics font", err) end
        if #undo == 0 then return nil end
        return function()
            for _, u in ipairs(undo) do
                local undone, e = pcall(backend.unset, ctrl, u[1], u[2], u[3])
                if not undone then log("lyrics font: back to the game's", e) end
            end
        end
    end

    return F
end

return M
