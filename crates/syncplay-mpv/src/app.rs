use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use syncplay_proto::privacy::{
    encode_file_info, is_http_url, sanitize_media_name, FileMatchStatus, LocalMediaFile,
    PrivacyMode,
};
use syncplay_proto::room::{RoomEvent, RoomState};
use syncplay_proto::sync_engine::{SyncAction, SyncEngine};
use syncplay_proto::transport::{connect_and_handshake, ConnectConfig, SyncplayConnection};
use syncplay_proto::wire::{
    ClientMessage, ControllerAuth, NewControlledRoom, PlaylistChange, PlaylistIndex, ReadyState,
    RoomRef, ServerMessage, SetPacket,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::{parse_chat_shortcut, AppConfig};
use crate::config_bridge::{run_config_dialog, ConfigPanelResponse};
use crate::ime_bridge::{ImeBridge, ImeEvent};
use crate::media_index::{MediaIndex, ResolvedMedia};
use crate::mpv_ipc::{media_names_match, LocalPlayback, MpvEvent, MpvIpc};
use crate::portal;

const MAX_FEED_ENTRIES: usize = 64;
const UI_PUSH_INTERVAL: Duration = Duration::from_millis(100);
const PLAYLIST_UPDATE_LOAD_DELAY: Duration = Duration::from_millis(150);

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub config: AppConfig,
    pub config_path: PathBuf,
    pub profile_name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub room: String,
    pub server_password: Option<String>,
    pub require_tls: bool,
    pub use_ime_bar: bool,
    pub ipc_socket: Option<PathBuf>,
    pub media_args: Vec<String>,
    pub extra_mpv_args: Vec<String>,
    pub extra_ca_certs: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
struct UiFeedEntry {
    id: u64,
    kind: &'static str,
    sender: Option<String>,
    text: String,
    timestamp: String,
    #[serde(skip_serializing)]
    created_at: Instant,
    age_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
struct UiUserEntry {
    username: String,
    is_ready: bool,
    controller: bool,
    file_name: String,
    match_status: FileMatchStatus,
}

#[derive(Debug, Clone, Serialize)]
struct UiPlaylistEntry {
    name: String,
    available: bool,
}

#[derive(Debug, Clone, Serialize)]
struct UiStateSnapshot {
    connected: bool,
    reconnecting: bool,
    tls_active: bool,
    room: String,
    is_controlled_room: bool,
    is_operator: bool,
    username: String,
    profile: String,
    privacy_mode: &'static str,
    is_ready: bool,
    slowdown_active: bool,
    show_hud_on_start: bool,
    autohide_hud_on_play: bool,
    chat_fade_seconds: u64,
    chat_max_visible: usize,
    use_ime_bar_for_chat: bool,
    danmaku_chat: bool,
    danmaku_duration_secs: f64,
    danmaku_font_size: u32,
    danmaku_lanes: usize,
    chat_shortcut: String,
    chat_shortcut_mpv: String,
    ime_available: bool,
    config_revision: u64,
    ready_countdown_secs: Option<u64>,
    users: Vec<UiUserEntry>,
    playlist: Vec<UiPlaylistEntry>,
    playlist_index: Option<usize>,
    feed: Vec<UiFeedEntry>,
    profiles: Vec<String>,
}

#[derive(Debug, Clone)]
struct ReadyCountdown {
    starts_at: Instant,
    last_announced_secs: u64,
}

impl ReadyCountdown {
    fn start(now: Instant, delay_secs: u64) -> Self {
        Self {
            starts_at: now + Duration::from_secs(delay_secs),
            last_announced_secs: delay_secs,
        }
    }

    fn remaining_secs(&self, now: Instant) -> u64 {
        if now >= self.starts_at {
            0
        } else {
            let rem_ms = self.starts_at.duration_since(now).as_millis();
            rem_ms.div_ceil(1000) as u64
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ServerPlaystateSnapshot {
    position: f64,
    paused: bool,
    received_at: Instant,
}

impl ServerPlaystateSnapshot {
    fn estimated_position(self, now: Instant) -> f64 {
        if self.paused {
            self.position.max(0.0)
        } else {
            (self.position
                + now
                    .saturating_duration_since(self.received_at)
                    .as_secs_f64())
            .max(0.0)
        }
    }
}

struct AppState {
    opts: RunOptions,
    room: RoomState,
    sync: SyncEngine,
    media_index: MediaIndex,
    filename_privacy: PrivacyMode,
    filesize_privacy: PrivacyMode,
    feed: VecDeque<UiFeedEntry>,
    next_feed_id: u64,
    connected: bool,
    reconnecting: bool,
    ui_dirty: bool,
    last_loaded_playlist_item: Option<String>,
    pending_playlist_load: Option<Instant>,
    pending_initial_playlist: Vec<String>,
    last_server_playstate: Option<ServerPlaystateSnapshot>,
    ime_available: bool,
    config_revision: u64,
    config_dialog_open: bool,
    last_all_users_ready: bool,
    ready_countdown: Option<ReadyCountdown>,
}

impl AppState {
    fn new(opts: RunOptions, watch_tx: mpsc::UnboundedSender<()>, ime_available: bool) -> Self {
        let mut media_index = MediaIndex::new(
            opts.config.expanded_media_dirs(),
            opts.config.default.trusted_domains.clone(),
            Some(watch_tx),
        );

        let mut initial_playlist = Vec::new();
        for arg in &opts.media_args {
            let path = PathBuf::from(arg);
            if path.exists() {
                media_index.register_explicit_file(&path);
            }
            let clean = sanitize_media_name(arg);
            if !clean.is_empty() {
                initial_playlist.push(clean);
            }
        }

        let filename_privacy = opts.config.default.filename_privacy;
        let filesize_privacy = opts.config.default.filesize_privacy;
        let room = RoomState::new(opts.username.clone(), opts.room.clone(), false);
        let sync = SyncEngine::new(opts.config.sync.clone());

        Self {
            opts,
            room,
            sync,
            media_index,
            filename_privacy,
            filesize_privacy,
            feed: VecDeque::with_capacity(MAX_FEED_ENTRIES),
            next_feed_id: 1,
            connected: false,
            reconnecting: false,
            ui_dirty: true,
            last_loaded_playlist_item: None,
            pending_playlist_load: None,
            pending_initial_playlist: initial_playlist,
            last_server_playstate: None,
            ime_available,
            config_revision: 0,
            config_dialog_open: false,
            last_all_users_ready: false,
            ready_countdown: None,
        }
    }

    fn ready_countdown_remaining(&self) -> Option<u64> {
        self.ready_countdown
            .as_ref()
            .map(|c| c.remaining_secs(Instant::now()))
            .filter(|&s| s > 0)
    }

    fn connect_config(&self) -> ConnectConfig {
        ConnectConfig {
            host: self.opts.host.clone(),
            port: self.opts.port,
            username: self.opts.username.clone(),
            room: self.room.room_name.clone(),
            server_password: self.opts.server_password.clone(),
            require_tls: self.opts.require_tls,
            extra_ca_certs: self
                .opts
                .extra_ca_certs
                .iter()
                .map(|raw| raw.clone().into())
                .collect(),
        }
    }

    fn push_chat(&mut self, sender: String, text: String) {
        self.push_feed("chat", Some(sender), text);
    }

    fn push_notice(&mut self, text: impl Into<String>) {
        self.push_feed("system", None, text.into());
    }

    fn push_feed(&mut self, kind: &'static str, sender: Option<String>, text: String) {
        if self.feed.len() >= MAX_FEED_ENTRIES {
            self.feed.pop_front();
        }
        let id = self.next_feed_id;
        self.next_feed_id += 1;
        self.feed.push_back(UiFeedEntry {
            id,
            kind,
            sender,
            text,
            timestamp: current_hh_mm(),
            created_at: Instant::now(),
            age_secs: 0,
        });
        self.ui_dirty = true;
    }

    fn build_ui_snapshot(&self, local: &LocalPlayback) -> Value {
        let local_file = local_media_from_playback(local);

        let users = self
            .room
            .users
            .values()
            .map(|u| UiUserEntry {
                username: u.username.clone(),
                is_ready: u.is_ready.unwrap_or(false),
                controller: u.controller,
                file_name: u
                    .file
                    .as_ref()
                    .and_then(|f| f.name.clone())
                    .unwrap_or_default(),
                match_status: self.room.peer_match_status(u, local_file.as_ref()),
            })
            .collect();

        let playlist = self
            .room
            .playlist
            .iter()
            .map(|item| UiPlaylistEntry {
                name: item.clone(),
                available: self.media_index.is_available(item),
            })
            .collect();

        let now = Instant::now();
        let feed = self
            .feed
            .iter()
            .map(|entry| {
                let mut cloned = entry.clone();
                cloned.age_secs = now.duration_since(entry.created_at).as_secs();
                cloned
            })
            .collect();

        let (chat_shortcut, chat_shortcut_mpv) =
            match parse_chat_shortcut(&self.opts.config.ui.chat_shortcut) {
                Ok(Some(parsed)) => (parsed.canonical, parsed.mpv_binding),
                Ok(None) | Err(_) => (String::new(), String::new()),
            };

        let profiles = self.opts.config.profiles.keys().cloned().collect();

        let snap = UiStateSnapshot {
            connected: self.connected,
            reconnecting: self.reconnecting,
            tls_active: self.room.tls_active,
            room: self.room.room_name.clone(),
            is_controlled_room: self.room.is_controlled_room(),
            is_operator: self.room.is_operator,
            username: self.room.username.clone(),
            profile: self.opts.profile_name.clone(),
            privacy_mode: self.filename_privacy.as_str(),
            is_ready: self.room.is_ready,
            slowdown_active: self.sync.is_slowed_down(),
            show_hud_on_start: self.opts.config.ui.show_hud_on_start,
            autohide_hud_on_play: self.opts.config.ui.autohide_hud_on_play,
            chat_fade_seconds: self.opts.config.ui.chat_fade_seconds,
            chat_max_visible: self.opts.config.ui.chat_max_visible,
            use_ime_bar_for_chat: self.opts.config.ui.use_ime_bar_for_chat,
            danmaku_chat: self.opts.config.ui.danmaku_chat,
            danmaku_duration_secs: self.opts.config.ui.danmaku_duration_secs,
            danmaku_font_size: self.opts.config.ui.danmaku_font_size,
            danmaku_lanes: self.opts.config.ui.danmaku_lanes,
            chat_shortcut,
            chat_shortcut_mpv,
            ime_available: self.ime_available,
            config_revision: self.config_revision,
            ready_countdown_secs: self.ready_countdown_remaining(),
            users,
            playlist,
            playlist_index: self.room.playlist_index,
            feed,
            profiles,
        };

        serde_json::to_value(snap).unwrap_or(Value::Null)
    }
}

enum NetCommand {
    Send(Box<ClientMessage>),
    Reconnect,
}

impl NetCommand {
    fn send(msg: ClientMessage) -> Self {
        Self::Send(Box::new(msg))
    }
}

enum NetInbound {
    Connected {
        hello: syncplay_proto::wire::HelloServer,
        tls_active: bool,
    },
    Message(ServerMessage),
    Disconnected(String),
}

pub async fn run(opts: RunOptions) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (mpv, mut mpv_rx) = if let Some(sock) = &opts.ipc_socket {
        info!(socket = %sock.display(), "attaching to existing mpv IPC socket");
        MpvIpc::attach(sock).await?
    } else {
        info!("spawning mpv with syncplay_ui.lua");
        MpvIpc::spawn_and_connect(&opts.media_args, &opts.extra_mpv_args).await?
    };
    let mut mpv = mpv;

    let (mut ime, mut ime_rx) = ImeBridge::spawn_if_enabled(opts.use_ime_bar).await;
    let (watch_tx, mut watch_rx) = mpsc::unbounded_channel();
    let (portal_tx, mut portal_rx) = mpsc::unbounded_channel::<Vec<PathBuf>>();
    let (config_tx, mut config_rx) = mpsc::unbounded_channel::<Result<Option<AppConfig>, String>>();

    let mut state = AppState::new(opts, watch_tx, ime.is_available());

    let (net_cmd_tx, net_cmd_rx) = mpsc::unbounded_channel::<NetCommand>();
    let (net_in_tx, mut net_in_rx) = mpsc::unbounded_channel::<NetInbound>();
    let (conn_cfg_tx, conn_cfg_rx) = tokio::sync::watch::channel(state.connect_config());
    let (shortcut_cfg_tx, shortcut_cfg_rx) =
        tokio::sync::watch::channel(state.opts.config.ui.chat_shortcut.clone());
    let (global_chat_tx, mut global_chat_rx) = mpsc::unbounded_channel::<()>();

    let net_task = tokio::spawn(network_supervisor(conn_cfg_rx, net_cmd_rx, net_in_tx));
    let shortcut_task = tokio::spawn(portal::global_shortcut_supervisor(
        shortcut_cfg_rx,
        global_chat_tx,
    ));

    let mut ui_ticker = tokio::time::interval(UI_PUSH_INTERVAL);
    ui_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut mpv_disconnected = false;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received Ctrl-C, shutting down");
                break;
            }
            maybe_net = net_in_rx.recv() => {
                let Some(event) = maybe_net else { break; };
                handle_net_inbound(event, &mut state, &mpv, &net_cmd_tx).await;
            }
            maybe_mpv = mpv_rx.recv() => {
                let Some(event) = maybe_mpv else {
                    mpv_disconnected = true;
                    break;
                };
                if matches!(event, MpvEvent::Disconnected) {
                    mpv_disconnected = true;
                    break;
                }
                handle_mpv_event(
                    event,
                    &mut state,
                    &mpv,
                    &mut ime,
                    &net_cmd_tx,
                    &conn_cfg_tx,
                    &portal_tx,
                    &config_tx,
                ).await;
            }
            maybe_ime = ime_rx.recv() => {
                if let Some(ime_ev) = maybe_ime {
                    handle_ime_event(ime_ev, &mut state, &mut ime, &mpv, &net_cmd_tx).await;
                }
            }
            Some(_) = watch_rx.recv() => {
                // Drain bursty filesystem events
                while watch_rx.try_recv().is_ok() {}
                state.media_index.rescan();
                state.ui_dirty = true;
            }
            Some(picked) = portal_rx.recv() => {
                if !picked.is_empty() {
                    add_files_to_playlist(&picked, &mut state, &net_cmd_tx, &mpv).await;
                }
            }
            Some(res) = config_rx.recv() => {
                state.config_dialog_open = false;
                match res {
                    Ok(Some(new_cfg)) => {
                        apply_live_config(
                            new_cfg,
                            &mut state,
                            &mpv,
                            &net_cmd_tx,
                            &conn_cfg_tx,
                            &shortcut_cfg_tx,
                        )
                        .await;
                    }
                    Ok(None) => {}
                    Err(msg) => {
                        warn!(error = %msg, "config panel failed");
                        let _ = mpv.send_toast(&msg).await;
                    }
                }
            }
            Some(()) = global_chat_rx.recv() => {
                open_chat_prompt(&mut state, &mpv, &mut ime).await;
            }
            _ = ui_ticker.tick() => {
                flush_pending_playlist_load(&mut state, &mpv).await;
                tick_ready_countdown(&mut state, &mpv, &net_cmd_tx).await;
                if state.ui_dirty {
                    let pb = mpv.snapshot();
                    let snap = state.build_ui_snapshot(&pb);
                    let _ = mpv.send_ui_state(&snap).await;
                    state.ui_dirty = false;
                }
            }
        }
    }

    net_task.abort();
    shortcut_task.abort();
    ime.shutdown().await;
    if !mpv_disconnected {
        mpv.shutdown().await;
    }
    Ok(())
}

async fn network_supervisor(
    mut cfg_rx: tokio::sync::watch::Receiver<ConnectConfig>,
    mut cmd_rx: mpsc::UnboundedReceiver<NetCommand>,
    in_tx: mpsc::UnboundedSender<NetInbound>,
) {
    let mut backoff_secs = 1u64;

    loop {
        let cfg = cfg_rx.borrow_and_update().clone();
        info!(host = %cfg.host, port = cfg.port, room = %cfg.room, "connecting to Syncplay server");

        match connect_and_handshake(&cfg).await {
            Ok((mut conn, hello)) => {
                // Drop stale outbound packets queued before connection established.
                let mut reconnect_requested = false;
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        NetCommand::Send(_) => {}
                        NetCommand::Reconnect => {
                            reconnect_requested = true;
                        }
                    }
                }
                if reconnect_requested {
                    let _ = conn.shutdown().await;
                    backoff_secs = 1;
                    continue;
                }
                backoff_secs = 1;
                let tls_active = conn.tls_active;
                let _ = in_tx.send(NetInbound::Connected { hello, tls_active });
                let reason = run_connection_loop(conn, &mut cmd_rx, &in_tx).await;
                warn!(reason = %reason, "Syncplay connection ended");
                let _ = in_tx.send(NetInbound::Disconnected(reason));
            }
            Err(err) => {
                warn!(error = %err, "Syncplay connect/handshake failed");
                let _ = in_tx.send(NetInbound::Disconnected(err.to_string()));
            }
        }

        // Wait either for backoff timer or an explicit reconnect / config update.
        let delay = Duration::from_secs(backoff_secs);
        backoff_secs = (backoff_secs * 2).min(30);

        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = cfg_rx.changed() => {
                backoff_secs = 1;
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(NetCommand::Reconnect) => {
                        backoff_secs = 1;
                    }
                    Some(NetCommand::Send(_)) => {}
                    None => return,
                }
            }
        }
    }
}

