# `syncplay-mpv`

A single-window Syncplay client for Linux (Wayland / KDE Plasma + NixOS) that runs directly inside **`mpv`**. All day-to-day Syncplay operations—playback synchronization, room/server switching, readiness toggling, danmaku & pinned chat, shared playlist management, controlled rooms (operator mode), and media directory matching—live inside `mpv` without a separate control window.

To work around `mpv`'s lack of Wayland IME (`zwp_text_input_v3`) support for Japanese/CJK input (Fcitx5 / IBus), `syncplay-mpv` pairs the native `mpv` UI with a warm **`gtk4-layer-shell` IME input bar** (`syncplay-ime-bar`) and an optional Syncplay-style startup **`syncplay-launcher`** server selector dialog.

---

## Features

- **Zero separate control window during playback**: Room/user status pill, danmaku chat, system notices, shared playlist, and command palette render directly on `mpv`'s GPU OSD.
- **Syncplay-style startup launcher (`syncplay-launcher`)**: GTK4 dialog to pick saved profiles or public `syncplay.pl` presets, set server/room/username/password, toggle TLS, open the settings panel, and persist `~/.config/syncplay-mpv/config.toml`.
- **Live GTK4 Settings Panel (`syncplay-config`)**: Multi-tab configuration editor (General, UI & Danmaku, Sync, Media & Domains, Profiles) accessible from `mpv` (`Alt+,` or `Alt+m`), the startup launcher (`Settings...`), CLI (`--settings`), or desktop menu, with live hot-reloading and `config.toml` persistence.
- **Danmaku (弾幕) scrolling chat**: 60 FPS GPU ASS scrolling chat across upper/mid-screen lanes (keeping bottom subtitles clear) with UTF-8/CJK width estimation, lane collision avoidance, deterministic sender colors, and a live toggle.
- **Native `uosc` integration (5.x)**: Automatically detects `uosc` (`uosc-version` or `input-bindings`), adapts overlay margins to `user-data/osc/margins`, and upgrades the Command Palette (`Alt+m`) and Shared Playlist (`Alt+p`) to searchable `uosc` menus with Material icons, nested submenus, live `update-menu` syncing, and row actions—while keeping full `mp.input` + ASS drawer fallback when `uosc` is absent.
- **Full Wayland IME support (`syncplay-ime-bar`)**: Warm hidden-until-needed `gtk4-layer-shell` overlay that grabs `KeyboardMode::Exclusive` on `t`, handles Fcitx5/IBus composition, and returns focus to `mpv` immediately on `Enter`/`Esc`.
- **Syncplay 1.7.x wire compatibility**: Opportunistic `STARTTLS` (`tokio-rustls`), `PingService` RTT + forward-delay compensation, `ignoringOnTheFly` echo/race suppression, drift correction (`0.95x` slowdown / hard seek), privacy hashing (`SendRaw` / `SendHashed` / `DoNotSend`), controlled rooms (`+room` / operator auth), `xdg-desktop-portal` file picker (`ashpd`), and recursive `media_dirs` indexing (`walkdir` + `notify`).

---

## Architecture & Design

```mermaid
flowchart LR
    Server["Syncplay Server\n(TCP + STARTTLS, JSON lines)"]

    subgraph Daemon["syncplay-mpv (Rust + Tokio)"]
        Launcher["Launcher Bridge\n(syncplay-launcher)"]
        Proto["syncplay-proto\n(Wire Codec, STARTTLS, SyncEngine)"]
        State["Room & Playlist State"]
        Index["Media Dir Indexer\n(walkdir + notify)"]
        MpvIpc["mpv JSON IPC Client\n(Unix Socket + EchoGuard)"]
        Portal["xdg-desktop-portal\nFile Picker (ashpd)"]
        ImeCtrl["IME Bar Supervisor\n(stdin/stdout JSON)"]
    end

    subgraph Mpv["mpv v0.42+ Window (Single GPU Surface)"]
        Core["mpv Playback Core"]
        Lua["syncplay_ui.lua\n(HUD, Danmaku, uosc / mp.input)"]
        Uosc["uosc 5.x (optional)\n(Menus & OSC Margins)"]
    end

    subgraph GtkHelpers["GTK4 Helpers"]
        LaunchWin["syncplay-launcher\n(Startup Server Dialog)"]
        ImeBar["syncplay-ime-bar\n(gtk4-layer-shell Overlay)"]
    end

    Server <-->|"TCP / TLS JSON\r\n"| Proto
    Proto <--> State
    Index --> State
    State <--> MpvIpc
    MpvIpc <-->|"Unix IPC Socket"| Core
    Core <-->|"script-message-to &\nuser-data/syncplay/req"| Lua
    Lua <-.->|"open-menu / update-menu\nuser-data/osc/margins"| Uosc
    Launcher <-->|"stdin/stdout JSON"| LaunchWin
    ImeCtrl <-->|"stdin/stdout JSON"| ImeBar
    Portal -.->|"Native KDE/Portal Dialog"| State
```

