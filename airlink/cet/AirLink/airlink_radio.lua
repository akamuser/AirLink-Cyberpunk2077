-- AirLink CET mod: the "AirLink" entry in the game's own vehicle-radio station list.
--
-- Method (own implementation; see DECISIONS.md section 11 for the evidence):
--   * a TweakDB station record (cloned from a vanilla one) gives the list an item with our name, icon, index;
--   * VehiclesManagerDataHelper::GetRadioStations is wrapped so the item is inserted in frequency order;
--   * VehicleRadioPopupGameController::Activate is wrapped: picking our item tunes AirLink (the vanilla
--     radio is switched off, `tuned on` goes to AirLink.exe) and does NOT call the game; picking anything
--     else un-tunes and goes on to the game;
--   * a few Observe hooks only draw "AirLink is playing" (selected row, equalizer icon, track name) and
--     un-tune when the player cycles or toggles the vanilla radio.
-- 2026-12-14: AirLink is also declared as the playing station (SendRadioEvent override, VehRadioState /
-- VehRadioStationName blackboard, HUD widget, PocketRadio override) and may use a custom icon; see DECISIONS.md 12.
-- The same technique, observed in RadioExt (keanuWheeze, source-available licence: reuse of its code needs
-- credit / permission), is used for which game functions to hook. No RadioExt code is copied here.
--
-- Everything is pcall-guarded. If any piece is missing in a game build, that piece is skipped and logged once;
-- the "Tune AirLink radio" hotkey (init.lua) keeps working on its own. CET's sandbox has no `_G`: game
-- globals (Override, TweakDB, ...) are read directly, always inside pcall.
local M = {}

-- Vanilla names carry the frequency as a number word ("99.9 Impulse"); the game's own sort and RadioExt's
-- parser (first or last word, comma allowed) read it from there. So the number is part of the name now.
M.FM = 404.0
M.NAME = "404.0 AirLink"
M.RECORD = "RadioStation.AirLinkCET"            -- RadioExt would name a folder "AirLink" "RadioStation.AirLink_custom"
M.ICON = "UIIcon.RadioHipHop"                    -- vanilla fallback record (the one RadioExt uses for "default")
-- Custom icon: an archive (made by the art tool) holds this inkatlas with a part named "airlink"; the UIIcon
-- record is created here in Lua the way RadioExt's `customIcon` does (clone UIIcon.ICEMinor, set 2 flats).
M.CUSTOM_ICON = "UIIcon.AirLinkStation"
M.ATLAS = "base\\gameplay\\gui\\airlink\\airlink_icon.inkatlas"
M.ATLAS_PART = "airlink"
M.BASE_RECORD = "RadioStation.Pop"               -- vanilla record that is cloned
M.INDEX_GAP = 100                                -- our index = vanilla station count + 100 (RadioExt uses count + 0..n)

-- ---------------------------------------------------------------- pure helpers (unit tested)

-- The 2.51 scripts name script fields with an `m_` prefix (m_selectedItem, m_isOn, ...); RadioExt, which works
-- in production, reads them without it. Which spelling CET's property lookup accepts is not known here, so every
-- game-object field goes through these two: read tries the plain name, then `m_` + name; write goes to the
-- spelling that reads back non-nil (plain first), else tries both. Each access is under pcall.
local function try_get(obj, key)
    local ok, v = pcall(function() return obj[key] end)
    if ok then return v end
    return nil
end
function M.field(obj, name)
    if obj == nil then return nil end
    local v = try_get(obj, name)
    if v == nil then v = try_get(obj, "m_" .. name) end
    return v
end
function M.set_field(obj, name, value)
    if obj == nil then return false end
    for _, key in ipairs({ name, "m_" .. name }) do
        if try_get(obj, key) ~= nil then
            if pcall(function() obj[key] = value end) then return true end
        end
    end
    for _, key in ipairs({ name, "m_" .. name }) do
        if pcall(function() obj[key] = value end) then return true end
    end
    return false
end
local field, set_field = M.field, M.set_field

