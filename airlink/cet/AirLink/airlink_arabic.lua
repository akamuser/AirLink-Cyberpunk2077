-- AirLink CET mod: makes right-to-left text ready for the screen (Arabic, Persian, Urdu, Hebrew and others).
--
-- Unless the game itself is in Arabic, its text engine draws the characters in the order they are sent, from left to
-- right, and does not join Arabic letters (measured in the game 2027-01-01). So both are done here. Unicode has the
-- joined shapes as characters of their own (Arabic Presentation Forms, U+FB50 to U+FEFC). The game's Arial has all of
-- them, so airlink_fonts.lua picks it for such a text by itself.
local M = {}

-- letter -> its shape when it stands alone. The shapes that follow: joined to the letter before it, to the letter
-- after it, to both. A letter of FORMS2 never joins the letter after it, so it has only the first two.
local FORMS4 = {
    [0x626] = 0xFE89, [0x628] = 0xFE8F, [0x62A] = 0xFE95, [0x62B] = 0xFE99, [0x62C] = 0xFE9D, [0x62D] = 0xFEA1,
    [0x62E] = 0xFEA5, [0x633] = 0xFEB1, [0x634] = 0xFEB5, [0x635] = 0xFEB9, [0x636] = 0xFEBD, [0x637] = 0xFEC1,
    [0x638] = 0xFEC5, [0x639] = 0xFEC9, [0x63A] = 0xFECD, [0x641] = 0xFED1, [0x642] = 0xFED5, [0x643] = 0xFED9,
    [0x644] = 0xFEDD, [0x645] = 0xFEE1, [0x646] = 0xFEE5, [0x647] = 0xFEE9, [0x64A] = 0xFEF1,
    [0x679] = 0xFB66, [0x67A] = 0xFB5E, [0x67B] = 0xFB52, [0x67E] = 0xFB56, [0x67F] = 0xFB62, [0x680] = 0xFB5A,
    [0x683] = 0xFB76, [0x684] = 0xFB72, [0x686] = 0xFB7A, [0x687] = 0xFB7E, [0x6A4] = 0xFB6A, [0x6A6] = 0xFB6E,
    [0x6A9] = 0xFB8E, [0x6AD] = 0xFBD3, [0x6AF] = 0xFB92, [0x6B1] = 0xFB9A, [0x6B3] = 0xFB96, [0x6BB] = 0xFBA0,
    [0x649] = 0xFEEF, [0x6BE] = 0xFBAA, [0x6C1] = 0xFBA6, [0x6CC] = 0xFBFC, [0x6D0] = 0xFBE4,
    -- Kurdish yeh and lam with a small v: no shapes of their own, so they are shown without the v.
    [0x6CE] = 0xFBFC, [0x6B5] = 0xFEDD,
}
local FORMS2 = {
    [0x622] = 0xFE81, [0x623] = 0xFE83, [0x624] = 0xFE85, [0x625] = 0xFE87, [0x627] = 0xFE8D, [0x629] = 0xFE93,
    [0x62F] = 0xFEA9, [0x630] = 0xFEAB, [0x631] = 0xFEAD, [0x632] = 0xFEAF, [0x648] = 0xFEED,
    [0x671] = 0xFB50, [0x688] = 0xFB88, [0x68C] = 0xFB84, [0x68D] = 0xFB82, [0x68E] = 0xFB86, [0x691] = 0xFB8C,
    [0x698] = 0xFB8A, [0x6BA] = 0xFB9E, [0x6C0] = 0xFBA4, [0x6C2] = 0xFBA4, [0x6C5] = 0xFBE0, [0x6C6] = 0xFBD9, [0x6C7] = 0xFBD7,
    [0x6C8] = 0xFBDB, [0x6C9] = 0xFBE2, [0x6CB] = 0xFBDE, [0x6D2] = 0xFBAE, [0x6D3] = 0xFBB0,
    [0x6D5] = 0xFEE9, [0x695] = 0xFEAD, -- Kurdish: ae looks like heh; reh with a small v, shown without it
}
local ALEF_MAKSURA, MAKSURA_START = 0x649, 0xFBE8 -- its shapes joined to the letter after it are in another place
local LAM = 0x644
local LAM_ALEF = { [0x622] = 0xFEF5, [0x623] = 0xFEF7, [0x625] = 0xFEF9, [0x627] = 0xFEFB } -- one shape for both letters
local STRETCH, ZWNJ, ZWJ = 0x640, 0x200C, 0x200D -- the stretch mark and ZWJ join both sides, ZWNJ keeps letters apart