### Key Design Decisions

1. **Rust Daemon + Thin Lua View (`syncplay_ui.lua`)**
   `mpv`'s embedded Lua runtime lacks non-blocking TCP/TLS sockets, `notify` filesystem watchers, and `zbus` portal clients. Keeping networking, TLS, sync math, and file indexing in Rust while keeping `syncplay_ui.lua` as a pure view + keybinding layer prevents blocking `mpv`'s render loop and requires zero external Lua C modules.

2. **Pure `mpv` IPC (Zero Extra Sockets for Lua)**
   - **Daemon → Lua**: Sends `["script-message-to", "syncplay_ui", "state", "<json>"]` (throttled ≤10 Hz, dirty-flagged) plus targeted `"toast"` and `"fallback-input"` messages over `mpv`'s existing Unix JSON IPC socket.
   - **Lua → Daemon**: Writes an incrementing sequence payload to `mp.set_property_native("user-data/syncplay/req", { seq = n, cmd = "...", args = {...} })`, observed once by the daemon via `observe_property` with sequence deduplication.

3. **Handshake & Sync Safety (`EchoGuard` + `ignoringOnTheFly`)**
   - **Pre-`Hello` buffering**: Real Syncplay servers emit initial `Set` packets (`ready`, `playlistChange`, `playlistIndex`) before replying with `Hello`. `SyncplayConnection` buffers any pre-`Hello` messages during the handshake and drains them immediately afterward.
   - **Echo suppression**: `MpvIpc` tracks daemon-initiated `set_pause`, `seek_absolute`, and `load_file` windows in `EchoGuard` so remote sync actions never bounce back as local user events, while `SyncEngine` uses `ignoringOnTheFly` sequence numbers to prevent seek/pause feedback loops.

4. **Warm `gtk4-layer-shell` IME Bar (`<10 ms` Latency)**
   Instead of cold-starting GTK4 on every chat keypress, `syncplay-mpv` spawns `syncplay-ime-bar` once on Wayland startup as an unmapped `Layer::Overlay` window (`KeyboardMode::None`). Pressing `t` maps the capsule with `KeyboardMode::Exclusive` (activating `zwp_text_input_v3` / Fcitx5), and `Enter`/`Esc` unmaps it back to `KeyboardMode::None` without relying on focus-out events that Fcitx5 candidate popups can transiently trigger.

5. **GPU ASS Danmaku + `uosc` Awareness**
   - Chat messages (`kind == "chat"`) spawn horizontal scrolling bullets across `danmaku_lanes` upper/mid lanes at 60 FPS using an on-demand timer that automatically stops when the screen clears (zero idle CPU).
   - When `uosc` is loaded (from your user/Home Manager `mpv` config—`flake.nix` appends `pkgs.mpv` via `--suffix PATH` so your wrapped `mpv` takes priority), `syncplay_ui.lua` observes `user-data/osc/margins` so the HUD, danmaku lanes, and notice feed automatically avoid overlapping `uosc`'s top and bottom bars.

### Workspace Layout

