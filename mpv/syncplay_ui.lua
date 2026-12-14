-- syncplay_ui.lua: Native mpv GPU ASS HUD, mp.input menus & keybindings
local mp = require("mp")
local utils = require("mp.utils")
local input_ok, mp_input = pcall(require, "mp.input")

local RES_X = 1280
local RES_Y = 720

local seq = 0
local app_state = {
    connected = false,
    reconnecting = false,
    tls_active = false,
    room = "lobby",
    is_controlled_room = false,
    is_operator = false,
    username = "",
    profile = "default",
    privacy_mode = "SendRaw",
    is_ready = false,
    slowdown_active = false,
    show_hud_on_start = true,
    autohide_hud_on_play = true,
    chat_fade_seconds = 10,
    chat_max_visible = 8,
    use_ime_bar_for_chat = true,
    danmaku_chat = true,
    danmaku_duration_secs = 8.0,
    danmaku_font_size = 28,
    danmaku_lanes = 10,
    chat_shortcut = "Super+c",
    chat_shortcut_mpv = "Meta+c",
    ime_available = false,
    config_revision = 0,
    ready_countdown_secs = nil,
    users = {},
    playlist = {},
    playlist_index = nil,
    feed = {},
    profiles = {},
}

local hud_mode = "expanded" -- expanded | compact | hidden
local hud_initialized = false
local hud_autohide_enabled = true
local hud_autohide_initialized = false
local hud_hovered = false
local hud_manual_pin = false
local hud_last_visible = nil
local mpv_paused = mp.get_property_bool("pause", true)
local mpv_idle = mp.get_property_bool("idle-active", true)
local mpv_eof = mp.get_property_bool("eof-reached", false)
local was_video_playing = (not mpv_idle) and (not mpv_paused) and (not mpv_eof)
local danmaku_enabled = true
local danmaku_initialized = false
local last_config_revision = 0
local chat_pinned = false
local playlist_open = false
local playlist_cursor = 1
local playlist_scroll = 0
local max_playlist_rows = 12
local toast_message = nil
local toast_expires_at = 0

local uosc_available = false
local osc_margins = { l = 0, r = 0, t = 0, b = 0 }

local active_danmaku = {}
local last_seen_danmaku_id = 0
local lane_tracks = {}

local DANMAKU_COLORS = {
    "FECC9C", -- sky blue (BGR)
    "80E080", -- mint green
    "6CB8FF", -- warm orange
    "C679FF", -- pink
    "F993BD", -- lavender
    "8CFAF1", -- soft yellow
    "FDE98B", -- cyan
    "D0B8FF", -- rose
}

local hud_overlay = mp.create_osd_overlay("ass-events")
hud_overlay.res_x = RES_X
hud_overlay.res_y = RES_Y

local chat_overlay = mp.create_osd_overlay("ass-events")
chat_overlay.res_x = RES_X
chat_overlay.res_y = RES_Y

local danmaku_overlay = mp.create_osd_overlay("ass-events")
danmaku_overlay.res_x = RES_X
danmaku_overlay.res_y = RES_Y

local playlist_overlay = mp.create_osd_overlay("ass-events")
playlist_overlay.res_x = RES_X
playlist_overlay.res_y = RES_Y

local function escape_ass(str)
    if str == nil then
        return ""
    end
    local s = tostring(str)
    s = s:gsub("\\", "\\\\")
    s = s:gsub("{", "\\{")
    s = s:gsub("}", "\\}")
    s = s:gsub("[\r\n]+", " ")
    return s
end

local function send_cmd(cmd, args)
    seq = seq + 1
    mp.set_property_native("user-data/syncplay/req", {
        seq = seq,
        cmd = cmd,
        args = args or {},
    })
end

local function show_toast(msg, duration_secs)
    toast_message = msg
    toast_expires_at = mp.get_time() + (duration_secs or 3.0)
end

local function open_mpv_input(mode, prompt)
    if not input_ok or not mp_input or not mp_input.get then
        mp.osd_message("mp.input is unavailable in this mpv build", 2.5)
        return
    end
    mp_input.get({
        prompt = prompt,
        submit = function(text)
            if mp_input.terminate then
                mp_input.terminate()
            end
            if not text or text == "" then
                return
            end
            if mode == "chat" then
                send_cmd("chat", { text = text })
            elseif mode == "room" then
                send_cmd("switch_room", { room = text })
            elseif mode == "create_controlled_room" then
                send_cmd("create_controlled_room", { room = text })
            elseif mode == "operator_auth" then
                send_cmd("authenticate_operator", { password = text })
            end
        end,
    })
end

local function hud_top_y()
    return math.max(20, math.floor((osc_margins.t or 0) * RES_Y) + 12)
end

local function chat_bottom_y()
    return math.min(RES_Y - 30, RES_Y - math.floor((osc_margins.b or 0) * RES_Y) - 18)
end

local function danmaku_top_y()
    return math.max(36, math.floor((osc_margins.t or 0) * RES_Y) + 16)
end

local function is_uosc_available()
    if uosc_available then
        return true
    end
    local bindings = mp.get_property_native("input-bindings")
    if type(bindings) == "table" then
        for _, b in ipairs(bindings) do
            if type(b) == "table" and b.owner == "uosc" then
                uosc_available = true
                return true
            end
        end
    end
    return false
end

local function is_video_playing()
    return (not mpv_idle) and (not mpv_paused) and (not mpv_eof)
end

local function is_hud_autohidden()
    return hud_autohide_enabled and is_video_playing() and not hud_hovered and not hud_manual_pin
end

