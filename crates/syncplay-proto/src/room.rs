use std::collections::BTreeMap;

use crate::privacy::{files_match, FileMatchStatus, LocalMediaFile};
use crate::wire::{ChatBroadcast, FileInfo, HelloServer, ListResponse, SetPacket};

/// User entry tracked inside the active room.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomUser {
    pub username: String,
    pub room: String,
    pub is_ready: Option<bool>,
    pub controller: bool,
    pub file: Option<FileInfo>,
    pub position: Option<f64>,
}

/// Domain events generated while reducing incoming server packets.
#[derive(Debug, Clone, PartialEq)]
pub enum RoomEvent {
    Chat {
        username: String,
        message: String,
    },
    SystemNotice(String),
    UserJoined(String),
    UserLeft(String),
    PlaylistUpdated {
        files: Vec<String>,
        active_index: Option<usize>,
    },
    PlaylistIndexChanged {
        index: usize,
    },
    ControlledRoomCreated {
        room_name: String,
        password: Option<String>,
    },
    ControllerAuthResult {
        room: String,
        success: bool,
        user: Option<String>,
    },
}

/// Authoritative room, user, readiness, playlist, and operator state.
#[derive(Debug, Clone)]
pub struct RoomState {
    pub username: String,
    pub room_name: String,
    pub tls_active: bool,
    pub motd: Option<String>,
    pub max_chat_length: usize,
    pub users: BTreeMap<String, RoomUser>,
    pub playlist: Vec<String>,
    pub playlist_index: Option<usize>,
    pub is_ready: bool,
    pub is_operator: bool,
    pub operator_passwords: BTreeMap<String, String>,
}

impl RoomState {
    pub fn new(username: String, room_name: String, tls_active: bool) -> Self {
        Self {
            username,
            room_name,
            tls_active,
            motd: None,
            max_chat_length: 150,
            users: BTreeMap::new(),
            playlist: Vec::new(),
            playlist_index: None,
            is_ready: false,
            is_operator: false,
            operator_passwords: BTreeMap::new(),
        }
    }

    pub fn is_controlled_room(&self) -> bool {
        self.room_name.starts_with('+')
    }

    /// Returns `true` when at least two users are in the room and every user is ready.
    pub fn all_users_ready(&self) -> bool {
        self.users.len() >= 2 && self.users.values().all(|u| u.is_ready == Some(true))
    }

    /// Returns `true` when any peer in the room has a media file loaded.
    pub fn any_peer_has_file(&self) -> bool {
        self.users
            .values()
            .filter(|u| u.username != self.username)
            .any(|u| {
                u.file.as_ref().is_some_and(|f| {
                    f.name.as_deref().is_some_and(|n| !n.is_empty())
                        || f.duration.is_some_and(|d| d > 0.0)
                })
            })
    }

    /// Returns `true` when any peer in the room appears to have `local_file` loaded
    /// (matching raw/hashed filename, or close duration under `DoNotSend` privacy).
    pub fn any_peer_matches_file(&self, local_file: &LocalMediaFile) -> bool {
        self.users
            .values()
            .filter(|u| u.username != self.username)
            .any(|u| match files_match(Some(local_file), u.file.as_ref()) {
                FileMatchStatus::Match | FileMatchStatus::SizeMismatch => true,
                FileMatchStatus::Unknown => {
                    local_file.duration > 1.0
                        && u.file
                            .as_ref()
                            .and_then(|f| f.duration)
                            .is_some_and(|d| d > 1.0 && (d - local_file.duration).abs() <= 5.0)
                }
                FileMatchStatus::NameMismatch => false,
            })
    }

    /// Returns `true` when any peer in the room has a file whose name matches `raw_name`.
    pub fn any_peer_has_matching_name(&self, raw_name: &str) -> bool {
        let probe = LocalMediaFile {
            name: raw_name.to_string(),
            duration: 0.0,
            size: 0,
        };
        self.any_peer_matches_file(&probe)
    }

    /// Updates state from the server's `Hello` response.
    pub fn apply_hello(&mut self, hello: &HelloServer) -> Vec<RoomEvent> {
        self.username = hello.username.clone();
        self.room_name = hello.room.name.clone();
        self.motd = hello.motd.clone();
        if let Some(len) = hello
            .features
            .as_ref()
            .and_then(|f| f.max_chat_message_length)
        {
            self.max_chat_length = len;
        }
        let mut events = Vec::new();
        if let Some(motd) = &hello.motd {
            if !motd.trim().is_empty() {
                events.push(RoomEvent::SystemNotice(format!("MOTD: {}", motd.trim())));
            }
        }
        events
    }