-- A letter and a hamza or madda written as two characters.
local COMPOSE = {
    [0x653] = { [0x627] = 0x622 },
    [0x654] = { [0x627] = 0x623, [0x648] = 0x624, [0x64A] = 0x626, [0x6CC] = 0x626, [0x647] = 0x6C0, [0x6D5] = 0x6C0,
        [0x6C1] = 0x6C2 },
    [0x655] = { [0x627] = 0x625 },
}

-- Vowel marks. The engine does not put them over their letter; text is normally written without them, so they are
-- left out. Hebrew points: the same.
local function is_mark(c)
    return (c >= 0x64B and c <= 0x65F) or c == 0x670 or (c >= 0x610 and c <= 0x61A) or (c >= 0x6D6 and c <= 0x6DC)
        or (c >= 0x6DF and c <= 0x6E4) or c == 0x6E7 or c == 0x6E8 or (c >= 0x6EA and c <= 0x6ED)
        or (c >= 0x591 and c <= 0x5BD) or c == 0x5BF or c == 0x5C1 or c == 0x5C2 or c == 0x5C4 or c == 0x5C5 or c == 0x5C7
end

local function decode(ch)
    local b = ch:byte(1)
    local cp = b < 0x80 and b or b < 0xE0 and b - 0xC0 or b < 0xF0 and b - 0xE0 or b - 0xF0
    for i = 2, #ch do cp = cp * 64 + ch:byte(i) - 128 end
    return cp
end

local function encode3(cp) -- U+0800 to U+FFFF: every shape
    return string.char(0xE0 + math.floor(cp / 4096), 0x80 + math.floor(cp / 64) % 64, 0x80 + cp % 64)
end

local function joins_next(c) return c ~= nil and (FORMS4[c] ~= nil or c == STRETCH or c == ZWJ) end
local function joins_before(c) return joins_next(c) or FORMS2[c] ~= nil end

-- Is there anything to do? U+0590 to U+06FF, and the joined shapes: U+FB1D to U+FDFF, U+FE70 to U+FEFC.
local NEEDED = { "[\215-\219][\128-\191]", "\214[\144-\191]", "\239[\173-\183\186]", "\239\172[\157-\191]",
    "\239\185[\176-\191]", "\239\187[\128-\188]" }
function M.needed(text)
    for _, p in ipairs(NEEDED) do if text:find(p) then return true end end
    return false
end