```text
.
├── flake.nix                            # Nix devShell + wrapped package (syncplay-mpv, syncplay-ime-bar, syncplay-launcher)
├── Cargo.toml                           # Cargo workspace root
├── crates/
│   ├── syncplay-proto/                  # Pure Syncplay wire codec, STARTTLS, SyncEngine, PrivacyMode & RoomState
│   │   └── src/
│   │       ├── wire.rs                  # Serde JSON-lines types (TLS, Hello, State, Set, List, Chat, Error)
│   │       ├── transport.rs             # TCP + opportunistic STARTTLS (tokio-rustls/ring) & pre-Hello buffering
│   │       ├── sync_engine.rs           # PingService RTT, ignoringOnTheFly handshake, drift tiers
│   │       ├── privacy.rs               # SendRaw / SendHashed (12-char SHA-256) / DoNotSend & peer file matching
│   │       └── room.rs                  # Room users, readiness, shared playlist & controlled room state
│   ├── syncplay-mpv/                    # Main CLI launcher & async daemon
│   │   └── src/
│   │       ├── main.rs                  # clap CLI, launcher integration & startup options
│   │       ├── config.rs                # ~/.config/syncplay-mpv/config.toml parser & serializer
│   │       ├── config_bridge.rs         # Spawns syncplay-config & hot-reloads updated config
│   │       ├── launcher_bridge.rs       # Spawns syncplay-launcher & persists selected profile
│   │       ├── mpv_ipc.rs               # mpv launcher / --ipc-socket attach + EchoGuard IPC client
│   │       ├── media_index.rs           # Recursive media_dirs indexer (walkdir + notify) & URL allowlist
│   │       ├── portal.rs                # Native xdg-desktop-portal file picker (ashpd)
│   │       ├── ime_bridge.rs            # Child process stdin/stdout JSON bridge to syncplay-ime-bar
│   │       └── app.rs                   # Central tokio::select! coordinator & reconnect backoff
│   └── syncplay-ime-bar/                # GTK4 Wayland helper binaries
│       └── src/
│           ├── main.rs                  # Warm gtk4-layer-shell IME overlay (syncplay-ime-bar)
│           ├── protocol.rs              # IME bar stdin/stdout JSON protocol
│           ├── launcher.rs              # Syncplay-style startup connect dialog (syncplay-launcher)
│           ├── launcher_protocol.rs     # Launcher stdin/stdout JSON protocol & host:port parser
│           ├── config_panel.rs          # Tabbed GTK4 settings/config panel (syncplay-config)
│           └── config_protocol.rs       # Config panel stdin/stdout JSON protocol & validation
├── assets/
│   ├── syncplay-mpv.desktop             # Freedesktop application entry & MIME associations
│   └── syncplay-mpv.svg                 # Scalable application icon
├── mpv/
│   └── syncplay_ui.lua                  # GPU ASS HUD, danmaku engine, uosc menus, mp.input & playlist drawer
└── tests/
    └── mock_server.rs                   # TCP+STARTTLS mock Syncplay server & headless mpv IPC integration tests
```

---

## Keymap Reference

Standard `mpv` playback bindings (`Space`, `Left`/`Right`, `f`, etc.) remain untouched—the daemon observes `pause`, `time-pos`, and `seek` directly over IPC.

### Global `mpv` Keybindings

You can remap any binding in `~/.config/mpv/input.conf` using the **Binding Name** column (for example: `Ctrl+r script-binding syncplay-toggle-ready`).

| Key | Binding Name | Action | Behavior & Notes |
| :--- | :--- | :--- | :--- |
| `Alt+r` | `syncplay-toggle-ready` | Toggle Ready / Not Ready | Sends `Set.ready` immediately and updates the HUD / `uosc` menu. Files stay paused and Not Ready when added/loaded, and pausing playback resets readiness to Not Ready; once all users in the room are ready (2+ users), playback starts after `ready_countdown_secs` (default 3s). |
| `Super+c` *(configurable)* | `syncplay-chat-global` | Open Chat Input (Global + mpv) | Registered system-wide via XDG `GlobalShortcuts` (on supporting desktops such as KDE Plasma / Wayland) and inside `mpv` (mapped as `Meta+c`). Configured via `ui.chat_shortcut` in `config.toml` or the Settings panel (`Alt+,`). |
| `t` | `syncplay-chat-ime` | Open Chat Input (IME) | Opens the warm `syncplay-ime-bar` overlay for full Fcitx5/IBus composition; automatically falls back to `mp.input.get` if unavailable or disabled. |
| `T` (`Shift+t`) | `syncplay-chat-fast` | Fast Chat Input (Built-in) | Always uses `mpv`'s built-in `mp.input.get` prompt (quick ASCII / paste without leaving `mpv`). |
| `Alt+s` | `syncplay-cycle-hud` | Cycle Room & Status HUD | Cycles the top-right pill through **Expanded** (room + user list + file match) → **Compact** (header badge only) → **Hidden**. Auto-hides while video is playing; hover the top-right corner or press `Alt+s` to reveal. |
| `Alt+c` | `syncplay-pin-chat` | Pin / Unpin Chat Feed | Pins the bottom-left chat history (showing both chat messages and system notices without fading), or unpins to return to danmaku + auto-fading notices. |
| `Alt+p` | `syncplay-toggle-playlist` | Toggle Shared Playlist | Opens `uosc`'s searchable `syncplay-playlist` menu when `uosc` is available, or toggles the built-in ASS Shared Playlist Drawer otherwise. |
| `Alt+a` | `syncplay-add-files` | Add Files to Playlist | Opens the native `xdg-desktop-portal` multi-file picker (`ashpd`) to queue local files onto the shared playlist (even outside `media_dirs`). |
| `Alt+m` | `syncplay-menu` | Open Command Palette | Opens `uosc`'s `syncplay-menu` (with icons, hints, and Room Users / Profiles submenus) when `uosc` is available, or `mp.input.select` otherwise. |
| `Alt+,` | `syncplay-open-config` | Open Settings Panel | Opens the GTK4 `syncplay-config` settings panel and hot-reloads saved changes into the active session. |