local function set_hud_visible_state(visible)
    if hud_last_visible ~= visible then
        hud_last_visible = visible
        mp.set_property_bool("user-data/syncplay/hud-visible", visible)
    end
end

local function render_hud()
    if hud_mode == "hidden" or is_hud_autohidden() then
        if hud_overlay.data and hud_overlay.data ~= "" then
            hud_overlay.data = ""
            hud_overlay:update()
        end
        set_hud_visible_state(false)
        return
    end

    local tls_badge = app_state.tls_active and "{\\c&H80E080&}[TLS]{\\c&HFFFFFF&}" or "{\\c&H80A0FF&}[PLAIN]{\\c&HFFFFFF&}"
    local conn_str = app_state.connected and tls_badge
        or (app_state.reconnecting and "{\\c&H50B8FF&}[RECONNECTING]{\\c&HFFFFFF&}" or "{\\c&H6060FF&}[OFFLINE]{\\c&HFFFFFF&}")
    local ready_badge = app_state.is_ready and "{\\c&H80E080&}● READY{\\c&HFFFFFF&}" or "{\\c&H909090&}○ NOT READY{\\c&HFFFFFF&}"
    local slow_badge = app_state.slowdown_active and " {\\c&H50D0FF&}[0.95x]{\\c&HFFFFFF&}" or ""
    local countdown_badge = (type(app_state.ready_countdown_secs) == "number" and app_state.ready_countdown_secs > 0)
        and string.format(" {\\c&H50E0FF&}[PLAY IN %ds]{\\c&HFFFFFF&}", math.floor(app_state.ready_countdown_secs))
        or ""

    local user_count = #(app_state.users or {})
    local lines = {}
    local header = string.format(
        "{\\b1}%s #%s (%d){\\b0}  %s%s%s",
        conn_str,
        escape_ass(app_state.room or "lobby"),
        user_count,
        ready_badge,
        slow_badge,
        countdown_badge
    )
    table.insert(lines, header)

    if hud_mode == "expanded" then
        local meta = string.format(
            "{\\fs13\\c&HB0B0B0&}profile:%s | privacy:%s%s{\\fs16\\c&HFFFFFF&}",
            escape_ass(app_state.profile or "default"),
            escape_ass(app_state.privacy_mode or "SendRaw"),
            app_state.is_operator and " | ★ operator" or ""
        )
        table.insert(lines, meta)

        for _, u in ipairs(app_state.users or {}) do
            local star = u.controller and "{\\c&H40D0FF&}★{\\c&HFFFFFF&}" or " "
            local dot = u.is_ready and "{\\c&H80E080&}●{\\c&HFFFFFF&}" or "{\\c&H909090&}○{\\c&HFFFFFF&}"
            local file_name = u.file_name and u.file_name ~= "" and escape_ass(u.file_name) or "(no file)"
            local mismatch = ""
            if u.match_status == "name_mismatch" then
                mismatch = " {\\c&H5080FF&}(diff!){\\c&HFFFFFF&}"
            elseif u.match_status == "size_mismatch" then
                mismatch = " {\\c&H50B8FF&}(size!){\\c&HFFFFFF&}"
            end
            table.insert(lines, string.format("%s %s %s  {\\fs13\\c&HD0D0D0&}%s{\\fs16\\c&HFFFFFF&}%s",
                star, dot, escape_ass(u.username), file_name, mismatch))
        end
    end

    local body = table.concat(lines, "\\N")
    hud_overlay.data = string.format(
        "{\\an9\\pos(%d,%d)\\fnSans\\fs16\\bord2\\shad1\\1c&HFFFFFF&\\3c&H101014&\\3a&H30&}%s",
        RES_X - 20,
        hud_top_y(),
        body
    )
    hud_overlay:update()
    set_hud_visible_state(true)
end