async fn run_connection_loop(
    mut conn: SyncplayConnection,
    cmd_rx: &mut mpsc::UnboundedReceiver<NetCommand>,
    in_tx: &mpsc::UnboundedSender<NetInbound>,
) -> String {
    loop {
        tokio::select! {
            recv_res = conn.recv() => {
                match recv_res {
                    Ok(Some(msg)) => {
                        if in_tx.send(NetInbound::Message(msg)).is_err() {
                            return "client shutting down".to_string();
                        }
                    }
                    Ok(None) => return "server closed connection".to_string(),
                    Err(err) => return err.to_string(),
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(NetCommand::Send(msg)) => {
                        if let Err(err) = conn.send(&msg).await {
                            return err.to_string();
                        }
                    }
                    Some(NetCommand::Reconnect) => {
                        let _ = conn.shutdown().await;
                        return "manual reconnect requested".to_string();
                    }
                    None => return "command channel closed".to_string(),
                }
            }
        }
    }
}

async fn handle_net_inbound(
    event: NetInbound,
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    match event {
        NetInbound::Connected { hello, tls_active } => {
            state.connected = true;
            state.reconnecting = false;
            state.last_all_users_ready = false;
            state.last_server_playstate = None;
            state.pending_playlist_load = None;
            state.sync.reset_on_connect();
            cancel_ready_countdown(state, mpv, false).await;
            state.room.tls_active = tls_active;
            state.room.users.clear();
            let events = state.room.apply_hello(&hello);
            state.push_notice(format!(
                "Connected to {}:{} ({}) in #{}",
                state.opts.host,
                state.opts.port,
                if tls_active { "TLS" } else { "plain" },
                state.room.room_name
            ));
            for ev in events {
                process_room_event(ev, state, mpv, net_tx).await;
            }

            // Send current file metadata if media is loaded
            let pb = mpv.snapshot();
            if let Some(local) = local_media_from_playback(&pb) {
                let info = encode_file_info(&local, state.filename_privacy, state.filesize_privacy);
                let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                    file: Some(info),
                    ..Default::default()
                })));
            }

            // Send initial readiness
            let auto_ready =
                if pb.filename.is_some() && state.opts.config.default.auto_ready_on_load {
                    true
                } else {
                    state.room.is_ready
                };
            state.room.is_ready = auto_ready;
            let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                ready: Some(ReadyState {
                    username: None,
                    is_ready: Some(auto_ready),
                    manually_initiated: Some(false),
                    set_by: None,
                }),
                ..Default::default()
            })));

            // Re-authenticate controlled room operator password if stored
            if let Some(pw) = state
                .room
                .operator_passwords
                .get(&state.room.room_name)
                .cloned()
            {
                let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                    controller_auth: Some(ControllerAuth {
                        user: None,
                        room: Some(state.room.room_name.clone()),
                        password: Some(pw),
                        success: None,
                    }),
                    ..Default::default()
                })));
            }

            state.ui_dirty = true;
        }
        NetInbound::Disconnected(reason) => {
            if state.connected || !state.reconnecting {
                state.push_notice(format!("Disconnected: {reason} (reconnecting...)"));
            }
            state.connected = false;
            state.reconnecting = true;
            state.last_all_users_ready = false;
            state.last_server_playstate = None;
            state.pending_playlist_load = None;
            cancel_ready_countdown(state, mpv, false).await;
            state.ui_dirty = true;
        }
        NetInbound::Message(msg) => match msg {
            ServerMessage::State(pkt) => {
                let pb = mpv.snapshot();
                let is_server_forced = pkt
                    .ignoring_on_the_fly
                    .as_ref()
                    .and_then(|i| i.server)
                    .filter(|&s| s > 0)
                    .is_some();
                let had_pending_client_ignore = state.sync.has_pending_client_ignore();
                if is_server_forced || !had_pending_client_ignore {
                    if let Some(ps) = &pkt.playstate {
                        if let Some(pos) = ps.position {
                            state.last_server_playstate = Some(ServerPlaystateSnapshot {
                                position: pos.max(0.0),
                                paused: ps.paused.unwrap_or(pb.paused),
                                received_at: Instant::now(),
                            });
                        }
                    }
                }
                let was_slow = state.sync.is_slowed_down();
                let (actions, reply) =
                    state
                        .sync
                        .on_server_state(&pkt, pb.position, pb.paused, unix_now_secs());
                let has_loaded_media = pb.path.is_some() || pb.filename.is_some();
                let local_seek_in_progress = mpv.is_user_seeking() && !is_server_forced;

                for action in actions {
                    match action {
                        SyncAction::SetPaused(paused) => {
                            let _ = mpv.set_pause(paused).await;
                            if paused {
                                set_not_ready(state, net_tx);
                                cancel_ready_countdown(state, mpv, true).await;
                            } else {
                                cancel_ready_countdown(state, mpv, false).await;
                            }
                            if let Some(by) = pkt.playstate.as_ref().and_then(|p| p.set_by.as_ref())
                            {
                                if by != &state.room.username {
                                    let verb = if paused { "paused" } else { "unpaused" };
                                    state.push_notice(format!("{by} {verb}"));
                                }
                            }
                        }
                        SyncAction::HardSeek(pos) => {
                            if !has_loaded_media || local_seek_in_progress {
                                continue;
                            }
                            let _ = mpv.seek_absolute(pos).await;
                            if let Some(by) = pkt.playstate.as_ref().and_then(|p| p.set_by.as_ref())
                            {
                                if by != &state.room.username
                                    && pkt
                                        .playstate
                                        .as_ref()
                                        .and_then(|p| p.do_seek)
                                        .unwrap_or(false)
                                {
                                    state.push_notice(format!(
                                        "{by} sought to {}",
                                        format_time(pos)
                                    ));
                                }
                            }
                        }
                        SyncAction::SetSpeed(speed) => {
                            if !has_loaded_media || local_seek_in_progress {
                                continue;
                            }
                            let _ = mpv.set_speed(speed).await;
                            state.ui_dirty = true;
                        }
                    }
                }
                if was_slow != state.sync.is_slowed_down() {
                    state.ui_dirty = true;
                }

                let _ = net_tx.send(NetCommand::send(ClientMessage::State(reply)));
            }
            ServerMessage::List(list) => {
                state.room.apply_list(&list);
                publish_initial_playlist_if_room_empty(state, net_tx);
                reconcile_ready_countdown(state, mpv, net_tx).await;
                state.ui_dirty = true;
            }
            ServerMessage::Set(set) => {
                let events = state.room.apply_set(&set);
                for ev in events {
                    process_room_event(ev, state, mpv, net_tx).await;
                }
                reconcile_ready_countdown(state, mpv, net_tx).await;
                state.ui_dirty = true;
            }
            ServerMessage::Chat(chat) => {
                let ev = state.room.apply_chat(&chat);
                process_room_event(ev, state, mpv, net_tx).await;
            }
            ServerMessage::Error(err) => {
                state.push_notice(format!("Server error: {}", err.message));
                let _ = mpv.send_toast(&err.message).await;
            }
            ServerMessage::Tls(_) | ServerMessage::Hello(_) => {}
        },
    }
}