    /// Replaces room member map from a `List` response.
    pub fn apply_list(&mut self, list: &ListResponse) {
        self.users.clear();
        if let Some(room_users) = list.get(&self.room_name) {
            for (name, listed) in room_users {
                let controller = listed.controller.unwrap_or(false);
                if name == &self.username {
                    if let Some(r) = listed.is_ready {
                        self.is_ready = r;
                    }
                    self.is_operator = controller;
                }
                self.users.insert(
                    name.clone(),
                    RoomUser {
                        username: name.clone(),
                        room: self.room_name.clone(),
                        is_ready: listed.is_ready,
                        controller,
                        file: listed.file.clone(),
                        position: listed.position,
                    },
                );
            }
        }
    }

    /// Reduces a `Set` packet into room state changes and events.
    pub fn apply_set(&mut self, set: &SetPacket) -> Vec<RoomEvent> {
        let mut events = Vec::new();

        if let Some(users_diff) = &set.user {
            for (uname, diff) in users_diff {
                let is_leaving = diff.event.as_ref().and_then(|e| e.left).unwrap_or(false);
                let is_joining = diff.event.as_ref().and_then(|e| e.joined).unwrap_or(false);
                let moved_elsewhere = diff
                    .room
                    .as_ref()
                    .map(|r| r.name != self.room_name)
                    .unwrap_or(false);

                if uname == &self.username {
                    if let Some(room) = &diff.room {
                        if room.name != self.room_name {
                            self.room_name = room.name.clone();
                            self.is_operator = false;
                            self.users.clear();
                            events.push(RoomEvent::SystemNotice(format!(
                                "Joined room {}",
                                self.room_name
                            )));
                        }
                    }
                }

                if is_leaving || (uname != &self.username && moved_elsewhere) {
                    if self.users.remove(uname).is_some() {
                        events.push(RoomEvent::UserLeft(uname.clone()));
                        events.push(RoomEvent::SystemNotice(format!("{uname} left the room")));
                    }
                    continue;
                }

                let target_room = diff
                    .room
                    .as_ref()
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| self.room_name.clone());

                if target_room != self.room_name {
                    continue;
                }

                let entry = self.users.entry(uname.clone()).or_insert_with(|| RoomUser {
                    username: uname.clone(),
                    room: target_room.clone(),
                    is_ready: None,
                    controller: false,
                    file: None,
                    position: None,
                });
                entry.room = target_room;
                if let Some(file) = &diff.file {
                    entry.file = Some(file.clone());
                }
                if let Some(ready) = diff.is_ready {
                    entry.is_ready = Some(ready);
                    if uname == &self.username {
                        self.is_ready = ready;
                    }
                }
                if let Some(ctrl) = diff.controller {
                    entry.controller = ctrl;
                    if uname == &self.username {
                        self.is_operator = ctrl;
                    }
                }

                if is_joining {
                    events.push(RoomEvent::UserJoined(uname.clone()));
                    events.push(RoomEvent::SystemNotice(format!("{uname} joined the room")));
                }
            }
        }

        if let Some(ready) = &set.ready {
            if let Some(is_ready) = ready.is_ready {
                let target_user = ready.username.as_deref().unwrap_or(&self.username);
                if target_user == self.username {
                    self.is_ready = is_ready;
                }
                if let Some(user) = self.users.get_mut(target_user) {
                    user.is_ready = Some(is_ready);
                }
                if ready.manually_initiated.unwrap_or(false) {
                    let state_word = if is_ready { "ready" } else { "not ready" };
                    if let Some(set_by) = &ready.set_by {
                        events.push(RoomEvent::SystemNotice(format!(
                            "{set_by} set {target_user} as {state_word}"
                        )));
                    } else {
                        events.push(RoomEvent::SystemNotice(format!(
                            "{target_user} is {state_word}"
                        )));
                    }
                }
            }
        }

