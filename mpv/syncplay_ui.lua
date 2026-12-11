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
    chat_fade_seconds = 10,
    chat_max_visible = 8,
    use_ime_bar_for_chat = true,
    ime_available = false,
    users = {},
    playlist = {},
    playlist_index = nil,
    feed = {},
    profiles = {},
}

local hud_mode = "expanded" -- expanded | compact | hidden
local hud_initialized = false
local chat_pinned = false
local playlist_open = false
local playlist_cursor = 1
local playlist_scroll = 0
local max_playlist_rows = 12
local toast_message = nil
local toast_expires_at = 0

local hud_overlay = mp.create_osd_overlay("ass-events")
hud_overlay.res_x = RES_X
hud_overlay.res_y = RES_Y

local chat_overlay = mp.create_osd_overlay("ass-events")
chat_overlay.res_x = RES_X
chat_overlay.res_y = RES_Y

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

local function render_hud()
    if hud_mode == "hidden" then
        hud_overlay.data = ""
        hud_overlay:update()
        return
    end

    local tls_badge = app_state.tls_active and "{\\c&H80E080&}[TLS]{\\c&HFFFFFF&}" or "{\\c&H80A0FF&}[PLAIN]{\\c&HFFFFFF&}"
    local conn_str = app_state.connected and tls_badge
        or (app_state.reconnecting and "{\\c&H50B8FF&}[RECONNECTING]{\\c&HFFFFFF&}" or "{\\c&H6060FF&}[OFFLINE]{\\c&HFFFFFF&}")
    local ready_badge = app_state.is_ready and "{\\c&H80E080&}● READY{\\c&HFFFFFF&}" or "{\\c&H909090&}○ NOT READY{\\c&HFFFFFF&}"
    local slow_badge = app_state.slowdown_active and " {\\c&H50D0FF&}[0.95x]{\\c&HFFFFFF&}" or ""

    local user_count = #(app_state.users or {})
    local lines = {}
    local header = string.format(
        "{\\b1}%s #%s (%d){\\b0}  %s%s",
        conn_str,
        escape_ass(app_state.room or "lobby"),
        user_count,
        ready_badge,
        slow_badge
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
        20,
        body
    )
    hud_overlay:update()
end

local function render_chat()
    local now = mp.get_time()
    local fade_secs = tonumber(app_state.chat_fade_seconds) or 10
    local max_visible = tonumber(app_state.chat_max_visible) or 8
    local lines = {}

    if toast_message and now < toast_expires_at then
        table.insert(lines, string.format("{\\c&H80E0FF&}[*] %s{\\c&HFFFFFF&}", escape_ass(toast_message)))
    end

    local feed = app_state.feed or {}
    local start_idx = math.max(1, #feed - max_visible + 1)
    for i = start_idx, #feed do
        local entry = feed[i]
        local age = tonumber(entry.age_secs) or 0
        if chat_pinned or age <= fade_secs then
            local ts = escape_ass(entry.timestamp or "--:--")
            if entry.kind == "chat" then
                table.insert(lines, string.format(
                    "{\\c&HA0A0A0&}[%s]{\\c&HFFFFFF&} {\\b1\\c&H9CDCFE&}%s:{\\b0\\c&HFFFFFF&} %s",
                    ts,
                    escape_ass(entry.sender or "?"),
                    escape_ass(entry.text or "")
                ))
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
        RES_Y - 30,
        header,
        table.concat(lines, "\\N")
    )
    chat_overlay:update()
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

local function open_command_palette()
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
        render_all()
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
    if hud_mode == "expanded" then
        hud_mode = "compact"
    elseif hud_mode == "compact" then
        hud_mode = "hidden"
    else
        hud_mode = "expanded"
    end
    render_hud()
end)

mp.add_key_binding("Alt+c", "syncplay-pin-chat", function()
    chat_pinned = not chat_pinned
    render_chat()
end)

mp.add_key_binding("Alt+p", "syncplay-toggle-playlist", function()
    set_playlist_open(not playlist_open)
end)

mp.add_key_binding("Alt+a", "syncplay-add-files", function()
    send_cmd("open_file_picker")
end)

mp.add_key_binding("Alt+m", "syncplay-menu", function()
    open_command_palette()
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
render_all()