async fn process_room_event(
    ev: RoomEvent,
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    match ev {
        RoomEvent::Chat { username, message } => {
            state.push_chat(username, message);
        }
        RoomEvent::SystemNotice(msg) => {
            state.push_notice(msg);
        }
        RoomEvent::UserJoined(_) => {
            state.ui_dirty = true;
        }
        RoomEvent::UserLeft(_) => {
            if state.opts.config.default.pause_on_leave {
                let pb = mpv.snapshot();
                if !pb.paused {
                    let _ = mpv.set_pause(true).await;
                    set_not_ready(state, net_tx);
                    cancel_ready_countdown(state, mpv, false).await;
                    if state.connected && can_control_room(state) {
                        let pkt =
                            state
                                .sync
                                .on_local_change(pb.position, true, false, unix_now_secs());
                        let _ = net_tx.send(NetCommand::send(ClientMessage::State(pkt)));
                    }
                    state.push_notice("Paused playback because a peer left");
                }
            }
            state.ui_dirty = true;
        }
        RoomEvent::PlaylistUpdated { active_index, .. } => {
            let active_loaded_or_loading = active_index
                .and_then(|idx| state.room.playlist.get(idx))
                .is_some_and(|entry| is_track_loaded_or_loading(entry, mpv));
            schedule_playlist_update_load(
                state,
                active_index,
                active_loaded_or_loading,
                Instant::now(),
            );
            state.ui_dirty = true;
        }
        RoomEvent::PlaylistIndexChanged { index } => {
            state.pending_playlist_load = None;
            load_playlist_index(index, state, mpv).await;
            state.ui_dirty = true;
        }
        RoomEvent::ControlledRoomCreated { .. } => {
            state.ui_dirty = true;
        }
        RoomEvent::ControllerAuthResult { success, .. } => {
            if !success {
                let _ = mpv.send_toast("Operator authentication failed").await;
            }
            state.ui_dirty = true;
        }
    }
}

fn is_track_loaded_or_loading(entry: &str, mpv: &MpvIpc) -> bool {
    let pb = mpv.snapshot();
    canonical_media_name(pb.path.as_deref(), pb.filename.as_deref())
        .is_some_and(|cur| media_names_match(&cur, entry))
        || mpv.is_loading_media(entry)
}

fn schedule_playlist_update_load(
    state: &mut AppState,
    active_index: Option<usize>,
    active_loaded_or_loading: bool,
    now: Instant,
) {
    if let Some(idx) = active_index {
        if active_loaded_or_loading {
            state.last_loaded_playlist_item = state.room.playlist.get(idx).cloned();
            state.pending_playlist_load = None;
        } else {
            state.pending_playlist_load = Some(now + PLAYLIST_UPDATE_LOAD_DELAY);
        }
    } else if state.room.playlist.is_empty() {
        state.pending_playlist_load = None;
    }
}

async fn flush_pending_playlist_load(state: &mut AppState, mpv: &MpvIpc) {
    if state
        .pending_playlist_load
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        state.pending_playlist_load = None;
        if let Some(idx) = state.room.playlist_index {
            load_playlist_index(idx, state, mpv).await;
        }
    }
}

