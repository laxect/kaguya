use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::ServerConfig;
use serde_json::{json, Value};
use syncplay_mpv::mpv_ipc::{resolve_lua_script_path, MpvEvent, MpvIpc};
use syncplay_proto::privacy::{encode_file_info, LocalMediaFile, PrivacyMode};
use syncplay_proto::room::{RoomEvent, RoomState};
use syncplay_proto::sync_engine::{SyncAction, SyncConfig, SyncEngine};
use syncplay_proto::transport::{connect_and_handshake, ConnectConfig, ProtoError};
use syncplay_proto::wire::{
    md5_password_hex, ChatBroadcast, ClientMessage, ControllerAuth, ErrorPacket, FileInfo,
    FileSize, HelloFeatures, HelloServer, IgnoringOnTheFly, ListResponse, ListedUser,
    NewControlledRoom, PingInfo, PlayState, PlaylistChange, PlaylistIndex, ReadyState, RoomRef,
    ServerMessage, SetPacket, StatePacket, TlsPacket,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};
use tokio::process::Command;
use tokio_rustls::TlsAcceptor;

async fn read_plain_line(stream: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut b = [0u8; 1];
    loop {
        let n = stream.read(&mut b).await.unwrap();
        assert!(n > 0, "unexpected EOF before STARTTLS");
        bytes.push(b[0]);
        if b[0] == b'\n' {
            break;
        }
    }
    String::from_utf8(bytes).unwrap()
}

fn make_localhost_cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let certified = generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = certified.cert.der().clone();
    let key_der =
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));
    (cert_der, key_der)
}