local function sender_danmaku_color(sender)
    local h = 0
    for i = 1, #sender do
        h = (h * 31 + string.byte(sender, i)) % 2147483647
    end
    return DANMAKU_COLORS[(h % #DANMAKU_COLORS) + 1]
end

local function estimate_text_width(str, font_size)
    local width = 0
    for i = 1, #str do
        local b = string.byte(str, i)
        if b < 0x80 then
            width = width + font_size * 0.56
        elseif b >= 0xC0 then
            width = width + font_size
        end
    end
    return math.max(font_size, width)
end

local danmaku_timer
local saved_sync

-- Request a presentation on each vsync without blending adjacent video frames.
local function start_danmaku_sync()
    if saved_sync or mp.get_property_bool("interpolation") then return end
    local sync = mp.get_property("video-sync")
    if not sync then return end
    saved_sync = { mode = sync, scaler = mp.get_property("tscale") }
    if sync == "audio" then
        mp.set_property("video-sync", "display-vdrop")
    end
    mp.set_property("tscale", "nearest")
    mp.set_property_bool("interpolation", true)
end

local function stop_danmaku()
    danmaku_timer:stop()
    if not saved_sync then return end
    mp.set_property_bool("interpolation", false)
    if saved_sync.scaler and mp.get_property("tscale") == "nearest" then
        mp.set_property("tscale", saved_sync.scaler)
    end
    if saved_sync.mode == "audio" and mp.get_property("video-sync") == "display-vdrop" then
        mp.set_property("video-sync", "audio")
    end
    saved_sync = nil
end

local function render_danmaku()
    if not danmaku_enabled or #active_danmaku == 0 then
        if danmaku_overlay.data ~= "" then
            danmaku_overlay.data = ""
            danmaku_overlay:update()
        end
        stop_danmaku()
        return
    end

    local now = mp.get_time()
    local kept = {}
    local lines = {}

    for _, b in ipairs(active_danmaku) do
        local elapsed = now - b.start_time
        local x = b.start_x - b.speed * elapsed
        if elapsed < b.duration and (x + b.width) > -20 then
            table.insert(kept, b)
            local sender_fs = math.max(12, math.floor(b.font_size * 0.78))
            table.insert(lines, string.format(
                "{\\an4\\pos(%.1f,%.1f)\\fnSans\\b1\\bord2\\shad1\\3c&H101014&\\alpha&H18&}{\\fs%d\\c&H%s&}%s: {\\fs%d\\c&HFFFFFF&}%s",
                x,
                b.y,
                sender_fs,
                b.color,
                escape_ass(b.sender),
                b.font_size,
                escape_ass(b.text)
            ))
        end
    end

    active_danmaku = kept
    if #kept == 0 then
        danmaku_overlay.data = ""
        danmaku_overlay:update()
        stop_danmaku()
        return
    end

    danmaku_overlay.data = table.concat(lines, "\n")
    danmaku_overlay:update()
end

danmaku_timer = mp.add_periodic_timer(1 / 60, render_danmaku)
danmaku_timer:stop()

local function spawn_danmaku(sender, text)
    local now = mp.get_time()
    local duration = math.max(2.0, tonumber(app_state.danmaku_duration_secs) or 8.0)
    local font_size = math.max(12, math.floor(tonumber(app_state.danmaku_font_size) or 28))
    local num_lanes = math.max(1, math.floor(tonumber(app_state.danmaku_lanes) or 10))
    local top_margin = danmaku_top_y()
    local lane_height = font_size + 10

    local display_str = sender .. ": " .. text
    local width = estimate_text_width(display_str, font_size)
    local speed = (RES_X + width) / duration

    local chosen_lane = nil
    local fallback_lane = 1
    local best_right = math.huge

    for lane = 1, num_lanes do
        local prev = lane_tracks[lane]
        if prev == nil then
            chosen_lane = lane
            break
        end
        local prev_elapsed = now - prev.start_time
        local prev_right = prev.start_x - prev.speed * prev_elapsed + prev.width
        local prev_remaining = math.max(0, prev.duration - prev_elapsed)
        local new_at_prev_end = RES_X - speed * prev_remaining

        if prev_remaining <= 0 or (prev_right + 40 <= RES_X and new_at_prev_end >= 40) then
            chosen_lane = lane
            break
        end
        if prev_right < best_right then
            best_right = prev_right
            fallback_lane = lane
        end
    end

    local lane = chosen_lane or fallback_lane
    local y = top_margin + (lane - 1) * lane_height
    local bullet = {
        sender = sender,
        text = text,
        color = sender_danmaku_color(sender),
        font_size = font_size,
        width = width,
        start_x = RES_X,
        y = y,
        start_time = now,
        duration = duration,
        speed = speed,
    }
    lane_tracks[lane] = bullet
    table.insert(active_danmaku, bullet)
    start_danmaku_sync()
    danmaku_timer:resume()
    render_danmaku()
end

local function ingest_danmaku_from_feed()
    for _, entry in ipairs(app_state.feed or {}) do
        local eid = tonumber(entry.id)
        if eid and eid > last_seen_danmaku_id then
            last_seen_danmaku_id = eid
            local age = tonumber(entry.age_secs) or 0
            if danmaku_enabled and entry.kind == "chat" and age <= 5 then
                spawn_danmaku(entry.sender or "?", entry.text or "")
            end
        end
    end
end

local function render_chat()
    local now = mp.get_time()
    local fade_secs = tonumber(app_state.chat_fade_seconds) or 10
    local max_visible = tonumber(app_state.chat_max_visible) or 8
    local lines = {}

    if toast_message and now < toast_expires_at then
        table.insert(lines, string.format("{\\c&H80E0FF&}[*] %s{\\c&HFFFFFF&}", escape_ass(toast_message)))
    end

    local show_chat_in_feed = chat_pinned or not danmaku_enabled
    local feed = app_state.feed or {}
    local start_idx = math.max(1, #feed - max_visible + 1)
    for i = start_idx, #feed do
        local entry = feed[i]
        local age = tonumber(entry.age_secs) or 0
        if chat_pinned or age <= fade_secs then
            local ts = escape_ass(entry.timestamp or "--:--")
            if entry.kind == "chat" then
                if show_chat_in_feed then
                    table.insert(lines, string.format(
                        "{\\c&HA0A0A0&}[%s]{\\c&HFFFFFF&} {\\b1\\c&H9CDCFE&}%s:{\\b0\\c&HFFFFFF&} %s",
                        ts,
                        escape_ass(entry.sender or "?"),
                        escape_ass(entry.text or "")
                    ))
                end
            else
                table.insert(lines, string.format(
                    "{\\c&HA0A0A0&}[%s]{\\c&HC8D0D8&} * %s{\\c&HFFFFFF&}",
                    ts,
                    escape_ass(entry.text or "")
                ))
            end
        end
    end

    if chat_pinned and #lines == 0 then
        table.insert(lines, "{\\c&HA0A0A0&}[Chat pinned - no recent messages]{\\c&HFFFFFF&}")
    end

    if #lines == 0 then
        chat_overlay.data = ""
        chat_overlay:update()
        return
    end

    local header = chat_pinned and "{\\fs12\\c&H80E0FF&}[CHAT PINNED - Alt+c]{\\fs16\\c&HFFFFFF&}\\N" or ""
    chat_overlay.data = string.format(
        "{\\an1\\pos(%d,%d)\\fnSans\\fs16\\bord2\\shad1\\1c&HFFFFFF&\\3c&H101014&\\3a&H30&}%s%s",
        20,
        chat_bottom_y(),
        header,
        table.concat(lines, "\\N")
    )
    chat_overlay:update()
end

local function toggle_hud_autohide()
    hud_autohide_enabled = not hud_autohide_enabled
    hud_manual_pin = false
    render_hud()
    show_toast(hud_autohide_enabled and "HUD auto-hide on play enabled" or "HUD auto-hide on play disabled", 2.5)
    render_chat()
end

local function clamp_playlist_cursor()
    local total = #(app_state.playlist or {})
    if total == 0 then
        playlist_cursor = 1
        playlist_scroll = 0
        return
    end
    if playlist_cursor < 1 then
        playlist_cursor = 1
    elseif playlist_cursor > total then
        playlist_cursor = total
    end
    if playlist_cursor - 1 < playlist_scroll then
        playlist_scroll = playlist_cursor - 1
    elseif playlist_cursor > playlist_scroll + max_playlist_rows then
        playlist_scroll = playlist_cursor - max_playlist_rows
    end
end

local function render_playlist()
    if not playlist_open then
        playlist_overlay.data = ""
        playlist_overlay:update()
        return
    end

    local items = app_state.playlist or {}
    local total = #items
    clamp_playlist_cursor()

    local active_idx = app_state.playlist_index ~= nil and (app_state.playlist_index + 1) or nil
    local active_display = active_idx and tostring(active_idx) or "-"

    local lines = {}
    table.insert(lines, string.format(
        "{\\b1\\c&H9CDCFE&}SHARED PLAYLIST (%s/%d){\\b0\\c&HFFFFFF&}",
        active_display,
        total
    ))

    if total == 0 then
        table.insert(lines, "{\\c&HA0A0A0&}(empty - press Alt+a or drop files){\\c&HFFFFFF&}")
    else
        local first = playlist_scroll + 1
        local last = math.min(total, playlist_scroll + max_playlist_rows)
        for i = first, last do
            local item = items[i]
            local is_playing = (active_idx == i)
            local is_cursor = (playlist_cursor == i)
            local play_mark = is_playing and "{\\c&H80E080&}▶{\\c&HFFFFFF&}" or " "
            local status_mark = item.available
                and "{\\c&H80E080&}✓{\\c&HFFFFFF&}"
                or "{\\c&H6070FF&}✗{\\c&HFFFFFF&}"
            local name = escape_ass(item.name or "")
            local row_prefix = is_cursor and "{\\b1\\c&H50E0FF&}> " or "{\\b0\\c&HFFFFFF&}  "
            table.insert(lines, string.format(
                "%s%s%2d. %s %s{\\b0\\c&HFFFFFF&}",
                row_prefix,
                play_mark,
                i,
                status_mark,
                name
            ))
        end
    end

    table.insert(lines, "{\\fs12\\c&HB0B0B0&}[Enter Play] [Alt+Up/Dn Move] [Alt+a Add] [Del Rm] [Esc Close]{\\fs15\\c&HFFFFFF&}")

    playlist_overlay.data = string.format(
        "{\\an9\\pos(%d,%d)\\fnSans\\fs15\\bord2\\shad1\\1c&HFFFFFF&\\3c&H101014&\\3a&H28&}%s",
        RES_X - 20,
        220,
        table.concat(lines, "\\N")
    )
    playlist_overlay:update()
end

local function render_all()
    render_hud()
    render_chat()
    render_playlist()
end

local function set_playlist_open(open)
    playlist_open = open
    if playlist_open then
        if app_state.playlist_index ~= nil then
            playlist_cursor = app_state.playlist_index + 1
        end
        clamp_playlist_cursor()
        mp.add_forced_key_binding("UP", "syncplay-pl-up", function()
            playlist_cursor = playlist_cursor - 1
            clamp_playlist_cursor()
            render_playlist()
        end, { repeatable = true })
        mp.add_forced_key_binding("DOWN", "syncplay-pl-down", function()
            playlist_cursor = playlist_cursor + 1
            clamp_playlist_cursor()
            render_playlist()
        end, { repeatable = true })
        mp.add_forced_key_binding("ENTER", "syncplay-pl-enter", function()
            if #(app_state.playlist or {}) > 0 then
                send_cmd("playlist_select", { index = playlist_cursor - 1 })
            end
        end)
        mp.add_forced_key_binding("Alt+UP", "syncplay-pl-move-up", function()
            if playlist_cursor > 1 then
                send_cmd("playlist_move", { from = playlist_cursor - 1, to = playlist_cursor - 2 })
                playlist_cursor = playlist_cursor - 1
                clamp_playlist_cursor()
                render_playlist()
            end
        end)
        mp.add_forced_key_binding("Alt+DOWN", "syncplay-pl-move-down", function()
            if playlist_cursor < #(app_state.playlist or {}) then
                send_cmd("playlist_move", { from = playlist_cursor - 1, to = playlist_cursor })
                playlist_cursor = playlist_cursor + 1
                clamp_playlist_cursor()
                render_playlist()
            end
        end)
        mp.add_forced_key_binding("DEL", "syncplay-pl-del", function()
            if #(app_state.playlist or {}) > 0 then
                send_cmd("playlist_remove", { index = playlist_cursor - 1 })
            end
        end)
        mp.add_forced_key_binding("BS", "syncplay-pl-bs", function()
            if #(app_state.playlist or {}) > 0 then
                send_cmd("playlist_remove", { index = playlist_cursor - 1 })
            end
        end)
        mp.add_forced_key_binding("ESC", "syncplay-pl-esc", function()
            set_playlist_open(false)
        end)
        mp.add_forced_key_binding("MBTN_LEFT", "syncplay-pl-click", function()
            local mpos = mp.get_property_native("mouse-pos")
            local dims = mp.get_property_native("osd-dimensions")
            if not mpos or not dims or not dims.w or dims.w == 0 or not dims.h or dims.h == 0 then
                return
            end
            local osd_x = mpos.x * RES_X / dims.w
            local osd_y = mpos.y * RES_Y / dims.h
            if osd_x >= RES_X - 460 and osd_y >= 220 then
                local row = math.floor((osd_y - 242) / 20) + 1
                local target = playlist_scroll + row
                if target >= 1 and target <= #(app_state.playlist or {}) then
                    playlist_cursor = target
                    send_cmd("playlist_select", { index = target - 1 })
                    render_playlist()
                end
            end
        end)
    else
        for _, name in ipairs({
            "syncplay-pl-up", "syncplay-pl-down", "syncplay-pl-enter",
            "syncplay-pl-move-up", "syncplay-pl-move-down",
            "syncplay-pl-del", "syncplay-pl-bs", "syncplay-pl-esc", "syncplay-pl-click"
        }) do
            mp.remove_key_binding(name)
        end
    end
    render_playlist()
end

local function prompt_text(mode, label)
    if app_state.use_ime_bar_for_chat ~= false and app_state.ime_available and mode ~= "operator_auth" then
        send_cmd("open_ime", { mode = mode })
    else
        open_mpv_input(mode, label)
    end
end

local function build_uosc_playlist_menu()
    local items = {}
    local active_idx = app_state.playlist_index ~= nil and (app_state.playlist_index + 1) or nil
    local row_actions = {
        { name = "move_up", icon = "arrow_upward", label = "Move up" },
        { name = "move_down", icon = "arrow_downward", label = "Move down" },
        { name = "remove", icon = "delete", label = "Remove" },
    }

    for i, entry in ipairs(app_state.playlist or {}) do
        local is_active = (active_idx == i)
        table.insert(items, {
            title = string.format("%d. %s", i, entry.name or ""),
            icon = is_active and "play_arrow" or (entry.available and "movie" or "error_outline"),
            hint = entry.available and "✓" or "✗ missing",
            active = is_active,
            muted = not entry.available,
            value = { op = "select", index = i - 1 },
            actions = row_actions,
        })
    end

    table.insert(items, {
        title = "Add Files to Shared Playlist...",
        icon = "playlist_add",
        hint = "Alt+a",
        separator = true,
        value = { op = "add_files" },
    })

    local active_display = active_idx and tostring(active_idx) or "-"
    local total = #(app_state.playlist or {})
    return {
        type = "syncplay-playlist",
        title = string.format("Shared Playlist (%s/%d)", active_display, total),
        footnote = "Enter: play  |  Ctrl+Up/Down: reorder  |  Alt+a: add files",
        search_style = "on_demand",
        on_move = "callback",
        selected_index = active_idx,
        callback = { mp.get_script_name(), "uosc-playlist-event" },
        items = items,
    }
end

local function build_uosc_command_menu()
    local user_items = {}
    for _, u in ipairs(app_state.users or {}) do
        local badges = {}
        if u.controller then
            table.insert(badges, "★")
        end
        table.insert(badges, u.is_ready and "Ready" or "Not Ready")
        local file_hint = (u.file_name and u.file_name ~= "") and u.file_name or "(no file)"
        if u.match_status == "name_mismatch" then
            file_hint = file_hint .. " (diff!)"
        elseif u.match_status == "size_mismatch" then
            file_hint = file_hint .. " (size!)"
        end
        table.insert(user_items, {
            title = string.format("%s [%s]", u.username, table.concat(badges, " ")),
            icon = u.is_ready and "check_circle" or "radio_button_unchecked",
            hint = file_hint,
            active = (u.username == app_state.username),
            keep_open = true,
            value = { op = "set_user_ready", username = u.username, is_ready = not u.is_ready },
        })
    end
    if #user_items == 0 then
        table.insert(user_items, {
            title = "No users in room",
            muted = true,
            selectable = false,
            value = { op = "noop" },
        })
    end

    local profile_items = {}
    for _, prof in ipairs(app_state.profiles or {}) do
        local is_cur = (prof == app_state.profile)
        table.insert(profile_items, {
            title = prof,
            icon = is_cur and "radio_button_checked" or "radio_button_unchecked",
            active = is_cur,
            value = { op = "switch_profile", profile = prof },
        })
    end

    local conn_label = app_state.connected and (app_state.tls_active and "TLS" or "Plain")
        or (app_state.reconnecting and "Reconnecting" or "Offline")

    return {
        type = "syncplay-menu",
        title = string.format("Syncplay — #%s", app_state.room or "lobby"),
        footnote = string.format("%s  |  profile: %s  |  privacy: %s",
            conn_label,
            app_state.profile or "default",
            app_state.privacy_mode or "SendRaw"),
        search_style = "on_demand",
        search_submenus = true,
        callback = { mp.get_script_name(), "uosc-menu-event" },
        items = {
            {
                title = app_state.is_ready and "Set Not Ready" or "Set Ready",
                icon = app_state.is_ready and "check_circle" or "radio_button_unchecked",
                hint = "Alt+r",
                active = app_state.is_ready,
                value = { op = "toggle_ready" },
            },
            {
                title = "Shared Playlist",
                icon = "playlist_play",
                hint = string.format("%d items  |  Alt+p", #(app_state.playlist or {})),
                value = { op = "open_playlist" },
            },
            {
                title = "Send Chat Message...",
                icon = "chat",
                hint = (app_state.chat_shortcut and app_state.chat_shortcut ~= "")
                    and string.format("%s / t / T", app_state.chat_shortcut)
                    or "t / T",
                value = { op = "chat" },
            },
            {
                title = danmaku_enabled and "Danmaku Chat: On" or "Danmaku Chat: Off",
                icon = "subtitles",
                active = danmaku_enabled,
                value = { op = "toggle_danmaku" },
            },
            {
                title = chat_pinned and "Unpin Chat Feed" or "Pin Chat Feed",
                icon = "push_pin",
                hint = "Alt+c",
                active = chat_pinned,
                value = { op = "toggle_chat_pin" },
            },
            {
                title = hud_autohide_enabled and "Auto-hide HUD on Play: On" or "Auto-hide HUD on Play: Off",
                icon = hud_autohide_enabled and "visibility_off" or "visibility",
                active = hud_autohide_enabled,
                value = { op = "toggle_hud_autohide" },
            },
            {
                title = string.format("Room Users (%d)", #(app_state.users or {})),
                icon = "group",
                items = user_items,
            },
            {
                title = "Switch Room...",
                icon = "meeting_room",
                separator = true,
                value = { op = "switch_room" },
            },
            {
                title = "Create Controlled Room...",
                icon = "admin_panel_settings",
                value = { op = "create_controlled_room" },
            },
            {
                title = "Identify as Room Operator...",
                icon = "vpn_key",
                value = { op = "operator_auth" },
            },
            {
                title = string.format("Server Profiles (%s)", app_state.profile or "default"),
                icon = "dns",
                separator = true,
                items = profile_items,
            },
            {
                title = string.format("Cycle Privacy Mode (%s)", app_state.privacy_mode or "SendRaw"),
                icon = "security",
                value = { op = "cycle_privacy" },
            },
            {
                title = "Add Files to Shared Playlist...",
                icon = "playlist_add",
                hint = "Alt+a",
                value = { op = "open_file_picker" },
            },
            {
                title = "Reload Media Directories",
                icon = "folder_open",
                value = { op = "reload_media_dirs" },
            },
            {
                title = "Reconnect to Server",
                icon = "refresh",
                value = { op = "reconnect" },
            },
            {
                title = "Settings / Config Panel...",
                icon = "settings",
                hint = "Alt+,",
                separator = true,
                value = { op = "open_config" },
            },
        },
    }
end

local function toggle_uosc_playlist_menu()
    if mp.get_property_native("user-data/uosc/menu/type") == "syncplay-playlist" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-playlist")
        return
    end
    mp.commandv("script-message-to", "uosc", "open-menu", utils.format_json(build_uosc_playlist_menu()))
end

local function open_uosc_command_menu()
    if mp.get_property_native("user-data/uosc/menu/type") == "syncplay-menu" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
        return
    end
    mp.commandv("script-message-to", "uosc", "open-menu", utils.format_json(build_uosc_command_menu()))
end

local function sync_open_uosc_menu()
    if not is_uosc_available() then
        return
    end
    local open_type = mp.get_property_native("user-data/uosc/menu/type")
    if open_type == "syncplay-playlist" then
        mp.commandv("script-message-to", "uosc", "update-menu", utils.format_json(build_uosc_playlist_menu()))
    elseif open_type == "syncplay-menu" then
        mp.commandv("script-message-to", "uosc", "update-menu", utils.format_json(build_uosc_command_menu()))
    end
end

local function open_command_palette()
    if is_uosc_available() then
        open_uosc_command_menu()
        return
    end
    if not input_ok or not mp_input or not mp_input.select then
        mp.osd_message("mp.input.select unavailable", 2.0)
        return
    end

    local actions = {
        {
            label = app_state.is_ready and "Toggle Readiness (currently: Ready)" or "Toggle Readiness (currently: Not Ready)",
            run = function() send_cmd("toggle_ready") end,
        },
        {
            label = "Switch Room...",
            run = function() prompt_text("room", "Room name: ") end,
        },
        {
            label = "Create Controlled Room...",
            run = function() prompt_text("create_controlled_room", "Controlled room (+name): ") end,
        },
        {
            label = "Identify as Room Operator...",
            run = function() open_mpv_input("operator_auth", "Operator password: ") end,
        },
        {
            label = "Set Other User Ready...",
            run = function()
                local peers = {}
                for _, u in ipairs(app_state.users or {}) do
                    if u.username ~= app_state.username then
                        table.insert(peers, u)
                    end
                end
                if #peers == 0 then
                    show_toast("No other users in room", 2.5)
                    render_chat()
                    return
                end
                local labels = {}
                for _, p in ipairs(peers) do
                    table.insert(labels, string.format("%s (%s)", p.username, p.is_ready and "Ready" or "Not Ready"))
                end
                mp_input.select({
                    prompt = "Toggle readiness for user:",
                    items = labels,
                    submit = function(idx)
                        local p = peers[idx]
                        if p then
                            send_cmd("set_user_ready", {
                                username = p.username,
                                is_ready = not p.is_ready,
                            })
                        end
                    end,
                })
            end,
        },
        {
            label = string.format("Switch Server Profile (current: %s)...", app_state.profile or "default"),
            run = function()
                local profiles = app_state.profiles or {}
                if #profiles == 0 then
                    show_toast("No profiles configured", 2.5)
                    render_chat()
                    return
                end
                mp_input.select({
                    prompt = "Select server profile:",
                    items = profiles,
                    submit = function(idx)
                        local prof = profiles[idx]
                        if prof then
                            send_cmd("switch_profile", { profile = prof })
                        end
                    end,
                })
            end,
        },
        {
            label = string.format("Toggle Danmaku Chat (currently: %s)", danmaku_enabled and "On" or "Off"),
            run = function()
                danmaku_enabled = not danmaku_enabled
                if not danmaku_enabled then
                    active_danmaku = {}
                    lane_tracks = {}
                    render_danmaku()
                end
                show_toast(danmaku_enabled and "Danmaku chat enabled" or "Danmaku chat disabled", 2.5)
                render_chat()
            end,
        },
        {
            label = string.format("Toggle Auto-hide HUD on Play (currently: %s)", hud_autohide_enabled and "On" or "Off"),
            run = toggle_hud_autohide,
        },
        {
            label = string.format("Cycle Privacy Mode (current: %s)", app_state.privacy_mode or "SendRaw"),
            run = function() send_cmd("cycle_privacy") end,
        },
        {
            label = "Add Files to Shared Playlist (Alt+a)",
            run = function() send_cmd("open_file_picker") end,
        },
        {
            label = "Reload Media Directories",
            run = function() send_cmd("reload_media_dirs") end,
        },
        {
            label = "Reconnect to Server",
            run = function() send_cmd("reconnect") end,
        },
        {
            label = "Settings / Config Panel (Alt+,)",
            run = function() send_cmd("open_config") end,
        },
    }

    local items = {}
    for _, a in ipairs(actions) do
        table.insert(items, a.label)
    end

    mp_input.select({
        prompt = "Syncplay Command Palette:",
        items = items,
        submit = function(idx)
            local chosen = actions[idx]
            if chosen then
                chosen.run()
            end
        end,
    })
end

local bound_chat_shortcut_mpv = nil

local function sync_chat_shortcut_binding()
    local desired = app_state.chat_shortcut_mpv
    if desired == "" then
        desired = nil
    end
    if desired == bound_chat_shortcut_mpv then
        return
    end
    if bound_chat_shortcut_mpv ~= nil then
        mp.remove_key_binding("syncplay-chat-global")
    end
    bound_chat_shortcut_mpv = desired
    if desired ~= nil then
        mp.add_key_binding(desired, "syncplay-chat-global", function()
            prompt_text("chat", "Chat: ")
        end)
    end
end

mp.register_script_message("state", function(json_str)
    local ok, data = pcall(utils.parse_json, json_str)
    if ok and type(data) == "table" then
        app_state = data
        if not hud_initialized then
            hud_initialized = true
            if app_state.show_hud_on_start == false then
                hud_mode = "hidden"
            end
        end
        if not hud_autohide_initialized then
            hud_autohide_initialized = true
            if app_state.autohide_hud_on_play == false then
                hud_autohide_enabled = false
            end
        end
        if not danmaku_initialized then
            danmaku_initialized = true
            if app_state.danmaku_chat == false then
                danmaku_enabled = false
            end
        end
        local rev = tonumber(app_state.config_revision) or 0
        if rev > last_config_revision then
            last_config_revision = rev
            danmaku_enabled = (app_state.danmaku_chat ~= false)
            if not danmaku_enabled then
                active_danmaku = {}
                lane_tracks = {}
                render_danmaku()
            end
            hud_autohide_enabled = (app_state.autohide_hud_on_play ~= false)
            hud_manual_pin = false
        end
        ingest_danmaku_from_feed()
        sync_chat_shortcut_binding()
        render_all()
        sync_open_uosc_menu()
    end
end)

mp.register_script_message("uosc-version", function(_)
    uosc_available = true
end)

mp.observe_property("user-data/osc/margins", "native", function(_, val)
    if type(val) == "table" then
        osc_margins = val
        render_all()
    end
end)

local function on_playback_state_changed()
    local playing = is_video_playing()
    if playing and not was_video_playing then
        hud_manual_pin = false
    end
    was_video_playing = playing
    render_hud()
end

mp.observe_property("pause", "bool", function(_, val)
    mpv_paused = (val == nil) and true or val
    on_playback_state_changed()
end)

mp.observe_property("idle-active", "bool", function(_, val)
    mpv_idle = (val == nil) and true or val
    on_playback_state_changed()
end)

mp.observe_property("eof-reached", "bool", function(_, val)
    mpv_eof = (val == true)
    on_playback_state_changed()
end)

mp.observe_property("mouse-pos", "native", function(_, mpos)
    local hovered = false
    if type(mpos) == "table" and mpos.hover then
        local dims = mp.get_property_native("osd-dimensions")
        if dims and dims.w and dims.w > 0 and dims.h and dims.h > 0 then
            local osd_x = mpos.x * RES_X / dims.w
            local osd_y = mpos.y * RES_Y / dims.h
            if osd_x >= RES_X - 420 and osd_y <= 220 then
                hovered = true
            end
        end
    end
    if hovered ~= hud_hovered then
        hud_hovered = hovered
        if hud_autohide_enabled and is_video_playing() then
            render_hud()
        end
    end
end)

mp.register_script_message("uosc-menu-event", function(json_str)
    local ok, event = pcall(utils.parse_json, json_str)
    if not ok or type(event) ~= "table" or event.type ~= "activate" then
        return
    end
    local val = event.value
    local op = type(val) == "table" and val.op or val
    if not op or op == "noop" then
        return
    end

    if op == "toggle_ready" then
        send_cmd("toggle_ready")
    elseif op == "open_playlist" then
        mp.commandv("script-message-to", "uosc", "open-menu", utils.format_json(build_uosc_playlist_menu()))
        return
    elseif op == "chat" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
        prompt_text("chat", "Chat: ")
        return
    elseif op == "toggle_danmaku" then
        danmaku_enabled = not danmaku_enabled
        if not danmaku_enabled then
            active_danmaku = {}
            lane_tracks = {}
            render_danmaku()
        end
        show_toast(danmaku_enabled and "Danmaku chat enabled" or "Danmaku chat disabled", 2.5)
        render_chat()
    elseif op == "toggle_chat_pin" then
        chat_pinned = not chat_pinned
        render_chat()
    elseif op == "toggle_hud_autohide" then
        toggle_hud_autohide()
    elseif op == "set_user_ready" and type(val) == "table" and val.username then
        send_cmd("set_user_ready", { username = val.username, is_ready = val.is_ready })
        return
    elseif op == "switch_room" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
        prompt_text("room", "Room name: ")
        return
    elseif op == "create_controlled_room" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
        prompt_text("create_controlled_room", "Controlled room (+name): ")
        return
    elseif op == "operator_auth" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
        open_mpv_input("operator_auth", "Operator password: ")
        return
    elseif op == "switch_profile" and type(val) == "table" and val.profile then
        send_cmd("switch_profile", { profile = val.profile })
    elseif op == "cycle_privacy" then
        send_cmd("cycle_privacy")
    elseif op == "open_file_picker" then
        send_cmd("open_file_picker")
    elseif op == "reload_media_dirs" then
        send_cmd("reload_media_dirs")
    elseif op == "reconnect" then
        send_cmd("reconnect")
    elseif op == "open_config" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
        send_cmd("open_config")
        return
    end

    if not event.keep_open and not event.modifiers then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-menu")
    end
end)

mp.register_script_message("uosc-playlist-event", function(json_str)
    local ok, event = pcall(utils.parse_json, json_str)
    if not ok or type(event) ~= "table" then
        return
    end
    local total = #(app_state.playlist or {})
    if event.type == "move" then
        local from = tonumber(event.from_index)
        local to = tonumber(event.to_index)
        if from and to and from >= 1 and from <= total and to >= 1 and to <= total and from ~= to then
            send_cmd("playlist_move", { from = from - 1, to = to - 1 })
        end
        return
    end
    if event.type ~= "activate" or type(event.value) ~= "table" then
        return
    end

    local val = event.value
    if val.op == "add_files" then
        mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-playlist")
        send_cmd("open_file_picker")
        return
    end
    if val.op ~= "select" or val.index == nil then
        return
    end

    local idx = tonumber(val.index)
    if not idx then
        return
    end

    if event.action == "move_up" then
        if idx > 0 then
            send_cmd("playlist_move", { from = idx, to = idx - 1 })
        end
    elseif event.action == "move_down" then
        if idx + 1 < total then
            send_cmd("playlist_move", { from = idx, to = idx + 1 })
        end
    elseif event.action == "remove" then
        send_cmd("playlist_remove", { index = idx })
    else
        send_cmd("playlist_select", { index = idx })
        if not event.keep_open and not event.modifiers then
            mp.commandv("script-message-to", "uosc", "close-menu", "syncplay-playlist")
        end
    end
end)

mp.register_script_message("toast", function(msg)
    show_toast(msg, 3.5)
    render_chat()
end)

mp.register_script_message("fallback-input", function(mode, prompt)
    open_mpv_input(mode or "chat", prompt or "Input: ")
end)

mp.add_key_binding("Alt+r", "syncplay-toggle-ready", function()
    send_cmd("toggle_ready")
end)

mp.add_key_binding("t", "syncplay-chat-ime", function()
    prompt_text("chat", "Chat: ")
end)

mp.add_key_binding("T", "syncplay-chat-fast", function()
    open_mpv_input("chat", "Chat: ")
end)

mp.add_key_binding("Alt+s", "syncplay-cycle-hud", function()
    if hud_mode ~= "hidden" and is_hud_autohidden() then
        hud_manual_pin = true
        render_hud()
        return
    end
    if hud_mode == "expanded" then
        hud_mode = "compact"
    elseif hud_mode == "compact" then
        hud_mode = "hidden"
        hud_manual_pin = false
    else
        hud_mode = "expanded"
        if is_video_playing() then
            hud_manual_pin = true
        end
    end
    render_hud()
end)

mp.add_key_binding("Alt+c", "syncplay-pin-chat", function()
    chat_pinned = not chat_pinned
    render_chat()
end)

mp.add_key_binding("Alt+p", "syncplay-toggle-playlist", function()
    if is_uosc_available() then
        toggle_uosc_playlist_menu()
    else
        set_playlist_open(not playlist_open)
    end
end)

mp.add_key_binding("Alt+a", "syncplay-add-files", function()
    send_cmd("open_file_picker")
end)

mp.add_key_binding("Alt+m", "syncplay-menu", function()
    open_command_palette()
end)

mp.add_key_binding("Alt+,", "syncplay-open-config", function()
    send_cmd("open_config")
end)

mp.add_periodic_timer(1.0, function()
    for _, entry in ipairs(app_state.feed or {}) do
        if entry.age_secs ~= nil then
            entry.age_secs = entry.age_secs + 1
        end
    end
    render_chat()
end)

-- Notify daemon immediately upon script load (especially needed in --ipc-socket attach mode).
send_cmd("ui_ready", {})
sync_chat_shortcut_binding()
render_all()