        if let Some(pc) = &set.playlist_change {
            self.playlist = pc.files.clone();
            if self.playlist.is_empty() {
                self.playlist_index = None;
            } else if let Some(idx) = self.playlist_index {
                if idx >= self.playlist.len() {
                    self.playlist_index = Some(0);
                }
            }
            if let Some(u) = &pc.user {
                events.push(RoomEvent::SystemNotice(format!(
                    "{u} updated shared playlist ({} items)",
                    self.playlist.len()
                )));
            }
            let emit_active = if set.playlist_index.is_some() {
                None
            } else {
                self.playlist_index
            };
            events.push(RoomEvent::PlaylistUpdated {
                files: self.playlist.clone(),
                active_index: emit_active,
            });
        }

        if let Some(pi) = &set.playlist_index {
            if let Some(idx) = pi.index {
                self.playlist_index = Some(idx);
                if let Some(u) = &pi.user {
                    if let Some(name) = self.playlist.get(idx) {
                        events.push(RoomEvent::SystemNotice(format!(
                            "{u} selected playlist item #{}: {name}",
                            idx + 1
                        )));
                    }
                }
                events.push(RoomEvent::PlaylistIndexChanged { index: idx });
            }
        }

        if let Some(ncr) = &set.new_controlled_room {
            if let Some(pw) = &ncr.password {
                self.operator_passwords
                    .insert(ncr.room_name.clone(), pw.clone());
            }
            self.room_name = ncr.room_name.clone();
            self.is_operator = true;
            events.push(RoomEvent::ControlledRoomCreated {
                room_name: ncr.room_name.clone(),
                password: ncr.password.clone(),
            });
            events.push(RoomEvent::SystemNotice(match &ncr.password {
                Some(pw) => format!(
                    "Created controlled room {} (operator password: {pw})",
                    ncr.room_name
                ),
                None => format!("Created controlled room {}", ncr.room_name),
            }));
        }

        if let Some(auth) = &set.controller_auth {
            if let Some(success) = auth.success {
                let room = auth.room.clone().unwrap_or_else(|| self.room_name.clone());
                let target_user = auth.user.clone();
                if success {
                    if target_user.as_deref().unwrap_or(&self.username) == self.username {
                        self.is_operator = true;
                        if let Some(pw) = &auth.password {
                            self.operator_passwords.insert(room.clone(), pw.clone());
                        }
                    }
                    if let Some(u) = &target_user {
                        if let Some(entry) = self.users.get_mut(u) {
                            entry.controller = true;
                        }
                    }
                    events.push(RoomEvent::SystemNotice(format!(
                        "{} authenticated as operator in {room}",
                        target_user.as_deref().unwrap_or(&self.username)
                    )));
                } else {
                    events.push(RoomEvent::SystemNotice(format!(
                        "Operator authentication failed for {room}"
                    )));
                }
                events.push(RoomEvent::ControllerAuthResult {
                    room,
                    success,
                    user: target_user,
                });
            }
        }