#[allow(deprecated)]
#[tokio::test]
async fn mock_syncplay_starttls_full_lifecycle() {
    let (cert_der, key_der) = make_localhost_cert();
    let cert_for_client = cert_der.clone();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server_task = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();

        // 1. STARTTLS negotiation
        let tls_req = read_plain_line(&mut tcp).await;
        let parsed: ClientMessage = serde_json::from_str(tls_req.trim()).unwrap();
        assert_eq!(parsed, ClientMessage::start_tls());

        let tls_ok = serde_json::to_string(&ServerMessage::Tls(TlsPacket {
            start_tls: "true".to_string(),
        }))
        .unwrap()
            + "\r\n";
        tcp.write_all(tls_ok.as_bytes()).await.unwrap();
        tcp.flush().await.unwrap();

        let tls_stream = acceptor.accept(tcp).await.unwrap();
        let (r, mut w) = tokio::io::split(tls_stream);
        let mut lines = BufReader::new(r).lines();

        // 2. Hello
        let hello_line = lines.next_line().await.unwrap().unwrap();
        let ClientMessage::Hello(hello) = serde_json::from_str(&hello_line).unwrap() else {
            panic!("expected Hello, got {hello_line}");
        };
        assert_eq!(hello.username, "alice");
        assert_eq!(
            hello.password.as_deref(),
            Some(md5_password_hex("pass123").as_str())
        );
        assert_eq!(hello.room.name, "anime-night");
        assert_eq!(hello.features.managed_rooms, Some(true));

        // Simulate real Syncplay server broadcasting Set.ready before HelloServer
        let pre_hello_ready =
            r#"{"Set":{"ready":{"username":"alice","isReady":null,"manuallyInitiated":false}}}"#
                .to_string()
                + "\r\n";
        w.write_all(pre_hello_ready.as_bytes()).await.unwrap();

        let server_hello = ServerMessage::Hello(HelloServer {
            username: "alice".to_string(),
            room: RoomRef {
                name: "anime-night".to_string(),
                password: None,
            },
            version: Some("1.7.6".to_string()),
            realversion: Some("1.7.6".to_string()),
            motd: Some("Welcome to mock Syncplay!".to_string()),
            features: Some(HelloFeatures {
                max_chat_message_length: Some(150),
                ..HelloFeatures::client_defaults()
            }),
        });
        w.write_all((serde_json::to_string(&server_hello).unwrap() + "\r\n").as_bytes())
            .await
            .unwrap();
        w.flush().await.unwrap();

        // 3. List request
        let list_line = lines.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<ClientMessage>(&list_line).unwrap(),
            ClientMessage::list_request()
        );

        let mut list = ListResponse::new();
        let mut room_users = BTreeMap::new();
        room_users.insert(
            "alice".to_string(),
            ListedUser {
                is_ready: Some(false),
                controller: Some(false),
                ..Default::default()
            },
        );
        room_users.insert(
            "bob".to_string(),
            ListedUser {
                is_ready: Some(true),
                controller: Some(false),
                file: Some(FileInfo {
                    name: Some("ep01.mkv".to_string()),
                    duration: Some(1440.0),
                    size: Some(FileSize::Hashed("deadbeef1234".to_string())),
                }),
                ..Default::default()
            },
        );
        list.insert("anime-night".to_string(), room_users);
        w.write_all(
            (serde_json::to_string(&ServerMessage::List(list)).unwrap() + "\r\n").as_bytes(),
        )
        .await
        .unwrap();
        w.flush().await.unwrap();

        // 4. Process Chat, Ready, Playlist, ControlledRoom, ControllerAuth, and State
        let mut forced_sent = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let msg: ClientMessage = serde_json::from_str(&line).unwrap();
            match msg {
                ClientMessage::Chat(text) => {
                    assert_eq!(text, "同期再生テスト");
                    let broadcast = ServerMessage::Chat(ChatBroadcast {
                        username: "alice".to_string(),
                        message: text,
                    });
                    w.write_all((serde_json::to_string(&broadcast).unwrap() + "\r\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                }
                ClientMessage::Set(set) => {
                    if let Some(ready) = set.ready {
                        let b = ServerMessage::Set(Box::new(SetPacket {
                            ready: Some(ReadyState {
                                username: Some("alice".to_string()),
                                is_ready: ready.is_ready,
                                manually_initiated: ready.manually_initiated,
                                set_by: Some("alice".to_string()),
                            }),
                            ..Default::default()
                        }));
                        w.write_all((serde_json::to_string(&b).unwrap() + "\r\n").as_bytes())
                            .await
                            .unwrap();
                    } else if let Some(pc) = set.playlist_change {
                        let b = ServerMessage::Set(Box::new(SetPacket {
                            playlist_change: Some(PlaylistChange {
                                user: Some("alice".to_string()),
                                files: pc.files,
                            }),
                            ..Default::default()
                        }));
                        w.write_all((serde_json::to_string(&b).unwrap() + "\r\n").as_bytes())
                            .await
                            .unwrap();
                    } else if let Some(pi) = set.playlist_index {
                        let b = ServerMessage::Set(Box::new(SetPacket {
                            playlist_index: Some(PlaylistIndex {
                                user: Some("alice".to_string()),
                                index: pi.index,
                            }),
                            ..Default::default()
                        }));
                        w.write_all((serde_json::to_string(&b).unwrap() + "\r\n").as_bytes())
                            .await
                            .unwrap();
                    } else if let Some(ncr) = set.new_controlled_room {
                        let b = ServerMessage::Set(Box::new(SetPacket {
                            new_controlled_room: Some(NewControlledRoom {
                                room_name: ncr.room_name,
                                password: Some("generated-op-pass".to_string()),
                            }),
                            ..Default::default()
                        }));
                        w.write_all((serde_json::to_string(&b).unwrap() + "\r\n").as_bytes())
                            .await
                            .unwrap();
                    } else if let Some(auth) = set.controller_auth {
                        let ok = auth.password.as_deref() == Some("generated-op-pass");
                        let b = ServerMessage::Set(Box::new(SetPacket {
                            controller_auth: Some(ControllerAuth {
                                user: Some("alice".to_string()),
                                room: auth.room,
                                password: None,
                                success: Some(ok),
                            }),
                            ..Default::default()
                        }));
                        w.write_all((serde_json::to_string(&b).unwrap() + "\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    w.flush().await.unwrap();
                }
                ClientMessage::State(st) => {
                    if !forced_sent {
                        forced_sent = true;
                        let server_state = ServerMessage::State(StatePacket {
                            ping: Some(PingInfo {
                                latency_calculation: Some(1234.5),
                                client_latency_calculation: st
                                    .ping
                                    .as_ref()
                                    .and_then(|p| p.client_latency_calculation),
                                server_rtt: Some(0.02),
                                ..Default::default()
                            }),
                            playstate: Some(PlayState {
                                position: Some(42.0),
                                paused: Some(false),
                                do_seek: Some(true),
                                set_by: Some("bob".to_string()),
                            }),
                            ignoring_on_the_fly: Some(IgnoringOnTheFly {
                                client: None,
                                server: Some(5),
                            }),
                        });
                        w.write_all(
                            (serde_json::to_string(&server_state).unwrap() + "\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                        w.flush().await.unwrap();
                    } else if st.ignoring_on_the_fly.as_ref().and_then(|i| i.server) == Some(5) {
                        break;
                    }
                }
                _ => {}
            }
        }
    });

    let cfg = ConnectConfig {
        host: "localhost".to_string(),
        port,
        username: "alice".to_string(),
        room: "anime-night".to_string(),
        server_password: Some("pass123".to_string()),
        require_tls: true,
        extra_ca_certs: vec![cert_for_client],
    };

    let (mut conn, hello) = connect_and_handshake(&cfg).await.unwrap();
    assert!(conn.tls_active);
    assert_eq!(hello.motd.as_deref(), Some("Welcome to mock Syncplay!"));

    let mut room = RoomState::new(hello.username.clone(), hello.room.name.clone(), true);
    let _ = room.apply_hello(&hello);

    // Receive buffered pre-Hello Set and initial List
    let mut got_pre_hello_set = false;
    loop {
        match conn.recv().await.unwrap().unwrap() {
            ServerMessage::Set(s) => {
                let _ = room.apply_set(&s);
                got_pre_hello_set = true;
            }
            ServerMessage::List(l) => {
                room.apply_list(&l);
                break;
            }
            other => panic!("expected buffered Set or List, got {other:?}"),
        }
    }
    assert!(got_pre_hello_set);
    assert_eq!(room.users.len(), 2);

    // Send file metadata, ready, chat, playlist, controlled room, auth, and state
    let local_file = LocalMediaFile {
        name: "ep01.mkv".to_string(),
        duration: 1440.0,
        size: 1024,
    };
    conn.send(&ClientMessage::set(SetPacket {
        file: Some(encode_file_info(
            &local_file,
            PrivacyMode::SendRaw,
            PrivacyMode::SendHashed,
        )),
        ..Default::default()
    }))
    .await
    .unwrap();

    conn.send(&ClientMessage::set(SetPacket {
        ready: Some(ReadyState {
            is_ready: Some(true),
            manually_initiated: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await
    .unwrap();

    conn.send(&ClientMessage::Chat("同期再生テスト".to_string()))
        .await
        .unwrap();

    conn.send(&ClientMessage::set(SetPacket {
        playlist_change: Some(PlaylistChange {
            user: None,
            files: vec!["ep01.mkv".to_string(), "ep02.mkv".to_string()],
        }),
        ..Default::default()
    }))
    .await
    .unwrap();

    conn.send(&ClientMessage::set(SetPacket {
        playlist_index: Some(PlaylistIndex {
            user: None,
            index: Some(1),
        }),
        ..Default::default()
    }))
    .await
    .unwrap();

    conn.send(&ClientMessage::set(SetPacket {
        new_controlled_room: Some(NewControlledRoom {
            room_name: "+oproom".to_string(),
            password: Some(String::new()),
        }),
        ..Default::default()
    }))
    .await
    .unwrap();

    conn.send(&ClientMessage::set(SetPacket {
        controller_auth: Some(ControllerAuth {
            room: Some("+oproom".to_string()),
            password: Some("generated-op-pass".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await
    .unwrap();

    let mut engine = SyncEngine::new(SyncConfig::default());
    let local_state = engine.on_local_change(10.0, true, false, 100.0);
    conn.send(&ClientMessage::State(local_state)).await.unwrap();

    let mut saw_chat = false;
    let mut saw_forced_seek = false;

    for _ in 0..10 {
        let Some(msg) = conn.recv().await.unwrap() else {
            break;
        };
        match msg {
            ServerMessage::Chat(c) => {
                if let RoomEvent::Chat { message, .. } = room.apply_chat(&c) {
                    assert_eq!(message, "同期再生テスト");
                    saw_chat = true;
                }
            }
            ServerMessage::Set(set) => {
                let _ = room.apply_set(&set);
            }
            ServerMessage::State(st) => {
                let (actions, reply) = engine.on_server_state(&st, 10.0, true, 100.1);
                assert!(actions.contains(&SyncAction::SetPaused(false)));
                assert!(actions.iter().any(|a| matches!(a, SyncAction::HardSeek(_))));
                saw_forced_seek = true;
                conn.send(&ClientMessage::State(reply)).await.unwrap();
                break;
            }
            _ => {}
        }
    }

    assert!(saw_chat);
    assert!(saw_forced_seek);
    assert!(room.is_ready);
    assert!(room.is_operator);
    assert_eq!(room.room_name, "+oproom");
    assert_eq!(room.playlist, vec!["ep01.mkv", "ep02.mkv"]);
    assert_eq!(room.playlist_index, Some(1));

    server_task.await.unwrap();
}

#[tokio::test]
async fn require_tls_aborts_when_server_refuses_starttls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let _ = read_plain_line(&mut tcp).await;
        let reply = serde_json::to_string(&ServerMessage::Error(ErrorPacket {
            message: "TLS not supported".to_string(),
        }))
        .unwrap()
            + "\r\n";
        tcp.write_all(reply.as_bytes()).await.unwrap();
    });

    let cfg = ConnectConfig {
        host: "127.0.0.1".to_string(),
        port,
        username: "alice".to_string(),
        room: "lobby".to_string(),
        server_password: None,
        require_tls: true,
        extra_ca_certs: Vec::new(),
    };

    let res = connect_and_handshake(&cfg).await;
    assert!(matches!(res, Err(ProtoError::TlsRequired)));
    server.await.unwrap();
}

#[tokio::test]
async fn headless_mpv_lua_ipc_roundtrip() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("syncplay_mpv_headless_{nonce}"));
    let home = base.join("home");
    let runtime = base.join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    let sock_path = runtime.join("mpv.sock");

    let lua_path: PathBuf = resolve_lua_script_path().unwrap();

    let mut child = Command::new("mpv")
        .arg("--no-config")
        .arg("--vo=null")
        .arg("--ao=null")
        .arg("--idle=yes")
        .arg(format!("--input-ipc-server={}", sock_path.display()))
        .arg(format!("--script={}", lua_path.display()))
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &runtime)
        .kill_on_drop(true)
        .spawn()
        .expect("mpv must be available in PATH for headless IPC test");

    // Wait up to 5s for mpv IPC socket
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(&sock_path).await {
            stream = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stream = stream.expect("timed out waiting for headless mpv IPC socket");
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();

    let observe = serde_json::to_string(&json!({
        "command": ["observe_property", 1, "user-data/syncplay/req"]
    }))
    .unwrap()
        + "\n";
    w.write_all(observe.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    // Wait until syncplay_ui.lua has finished loading and emitted ui_ready.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut script_ready = false;
    while tokio::time::Instant::now() < ready_deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(3), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("event").and_then(Value::as_str) == Some("property-change")
                && val.get("name").and_then(Value::as_str) == Some("user-data/syncplay/req")
                && val
                    .get("data")
                    .and_then(|d| d.get("cmd"))
                    .and_then(Value::as_str)
                    == Some("ui_ready")
            {
                script_ready = true;
                break;
            }
        }
    }
    assert!(script_ready, "syncplay_ui.lua did not emit ui_ready");

    // Push full state including danmaku config and Japanese chat feed item
    let state_payload = serde_json::to_string(&json!({
        "connected": true,
        "reconnecting": false,
        "tls_active": true,
        "room": "anime-night",
        "is_controlled_room": false,
        "is_operator": false,
        "username": "alice",
        "profile": "public",
        "privacy_mode": "SendRaw",
        "is_ready": false,
        "slowdown_active": false,
        "show_hud_on_start": true,
        "autohide_hud_on_play": true,
        "chat_fade_seconds": 10,
        "chat_max_visible": 8,
        "use_ime_bar_for_chat": false,
        "danmaku_chat": true,
        "danmaku_duration_secs": 8.0,
        "danmaku_font_size": 28,
        "danmaku_lanes": 10,
        "chat_shortcut": "Super+c",
        "chat_shortcut_mpv": "Meta+c",
        "ime_available": false,
        "config_revision": 0,
        "ready_countdown_secs": null,
        "users": [{"username": "alice", "is_ready": false, "controller": false, "file_name": "ep01.mkv", "match_status": "match"}],
        "playlist": [{"name": "ep01.mkv", "available": true}],
        "playlist_index": 0,
        "feed": [{"id": 1, "kind": "chat", "sender": "alice", "text": "同期再生テスト", "timestamp": "22:15", "age_secs": 0}],
        "profiles": ["public"]
    }))
    .unwrap();

    let push_state = serde_json::to_string(&json!({
        "command": ["script-message-to", "syncplay_ui", "state", state_payload]
    }))
    .unwrap()
        + "\n";
    w.write_all(push_state.as_bytes()).await.unwrap();

    let announce_uosc = serde_json::to_string(&json!({
        "command": ["script-message", "uosc-version", "5.13.0"]
    }))
    .unwrap()
        + "\n";
    w.write_all(announce_uosc.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    for (target, event_json, expected_cmd) in [
        (
            "uosc-menu-event",
            "{\"type\":\"activate\",\"value\":{\"op\":\"toggle_ready\"}}",
            "toggle_ready",
        ),
        (
            "uosc-playlist-event",
            "{\"type\":\"activate\",\"value\":{\"op\":\"select\",\"index\":0}}",
            "playlist_select",
        ),
        (
            "uosc-menu-event",
            "{\"type\":\"activate\",\"value\":{\"op\":\"open_config\"}}",
            "open_config",
        ),
    ] {
        send_ipc_json(
            &mut w,
            json!({
                "command": ["script-message-to", "syncplay_ui", target, event_json]
            }),
        )
        .await
        .unwrap();
        wait_for_ui_req(&mut lines, expected_cmd).await;
    }

    // Dynamically update chat_shortcut_mpv and verify mpv rebinds syncplay-chat-global.
    let updated_state_payload = serde_json::to_string(&json!({
        "connected": true,
        "reconnecting": false,
        "tls_active": true,
        "room": "anime-night",
        "is_controlled_room": false,
        "is_operator": false,
        "username": "alice",
        "profile": "public",
        "privacy_mode": "SendRaw",
        "is_ready": false,
        "slowdown_active": false,
        "show_hud_on_start": true,
        "autohide_hud_on_play": true,
        "chat_fade_seconds": 10,
        "chat_max_visible": 8,
        "use_ime_bar_for_chat": false,
        "danmaku_chat": true,
        "danmaku_duration_secs": 8.0,
        "danmaku_font_size": 28,
        "danmaku_lanes": 10,
        "chat_shortcut": "Ctrl+Alt+t",
        "chat_shortcut_mpv": "Ctrl+Alt+t",
        "ime_available": false,
        "config_revision": 1,
        "ready_countdown_secs": null,
        "users": [],
        "playlist": [],
        "playlist_index": null,
        "feed": [],
        "profiles": ["public"]
    }))
    .unwrap();
    send_ipc_json(
        &mut w,
        json!({
            "command": ["script-message-to", "syncplay_ui", "state", updated_state_payload]
        }),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    send_ipc_json(
        &mut w,
        json!({
            "command": ["get_property", "input-bindings"],
            "request_id": 99
        }),
    )
    .await
    .unwrap();

    let mut found_dynamic_binding = false;
    let bind_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < bind_deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("request_id").and_then(Value::as_u64) == Some(99) {
                if let Some(bindings) = val.get("data").and_then(Value::as_array) {
                    found_dynamic_binding = bindings.iter().any(|b| {
                        b.get("key")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k.eq_ignore_ascii_case("Ctrl+Alt+t"))
                            && b.get("cmd")
                                .and_then(Value::as_str)
                                .is_some_and(|c| c.contains("syncplay-chat-global"))
                    });
                }
                break;
            }
        }
    }
    assert!(
        found_dynamic_binding,
        "expected syncplay-chat-global to be dynamically bound to Ctrl+Alt+t"
    );

    let quit = serde_json::to_string(&json!({ "command": ["quit"] })).unwrap() + "\n";
    let _ = w.write_all(quit.as_bytes()).await;
    let _ = w.flush().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = std::fs::remove_dir_all(&base);
}

async fn send_ipc_json(
    w: &mut tokio::net::unix::OwnedWriteHalf,
    payload: Value,
) -> std::io::Result<()> {
    let line = serde_json::to_string(&payload).unwrap() + "\n";
    w.write_all(line.as_bytes()).await?;
    w.flush().await
}

async fn wait_for_ui_req(
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    expected_cmd: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("event").and_then(Value::as_str) == Some("property-change")
                && val.get("name").and_then(Value::as_str) == Some("user-data/syncplay/req")
                && val
                    .get("data")
                    .and_then(|d| d.get("cmd"))
                    .and_then(Value::as_str)
                    == Some(expected_cmd)
            {
                return;
            }
        }
    }
    panic!("did not observe {expected_cmd} on user-data/syncplay/req");
}

async fn wait_for_hud_visible(
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    expected: bool,
    step: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(3), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("event").and_then(Value::as_str) == Some("property-change")
                && val.get("name").and_then(Value::as_str) == Some("user-data/syncplay/hud-visible")
                && val.get("data").and_then(Value::as_bool) == Some(expected)
            {
                return;
            }
        }
    }
    panic!("timed out waiting for user-data/syncplay/hud-visible == {expected} ({step})");
}

#[tokio::test]
async fn headless_mpv_hud_autohides_while_playing() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("syncplay_mpv_autohide_{nonce}"));
    let home = base.join("home");
    let runtime = base.join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    let sock_path = runtime.join("mpv.sock");

    let lua_path: PathBuf = resolve_lua_script_path().unwrap();

    let mut child = Command::new("mpv")
        .arg("--no-config")
        .arg("--vo=null")
        .arg("--ao=null")
        .arg("--idle=yes")
        .arg("--keep-open=yes")
        .arg(format!("--input-ipc-server={}", sock_path.display()))
        .arg(format!("--script={}", lua_path.display()))
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &runtime)
        .kill_on_drop(true)
        .spawn()
        .expect("mpv must be available in PATH for headless IPC test");

    let mut stream = None;
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(&sock_path).await {
            stream = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stream = stream.expect("timed out waiting for headless mpv IPC socket");
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();

    send_ipc_json(
        &mut w,
        json!({ "command": ["observe_property", 1, "user-data/syncplay/req"] }),
    )
    .await
    .unwrap();
    send_ipc_json(
        &mut w,
        json!({ "command": ["observe_property", 2, "user-data/syncplay/hud-visible"] }),
    )
    .await
    .unwrap();

    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut script_ready = false;
    while tokio::time::Instant::now() < ready_deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(3), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("event").and_then(Value::as_str) == Some("property-change")
                && val.get("name").and_then(Value::as_str) == Some("user-data/syncplay/req")
                && val
                    .get("data")
                    .and_then(|d| d.get("cmd"))
                    .and_then(Value::as_str)
                    == Some("ui_ready")
            {
                script_ready = true;
                break;
            }
        }
    }
    assert!(script_ready, "syncplay_ui.lua did not emit ui_ready");

    let state_payload = serde_json::to_string(&json!({
        "connected": true,
        "reconnecting": false,
        "tls_active": true,
        "room": "anime-night",
        "is_controlled_room": false,
        "is_operator": false,
        "username": "alice",
        "profile": "public",
        "privacy_mode": "SendRaw",
        "is_ready": false,
        "slowdown_active": false,
        "show_hud_on_start": true,
        "autohide_hud_on_play": true,
        "chat_fade_seconds": 10,
        "chat_max_visible": 8,
        "use_ime_bar_for_chat": false,
        "danmaku_chat": true,
        "danmaku_duration_secs": 8.0,
        "danmaku_font_size": 28,
        "danmaku_lanes": 10,
        "chat_shortcut": "Super+c",
        "chat_shortcut_mpv": "Meta+c",
        "ime_available": false,
        "config_revision": 0,
        "ready_countdown_secs": 3,
        "users": [{"username": "alice", "is_ready": false, "controller": false, "file_name": "ep01.mkv", "match_status": "match"}],
        "playlist": [],
        "playlist_index": null,
        "feed": [],
        "profiles": ["public"]
    }))
    .unwrap();

    send_ipc_json(
        &mut w,
        json!({ "command": ["script-message-to", "syncplay_ui", "state", state_payload] }),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. HUD is visible while idle.
    send_ipc_json(
        &mut w,
        json!({
            "command": ["get_property", "user-data/syncplay/hud-visible"],
            "request_id": 100
        }),
    )
    .await
    .unwrap();
    let mut initial_visible = None;
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < init_deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("request_id").and_then(Value::as_u64) == Some(100) {
                initial_visible = val.get("data").and_then(Value::as_bool);
                break;
            }
        }
    }
    assert_eq!(
        initial_visible,
        Some(true),
        "HUD should be visible while idle"
    );

    // 2. Loading synthetic video causes HUD to autohide while playing.
    send_ipc_json(
        &mut w,
        json!({ "command": ["loadfile", "av://lavfi:color=c=black:s=64x64:d=10"] }),
    )
    .await
    .unwrap();
    wait_for_hud_visible(&mut lines, false, "while playing").await;

    // 3. Pausing shows the HUD again.
    send_ipc_json(
        &mut w,
        json!({ "command": ["set_property", "pause", true] }),
    )
    .await
    .unwrap();
    wait_for_hud_visible(&mut lines, true, "when paused").await;

    // 4. Resuming playback autohides the HUD again.
    send_ipc_json(
        &mut w,
        json!({ "command": ["set_property", "pause", false] }),
    )
    .await
    .unwrap();
    wait_for_hud_visible(&mut lines, false, "when resumed").await;

    // 5. Pressing Alt+s (syncplay-cycle-hud) reveals the HUD while playing.
    send_ipc_json(
        &mut w,
        json!({ "command": ["script-binding", "syncplay-cycle-hud"] }),
    )
    .await
    .unwrap();
    wait_for_hud_visible(&mut lines, true, "after Alt+s reveal").await;

    // 6. Disabling autohide keeps HUD visible across pause/unpause.
    send_ipc_json(
        &mut w,
        json!({
            "command": [
                "script-message-to",
                "syncplay_ui",
                "uosc-menu-event",
                "{\"type\":\"activate\",\"value\":{\"op\":\"toggle_hud_autohide\"}}"
            ]
        }),
    )
    .await
    .unwrap();
    send_ipc_json(
        &mut w,
        json!({ "command": ["set_property", "pause", true] }),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    send_ipc_json(
        &mut w,
        json!({ "command": ["set_property", "pause", false] }),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    send_ipc_json(
        &mut w,
        json!({
            "command": ["get_property", "user-data/syncplay/hud-visible"],
            "request_id": 200
        }),
    )
    .await
    .unwrap();
    let mut after_disable_visible = None;
    let disable_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < disable_deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("request_id").and_then(Value::as_u64) == Some(200) {
                after_disable_visible = val.get("data").and_then(Value::as_bool);
                break;
            }
        }
    }
    assert_eq!(
        after_disable_visible,
        Some(true),
        "HUD should remain visible when autohide is disabled"
    );

    // 7. Live config update (config_revision: 1, autohide_hud_on_play: true) re-enables autohide.
    let updated_state_payload = serde_json::to_string(&json!({
        "connected": true,
        "reconnecting": false,
        "tls_active": true,
        "room": "anime-night",
        "is_controlled_room": false,
        "is_operator": false,
        "username": "alice",
        "profile": "public",
        "privacy_mode": "SendRaw",
        "is_ready": false,
        "slowdown_active": false,
        "show_hud_on_start": true,
        "autohide_hud_on_play": true,
        "chat_fade_seconds": 10,
        "chat_max_visible": 8,
        "use_ime_bar_for_chat": false,
        "danmaku_chat": true,
        "danmaku_duration_secs": 8.0,
        "danmaku_font_size": 28,
        "danmaku_lanes": 10,
        "chat_shortcut": "Super+c",
        "chat_shortcut_mpv": "Meta+c",
        "ime_available": false,
        "config_revision": 1,
        "ready_countdown_secs": null,
        "users": [{"username": "alice", "is_ready": false, "controller": false, "file_name": "ep01.mkv", "match_status": "match"}],
        "playlist": [],
        "playlist_index": null,
        "feed": [],
        "profiles": ["public"]
    }))
    .unwrap();
    send_ipc_json(
        &mut w,
        json!({ "command": ["script-message-to", "syncplay_ui", "state", updated_state_payload] }),
    )
    .await
    .unwrap();
    wait_for_hud_visible(&mut lines, false, "after live config reload").await;

    let _ = send_ipc_json(&mut w, json!({ "command": ["quit"] })).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn headless_mpv_stays_paused_on_initial_and_loaded_file() {
    let extra_args = vec![
        "--no-config".to_string(),
        "--vo=null".to_string(),
        "--ao=null".to_string(),
        "--force-window=no".to_string(),
    ];
    let (mut mpv, mut rx) = MpvIpc::spawn_and_connect(
        &["av://lavfi:color=c=black:s=64x64:d=10".to_string()],
        &extra_args,
    )
    .await
    .expect("spawn_and_connect with headless mpv failed");

    let initial_loaded = tokio::time::timeout(Duration::from_secs(5), async {
        if mpv.snapshot().filename.is_some() {
            return true;
        }
        while let Some(ev) = rx.recv().await {
            if matches!(ev, MpvEvent::FileLoaded { .. })
                || (matches!(ev, MpvEvent::MetadataUpdated) && mpv.snapshot().filename.is_some())
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(initial_loaded, "initial file was not observed on mpv IPC");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        mpv.snapshot().paused,
        "initial loaded file must remain paused"
    );

    // Unpause, then load a new file and confirm it resets to paused.
    mpv.set_pause(false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!mpv.snapshot().paused);

    mpv.load_file("av://lavfi:color=c=black:s=64x64:d=5")
        .await
        .unwrap();
    let second_loaded = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if matches!(ev, MpvEvent::FileLoaded { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(second_loaded, "did not observe second FileLoaded event");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        mpv.snapshot().paused,
        "newly loaded file must stay paused instead of auto-playing"
    );

    mpv.shutdown().await;
}

#[tokio::test]
async fn headless_mpv_user_seek_reports_post_seek_position() {
    let extra_args = vec![
        "--no-config".to_string(),
        "--vo=null".to_string(),
        "--ao=null".to_string(),
        "--force-window=no".to_string(),
    ];
    let (mut mpv, mut rx) = MpvIpc::spawn_and_connect(
        &["av://lavfi:color=c=black:s=64x64:d=60".to_string()],
        &extra_args,
    )
    .await
    .expect("spawn_and_connect with headless mpv failed");

    let initial_loaded = tokio::time::timeout(Duration::from_secs(5), async {
        if mpv.snapshot().filename.is_some() {
            return true;
        }
        while let Some(ev) = rx.recv().await {
            if matches!(ev, MpvEvent::FileLoaded { .. })
                || (matches!(ev, MpvEvent::MetadataUpdated) && mpv.snapshot().filename.is_some())
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(initial_loaded, "initial file was not observed on mpv IPC");
    tokio::time::sleep(Duration::from_millis(120)).await;
    while rx.try_recv().is_ok() {}

    // 1. User seek forward while paused reports post-seek timestamp (~10s).
    mpv.send_command(json!(["seek", 10.0, "absolute"]))
        .await
        .unwrap();
    let paused_seek = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if let MpvEvent::UserSeek(pos) = ev {
                return Some(pos);
            }
        }
        None
    })
    .await
    .unwrap_or(None);
    let paused_pos = paused_seek.expect("did not observe UserSeek while paused");
    assert!(
        (9.0..=11.0).contains(&paused_pos),
        "expected paused UserSeek near 10.0, got {paused_pos}"
    );

    // 2. User seek forward while playing reports post-seek timestamp (~25s).
    mpv.set_pause(false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    while rx.try_recv().is_ok() {}

    mpv.send_command(json!(["seek", 25.0, "absolute"]))
        .await
        .unwrap();
    let playing_seek = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if let MpvEvent::UserSeek(pos) = ev {
                return Some(pos);
            }
        }
        None
    })
    .await
    .unwrap_or(None);
    let playing_pos = playing_seek.expect("did not observe UserSeek while playing");
    assert!(
        (24.0..=26.5).contains(&playing_pos),
        "expected playing UserSeek near 25.0, got {playing_pos}"
    );

    // 3. Daemon seek_absolute is suppressed, and a subsequent user seek still reports (~48s).
    mpv.seek_absolute(35.0).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Ok(ev) = rx.try_recv() {
        assert!(
            !matches!(ev, MpvEvent::UserSeek(_)),
            "daemon seek_absolute must not emit UserSeek: {ev:?}"
        );
    }

    mpv.send_command(json!(["seek", 48.0, "absolute"]))
        .await
        .unwrap();
    let post_daemon_seek = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if let MpvEvent::UserSeek(pos) = ev {
                return Some(pos);
            }
        }
        None
    })
    .await
    .unwrap_or(None);
    let post_daemon_pos =
        post_daemon_seek.expect("did not observe UserSeek after daemon seek_absolute");
    assert!(
        (47.0..=50.0).contains(&post_daemon_pos),
        "expected UserSeek near 48.0 after daemon seek, got {post_daemon_pos}"
    );

    mpv.shutdown().await;
}