-- The text with joined letters, still in reading order. A text without such letters comes back as it is.
function M.join(text)
    if not M.needed(text) then return text end
    local chars, cps = {}, {}
    for ch in text:gmatch("[%z\1-\127\192-\255][\128-\191]*") do
        local c, n = decode(ch), #cps
        local whole = COMPOSE[c] and COMPOSE[c][cps[n]]
        if whole then
            cps[n] = whole
        elseif not is_mark(c) then
            cps[n + 1], chars[n + 1] = c, ch
        end
    end
    local out, i, before = {}, 1, nil -- before: the letter in front of this one
    while i <= #cps do
        local c, step = cps[i], 1
        local joined = joins_next(before) and 1 or 0
        if c == LAM and LAM_ALEF[cps[i + 1]] then
            out[#out + 1], step = encode3(LAM_ALEF[cps[i + 1]] + joined), 2
        elseif c == ALEF_MAKSURA and joins_before(cps[i + 1]) then
            out[#out + 1] = encode3(MAKSURA_START + joined)
        elseif FORMS4[c] then
            out[#out + 1] = encode3(FORMS4[c] + joined + (joins_before(cps[i + 1]) and 2 or 0))
        elseif FORMS2[c] then
            out[#out + 1] = encode3(FORMS2[c] + joined)
        elseif c ~= ZWNJ and c ~= ZWJ then
            out[#out + 1] = chars[i]
        end
        before = cps[i + step - 1]
        i = i + step
    end
    return table.concat(out)
end

-- ---------------------------------------------------------------- the order on the screen

-- The usual rules (Unicode UAX 9) without nested directions. Two ways that do not work in the game: telling the widget
-- that its language is Arabic (the engine then orders the text, but now and then squeezes it into a column or puts it
-- outside the screen), and Unicode's direction characters (drawn as boxes).
local MIRROR = { ["("] = ")", [")"] = "(", ["["] = "]", ["]"] = "[", ["{"] = "}", ["}"] = "{", ["<"] = ">", [">"] = "<",
    ["\194\171"] = "\194\187", ["\194\187"] = "\194\171", ["\226\128\185"] = "\226\128\186", ["\226\128\186"] = "\226\128\185" }

-- The names of UAX 9. L: letter, R: Hebrew letter, AL: Arabic letter, EN: digit, AN: Arabic digit. Signs that can belong
-- to a number: ES, CS between two digits, ET next to one. nil: neutral.
local function class(ch, c)
    if c >= 48 and c <= 57 or c >= 0x6F0 and c <= 0x6F9 then return "EN" end
    if c >= 0x660 and c <= 0x669 or c == 0x66B or c == 0x66C then return "AN" end
    if ch:find("^[%+%-]$") or c == 0x2212 then return "ES" end
    if ch:find("^[%.,:/]$") or c == 0xA0 or c == 0x60C then return "CS" end
    if ch:find("^[#%$%%]$") or c >= 0xA2 and c <= 0xA5 or c == 0xB0 or c == 0xB1 or c == 0x66A or c >= 0x2030 and c <= 0x2034
        or c >= 0x20A0 and c <= 0x20CF then return "ET" end
    if c >= 0x590 and c <= 0x5FF or c >= 0xFB1D and c <= 0xFB4F then return "R" end
    if c >= 0x600 and c <= 0x8FF or c >= 0xFB50 and c <= 0xFDFF or c >= 0xFE70 and c <= 0xFEFC then return "AL" end
    if ch:find("^%a$") or c >= 0xC0 and c ~= 0xD7 and c ~= 0xF7 and not (c >= 0x2000 and c <= 0x2BFF)
        and not (c >= 0x3000 and c <= 0x3004) and not (c >= 0x3008 and c <= 0x3020) and not (c >= 0xFE00 and c <= 0xFE0F)
        and not (c >= 0xFF01 and c <= 0xFF0F) and not (c >= 0x1F000 and c <= 0x1FAFF) then return "L" end
    return nil
end

local function reverse(t, a, b)
    while a < b do t[a], t[b] = t[b], t[a]; a, b = a + 1, b - 1 end
end

-- The level of every character: odd ones run from right to left. base: 1 for a right-to-left text, 0 for another with
-- such words.
local function levels(chars, base)
    local n, cls, line = #chars, {}, base == 1 and "R" or "L"
    for i, ch in ipairs(chars) do cls[i] = class(ch, decode(ch)) end
    -- Numbers and their signs (rules W2 to W7). last: the letter in front.
    local last = line
    for i = 1, n do
        local c = cls[i]
        if c == "L" or c == "R" or c == "AL" then last = c elseif c == "EN" and last == "AL" then cls[i] = "AN" end
    end
    for i = 2, n do
        local c, digit = cls[i], cls[i - 1]
        if (digit == "EN" and (c == "CS" or c == "ES") or digit == "AN" and c == "CS") and cls[i + 1] == digit then cls[i] = digit end
    end
    for i = 2, n do if cls[i] == "ET" and cls[i - 1] == "EN" then cls[i] = "EN" end end
    for i = n - 1, 1, -1 do if cls[i] == "ET" and cls[i + 1] == "EN" then cls[i] = "EN" end end
    last = line
    for i = 1, n do
        local c = cls[i]
        if c == "AL" then cls[i] = "R" elseif c == "ES" or c == "ET" or c == "CS" then cls[i] = nil
        elseif c == "EN" and last == "L" then cls[i] = "L" end
        if cls[i] == "L" or cls[i] == "R" then last = cls[i] end
    end
    -- What a neutral character sees: numbers count as right-to-left.
    local function side(i) return i < 1 and line or i > n and line or cls[i] and (cls[i] == "L" and "L" or "R") end
    -- Brackets go together: with the line, or with what is in them when the text in front of them goes that way too.
    local open = {}
    local pairs_ = {}
    for i = 1, n do
        if chars[i]:find("^[%(%[{]$") then
            open[#open + 1] = i
        elseif chars[i]:find("^[%)%]}]$") then
            for k = #open, 1, -1 do
                if MIRROR[chars[open[k]]] == chars[i] then
                    pairs_[#pairs_ + 1] = { open[k], i }
                    for d = #open, k, -1 do open[d] = nil end
                    break
                end
            end
        end
    end
    table.sort(pairs_, function(x, y) return x[1] < y[1] end)
    for _, p in ipairs(pairs_) do
        local found
        for i = p[1] + 1, p[2] - 1 do
            local d = side(i)
            if d == line then found = line break end
            found = d or found
        end
        if found and found ~= line then
            local i = p[1] - 1
            while i >= 1 and not side(i) do i = i - 1 end
            if side(i) ~= found then found = line end
        end
        cls[p[1]], cls[p[2]] = found, found
    end
    -- Other neutral ones between two of one direction go with them, the rest with the line.
    local i = 1
    while i <= n do
        if cls[i] then
            i = i + 1
        else
            local j = i
            while j < n and not cls[j + 1] do j = j + 1 end
            local d = side(i - 1) == side(j + 1) and side(i - 1) or line
            for k = i, j do cls[k] = d end
            i = j + 1
        end
    end
    for k = 1, n do cls[k] = cls[k] == "R" and 1 or cls[k] == "L" and base * 2 or 2 end
    return cls
end

-- The characters first to last, one row, in the order of the screen.
local function screen_row(chars, level, first, last)
    local out = {}
    for k = first, last do
        out[k] = level[k] == 1 and MIRROR[chars[k]] or chars[k]
        -- A skin tone stays behind its emoji.
        if k > first and level[k] == 1 and chars[k]:find("^\240\159\143[\187-\191]$") then out[k - 1], out[k] = out[k], out[k - 1] end
    end
    for l = 2, 1, -1 do
        local k = first
        while k <= last do
            if level[k] >= l then
                local e = k
                while e < last and level[e + 1] >= l do e = e + 1 end
                reverse(out, k, e)
                k = e + 1
            else
                k = k + 1
            end
        end
    end
    return table.concat(out, "", first, last)
end

-- Widths in Arial Bold, the font of these lines: one hex digit per character from the given one on, in tenths of the
-- font size.
local WIDTHS = {
    [0x20] = "33566972334633336666666666336666A77777687367687878776779776333663666663663363966664636686654346",
    [0x5D0] = "665663466355566346566556577",
    [0xFB50] = "226633663366336633663366338833883366556655665566553333333344448945894589458945555533343433545588"
        .. "88232323232332323388888888888888888554455555555555556633334455777777776656656633",
    [0xFE80] = "523225522663322663334663366336655665566553333444499669966BB88BB885555555555545554883366335544552"
        .. "24444553334555566663356555555",
}
local function width_of(c)
    for first, digits in pairs(WIDTHS) do
        if c >= first and c < first + #digits then return tonumber(digits:sub(c - first + 1, c - first + 1), 16) end
    end
    return c >= 0x2E80 and 10 or 7
end

-- The widest row, same unit. A longer line gets more rows here, because the engine would put the line's end on top.
-- The game leaves 1300 px while a left weapon is out (else 1600), and its biggest subtitles have size 62.
M.ROW = 200

-- The text as it is sent to the game: letters joined, in the order of the screen. Other texts come back as they are.
-- Invisible characters other than ZWNJ and ZWJ must be gone already (airlink_fonts.lua).
function M.screen(text)
    if not M.needed(text) then return text end
    local chars, starts, width, base = {}, { 1 }, 0, nil -- starts: the first character of every row
    for word in M.join(text):gmatch("%S+") do
        local letters, wide = {}, 0
        for ch in word:gmatch("[%z\1-\127\192-\255][\128-\191]*") do
            local c = decode(ch)
            local k = class(ch, c)
            letters[#letters + 1] = ch
            wide = wide + width_of(c)
            if not base and (k == "R" or k == "AL") then base = 1 elseif not base and k == "L" then base = 0 end
        end
        if #chars > 0 then
            chars[#chars + 1] = " "
            if width + 3 + wide > M.ROW then starts[#starts + 1], width = #chars + 1, 0 else width = width + 3 end
        end
        width = width + wide
        for _, ch in ipairs(letters) do chars[#chars + 1] = ch end
    end
    local level, rows = levels(chars, base or 0), {}
    for i, first in ipairs(starts) do
        rows[i] = screen_row(chars, level, first, starts[i + 1] and starts[i + 1] - 2 or #chars)
    end
    return table.concat(rows, "\n")
end

return M