async fn load_playlist_index(idx: usize, state: &mut AppState, mpv: &MpvIpc) {
    state.pending_playlist_load = None;
    let Some(entry) = state.room.playlist.get(idx).cloned() else {
        return;
    };

    if is_track_loaded_or_loading(&entry, mpv) {
        state.last_loaded_playlist_item = Some(entry);
        return;
    }

    let pb = mpv.snapshot();
    let switching_from_loaded = pb.filename.is_some() || pb.path.is_some();
    match state.media_index.resolve_entry(&entry) {
        ResolvedMedia::LocalFile(path) => {
            let path_str = path.to_string_lossy().to_string();
            if mpv.is_loading_media(&path_str) {
                state.last_loaded_playlist_item = Some(entry);
                return;
            }
            if switching_from_loaded {
                state.last_server_playstate = None;
            }
            state.last_loaded_playlist_item = Some(entry.clone());
            let _ = mpv.load_file(&path_str).await;
            state.push_notice(format!("Loaded playlist track: {entry}"));
        }
        ResolvedMedia::TrustedUrl(url) => {
            if mpv.is_loading_media(&url) {
                state.last_loaded_playlist_item = Some(entry);
                return;
            }
            if switching_from_loaded {
                state.last_server_playstate = None;
            }
            state.last_loaded_playlist_item = Some(entry.clone());
            let _ = mpv.load_file(&url).await;
            state.push_notice(format!("Loaded trusted URL: {url}"));
        }
        ResolvedMedia::UntrustedUrl(url) => {
            let msg = format!("Blocked untrusted URL in playlist: {url}");
            state.push_notice(msg.clone());
            let _ = mpv.send_toast(&msg).await;
        }
        ResolvedMedia::Missing => {
            let msg = format!("Missing local file for playlist entry: {entry}");
            state.push_notice(msg.clone());
            let _ = mpv.send_toast(&msg).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_mpv_event(
    event: MpvEvent,
    state: &mut AppState,
    mpv: &MpvIpc,
    ime: &mut ImeBridge,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
    conn_cfg_tx: &tokio::sync::watch::Sender<ConnectConfig>,
    portal_tx: &mpsc::UnboundedSender<Vec<PathBuf>>,
    config_tx: &mpsc::UnboundedSender<Result<Option<AppConfig>, String>>,
) {
    match event {
        MpvEvent::UserPauseChanged(paused) => {
            if paused {
                set_not_ready(state, net_tx);
                cancel_ready_countdown(state, mpv, true).await;
            } else {
                cancel_ready_countdown(state, mpv, false).await;
            }
            if state.connected {
                let pb = mpv.snapshot();
                let pkt = state
                    .sync
                    .on_local_change(pb.position, paused, false, unix_now_secs());
                let _ = net_tx.send(NetCommand::send(ClientMessage::State(pkt)));
            }
            state.ui_dirty = true;
        }
        MpvEvent::UserSeek(pos) => {
            if state.connected {
                let pb = mpv.snapshot();
                let pkt = state
                    .sync
                    .on_local_change(pos, pb.paused, true, unix_now_secs());
                let _ = net_tx.send(NetCommand::send(ClientMessage::State(pkt)));
            }
        }
        MpvEvent::FileLoaded {
            path,
            filename,
            duration,
            file_size,
            external_drop,
        } => {
            if let Some(p) = &path {
                let pb_path = PathBuf::from(p);
                if pb_path.exists() {
                    state.media_index.register_explicit_file(&pb_path);
                }
            }

            let raw_name =
                canonical_media_name(path.as_deref(), filename.as_deref()).unwrap_or_default();

            if !raw_name.is_empty() {
                cancel_ready_countdown(state, mpv, true).await;
                if state.connected {
                    let local = LocalMediaFile {
                        name: raw_name.clone(),
                        duration,
                        size: file_size,
                    };
                    let info =
                        encode_file_info(&local, state.filename_privacy, state.filesize_privacy);
                    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                        file: Some(info),
                        ..Default::default()
                    })));

                    let joining_peer_file = state.room.any_peer_matches_file(&local);
                    let started_new_track = external_drop && !joining_peer_file;

                    if started_new_track {
                        reset_room_for_new_track(state, mpv, net_tx, true).await;
                    }

                    if state.opts.config.default.auto_ready_on_load {
                        if !state.room.is_ready {
                            state.room.is_ready = true;
                            if let Some(u) = state.room.users.get_mut(&state.room.username) {
                                u.is_ready = Some(true);
                            }
                            let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                                ready: Some(ReadyState {
                                    username: None,
                                    is_ready: Some(true),
                                    manually_initiated: Some(false),
                                    set_by: None,
                                }),
                                ..Default::default()
                            })));
                            reconcile_ready_countdown(state, mpv, net_tx).await;
                        }
                    } else {
                        reset_ready_if_manual_mode(state, net_tx);
                    }

                    if started_new_track && can_control_room(state) {
                        for p in mpv.snapshot().playlist_paths {
                            if !is_http_url(&p) {
                                let pb_p = Path::new(&p);
                                if pb_p.exists() {
                                    state.media_index.register_explicit_file(pb_p);
                                }
                            }
                            let clean = sanitize_media_name(&p);
                            if !clean.is_empty()
                                && !state
                                    .room
                                    .playlist
                                    .iter()
                                    .any(|x| media_names_match(x, &clean))
                            {
                                state.room.playlist.push(clean);
                            }
                        }
                        if !state
                            .room
                            .playlist
                            .iter()
                            .any(|x| media_names_match(x, &raw_name))
                        {
                            state.room.playlist.push(raw_name.clone());
                        }
                        let idx = state
                            .room
                            .playlist
                            .iter()
                            .position(|x| media_names_match(x, &raw_name))
                            .unwrap_or(0);
                        state.room.playlist_index = Some(idx);
                        state.last_loaded_playlist_item = Some(raw_name);
                        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                            playlist_change: Some(PlaylistChange {
                                user: None,
                                files: state.room.playlist.clone(),
                            }),
                            ..Default::default()
                        })));
                        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                            playlist_index: Some(PlaylistIndex {
                                user: None,
                                index: Some(idx),
                            }),
                            ..Default::default()
                        })));
                    } else if !started_new_track {
                        if let Some(snap) = state.last_server_playstate {
                            let target_pos = snap.estimated_position(Instant::now());
                            if target_pos > 0.5 {
                                let _ = mpv.seek_absolute(target_pos).await;
                            }
                            let _ = mpv.set_pause(snap.paused).await;
                        }
                    }
                }
            }
            state.ui_dirty = true;
        }
        MpvEvent::MetadataUpdated => {
            if state.connected {
                let pb = mpv.snapshot();
                if let Some(local) = local_media_from_playback(&pb) {
                    let info =
                        encode_file_info(&local, state.filename_privacy, state.filesize_privacy);
                    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                        file: Some(info),
                        ..Default::default()
                    })));
                }
            }
            state.ui_dirty = true;
        }
        MpvEvent::EofReached => {
            if let Some(idx) = state.room.playlist_index {
                let next_idx = idx + 1;
                let expected_name = state.room.playlist.get(idx).map(|e| sanitize_media_name(e));
                let loaded_matches_active = local_media_from_playback(&mpv.snapshot())
                    .zip(expected_name)
                    .is_some_and(|(m, exp)| media_names_match(&m.name, &exp));
                if state.connected
                    && can_control_room(state)
                    && loaded_matches_active
                    && next_idx < state.room.playlist.len()
                {
                    reset_room_for_new_track(state, mpv, net_tx, false).await;
                    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                        playlist_index: Some(PlaylistIndex {
                            user: None,
                            index: Some(next_idx),
                        }),
                        ..Default::default()
                    })));
                }
            }
        }
        MpvEvent::UiRequest { cmd, args } => {
            handle_ui_command(
                &cmd,
                &args,
                state,
                mpv,
                ime,
                net_tx,
                conn_cfg_tx,
                portal_tx,
                config_tx,
            )
            .await;
        }
        MpvEvent::Disconnected => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ui_command(
    cmd: &str,
    args: &Value,
    state: &mut AppState,
    mpv: &MpvIpc,
    ime: &mut ImeBridge,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
    conn_cfg_tx: &tokio::sync::watch::Sender<ConnectConfig>,
    portal_tx: &mpsc::UnboundedSender<Vec<PathBuf>>,
    config_tx: &mpsc::UnboundedSender<Result<Option<AppConfig>, String>>,
) {
    match cmd {
        "ui_ready" => {
            state.ui_dirty = true;
            let pb = mpv.snapshot();
            let snap = state.build_ui_snapshot(&pb);
            let _ = mpv.send_ui_state(&snap).await;
            state.ui_dirty = false;
        }
        "toggle_ready" => {
            let next = !state.room.is_ready;
            state.room.is_ready = next;
            if let Some(u) = state.room.users.get_mut(&state.room.username) {
                u.is_ready = Some(next);
            }
            if state.connected {
                let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                    ready: Some(ReadyState {
                        username: None,
                        is_ready: Some(next),
                        manually_initiated: Some(true),
                        set_by: None,
                    }),
                    ..Default::default()
                })));
            }
            if !next {
                cancel_ready_countdown(state, mpv, true).await;
            }
            reconcile_ready_countdown(state, mpv, net_tx).await;
            state.ui_dirty = true;
        }
        "open_ime" => {
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("chat");
            let prompt = match mode {
                "room" => format!("Room (current: #{}):", state.room.room_name),
                "create_controlled_room" => "Controlled room (+name):".to_string(),
                _ => format!("Chat (#{}):", state.room.room_name),
            };
            if !ime.show(mode, &prompt, "").await {
                state.ime_available = ime.is_available();
                state.ui_dirty = true;
                let _ = mpv.send_fallback_input(mode, &format!("{prompt} ")).await;
            }
        }
        "chat" => {
            if let Some(text) = args.get("text").and_then(Value::as_str) {
                send_chat_message(text, state, net_tx);
            }
        }
        "switch_room" => {
            if let Some(room) = args.get("room").and_then(Value::as_str) {
                switch_room(room, state, net_tx);
            }
        }
        "create_controlled_room" => {
            if let Some(room) = args.get("room").and_then(Value::as_str) {
                create_controlled_room(room, state, net_tx);
            }
        }
        "authenticate_operator" => {
            if let Some(password) = args.get("password").and_then(Value::as_str) {
                authenticate_operator(password, state, net_tx);
            }
        }
        "set_user_ready" => {
            if let (Some(username), Some(is_ready)) = (
                args.get("username").and_then(Value::as_str),
                args.get("is_ready").and_then(Value::as_bool),
            ) {
                let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                    ready: Some(ReadyState {
                        username: Some(username.to_string()),
                        is_ready: Some(is_ready),
                        manually_initiated: Some(true),
                        set_by: None,
                    }),
                    ..Default::default()
                })));
            }
        }
        "switch_profile" => {
            if let Some(profile_name) = args.get("profile").and_then(Value::as_str) {
                match state.opts.config.active_profile(Some(profile_name)) {
                    Ok((name, profile)) => {
                        state.opts.profile_name = name;
                        state.opts.host = profile.host;
                        state.opts.port = profile.port;
                        state.opts.username = profile.username;
                        state.opts.server_password = profile.server_password;
                        state.room =
                            RoomState::new(state.opts.username.clone(), profile.room, false);
                        state.connected = false;
                        state.reconnecting = true;
                        state.last_all_users_ready = false;
                        state.last_server_playstate = None;
                        state.last_loaded_playlist_item = None;
                        state.pending_playlist_load = None;
                        state.pending_initial_playlist.clear();
                        state.sync.reset_on_connect();
                        cancel_ready_countdown(state, mpv, false).await;
                        let _ = conn_cfg_tx.send(state.connect_config());
                        let _ = net_tx.send(NetCommand::Reconnect);
                        state.push_notice(format!(
                            "Switching to profile `{}`",
                            state.opts.profile_name
                        ));
                    }
                    Err(err) => {
                        let _ = mpv.send_toast(&err.to_string()).await;
                    }
                }
            }
        }
        "cycle_privacy" => {
            state.filename_privacy = state.filename_privacy.next();
            state.filesize_privacy = state.filename_privacy;
            state.push_notice(format!(
                "Privacy mode set to {}",
                state.filename_privacy.as_str()
            ));
            if state.connected {
                let pb = mpv.snapshot();
                if let Some(local) = local_media_from_playback(&pb) {
                    let info =
                        encode_file_info(&local, state.filename_privacy, state.filesize_privacy);
                    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                        file: Some(info),
                        ..Default::default()
                    })));
                }
            }
            state.ui_dirty = true;
        }
        "reload_media_dirs" => {
            state.media_index.rescan();
            state.push_notice("Reloaded media directories");
            state.ui_dirty = true;
        }
        "reconnect" => {
            state.reconnecting = true;
            let _ = net_tx.send(NetCommand::Reconnect);
            state.ui_dirty = true;
        }
        "open_file_picker" => {
            let tx = portal_tx.clone();
            let toast_msg = "Opening file picker...";
            let _ = mpv.send_toast(toast_msg).await;
            tokio::spawn(async move {
                match portal::pick_media_files().await {
                    Ok(files) => {
                        let _ = tx.send(files);
                    }
                    Err(err) => {
                        warn!(error = %err, "xdg-desktop-portal file chooser failed");
                    }
                }
            });
        }
        "open_config" => {
            if state.config_dialog_open {
                let _ = mpv.send_toast("Settings panel is already open").await;
                return;
            }
            state.config_dialog_open = true;
            let _ = mpv.send_toast("Opening settings...").await;
            let tx = config_tx.clone();
            let cfg_path = state.opts.config_path.clone();
            let cfg = state.opts.config.clone();
            tokio::spawn(async move {
                let outcome = match run_config_dialog(&cfg_path, &cfg).await {
                    Ok(Some(ConfigPanelResponse::Save { config })) => Ok(Some(*config)),
                    Ok(Some(ConfigPanelResponse::Cancel)) => Ok(None),
                    Ok(None) => Err("syncplay-config binary not found".to_string()),
                    Err(err) => Err(err.to_string()),
                };
                let _ = tx.send(outcome);
            });
        }
        "playlist_select" => {
            if let Some(idx) = args.get("index").and_then(Value::as_u64) {
                let idx = idx as usize;
                if let Some(target_entry) = state.room.playlist.get(idx).cloned() {
                    if state.room.playlist_index == Some(idx) {
                        load_playlist_index(idx, state, mpv).await;
                        state.ui_dirty = true;
                        return;
                    }
                    if state.connected && !can_control_room(state) {
                        let _ = mpv
                            .send_toast("Only room operators can change the playlist")
                            .await;
                        return;
                    }
                    if !state.connected {
                        state.room.playlist_index = Some(idx);
                        load_playlist_index(idx, state, mpv).await;
                        state.ui_dirty = true;
                        return;
                    }
                    if !state.room.any_peer_has_matching_name(&target_entry) {
                        reset_room_for_new_track(state, mpv, net_tx, false).await;
                    }
                    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                        playlist_index: Some(PlaylistIndex {
                            user: None,
                            index: Some(idx),
                        }),
                        ..Default::default()
                    })));
                }
            }
        }
        "playlist_remove" => {
            if let Some(idx) = args.get("index").and_then(Value::as_u64) {
                let idx = idx as usize;
                if idx < state.room.playlist.len() {
                    if state.connected && !can_control_room(state) {
                        let _ = mpv
                            .send_toast("Only room operators can edit the shared playlist")
                            .await;
                        return;
                    }
                    let mut updated = state.room.playlist.clone();
                    updated.remove(idx);
                    let old_idx = state.room.playlist_index;
                    let (new_idx, active_removed) =
                        playlist_index_after_remove(old_idx, idx, updated.len());
                    if active_removed && new_idx.is_some() {
                        reset_room_for_new_track(state, mpv, net_tx, false).await;
                    }
                    state.room.playlist = updated.clone();
                    state.room.playlist_index = new_idx;
                    if state.connected {
                        let index_update = if should_emit_playlist_index_on_remove(
                            old_idx,
                            new_idx,
                            active_removed,
                        ) {
                            new_idx.map(|i| PlaylistIndex {
                                user: None,
                                index: Some(i),
                            })
                        } else {
                            None
                        };
                        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                            playlist_change: Some(PlaylistChange {
                                user: None,
                                files: updated,
                            }),
                            playlist_index: index_update,
                            ..Default::default()
                        })));
                    } else if active_removed {
                        if let Some(i) = new_idx {
                            load_playlist_index(i, state, mpv).await;
                        }
                    }
                    state.ui_dirty = true;
                }
            }
        }
        "playlist_move" => {
            if let (Some(from), Some(to)) = (
                args.get("from").and_then(Value::as_u64),
                args.get("to").and_then(Value::as_u64),
            ) {
                let from = from as usize;
                let to = to as usize;
                if from < state.room.playlist.len() && to < state.room.playlist.len() && from != to
                {
                    if state.connected && !can_control_room(state) {
                        let _ = mpv
                            .send_toast("Only room operators can edit the shared playlist")
                            .await;
                        return;
                    }
                    let mut updated = state.room.playlist.clone();
                    let item = updated.remove(from);
                    updated.insert(to, item);
                    let old_idx = state.room.playlist_index;
                    let new_idx = playlist_index_after_move(old_idx, from, to);
                    state.room.playlist = updated.clone();
                    state.room.playlist_index = new_idx;
                    if state.connected {
                        let index_update = if new_idx != old_idx {
                            new_idx.map(|i| PlaylistIndex {
                                user: None,
                                index: Some(i),
                            })
                        } else {
                            None
                        };
                        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                            playlist_change: Some(PlaylistChange {
                                user: None,
                                files: updated,
                            }),
                            playlist_index: index_update,
                            ..Default::default()
                        })));
                    }
                    state.ui_dirty = true;
                }
            }
        }
        other => {
            debug!(cmd = %other, "ignoring unknown Lua UI command");
        }
    }
}