#[tokio::test]
async fn headless_mpv_startup_emits_no_spurious_pause_event() {
    let extra_args = vec![
        "--no-config".to_string(),
        "--vo=null".to_string(),
        "--ao=null".to_string(),
        "--force-window=no".to_string(),
    ];

    // 1. Idle startup must not emit MpvEvent::UserPauseChanged.
    let (mut idle_mpv, mut idle_rx) = MpvIpc::spawn_and_connect(&[], &extra_args)
        .await
        .expect("idle spawn_and_connect failed");
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(ev) = idle_rx.try_recv() {
        assert!(
            !matches!(ev, MpvEvent::UserPauseChanged(_)),
            "unexpected UserPauseChanged on idle mpv startup: {ev:?}"
        );
    }
    assert!(idle_mpv.snapshot().paused);
    idle_mpv.shutdown().await;

    // 2. Startup with initial media must not emit MpvEvent::UserPauseChanged.
    let (mut media_mpv, mut media_rx) = MpvIpc::spawn_and_connect(
        &["av://lavfi:color=c=black:s=64x64:d=3".to_string()],
        &extra_args,
    )
    .await
    .expect("media spawn_and_connect failed");
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(ev) = media_rx.try_recv() {
        assert!(
            !matches!(ev, MpvEvent::UserPauseChanged(_)),
            "unexpected UserPauseChanged on media mpv startup: {ev:?}"
        );
    }
    assert!(media_mpv.snapshot().paused);
    media_mpv.shutdown().await;
}