### Shared Playlist Controls (`Alt+p`)

#### When `uosc` is active (`syncplay-playlist` menu)

| Control | Action |
| :--- | :--- |
| `Up` / `Down` / Mouse Hover | Highlight playlist item |
| `Enter` / Click | Switch room playback to selected item (closes menu unless `Alt` is held) |
| `Ctrl+Up` / `Ctrl+Down` | Reorder selected track in the shared playlist (`on_move`) |
| `Left` / `Right` / Row Action Icons | Select and run inline row actions: `move_up` (`↑`), `move_down` (`↓`), or `remove` (`🗑`) |
| Type to search | Filter playlist entries (`search_style = "on_demand"`) |
| `Esc` | Close playlist menu |

#### Fallback ASS Playlist Drawer (when `uosc` is not loaded)

While the ASS drawer is open, `syncplay_ui.lua` binds modal forced keys and restores normal bindings when closed:

| Key / Mouse | Binding Name | Action |
| :--- | :--- | :--- |
| `UP` | `syncplay-pl-up` | Move cursor up (repeatable) |
| `DOWN` | `syncplay-pl-down` | Move cursor down (repeatable) |
| `ENTER` | `syncplay-pl-enter` | Switch shared playlist to selected item |
| `Alt+UP` | `syncplay-pl-move-up` | Move selected item one slot earlier |
| `Alt+DOWN` | `syncplay-pl-move-down` | Move selected item one slot later |
| `DEL` / `BS` | `syncplay-pl-del` / `syncplay-pl-bs` | Remove selected item from shared playlist |
| `MBTN_LEFT` | `syncplay-pl-click` | Click a row in the drawer to select & play it |
| `ESC` | `syncplay-pl-esc` | Close the ASS playlist drawer |

### Command Palette Actions (`Alt+m`)

Both the `uosc` menu and `mp.input.select` palette expose:

- **Set Ready / Set Not Ready** (`Alt+r`)
- **Shared Playlist** (`Alt+p`, in `uosc` menu)
- **Send Chat Message...** (`t` / `T`, in `uosc` menu)
- **Danmaku Chat: On / Off** (toggles scrolling danmaku bullets live)
- **Pin / Unpin Chat Feed** (`Alt+c`, in `uosc` menu)
- **Auto-hide HUD on Play: On / Off** (toggles auto-hiding the top-right HUD during playback)
- **Room Users / Set Other User Ready...** (operator mode: toggle another peer's readiness)
- **Switch Room...** (uses IME bar when available, so Japanese room names work cleanly)
- **Create Controlled Room...** (creates a `+room` and displays/stores the generated operator password)
- **Identify as Room Operator...** (prompts for operator password via masked `mp.input`)
- **Server Profiles / Switch Server Profile...** (switches profile and reconnects live)
- **Cycle Privacy Mode** (`SendRaw` → `SendHashed` → `DoNotSend`)
- **Add Files to Shared Playlist...** (`Alt+a`)
- **Reload Media Directories** (rescans `media_dirs`)
- **Reconnect to Server**
- **Settings / Config Panel...** (`Alt+,`, opens `syncplay-config` and hot-reloads changes)

### Wayland IME Chat Bar (`syncplay-ime-bar`)

| Key | Action |
| :--- | :--- |
| `Enter` | Commit active IME preedit (while composing) or submit message/room name and return focus to `mpv` |
| `Esc` | Cancel input, hide overlay, and return focus to `mpv` |

### Startup Launcher Dialog (`syncplay-launcher`)

| Key / Control | Action |
| :--- | :--- |
| `Enter` (in any field) / **Connect & Run mpv** | Validate address/username/room, optionally save `config.toml`, and launch `mpv` |
| **Settings...** | Open `syncplay-config`, save `config.toml`, and return to the launcher |
| `Esc` / **Cancel** / Close Window | Exit cleanly without launching `mpv` |

---

## Usage & CLI Options

Installing the Nix package places `share/applications/syncplay-mpv.desktop` and `share/icons/hicolor/scalable/apps/syncplay-mpv.svg` for desktop application launchers and file-manager "Open With" integration.

```bash
# Launch with the startup server selector dialog
nix run .#syncplay-mpv

# Open with a video queued on the shared playlist
nix run .#syncplay-mpv -- /path/to/episode01.mkv

# Skip the startup launcher and connect directly
nix run .#syncplay-mpv -- --no-launcher --host syncplay.pl --port 8999 --room anime-night --username alice episode01.mkv

# Attach to an already-running mpv IPC socket
nix run .#syncplay-mpv -- --ipc-socket /run/user/1000/mpv.sock
```

### CLI Flags

| Flag | Description |
| :--- | :--- |
| `[FILES]...` | Media files or stream URLs to play and queue on the shared playlist |
| `--config <PATH>` | Path to TOML config file (default: `~/.config/syncplay-mpv/config.toml`) |
| `-P, --profile <NAME>` | Server profile name from `config.toml` |
| `--host <HOST[:PORT]>` | Override server hostname (and optionally port) |
| `--port <PORT>` | Override server port |
| `-r, --room <ROOM>` | Override Syncplay room name |
| `-u, --username <USER>` | Override Syncplay username |
| `--password <PASSWORD>` | Override Syncplay server password |
| `--require-tls` | Require `STARTTLS` and abort if the server refuses TLS |
| `--no-tls-required` | Allow plaintext even if config sets `require_tls = true` |
| `--launcher` | Always show the startup launcher dialog |
| `--no-launcher` | Skip the startup launcher dialog and connect directly |
| `--no-ime-bar` | Disable spawning `syncplay-ime-bar` (always use `mp.input`) |
| `--ipc-socket <PATH>` | Attach to an existing `mpv` Unix IPC socket instead of spawning `mpv` |
| `--mpv-arg <ARG>` | Extra argument passed through to spawned `mpv` (repeatable) |
| `--settings` | Open the GTK4 settings/config panel, save `config.toml`, and exit |

---

## Configuration (`~/.config/syncplay-mpv/config.toml`)

A default configuration file is created automatically on first run:

```toml
[default]
profile = "public"
media_dirs = ["~/Videos", "~/Downloads"]
trusted_domains = ["youtube.com", "youtu.be", "twitch.tv"]
require_tls = false
auto_ready_on_load = false
auto_play_when_all_ready = true
ready_countdown_secs = 3
pause_on_leave = true
filename_privacy = "SendRaw"     # SendRaw | SendHashed | DoNotSend
filesize_privacy = "SendRaw"     # SendRaw | SendHashed | DoNotSend

[sync]
rewind_threshold = 4.0
fastforward_threshold = 5.0
slowdown_threshold = 1.5
slowdown_reset_threshold = 0.1
slowdown_rate = 0.95

[ui]
show_hud_on_start = true
autohide_hud_on_play = true
show_launcher_on_start = true
chat_fade_seconds = 10
chat_max_visible = 8
use_ime_bar_for_chat = true
danmaku_chat = true
danmaku_duration_secs = 8.0
danmaku_font_size = 28
danmaku_lanes = 10
chat_shortcut = "Super+c"        # global + mpv chat shortcut ("" to disable)

[profiles.public]
host = "syncplay.pl"
port = 8999
username = "gyara"
room = "lobby"
# server_password = ""
```

---

## Development & Verification

```bash
# Enter Nix devShell (Rust, Cargo, Clippy, rustfmt, mpv, GTK4 + gtk4-layer-shell)
nix develop

# Run all unit tests + mock STARTTLS server + headless mpv IPC integration tests
cargo test --workspace

# Strict lint & formatting checks
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# Build the wrapped Nix package
nix build .#syncplay-mpv
```