async fn handle_ime_event(
    ev: ImeEvent,
    state: &mut AppState,
    ime: &mut ImeBridge,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    match ev {
        ImeEvent::Submit { mode, text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            match mode.as_str() {
                "chat" => send_chat_message(trimmed, state, net_tx),
                "room" => switch_room(trimmed, state, net_tx),
                "create_controlled_room" => create_controlled_room(trimmed, state, net_tx),
                "operator_auth" => authenticate_operator(trimmed, state, net_tx),
                _ => send_chat_message(trimmed, state, net_tx),
            }
        }
        ImeEvent::Cancel { .. } => {}
        ImeEvent::Exited => {
            ime.mark_exited();
            state.ime_available = false;
            state.ui_dirty = true;
            let _ = mpv
                .send_toast("Wayland IME bar exited; using mp.input fallback")
                .await;
        }
    }
}

fn plan_playlist_append(
    playlist: &mut Vec<String>,
    current_loaded: Option<&str>,
    new_names: &[String],
) -> (Option<usize>, bool) {
    if !playlist.is_empty() {
        playlist.extend(new_names.iter().cloned());
        return (None, false);
    }
    if let Some(cur) = current_loaded.filter(|s| !s.is_empty()) {
        playlist.push(cur.to_string());
        for name in new_names {
            if name != cur {
                playlist.push(name.clone());
            }
        }
        return (Some(0), false);
    }
    playlist.extend(new_names.iter().cloned());
    (Some(0), true)
}

fn take_active_file(entry: &str, names: &mut Vec<String>) -> Option<String> {
    let index = names
        .iter()
        .position(|name| media_names_match(entry, name))?;
    Some(names.remove(index))
}