#[tokio::test]
async fn headless_mpv_multiple_media_args_loads_only_first_and_keeps_open_at_eof() {
    let extra_args = vec![
        "--no-config".to_string(),
        "--vo=null".to_string(),
        "--ao=null".to_string(),
        "--force-window=no".to_string(),
    ];
    let first_url = "av://lavfi:color=c=black:s=64x64:d=1".to_string();
    let second_url = "av://lavfi:color=c=blue:s=64x64:d=5".to_string();

    let (mut mpv, mut rx) =
        MpvIpc::spawn_and_connect(&[first_url.clone(), second_url.clone()], &extra_args)
            .await
            .expect("spawn_and_connect with multiple media args failed");

    assert!(mpv.is_loading_media(&first_url));
    assert!(!mpv.is_loading_media(&second_url));

    let initial_loaded = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if let MpvEvent::FileLoaded {
                path,
                external_drop,
                ..
            } = ev
            {
                assert!(
                    !external_drop,
                    "initial media load must not be marked external_drop"
                );
                return path;
            }
        }
        None
    })
    .await
    .unwrap_or(None);
    assert_eq!(initial_loaded.as_deref(), Some(first_url.as_str()));

    let sock_path = mpv
        .ipc_socket_path()
        .expect("expected owned mpv ipc socket");
    let probe_stream = UnixStream::connect(sock_path).await.unwrap();
    let (probe_r, mut probe_w) = probe_stream.into_split();
    let mut probe_lines = BufReader::new(probe_r).lines();
    send_ipc_json(
        &mut probe_w,
        json!({ "command": ["get_property", "playlist-count"], "request_id": 77 }),
    )
    .await
    .unwrap();
    let mut playlist_count = None;
    let pl_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < pl_deadline {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), probe_lines.next_line()).await
        else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val.get("request_id").and_then(Value::as_u64) == Some(77) {
                playlist_count = val.get("data").and_then(Value::as_u64);
                break;
            }
        }
    }
    assert_eq!(
        playlist_count,
        Some(1),
        "mpv must only load media_args[0] into its internal playlist"
    );

    mpv.set_pause(false).await.unwrap();

    let eof_seen = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            match ev {
                MpvEvent::EofReached => return true,
                MpvEvent::FileLoaded { path, .. } => {
                    panic!("unexpected second FileLoaded at EOF: {path:?}");
                }
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        eof_seen,
        "expected EofReached after first track without auto-advancing to second track"
    );

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(mpv.snapshot().path.as_deref(), Some(first_url.as_str()));
    while let Ok(ev) = rx.try_recv() {
        assert!(
            !matches!(ev, MpvEvent::FileLoaded { .. }),
            "must not auto-load second media arg after EOF: {ev:?}"
        );
    }

    mpv.shutdown().await;
}