-- Frequency of a station as the list shows it: "99.9 Impulse" or "Impulse 99.9" (decimal comma allowed),
-- first number wins, then the last word. nil when the name has none ("No Station", "Enable Aux Radio").
function M.parse_fm(text)
    text = tostring(text or ""):gsub(",", ".")
    local words = {}
    for w in text:gmatch("%S+") do words[#words + 1] = w end
    return tonumber(words[1]) or tonumber(words[#words])
end

-- New array: `list` with `item` inserted before the first station whose frequency is higher than `fm`
-- (position 1 is "No Station" and is never passed). `fm_of(x)` returns a number or nil.
function M.insert_sorted(list, item, fm, fm_of)
    local out, n = {}, 0
    for _, v in ipairs(list) do n = n + 1; out[n] = v end
    local pos = n + 1
    for i = 2, n do
        local f = fm_of(out[i])
        if f and f > fm then pos = i break end
    end
    table.insert(out, pos, item)
    return out
end

-- ---------------------------------------------------------------- the module

-- host (supplied by init.lua):
--   is_tuned() -> bool
--   select()   -> tunes AirLink (false when it cannot, e.g. AirLink.exe is not running or not in a vehicle)
--   untune()   -> un-tunes (no-op when not tuned)
--   vanilla_off() -> switch the mounted vehicle's vanilla radio off
--   track_text() -> "Title - Artist" or ""
--   log(key, err) -> log once
function M.install(host)
    local R = { hooks = {}, failed = {}, index = nil, record = nil, icon_record_ok = false, icon_in_use = M.ICON, atlas = "unknown" }
    local log = host.log or function() end

    local function pc(name, fn, ...)
        local ok, a, b = pcall(fn, ...)
        if not ok then log("radio " .. name, a) return nil end
        return a, b
    end

    -- ---- the station record
    local function setup_record()
        local count = RadioStationDataProvider.GetStationsCount()
        if type(count) ~= "number" then count = 20 end
        R.index = count + M.INDEX_GAP
        TweakDB:CloneRecord(M.RECORD, M.BASE_RECORD)
        TweakDB:SetFlat(M.RECORD .. ".displayName", M.NAME)
        TweakDB:SetFlat(M.RECORD .. ".icon", M.ICON)
        TweakDB:SetFlat(M.RECORD .. ".index", R.index)
        R.icon_record_ok = pcall(function() -- a failing icon never costs us the station
            TweakDB:CloneRecord(M.CUSTOM_ICON, "UIIcon.ICEMinor")
            TweakDB:SetFlat(M.CUSTOM_ICON .. ".atlasResourcePath", M.ATLAS)
            TweakDB:SetFlat(M.CUSTOM_ICON .. ".atlasPartName", M.ATLAS_PART)
            assert(TweakDBInterface.GetUIIconRecord(M.CUSTOM_ICON) ~= nil, "icon record not created")
        end) and true or false
        if not R.icon_record_ok then log("radio icon record", "UIIcon.AirLinkStation not created, vanilla icon used") end
        CName.add(M.NAME)
        R.record = TweakDBInterface.GetRadioStationRecord(M.RECORD)
        assert(R.record ~= nil, "station record not created")
    end

    local function is_ours(record)
        if record == nil then return false end
        local idx = record:Index()
        return idx ~= nil and idx == R.index
    end

    local function item_record(item)
        if item == nil then return nil end
        return field(item, "record")
    end

    local function fm_of(item)
        local ok, r = pcall(function()
            local text = GetLocalizedText(field(item, "record"):DisplayName())
            return M.parse_fm(text)
        end)
        if ok then return r end
        return nil
    end

    -- ---- hooks (each one installed alone, so one missing function does not take the others down)
    local function hook(name, fn)
        local ok, err = pcall(fn)
        if ok then R.hooks[#R.hooks + 1] = name else R.failed[#R.failed + 1] = name; log("radio hook " .. name, err) end
    end

    local function build_list(stations)
        if type(stations) ~= "table" then return nil end
        for _, it in ipairs(stations) do
            if is_ours(item_record(it)) then return nil end -- someone already added it
        end
        local item = RadioListItemData.new({ record = R.record })
        if field(item, "record") == nil then item = RadioListItemData.new({ m_record = R.record }) end
        return M.insert_sorted(stations, item, M.FM, fm_of)
    end

    -- Returns true when the pick was ours (the game's own Activate must then not run).
    local function on_activate(this)
        local sel = field(this, "selectedItem")
        if sel == nil then return false end
        local rec = field(sel:GetStationData(), "record")
        if is_ours(rec) then
            host.select()
            return true
        end
        host.untune()
        return false
    end

    local function show_equalizer(this, on)
        field(this, "equilizerIcon"):SetVisible(on)
        field(this, "codeTLicon"):SetVisible(not on)
    end

    -- ---- icon: custom (archive installed) or the vanilla record. Safe to call again (menu switch).
    local function atlas_present()
        local ok, r = pcall(function() return Game.GetResourceDepot():ResourceExists(M.ATLAS) end)
        if ok and type(r) == "boolean" then return r end
        return nil -- cannot tell
    end

    function R.apply_icon(want_custom)
        local use = M.ICON
        if want_custom and R.icon_record_ok then
            local present = atlas_present()
            R.atlas = present == nil and "unknown" or (present and "yes" or "no")
            if present ~= false then use = M.CUSTOM_ICON end -- unknown counts as installed (the menu switch undoes it)
        end
        local ok = pcall(function() TweakDB:SetFlat(M.RECORD .. ".icon", use) end)
        if ok then R.icon_in_use = use else log("radio icon", "SetFlat failed") end
        return R.icon_in_use
    end

    local function has_hook(name)
        for _, h in ipairs(R.hooks) do if h == name then return true end end
        return false
    end

    -- ---- the game's idea of "the radio is on, playing OUR station" (what RadioExt does, so that the list row,
    -- the HUD radio widget and the equalizer show it). The vehicle's own receiver is switched OFF by the event
    -- the SendRadioEvent override queues, so no vanilla audio plays (RadioExt's `QuickSlotsManager::SendRadioEvent`).
    local function declare(veh, on)
        pc("declare", function()
            local bb = veh:GetBlackboard()
            local defs = GetAllBlackboardDefs().Vehicle
            set_field(veh:GetVehicleComponent(), "radioState", on)
            bb:SetBool(defs.VehRadioState, on)
            if on then bb:SetName(defs.VehRadioStationName, M.NAME) end
        end)
        pc("songchanged", function() Game.GetUISystem():QueueEvent(VehicleRadioSongChanged.new()) end)
    end

    function R.engage(veh)
        if veh == nil then return end
        local sent = false
        if has_hook("SendRadioEvent") then
            if host.mark_self_toggle then host.mark_self_toggle() end
            sent = pc("sendradio", function()
                Game.GetPlayer():GetQuickSlotsManager():SendRadioEvent(true, true, R.index)
                return true
            end) == true
        end
        if not sent and host.vanilla_off then host.vanilla_off() end -- no override: plain "radio off" as before
        declare(veh, true)
        if host.later then
            host.later(150, function() if host.is_tuned() then declare(veh, true) end end)
            host.later(600, function() if host.is_tuned() then declare(veh, true) end end)
        end
    end

    -- soft = the player's radio key is about to be handled by the game itself (it flips the state):
    -- leave radioState alone, only drop the blackboard flag.
    function R.disengage(veh, soft)
        if veh == nil then return end
        if soft then
            pc("undeclare", function() veh:GetBlackboard():SetBool(GetAllBlackboardDefs().Vehicle.VehRadioState, false) end)
        else
            declare(veh, false)
        end
    end

    -- ---- pocket radio (on foot). AirLink is "the pocket radio's station", the vanilla music stays silent because
    -- the station index is one the game has no audio for (RadioExt's method).
    local function pocket()
        return Game.GetPlayer():GetPocketRadio()
    end

    function R.pocket_state()
        local ok, on, st = pcall(function() local p = pocket() return field(p, "isOn"), field(p, "station") end)
        if not ok then return nil end
        return on == true, st
    end

    function R.engage_pocket()
        local sent = false
        if has_hook("SendRadioEvent") then
            if host.mark_self_toggle then host.mark_self_toggle() end
            sent = pc("sendradio pocket", function()
                Game.GetPlayer():GetQuickSlotsManager():SendRadioEvent(true, true, R.index)
                return true
            end) == true
        end
        if host.later then
            -- The game did not switch the pocket radio on with our station (the event is handled by the engine
            -- side): do it directly, as RadioExt's cycle handler does (selectedStation / station, TurnOn).
            host.later(300, function()
                if not host.is_tuned() then return end
                local on, st = R.pocket_state()
                if on == true and st == R.index then return end
                if on == nil then return end
                if host.mark_self_toggle then host.mark_self_toggle() end
                pc("pocket turn on", function()
                    local p = pocket()
                    set_field(p, "selectedStation", R.index)
                    set_field(p, "station", R.index)
                    p:TurnOn(true)
                end)
            end)
        end
    end

    function R.disengage_pocket()
        if host.mark_self_toggle then host.mark_self_toggle() end
        pc("pocket turn off", function() pocket():TurnOff(true) end)
    end

    local setup_ok, setup_err = pcall(setup_record)
    if not setup_ok then
        log("radio record", setup_err)
        R.failed[1] = "record"
        return R -- no list entry; the hotkey is unaffected
    end

    R.apply_icon(host.use_custom_icon == nil or host.use_custom_icon())

    hook("GetRadioStations", function()
        Override("VehiclesManagerDataHelper", "GetRadioStations;GameObject", function(player, wrapped)
            local stations = wrapped(player)
            local ok, res = pcall(build_list, stations)
            if not ok then log("radio list", res) end
            if ok and res then return res end
            return stations
        end)
    end)

    -- Our index never reaches the game's vehicle radio: in a vehicle the receiver is switched off (so nothing
    -- vanilla plays: the index has no audio of its own) and the radio-state flags are set by R.engage. On foot
    -- the event goes on to the pocket radio the way RadioExt does it (a VehicleRadioEvent queued on the player,
    -- handled by PocketRadio::HandleVehicleRadioEvent): the pocket radio switches on with a station index that
    -- names no vanilla station, which is silent. Other indexes go on to the game.
    hook("SendRadioEvent", function()
        Override("QuickSlotsManager", "SendRadioEvent", function(this, toggle, setStation, station, wrapped)
            if station ~= R.index then return wrapped(toggle, setStation, station) end
            pc("sendradio override", function()
                if host.mark_self_toggle then host.mark_self_toggle() end
                local veh = Game.GetMountedVehicle(Game.GetPlayer())
                if not veh then
                    field(this, "Player"):QueueEvent(VehicleRadioEvent.new({ toggle = toggle, setStation = setStation, station = station }))
                    return
                end
                local ok = pcall(function()
                    field(this, "Player"):QueueEventForEntityID(field(this, "PlayerVehicleID"),
                        VehicleRadioEvent.new({ toggle = false, setStation = false, station = -1 }))
                end)
                if not ok then veh:ToggleRadioReceiver(false) end
            end)
        end)
    end)

    -- The engine sends this when the player gets into a vehicle, always with the last vanilla station; it
    -- would make the radio jump back to it. While AirLink is tuned (or about to be) the event is still passed
    -- on, but carrying our own index (what RadioExt does for its stations), so the pocket radio keeps the
    -- state that matches AirLink and the later hand-over to the pocket radio finds our station. 2026-12-14
    -- (4c) skipped the event; 4d passes it with the rewritten index because the pocket radio can play our
    -- station now (it is silent for an unknown index, AirLink.exe makes the sound).
    hook("PocketRadio", function()
        Override("PocketRadio", "HandleVehicleRadioStationChanged", function(this, evt, wrapped)
            local keep = false
            pcall(function() keep = host.keep_airlink ~= nil and host.keep_airlink() end)
            if keep then pc("rewrite station", function() evt.radioIndex = R.index end) end
            return wrapped(evt)
        end)
    end)

    -- Getting out of a vehicle: the game asks the vehicle whether its radio was playing and which station
    -- (PocketRadio::HandleVehicleUnmounted), then continues it on the pocket radio. Its own receiver is off
    -- while AirLink is tuned, so say "playing, station = ours" (RadioExt does the same for its stations).
    hook("WasRadioReceiverPlaying", function()
        Override("VehicleObject", "WasRadioReceiverPlaying", function(this, wrapped)
            if host.is_tuned() then return true end
            return wrapped()
        end)
    end)
    hook("GetCurrentRadioIndex", function()
        Override("VehicleObject", "GetCurrentRadioIndex", function(this, wrapped)
            if host.is_tuned() then return R.index end
            return wrapped()
        end)
    end)

    -- The pocket radio went on / off or changed station (the radio key on foot, the station list, the cycle
    -- key, or the game itself, e.g. combat): the host reconciles AirLink with it.
    local function pocket_seen(this)
        pc("pocket", function() if host.pocket_changed then host.pocket_changed(field(this, "isOn"), field(this, "station")) end end)
    end
    hook("PocketRadioTurnOn", function() ObserveAfter("PocketRadio", "TurnOn", pocket_seen) end)
    hook("PocketRadioTurnOff", function() ObserveAfter("PocketRadio", "TurnOff", pocket_seen) end)

    -- The HUD radio widget (station name + track under the minimap) for our station.
    hook("RadioWidget", function()
        ObserveAfter("VehicleSummonWidgetGameController", "TryShowVehicleRadioNotification", function(this)
            pc("widget", function()
                if not host.is_tuned() then return end
                this:PlayAnimation("OnSongChanged", inkAnimOptions.new(), "OnTimeOut")
                field(this, "rootWidget"):SetVisible(true)
                inkWidgetRef.SetVisible(field(this, "subText"), true)
                inkWidgetRef.SetVisible(field(this, "radioStationName"), true)
                inkTextRef.SetText(field(this, "radioStationName"), M.NAME)
                local t = host.track_text()
                inkTextRef.SetText(field(this, "subText"), t ~= "" and t or M.NAME)
            end)
        end)
    end)

    hook("Activate", function()
        Override("VehicleRadioPopupGameController", "Activate", function(this, wrapped)
            local ok, handled = pcall(on_activate, this)
            if not ok then log("radio activate", handled) handled = false end
            if handled then return end
            return wrapped()
        end)
    end)

    -- Open the list on our row while tuned (vanilla would highlight "No Station": its radio is off).
    hook("SetupData", function()
        ObserveAfter("VehicleRadioPopupGameController", "SetupData", function(this)
            pc("setupdata", function()
                if not host.is_tuned() then return end
                local src = field(this, "dataSource")
                for i = 0, src:GetArraySize() - 1 do
                    local rec = field(src:GetItem(i), "record")
                    if rec ~= nil and is_ours(rec) then
                        set_field(this, "startupIndex", i)
                        set_field(this, "currentRadioId", R.index)
                    end
                end
            end)
        end)
    end)

    -- The "playing" equalizer icon in the row.
    hook("UpdateEquializer", function()
        ObserveAfter("RadioStationListItemController", "UpdateEquializer", function(this)
            pc("equalizer", function()
                if not is_ours(field(field(this, "stationData"), "record")) then return end
                show_equalizer(this, host.is_tuned())
            end)
        end)
    end)

    hook("SetTrackName", function()
        ObserveAfter("VehicleRadioPopupGameController", "SetTrackName", function(this)
            pc("trackname", function()
                if not host.is_tuned() then return end
                local t = host.track_text()
                local tn = field(this, "trackName")
                tn:SetText(t ~= "" and t or M.NAME)
                tn:SetVisible(true)
            end)
        end)
    end)

    -- The radio on/off key: while tuned it means "radio off". Vanilla would switch its own radio on, so
    -- observe before (un-tune) and after (put the vanilla radio back off). Observers stack with other mods.
    hook("OnRadioToggleEvent", function()
        local was = false
        -- A toggle we caused ourselves (switching the vanilla radio off for AirLink) is ignored.
        local function ours() return host.self_toggle ~= nil and host.self_toggle() end
        Observe("VehicleComponent", "OnRadioToggleEvent", function()
            if ours() then was = false return end
            was = host.is_tuned()
            if was then pc("toggle", host.untune, true) end
        end)
        ObserveAfter("VehicleComponent", "OnRadioToggleEvent", function()
            if not was then return end
            was = false
            -- The game flipped its own state: if that left the vanilla radio playing, switch it off again.
            local active = host.vanilla_active and host.vanilla_active()
            if active ~= false then pc("toggle off", host.vanilla_off) end
        end)
    end)

    -- Station cycling key: `VehicleObject::NextRadioReceiverStation` is a native function in 2.51 (scripts line 72385), so
    -- an observer may never fire; the poll in init.lua (vanilla radio active again) is the real detector. There is no
    -- PrevRadioReceiverStation in 2.51 any more.
    hook("NextRadioReceiverStation", function()
        Observe("VehicleObject", "NextRadioReceiverStation", function() if not (host.self_toggle and host.self_toggle()) then pc("next", host.untune) end end)
    end)

    return R
end

return M