async fn add_files_to_playlist(
    paths: &[PathBuf],
    state: &mut AppState,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
    mpv: &MpvIpc,
) {
    let mut added_names = Vec::new();
    for path in paths {
        state.media_index.register_explicit_file(path);
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            added_names.push(name.to_string());
        }
    }
    if added_names.is_empty() {
        return;
    }

    let current_loaded = local_media_from_playback(&mpv.snapshot()).map(|m| m.name);

    if current_loaded.is_none() {
        if let Some(active_idx) = state.room.playlist_index {
            if let Some(matched_name) = state
                .room
                .playlist
                .get(active_idx)
                .and_then(|entry| take_active_file(entry, &mut added_names))
            {
                load_playlist_index(active_idx, state, mpv).await;
                state.push_notice(format!("Matched active playlist item: {matched_name}"));
                let _ = mpv.send_toast(&format!("Loaded {matched_name}")).await;
                state.ui_dirty = true;
                if added_names.is_empty() {
                    return;
                }
            }
        }
    }

    if state.connected && !can_control_room(state) {
        let _ = mpv
            .send_toast("Only room operators can edit the shared playlist")
            .await;
        return;
    }

    let added_count = added_names.len();
    let (new_index, switching_to_new_track) = plan_playlist_append(
        &mut state.room.playlist,
        current_loaded.as_deref(),
        &added_names,
    );

    let joining_peer_file = added_names
        .first()
        .is_some_and(|n| state.room.any_peer_has_matching_name(n));
    if switching_to_new_track && !joining_peer_file {
        reset_room_for_new_track(state, mpv, net_tx, false).await;
    }

    if let Some(idx) = new_index {
        state.room.playlist_index = Some(idx);
        if !switching_to_new_track {
            state.last_loaded_playlist_item = current_loaded;
        }
    }

    if state.connected {
        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
            playlist_change: Some(PlaylistChange {
                user: None,
                files: state.room.playlist.clone(),
            }),
            ..Default::default()
        })));
        if let Some(idx) = new_index {
            let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                playlist_index: Some(PlaylistIndex {
                    user: None,
                    index: Some(idx),
                }),
                ..Default::default()
            })));
        }
    } else if switching_to_new_track {
        if let Some(idx) = new_index {
            load_playlist_index(idx, state, mpv).await;
        }
    }
    state.push_notice(format!("Added {added_count} file(s) to shared playlist"));
    let _ = mpv
        .send_toast(&format!("Added {added_count} file(s) to playlist"))
        .await;
    state.ui_dirty = true;
}

async fn open_chat_prompt(state: &mut AppState, mpv: &MpvIpc, ime: &mut ImeBridge) {
    let prompt = format!("Chat (#{}):", state.room.room_name);
    if state.opts.config.ui.use_ime_bar_for_chat && ime.show("chat", &prompt, "").await {
        return;
    }
    state.ime_available = ime.is_available();
    state.ui_dirty = true;
    let _ = mpv.send_fallback_input("chat", &format!("{prompt} ")).await;
}

async fn apply_live_config(
    new_cfg: AppConfig,
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
    conn_cfg_tx: &tokio::sync::watch::Sender<ConnectConfig>,
    shortcut_cfg_tx: &tokio::sync::watch::Sender<String>,
) {
    if let Err(err) = new_cfg.save(&state.opts.config_path) {
        warn!(error = %err, "failed to save updated configuration");
        let _ = mpv
            .send_toast(&format!("Failed to save config: {err}"))
            .await;
    }

    if new_cfg.default.media_dirs != state.opts.config.default.media_dirs
        || new_cfg.default.trusted_domains != state.opts.config.default.trusted_domains
    {
        state.media_index.update_media_dirs(
            new_cfg.expanded_media_dirs(),
            new_cfg.default.trusted_domains.clone(),
        );
    }

    state.sync.config = new_cfg.sync.clone();

    if new_cfg.default.filename_privacy != state.filename_privacy
        || new_cfg.default.filesize_privacy != state.filesize_privacy
    {
        state.filename_privacy = new_cfg.default.filename_privacy;
        state.filesize_privacy = new_cfg.default.filesize_privacy;
        if state.connected {
            let pb = mpv.snapshot();
            if let Some(local) = local_media_from_playback(&pb) {
                let info = encode_file_info(&local, state.filename_privacy, state.filesize_privacy);
                let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
                    file: Some(info),
                    ..Default::default()
                })));
            }
        }
    }

    let target_profile_name = if new_cfg.profiles.contains_key(&state.opts.profile_name) {
        state.opts.profile_name.clone()
    } else {
        new_cfg.default.profile.clone()
    };
    if let Ok((resolved_name, resolved_profile)) =
        new_cfg.active_profile(Some(&target_profile_name))
    {
        let prev_profile_room = state
            .opts
            .config
            .profiles
            .get(&state.opts.profile_name)
            .map(|p| p.room.as_str());
        let profile_room_changed = prev_profile_room != Some(resolved_profile.room.as_str());
        let conn_changed = resolved_name != state.opts.profile_name
            || resolved_profile.host != state.opts.host
            || resolved_profile.port != state.opts.port
            || resolved_profile.username != state.opts.username
            || resolved_profile.server_password != state.opts.server_password
            || profile_room_changed
            || new_cfg.default.require_tls != state.opts.require_tls;

        if conn_changed {
            let next_room = if profile_room_changed || resolved_name != state.opts.profile_name {
                resolved_profile.room
            } else {
                state.room.room_name.clone()
            };
            state.opts.profile_name = resolved_name;
            state.opts.host = resolved_profile.host;
            state.opts.port = resolved_profile.port;
            state.opts.username = resolved_profile.username;
            state.opts.server_password = resolved_profile.server_password;
            state.opts.require_tls = new_cfg.default.require_tls;
            state.room = RoomState::new(state.opts.username.clone(), next_room, false);
            state.connected = false;
            state.reconnecting = true;
            state.last_all_users_ready = false;
            state.last_server_playstate = None;
            state.last_loaded_playlist_item = None;
            state.pending_playlist_load = None;
            state.pending_initial_playlist.clear();
            state.sync.reset_on_connect();
            cancel_ready_countdown(state, mpv, false).await;
            let _ = conn_cfg_tx.send(state.connect_config());
            let _ = net_tx.send(NetCommand::Reconnect);
        }
    }

    if !new_cfg.default.auto_play_when_all_ready {
        cancel_ready_countdown(state, mpv, true).await;
    }

    if new_cfg.ui.chat_shortcut != state.opts.config.ui.chat_shortcut {
        let _ = shortcut_cfg_tx.send(new_cfg.ui.chat_shortcut.clone());
    }

    state.opts.config = new_cfg;
    state.config_revision += 1;
    state.ui_dirty = true;
    state.push_notice("Configuration updated");
    let _ = mpv.send_toast("Configuration saved").await;
}

fn send_chat_message(text: &str, state: &mut AppState, net_tx: &mpsc::UnboundedSender<NetCommand>) {
    let max_len = state.room.max_chat_length.max(1);
    let msg: String = text.chars().take(max_len).collect();
    if !msg.is_empty() {
        let _ = net_tx.send(NetCommand::send(ClientMessage::Chat(msg)));
    }
}

fn switch_room(room: &str, state: &mut AppState, net_tx: &mpsc::UnboundedSender<NetCommand>) {
    let room = room.trim();
    if room.is_empty() {
        return;
    }
    let mut user_map = std::collections::BTreeMap::new();
    user_map.insert(
        state.room.username.clone(),
        syncplay_proto::wire::UserDiff {
            room: Some(RoomRef {
                name: room.to_string(),
                password: None,
            }),
            ..Default::default()
        },
    );
    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
        user: Some(user_map),
        ..Default::default()
    })));
    let _ = net_tx.send(NetCommand::send(ClientMessage::list_request()));
    state.room.room_name = room.to_string();
    state.room.is_operator = false;
    state.room.users.clear();
    state.room.playlist.clear();
    state.room.playlist_index = None;
    state.last_loaded_playlist_item = None;
    state.pending_playlist_load = None;
    state.last_server_playstate = None;
    state.sync.reset_on_connect();
    state.push_notice(format!("Switching to room #{room}"));
    state.ui_dirty = true;
}

fn create_controlled_room(
    raw_name: &str,
    state: &mut AppState,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return;
    }
    let room_name = if trimmed.starts_with('+') {
        trimmed.to_string()
    } else {
        format!("+{trimmed}")
    };
    let password = state
        .room
        .operator_passwords
        .get(&room_name)
        .cloned()
        .unwrap_or_default();
    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
        new_controlled_room: Some(NewControlledRoom {
            room_name: room_name.clone(),
            password: Some(password),
        }),
        ..Default::default()
    })));
    state.push_notice(format!("Requesting controlled room {room_name}"));
}

fn authenticate_operator(
    password: &str,
    state: &mut AppState,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    let password = password.trim();
    if password.is_empty() {
        return;
    }
    state
        .room
        .operator_passwords
        .insert(state.room.room_name.clone(), password.to_string());
    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
        controller_auth: Some(ControllerAuth {
            user: None,
            room: Some(state.room.room_name.clone()),
            password: Some(password.to_string()),
            success: None,
        }),
        ..Default::default()
    })));
}

fn canonical_media_name(path: Option<&str>, filename: Option<&str>) -> Option<String> {
    if let Some(p) = path.filter(|p| is_http_url(p)) {
        return Some(p.to_string());
    }
    filename
        .or(path)
        .map(sanitize_media_name)
        .filter(|s| !s.is_empty())
}

fn local_media_from_playback(pb: &LocalPlayback) -> Option<LocalMediaFile> {
    let name = canonical_media_name(pb.path.as_deref(), pb.filename.as_deref())?;
    Some(LocalMediaFile {
        name,
        duration: pb.duration,
        size: pb.file_size,
    })
}

fn unix_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn current_hh_mm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mins_today = (secs / 60) % (24 * 60);
    let h = mins_today / 60;
    let m = mins_today % 60;
    format!("{h:02}:{m:02}")
}