        events
    }

    pub fn apply_chat(&self, chat: &ChatBroadcast) -> RoomEvent {
        RoomEvent::Chat {
            username: chat.username.clone(),
            message: chat.message.clone(),
        }
    }

    /// Computes how a peer's loaded media compares to the local media file.
    pub fn peer_match_status(
        &self,
        peer: &RoomUser,
        local_file: Option<&LocalMediaFile>,
    ) -> FileMatchStatus {
        files_match(local_file, peer.file.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{
        ControllerAuth, ListedUser, NewControlledRoom, PlaylistChange, PlaylistIndex, ReadyState,
        RoomRef, UserDiff, UserEvent,
    };

    #[test]
    fn reduces_users_readiness_playlist_and_controlled_rooms() {
        let mut state = RoomState::new("alice".to_string(), "lobby".to_string(), true);

        let mut list = ListResponse::new();
        let mut lobby = BTreeMap::new();
        lobby.insert(
            "alice".to_string(),
            ListedUser {
                is_ready: Some(false),
                controller: Some(false),
                ..Default::default()
            },
        );
        list.insert("lobby".to_string(), lobby);
        state.apply_list(&list);
        assert_eq!(state.users.len(), 1);

        // Peer joins
        let mut join_map = BTreeMap::new();
        join_map.insert(
            "bob".to_string(),
            UserDiff {
                room: Some(RoomRef {
                    name: "lobby".to_string(),
                    password: None,
                }),
                event: Some(UserEvent {
                    joined: Some(true),
                    left: None,
                }),
                is_ready: Some(true),
                ..Default::default()
            },
        );
        let evs = state.apply_set(&SetPacket {
            user: Some(join_map),
            ..Default::default()
        });
        assert!(evs
            .iter()
            .any(|e| matches!(e, RoomEvent::UserJoined(u) if u == "bob")));
        assert_eq!(state.users["bob"].is_ready, Some(true));

        // Playlist change and index
        let _ = state.apply_set(&SetPacket {
            playlist_change: Some(PlaylistChange {
                user: Some("alice".to_string()),
                files: vec!["ep01.mkv".to_string(), "ep02.mkv".to_string()],
            }),
            playlist_index: Some(PlaylistIndex {
                user: Some("alice".to_string()),
                index: Some(1),
            }),
            ..Default::default()
        });
        assert_eq!(state.playlist, vec!["ep01.mkv", "ep02.mkv"]);
        assert_eq!(state.playlist_index, Some(1));

        // Ready update
        let _ = state.apply_set(&SetPacket {
            ready: Some(ReadyState {
                username: Some("alice".to_string()),
                is_ready: Some(true),
                manually_initiated: Some(true),
                set_by: None,
            }),
            ..Default::default()
        });
        assert!(state.is_ready);

        // Controlled room creation & operator auth
        let _ = state.apply_set(&SetPacket {
            new_controlled_room: Some(NewControlledRoom {
                room_name: "+anime".to_string(),
                password: Some("op-secret".to_string()),
            }),
            ..Default::default()
        });
        assert!(state.is_controlled_room());
        assert!(state.is_operator);
        assert_eq!(
            state.operator_passwords.get("+anime").map(String::as_str),
            Some("op-secret")
        );

        let _ = state.apply_set(&SetPacket {
            controller_auth: Some(ControllerAuth {
                user: Some("bob".to_string()),
                room: Some("+anime".to_string()),
                password: None,
                success: Some(true),
            }),
            ..Default::default()
        });
        assert!(state.users["bob"].controller);
    }

    #[test]
    fn all_users_ready_requires_at_least_two_users_all_ready() {
        let mut state = RoomState::new("alice".to_string(), "lobby".to_string(), true);
        assert!(!state.all_users_ready());

        // Single ready user is not enough.
        let mut list = ListResponse::new();
        let mut lobby = BTreeMap::new();
        lobby.insert(
            "alice".to_string(),
            ListedUser {
                is_ready: Some(true),
                ..Default::default()
            },
        );
        list.insert("lobby".to_string(), lobby);
        state.apply_list(&list);
        assert!(!state.all_users_ready());

        // Second user joins not ready -> false.
        let mut join_bob = BTreeMap::new();
        join_bob.insert(
            "bob".to_string(),
            UserDiff {
                room: Some(RoomRef {
                    name: "lobby".to_string(),
                    password: None,
                }),
                event: Some(UserEvent {
                    joined: Some(true),
                    left: None,
                }),
                is_ready: Some(false),
                ..Default::default()
            },
        );
        state.apply_set(&SetPacket {
            user: Some(join_bob),
            ..Default::default()
        });
        assert!(!state.all_users_ready());

        // Second user becomes ready -> true.
        state.apply_set(&SetPacket {
            ready: Some(ReadyState {
                username: Some("bob".to_string()),
                is_ready: Some(true),
                manually_initiated: Some(true),
                set_by: None,
            }),
            ..Default::default()
        });
        assert!(state.all_users_ready());

        // Third unready user joins -> false.
        let mut join_carol = BTreeMap::new();
        join_carol.insert(
            "carol".to_string(),
            UserDiff {
                room: Some(RoomRef {
                    name: "lobby".to_string(),
                    password: None,
                }),
                event: Some(UserEvent {
                    joined: Some(true),
                    left: None,
                }),
                is_ready: Some(false),
                ..Default::default()
            },
        );
        state.apply_set(&SetPacket {
            user: Some(join_carol),
            ..Default::default()
        });
        assert!(!state.all_users_ready());

        // Third user becomes ready -> true.
        state.apply_set(&SetPacket {
            ready: Some(ReadyState {
                username: Some("carol".to_string()),
                is_ready: Some(true),
                manually_initiated: Some(true),
                set_by: None,
            }),
            ..Default::default()
        });
        assert!(state.all_users_ready());

        // One user becomes not ready -> false.
        state.apply_set(&SetPacket {
            ready: Some(ReadyState {
                username: Some("alice".to_string()),
                is_ready: Some(false),
                manually_initiated: Some(true),
                set_by: None,
            }),
            ..Default::default()
        });
        assert!(!state.all_users_ready());
    }

    #[test]
    fn peer_file_detection_handles_raw_hashed_private_and_mismatch() {
        use crate::privacy::{encode_file_info, PrivacyMode};

        let mut state = RoomState::new("bob".to_string(), "lobby".to_string(), true);
        let local = LocalMediaFile {
            name: "ep01.mkv".to_string(),
            duration: 1440.0,
            size: 500_000,
        };

        // Self having a file does not count as a peer having a file.
        state.users.insert(
            "bob".to_string(),
            RoomUser {
                username: "bob".to_string(),
                room: "lobby".to_string(),
                is_ready: Some(false),
                controller: false,
                file: Some(encode_file_info(
                    &local,
                    PrivacyMode::SendRaw,
                    PrivacyMode::SendRaw,
                )),
                position: None,
            },
        );
        assert!(!state.any_peer_has_file());
        assert!(!state.any_peer_matches_file(&local));
        assert!(!state.any_peer_has_matching_name("ep01.mkv"));

        // Peer with raw matching filename (even different size) matches.
        let alice_file = LocalMediaFile {
            name: "ep01.mkv".to_string(),
            duration: 1440.0,
            size: 500_123,
        };
        state.users.insert(
            "alice".to_string(),
            RoomUser {
                username: "alice".to_string(),
                room: "lobby".to_string(),
                is_ready: Some(true),
                controller: false,
                file: Some(encode_file_info(
                    &alice_file,
                    PrivacyMode::SendRaw,
                    PrivacyMode::SendRaw,
                )),
                position: Some(720.0),
            },
        );
        assert!(state.any_peer_has_file());
        assert!(state.any_peer_matches_file(&local));
        assert!(state.any_peer_has_matching_name("ep01.mkv"));
        assert!(!state.any_peer_has_matching_name("ep02.mkv"));

        // Peer with hashed filename and size matches.
        state.users.get_mut("alice").unwrap().file = Some(encode_file_info(
            &local,
            PrivacyMode::SendHashed,
            PrivacyMode::SendHashed,
        ));
        assert!(state.any_peer_has_file());
        assert!(state.any_peer_matches_file(&local));
        assert!(state.any_peer_has_matching_name("ep01.mkv"));

        // Peer with DoNotSend privacy (empty name, matching duration) matches by duration.
        state.users.get_mut("alice").unwrap().file = Some(encode_file_info(
            &local,
            PrivacyMode::DoNotSend,
            PrivacyMode::DoNotSend,
        ));
        assert!(state.any_peer_has_file());
        assert!(state.any_peer_matches_file(&local));
        assert!(!state.any_peer_matches_file(&LocalMediaFile {
            name: "other.mkv".to_string(),
            duration: 300.0,
            size: 100,
        }));

        // Peer with mismatched filename does not match.
        state.users.get_mut("alice").unwrap().file = Some(FileInfo {
            name: Some("ep02.mkv".to_string()),
            duration: Some(1440.0),
            size: None,
        });
        assert!(state.any_peer_has_file());
        assert!(!state.any_peer_matches_file(&local));
        assert!(!state.any_peer_has_matching_name("ep01.mkv"));
    }

    #[test]
    fn apply_set_defers_active_index_load_when_playlist_index_also_present() {
        let mut state = RoomState::new("alice".to_string(), "lobby".to_string(), true);
        state.playlist = vec!["ep01.mkv".to_string(), "ep02.mkv".to_string()];
        state.playlist_index = Some(0);

        let events = state.apply_set(&SetPacket {
            playlist_change: Some(PlaylistChange {
                user: Some("alice".to_string()),
                files: vec!["ep02.mkv".to_string(), "ep01.mkv".to_string()],
            }),
            playlist_index: Some(PlaylistIndex {
                user: Some("alice".to_string()),
                index: Some(1),
            }),
            ..Default::default()
        });

        assert_eq!(state.playlist_index, Some(1));
        assert!(events.iter().any(|e| matches!(
            e,
            RoomEvent::PlaylistUpdated {
                active_index: None,
                ..
            }
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e, RoomEvent::PlaylistIndexChanged { index: 1 })));
    }
}
