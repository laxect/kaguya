use std::collections::BTreeMap;
use std::fmt;

use md5::{Digest, Md5};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Official Syncplay client protocol compatibility version.
pub const PROTOCOL_VERSION: &str = "1.2.255";
/// Reported real application version.
pub const REAL_VERSION: &str = "1.7.6";

/// Computes lowercase MD5 hex digest for a Syncplay server password.
pub fn md5_password_hex(cleartext: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(cleartext.as_bytes());
    hex::encode(hasher.finalize())
}

/// File size on the Syncplay wire: either an integer byte count or a 12-char hash string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSize {
    Bytes(u64),
    Hashed(String),
}

impl Serialize for FileSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bytes(n) => serializer.serialize_u64(*n),
            Self::Hashed(s) => serializer.serialize_str(s),
        }
    }
}

impl<'de> Deserialize<'de> for FileSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FileSizeVisitor;

        impl<'de> Visitor<'de> for FileSizeVisitor {
            type Value = FileSize;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an integer byte count, non-negative float, or hashed string")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(FileSize::Bytes(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(FileSize::Bytes(value.max(0) as u64))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(FileSize::Bytes(if value.is_finite() && value >= 0.0 {
                    value as u64
                } else {
                    0
                }))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if let Ok(parsed) = value.parse::<u64>() {
                    Ok(FileSize::Bytes(parsed))
                } else {
                    Ok(FileSize::Hashed(value.to_string()))
                }
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_any(FileSizeVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FileInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<FileSize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomRef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsPacket {
    #[serde(rename = "startTLS")]
    pub start_tls: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HelloFeatures {
    #[serde(rename = "sharedPlaylists", skip_serializing_if = "Option::is_none")]
    pub shared_playlists: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<bool>,
    #[serde(rename = "featureList", skip_serializing_if = "Option::is_none")]
    pub feature_list: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readiness: Option<bool>,
    #[serde(rename = "managedRooms", skip_serializing_if = "Option::is_none")]
    pub managed_rooms: Option<bool>,
    #[serde(rename = "persistentRooms", skip_serializing_if = "Option::is_none")]
    pub persistent_rooms: Option<bool>,
    #[serde(rename = "setOthersReadiness", skip_serializing_if = "Option::is_none")]
    pub set_others_readiness: Option<bool>,
    #[serde(
        rename = "maxChatMessageLength",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_chat_message_length: Option<usize>,
    #[serde(rename = "maxUsernameLength", skip_serializing_if = "Option::is_none")]
    pub max_username_length: Option<usize>,
    #[serde(rename = "maxRoomNameLength", skip_serializing_if = "Option::is_none")]
    pub max_room_name_length: Option<usize>,
    #[serde(rename = "maxFilenameLength", skip_serializing_if = "Option::is_none")]
    pub max_filename_length: Option<usize>,
}

impl HelloFeatures {
    /// Feature flags advertised by `syncplay-mpv` on handshake.
    pub fn client_defaults() -> Self {
        Self {
            shared_playlists: Some(true),
            chat: Some(true),
            feature_list: Some(true),
            readiness: Some(true),
            managed_rooms: Some(true),
            persistent_rooms: Some(true),
            set_others_readiness: Some(true),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloClient {
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub room: RoomRef,
    pub version: String,
    pub realversion: String,
    pub features: HelloFeatures,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloServer {
    pub username: String,
    pub room: RoomRef,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub realversion: Option<String>,
    #[serde(default)]
    pub motd: Option<String>,
    #[serde(default)]
    pub features: Option<HelloFeatures>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PingInfo {
    #[serde(rename = "latencyCalculation", skip_serializing_if = "Option::is_none")]
    pub latency_calculation: Option<f64>,
    #[serde(
        rename = "clientLatencyCalculation",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_latency_calculation: Option<f64>,
    #[serde(rename = "clientRtt", skip_serializing_if = "Option::is_none")]
    pub client_rtt: Option<f64>,
    #[serde(rename = "serverRtt", skip_serializing_if = "Option::is_none")]
    pub server_rtt: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PlayState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(rename = "doSeek", skip_serializing_if = "Option::is_none")]
    pub do_seek: Option<bool>,
    #[serde(rename = "setBy", skip_serializing_if = "Option::is_none")]
    pub set_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IgnoringOnTheFly {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StatePacket {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ping: Option<PingInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playstate: Option<PlayState>,
    #[serde(rename = "ignoringOnTheFly", skip_serializing_if = "Option::is_none")]
    pub ignoring_on_the_fly: Option<IgnoringOnTheFly>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UserEvent {
    #[serde(default)]
    pub joined: Option<bool>,
    #[serde(default)]
    pub left: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UserDiff {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<RoomRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<FileInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<UserEvent>,
    #[serde(rename = "isReady", skip_serializing_if = "Option::is_none")]
    pub is_ready: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReadyState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(rename = "isReady", skip_serializing_if = "Option::is_none")]
    pub is_ready: Option<bool>,
    #[serde(rename = "manuallyInitiated", skip_serializing_if = "Option::is_none")]
    pub manually_initiated: Option<bool>,
    #[serde(rename = "setBy", skip_serializing_if = "Option::is_none")]
    pub set_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaylistChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaylistIndex {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NewControlledRoom {
    #[serde(rename = "roomName")]
    pub room_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ControllerAuth {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SetPacket {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<FileInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<BTreeMap<String, UserDiff>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadyState>,
    #[serde(rename = "playlistChange", skip_serializing_if = "Option::is_none")]
    pub playlist_change: Option<PlaylistChange>,
    #[serde(rename = "playlistIndex", skip_serializing_if = "Option::is_none")]
    pub playlist_index: Option<PlaylistIndex>,
    #[serde(rename = "newControlledRoom", skip_serializing_if = "Option::is_none")]
    pub new_controlled_room: Option<NewControlledRoom>,
    #[serde(rename = "controllerAuth", skip_serializing_if = "Option::is_none")]
    pub controller_auth: Option<ControllerAuth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub features: Option<HelloFeatures>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBroadcast {
    pub username: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ListedUser {
    #[serde(default)]
    pub position: Option<f64>,
    #[serde(default)]
    pub file: Option<FileInfo>,
    #[serde(default)]
    pub controller: Option<bool>,
    #[serde(rename = "isReady", default)]
    pub is_ready: Option<bool>,
    #[serde(default)]
    pub features: Option<serde_json::Value>,
}

pub type ListResponse = BTreeMap<String, BTreeMap<String, ListedUser>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorPacket {
    pub message: String,
}

/// Outbound messages sent by the client to the Syncplay server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    #[serde(rename = "TLS")]
    Tls(TlsPacket),
    Hello(HelloClient),
    State(StatePacket),
    Set(Box<SetPacket>),
    List(Option<()>),
    Chat(String),
}

impl ClientMessage {
    pub fn set(packet: SetPacket) -> Self {
        Self::Set(Box::new(packet))
    }

    /// Serializes the message as a single CRLF-terminated Syncplay JSON wire line.
    pub fn to_wire_line(&self) -> Result<String, serde_json::Error> {
        let mut s = serde_json::to_string(self)?;
        s.push_str("\r\n");
        Ok(s)
    }

    pub fn start_tls() -> Self {
        Self::Tls(TlsPacket {
            start_tls: "send".to_string(),
        })
    }

    pub fn list_request() -> Self {
        Self::List(None)
    }
}

/// Inbound messages sent by the Syncplay server to the client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    #[serde(rename = "TLS")]
    Tls(TlsPacket),
    Hello(HelloServer),
    State(StatePacket),
    Set(Box<SetPacket>),
    List(ListResponse),
    Chat(ChatBroadcast),
    Error(ErrorPacket),
}

impl ServerMessage {
    /// Parses a single JSON line from the Syncplay server (trimming `\r\n`).
    pub fn from_wire_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line.trim_end_matches(['\r', '\n']))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_list_and_chat_client_messages() {
        assert_eq!(
            ClientMessage::list_request().to_wire_line().unwrap(),
            "{\"List\":null}\r\n"
        );
        assert_eq!(
            ClientMessage::Chat("こんにちは".to_string())
                .to_wire_line()
                .unwrap(),
            "{\"Chat\":\"こんにちは\"}\r\n"
        );
        assert_eq!(
            ClientMessage::start_tls().to_wire_line().unwrap(),
            "{\"TLS\":{\"startTLS\":\"send\"}}\r\n"
        );
    }

    #[test]
    fn parse_server_messages_with_unknown_and_hashed_fields() {
        let list_line = r#"{"List":{"anime":{"alice":{"position":12.5,"file":{"name":"a1b2c3d4e5f6","duration":1440.0,"size":"f6e5d4c3b2a1"},"controller":true,"isReady":true,"unknownField":123}}}}"#;
        let parsed = ServerMessage::from_wire_line(list_line).unwrap();
        match parsed {
            ServerMessage::List(rooms) => {
                let alice = &rooms["anime"]["alice"];
                assert_eq!(alice.controller, Some(true));
                assert_eq!(alice.is_ready, Some(true));
                assert_eq!(
                    alice.file.as_ref().unwrap().size,
                    Some(FileSize::Hashed("f6e5d4c3b2a1".to_string()))
                );
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let multi_set = r#"{"Set":{"user":{"bob":{"event":{"joined":true},"room":{"name":"anime"}}},"ready":{"username":"bob","isReady":false,"manuallyInitiated":false},"extraIgnored":true}}"#;
        match ServerMessage::from_wire_line(multi_set).unwrap() {
            ServerMessage::Set(set) => {
                assert_eq!(
                    set.user.unwrap()["bob"].event.as_ref().unwrap().joined,
                    Some(true)
                );
                assert_eq!(set.ready.unwrap().is_ready, Some(false));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let chat_line = r#"{"Chat":{"username":"bob","message":"同期再生テスト"}}"#;
        match ServerMessage::from_wire_line(chat_line).unwrap() {
            ServerMessage::Chat(c) => {
                assert_eq!(c.username, "bob");
                assert_eq!(c.message, "同期再生テスト");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn md5_password_matches_reference() {
        assert_eq!(
            md5_password_hex("secret"),
            "5ebe2294ecd0e0f08eab7690d2a6ee69"
        );
    }
}