fn format_time(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn can_control_room(state: &AppState) -> bool {
    !state.room.is_controlled_room() || state.room.is_operator
}

fn should_emit_playlist_index_on_remove(
    old_idx: Option<usize>,
    new_idx: Option<usize>,
    active_removed: bool,
) -> bool {
    new_idx != old_idx || active_removed
}

fn playlist_index_after_move(current: Option<usize>, from: usize, to: usize) -> Option<usize> {
    let idx = current?;
    if idx == from {
        Some(to)
    } else if from < idx && idx <= to {
        Some(idx - 1)
    } else if to <= idx && idx < from {
        Some(idx + 1)
    } else {
        Some(idx)
    }
}

fn playlist_index_after_remove(
    current: Option<usize>,
    removed: usize,
    new_len: usize,
) -> (Option<usize>, bool) {
    if new_len == 0 {
        return (None, current == Some(removed));
    }
    let Some(idx) = current else {
        return (None, false);
    };
    if removed < idx {
        (Some(idx - 1), false)
    } else if removed == idx {
        (Some(idx.min(new_len - 1)), true)
    } else {
        (Some(idx), false)
    }
}

fn publish_initial_playlist_if_room_empty(
    state: &mut AppState,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    if state.pending_initial_playlist.is_empty() {
        return;
    }
    let files = std::mem::take(&mut state.pending_initial_playlist);
    if state.room.playlist.is_empty()
        && !state.room.any_peer_has_file()
        && (!state.room.is_controlled_room() || state.room.is_operator)
    {
        state.room.playlist = files.clone();
        state.room.playlist_index = Some(0);
        state.last_loaded_playlist_item = files.first().cloned();
        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
            playlist_change: Some(PlaylistChange { user: None, files }),
            ..Default::default()
        })));
        let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
            playlist_index: Some(PlaylistIndex {
                user: None,
                index: Some(0),
            }),
            ..Default::default()
        })));
    }
}

fn prepare_room_state_for_new_track(
    state: &mut AppState,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    reset_ready_if_manual_mode(state, net_tx);
    if state.connected {
        let pkt = state.sync.on_local_change(0.0, true, true, unix_now_secs());
        let _ = net_tx.send(NetCommand::send(ClientMessage::State(pkt)));
    }
}

async fn reset_room_for_new_track(
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
    seek_local: bool,
) {
    state.last_server_playstate = Some(ServerPlaystateSnapshot {
        position: 0.0,
        paused: true,
        received_at: Instant::now(),
    });
    let _ = mpv.set_pause(true).await;
    if seek_local && mpv.snapshot().position > 0.2 {
        let _ = mpv.seek_absolute(0.0).await;
    }
    cancel_ready_countdown(state, mpv, true).await;
    prepare_room_state_for_new_track(state, net_tx);
}

fn set_not_ready(state: &mut AppState, net_tx: &mpsc::UnboundedSender<NetCommand>) -> bool {
    if !state.room.is_ready {
        return false;
    }
    state.room.is_ready = false;
    state.last_all_users_ready = false;
    if let Some(u) = state.room.users.get_mut(&state.room.username) {
        u.is_ready = Some(false);
    }
    let _ = net_tx.send(NetCommand::send(ClientMessage::set(SetPacket {
        ready: Some(ReadyState {
            username: None,
            is_ready: Some(false),
            manually_initiated: Some(false),
            set_by: None,
        }),
        ..Default::default()
    })));
    state.ui_dirty = true;
    true
}

fn reset_ready_if_manual_mode(state: &mut AppState, net_tx: &mpsc::UnboundedSender<NetCommand>) {
    if !state.opts.config.default.auto_ready_on_load {
        set_not_ready(state, net_tx);
    }
}

async fn cancel_ready_countdown(state: &mut AppState, mpv: &MpvIpc, announce: bool) {
    if state.ready_countdown.take().is_some() {
        state.ui_dirty = true;
        if announce {
            state.push_notice("Auto-play countdown canceled");
            let _ = mpv.send_toast("Auto-play countdown canceled").await;
        }
    }
}

async fn start_playback_after_countdown(
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    if state.room.is_controlled_room() && !state.room.is_operator {
        return;
    }
    let pb = mpv.snapshot();
    let _ = mpv.set_pause(false).await;
    let pkt = state
        .sync
        .on_local_change(pb.position, false, false, unix_now_secs());
    let _ = net_tx.send(NetCommand::send(ClientMessage::State(pkt)));
    state.push_notice("All users ready — starting playback");
    let _ = mpv.send_toast("Starting playback!").await;
    state.ui_dirty = true;
}

async fn reconcile_ready_countdown(
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    let now_all_ready = state.connected && state.room.all_users_ready();
    let was_all_ready = state.last_all_users_ready;
    state.last_all_users_ready = now_all_ready;

    if !now_all_ready {
        cancel_ready_countdown(state, mpv, true).await;
        return;
    }

    if !was_all_ready && state.opts.config.default.auto_play_when_all_ready {
        let pb = mpv.snapshot();
        if pb.paused && (pb.filename.is_some() || pb.path.is_some()) {
            let secs = state.opts.config.default.ready_countdown_secs;
            if secs == 0 {
                start_playback_after_countdown(state, mpv, net_tx).await;
            } else {
                state.ready_countdown = Some(ReadyCountdown::start(Instant::now(), secs));
                state.push_notice(format!("All users ready — starting playback in {secs}s"));
                let _ = mpv
                    .send_toast(&format!("All users ready — starting in {secs}..."))
                    .await;
                state.ui_dirty = true;
            }
        }
    }
}

