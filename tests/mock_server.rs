use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::ServerConfig;
use serde_json::{json, Value};
use syncplay_mpv::mpv_ipc::resolve_lua_script_path;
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

    // Check initial ui_ready or trigger toggle-ready binding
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
        "chat_fade_seconds": 10,
        "chat_max_visible": 8,
        "use_ime_bar_for_chat": false,
        "ime_available": false,
        "users": [{"username": "alice", "is_ready": false, "controller": false, "file_name": "ep01.mkv", "match_status": "match"}],
        "playlist": [{"name": "ep01.mkv", "available": true}],
        "playlist_index": 0,
        "feed": [{"kind": "chat", "sender": "alice", "text": "同期再生テスト", "timestamp": "22:15", "age_secs": 0}],
        "profiles": ["public"]
    }))
    .unwrap();

    let push_state = serde_json::to_string(&json!({
        "command": ["script-message-to", "syncplay_ui", "state", state_payload]
    }))
    .unwrap()
        + "\n";
    w.write_all(push_state.as_bytes()).await.unwrap();

    let trigger_ready = serde_json::to_string(&json!({
        "command": ["script-binding", "syncplay-toggle-ready"]
    }))
    .unwrap()
        + "\n";
    w.write_all(trigger_ready.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let mut saw_toggle_ready = false;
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
                    == Some("toggle_ready")
            {
                saw_toggle_ready = true;
                break;
            }
        }
    }

    assert!(
        saw_toggle_ready,
        "did not observe toggle_ready over user-data/syncplay/req"
    );

    let quit = serde_json::to_string(&json!({ "command": ["quit"] })).unwrap() + "\n";
    let _ = w.write_all(quit.as_bytes()).await;
    let _ = w.flush().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = std::fs::remove_dir_all(&base);
}