async fn tick_ready_countdown(
    state: &mut AppState,
    mpv: &MpvIpc,
    net_tx: &mpsc::UnboundedSender<NetCommand>,
) {
    let Some(countdown) = state.ready_countdown.as_ref() else {
        return;
    };
    let last_announced = countdown.last_announced_secs;
    let remaining = countdown.remaining_secs(Instant::now());

    let pb = mpv.snapshot();
    if !pb.paused {
        cancel_ready_countdown(state, mpv, false).await;
        return;
    }

    if !state.connected
        || !state.opts.config.default.auto_play_when_all_ready
        || !state.room.all_users_ready()
        || (pb.filename.is_none() && pb.path.is_none())
    {
        cancel_ready_countdown(state, mpv, true).await;
        return;
    }

    if remaining == 0 {
        state.ready_countdown = None;
        start_playback_after_countdown(state, mpv, net_tx).await;
    } else if remaining < last_announced {
        if let Some(c) = state.ready_countdown.as_mut() {
            c.last_announced_secs = remaining;
        }
        let _ = mpv
            .send_toast(&format!("All users ready — starting in {remaining}..."))
            .await;
        state.ui_dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_countdown_rounds_up_and_expires() {
        let start = Instant::now();
        let cd = ReadyCountdown::start(start, 3);
        assert_eq!(cd.remaining_secs(start), 3);
        assert_eq!(cd.remaining_secs(start + Duration::from_millis(1)), 3);
        assert_eq!(cd.remaining_secs(start + Duration::from_millis(999)), 3);
        assert_eq!(cd.remaining_secs(start + Duration::from_millis(1000)), 2);
        assert_eq!(cd.remaining_secs(start + Duration::from_millis(2500)), 1);
        assert_eq!(cd.remaining_secs(start + Duration::from_millis(3000)), 0);
        assert_eq!(cd.remaining_secs(start + Duration::from_millis(3500)), 0);
    }

    fn test_app_state() -> (AppState, mpsc::UnboundedReceiver<()>) {
        let (watch_tx, watch_rx) = mpsc::unbounded_channel();
        let mut cfg = AppConfig::default();
        cfg.default.media_dirs = Vec::new();
        let opts = RunOptions {
            config: cfg,
            config_path: PathBuf::from("/tmp/syncplay-test-config.toml"),
            profile_name: "public".to_string(),
            host: "127.0.0.1".to_string(),
            port: 8999,
            username: "alice".to_string(),
            room: "lobby".to_string(),
            server_password: None,
            require_tls: false,
            use_ime_bar: false,
            ipc_socket: None,
            media_args: Vec::new(),
            extra_mpv_args: Vec::new(),
            extra_ca_certs: Vec::new(),
        };
        (AppState::new(opts, watch_tx, false), watch_rx)
    }

    #[test]
    fn set_not_ready_resets_state_and_emits_packet() {
        let (mut state, _watch_rx) = test_app_state();
        let (net_tx, mut net_rx) = mpsc::unbounded_channel();
        state.room.is_ready = true;
        state.last_all_users_ready = true;
        state.room.users.insert(
            "alice".to_string(),
            syncplay_proto::room::RoomUser {
                username: "alice".to_string(),
                room: "lobby".to_string(),
                is_ready: Some(true),
                controller: false,
                file: None,
                position: None,
            },
        );

        assert!(set_not_ready(&mut state, &net_tx));
        assert!(!state.room.is_ready);
        assert!(!state.last_all_users_ready);
        assert_eq!(state.room.users["alice"].is_ready, Some(false));

        let cmd = net_rx.try_recv().expect("expected Set.ready packet");
        match cmd {
            NetCommand::Send(msg) => match *msg {
                ClientMessage::Set(set) => {
                    let ready = set.ready.expect("expected ready field");
                    assert_eq!(ready.is_ready, Some(false));
                    assert_eq!(ready.manually_initiated, Some(false));
                }
                other => panic!("unexpected client message: {other:?}"),
            },
            NetCommand::Reconnect => panic!("unexpected reconnect command"),
        }

        // Calling again when already not ready returns false and emits nothing.
        assert!(!set_not_ready(&mut state, &net_tx));
        assert!(net_rx.try_recv().is_err());
    }

    #[test]
    fn playlist_batch_keeps_files_around_active_match() {
        let mut playlist = vec!["ep01.mkv".to_string()];
        let mut names = ["ep02.mkv", "ep01.mkv", "ep03.mkv"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            take_active_file(&playlist[0], &mut names).as_deref(),
            Some("ep01.mkv")
        );
        assert_eq!(
            plan_playlist_append(&mut playlist, None, &names),
            (None, false)
        );
        assert_eq!(playlist, ["ep01.mkv", "ep02.mkv", "ep03.mkv"]);
    }

    #[test]
    fn plan_playlist_append_preserves_loaded_media_and_queues_new_files() {
        // 1. Empty playlist + idle player -> queues at index 0 and switches to new track.
        let mut pl = Vec::new();
        let (idx, switching) = plan_playlist_append(&mut pl, None, &["ep01.mkv".to_string()]);
        assert_eq!(idx, Some(0));
        assert!(switching);
        assert_eq!(pl, vec!["ep01.mkv"]);

        // 2. Empty playlist + already loaded video -> keeps loaded video at 0 and appends new file.
        let mut pl = Vec::new();
        let (idx, switching) = plan_playlist_append(
            &mut pl,
            Some("current.mkv"),
            &["current.mkv".to_string(), "next.mkv".to_string()],
        );
        assert_eq!(idx, Some(0));
        assert!(!switching);
        assert_eq!(pl, vec!["current.mkv", "next.mkv"]);

        // 3. Non-empty playlist -> appends without touching active index or switching.
        let (idx, switching) =
            plan_playlist_append(&mut pl, Some("current.mkv"), &["ep03.mkv".to_string()]);
        assert_eq!(idx, None);
        assert!(!switching);
        assert_eq!(pl, vec!["current.mkv", "next.mkv", "ep03.mkv"]);
    }

    #[test]
    fn prepare_room_state_for_new_track_seeks_to_zero_and_resets_ready() {
        let (mut state, _watch_rx) = test_app_state();
        let (net_tx, mut net_rx) = mpsc::unbounded_channel();
        state.connected = true;
        state.room.is_ready = true;

        prepare_room_state_for_new_track(&mut state, &net_tx);
        assert!(!state.room.is_ready);

        let mut saw_ready_false = false;
        let mut saw_zero_seek = false;
        while let Ok(cmd) = net_rx.try_recv() {
            if let NetCommand::Send(msg) = cmd {
                match *msg {
                    ClientMessage::Set(set) => {
                        if let Some(r) = set.ready {
                            assert_eq!(r.is_ready, Some(false));
                            saw_ready_false = true;
                        }
                    }
                    ClientMessage::State(st) => {
                        let ps = st.playstate.expect("expected playstate");
                        assert_eq!(ps.position, Some(0.0));
                        assert_eq!(ps.paused, Some(true));
                        assert_eq!(ps.do_seek, Some(true));
                        saw_zero_seek = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_ready_false);
        assert!(saw_zero_seek);
    }

    #[test]
    fn prepare_room_state_for_new_track_skips_state_when_disconnected() {
        let (mut state, _watch_rx) = test_app_state();
        let (net_tx, mut net_rx) = mpsc::unbounded_channel();
        state.connected = false;
        state.room.is_ready = true;

        prepare_room_state_for_new_track(&mut state, &net_tx);
        assert!(!state.room.is_ready);

        while let Ok(cmd) = net_rx.try_recv() {
            if let NetCommand::Send(msg) = cmd {
                if matches!(*msg, ClientMessage::State(_)) {
                    panic!("did not expect ClientMessage::State while disconnected");
                }
            }
        }
    }

    #[test]
    fn publish_initial_playlist_respects_active_peers_and_existing_playlist() {
        use syncplay_proto::wire::FileInfo;

        // 1. Empty room -> publishes pending_initial_playlist
        let (mut state, _watch_rx) = test_app_state();
        let (net_tx, mut net_rx) = mpsc::unbounded_channel();
        state.pending_initial_playlist = vec!["ep01.mkv".to_string()];
        publish_initial_playlist_if_room_empty(&mut state, &net_tx);
        assert!(state.pending_initial_playlist.is_empty());
        assert_eq!(state.room.playlist, vec!["ep01.mkv"]);
        assert_eq!(state.room.playlist_index, Some(0));
        let mut msg_count = 0;
        while net_rx.try_recv().is_ok() {
            msg_count += 1;
        }
        assert_eq!(msg_count, 2);

        // 2. Peer already has a file loaded -> discards pending_initial_playlist without publishing
        let (mut state, _watch_rx) = test_app_state();
        let (net_tx, mut net_rx) = mpsc::unbounded_channel();
        state.pending_initial_playlist = vec!["ep01.mkv".to_string()];
        state.room.users.insert(
            "bob".to_string(),
            syncplay_proto::room::RoomUser {
                username: "bob".to_string(),
                room: "lobby".to_string(),
                is_ready: Some(true),
                controller: false,
                file: Some(FileInfo {
                    name: Some("ep01.mkv".to_string()),
                    duration: Some(1400.0),
                    size: None,
                }),
                position: Some(700.0),
            },
        );
        publish_initial_playlist_if_room_empty(&mut state, &net_tx);
        assert!(state.pending_initial_playlist.is_empty());
        assert!(state.room.playlist.is_empty());
        assert_eq!(state.room.playlist_index, None);
        assert!(net_rx.try_recv().is_err());

        // 3. Playlist already populated -> discards pending_initial_playlist without overwriting
        let (mut state, _watch_rx) = test_app_state();
        let (net_tx, mut net_rx) = mpsc::unbounded_channel();
        state.pending_initial_playlist = vec!["other.mkv".to_string()];
        state.room.playlist = vec!["existing.mkv".to_string()];
        state.room.playlist_index = Some(0);
        publish_initial_playlist_if_room_empty(&mut state, &net_tx);
        assert!(state.pending_initial_playlist.is_empty());
        assert_eq!(state.room.playlist, vec!["existing.mkv"]);
        assert!(net_rx.try_recv().is_err());
    }

    #[test]
    fn playlist_index_after_move_tracks_active_item() {
        assert_eq!(playlist_index_after_move(Some(1), 1, 3), Some(3));
        assert_eq!(playlist_index_after_move(Some(2), 1, 3), Some(1));
        assert_eq!(playlist_index_after_move(Some(3), 1, 3), Some(2));
        assert_eq!(playlist_index_after_move(Some(0), 1, 3), Some(0));
        assert_eq!(playlist_index_after_move(Some(1), 3, 1), Some(2));
        assert_eq!(playlist_index_after_move(Some(3), 3, 1), Some(1));
        assert_eq!(playlist_index_after_move(None, 0, 2), None);
    }

    #[test]
    fn playlist_index_after_remove_shifts_and_detects_active_removal() {
        assert_eq!(playlist_index_after_remove(Some(2), 0, 2), (Some(1), false));
        assert_eq!(playlist_index_after_remove(Some(0), 2, 2), (Some(0), false));
        assert_eq!(playlist_index_after_remove(Some(1), 1, 2), (Some(1), true));
        assert_eq!(playlist_index_after_remove(Some(2), 2, 2), (Some(1), true));
        assert_eq!(playlist_index_after_remove(Some(0), 0, 0), (None, true));
        assert_eq!(playlist_index_after_remove(None, 0, 2), (None, false));
    }

    #[test]
    fn can_control_room_enforces_operator_in_controlled_rooms() {
        let (mut state, _watch_rx) = test_app_state();
        state.room.room_name = "lobby".to_string();
        state.room.is_operator = false;
        assert!(can_control_room(&state));

        state.room.room_name = "+anime".to_string();
        assert!(!can_control_room(&state));

        state.room.is_operator = true;
        assert!(can_control_room(&state));
    }

    #[test]
    fn should_emit_playlist_index_on_remove_handles_active_zero_removal() {
        // Removing active track at index 0 shifts index 1 -> 0 so old_idx == new_idx == Some(0).
        assert!(should_emit_playlist_index_on_remove(Some(0), Some(0), true));
        // Removing non-active track after active index keeps index unchanged and does not emit.
        assert!(!should_emit_playlist_index_on_remove(
            Some(0),
            Some(0),
            false
        ));
        // Removing earlier track shifts active index and emits.
        assert!(should_emit_playlist_index_on_remove(
            Some(1),
            Some(0),
            false
        ));
    }

    #[test]
    fn schedule_playlist_update_load_defers_and_clears_when_loaded_or_empty() {
        let (mut state, _watch_rx) = test_app_state();
        let now = Instant::now();
        state.room.playlist = vec!["ep01.mkv".to_string(), "ep02.mkv".to_string()];

        // Not yet loaded -> defers load until PLAYLIST_UPDATE_LOAD_DELAY.
        schedule_playlist_update_load(&mut state, Some(1), false, now);
        assert_eq!(
            state.pending_playlist_load,
            Some(now + PLAYLIST_UPDATE_LOAD_DELAY)
        );

        // Already loaded or loading -> cancels deferred load and records active item.
        schedule_playlist_update_load(&mut state, Some(0), true, now);
        assert!(state.pending_playlist_load.is_none());
        assert_eq!(state.last_loaded_playlist_item.as_deref(), Some("ep01.mkv"));

        // Empty playlist with None active_index clears any pending load.
        state.pending_playlist_load = Some(now + PLAYLIST_UPDATE_LOAD_DELAY);
        state.room.playlist.clear();
        schedule_playlist_update_load(&mut state, None, false, now);
        assert!(state.pending_playlist_load.is_none());
    }

    #[test]
    fn canonical_media_name_preserves_http_urls_and_sanitizes_local_paths() {
        assert_eq!(
            canonical_media_name(Some("https://example.com/anime/ep01.mkv"), Some("ep01.mkv"),)
                .as_deref(),
            Some("https://example.com/anime/ep01.mkv")
        );
        assert_eq!(
            canonical_media_name(Some("/dir/ep01.mkv"), Some("ep01.mkv")).as_deref(),
            Some("ep01.mkv")
        );
        assert_eq!(
            canonical_media_name(Some("/dir/ep02.mkv"), None).as_deref(),
            Some("ep02.mkv")
        );
        assert_eq!(canonical_media_name(None, None), None);
    }
}
