use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConfigPrivacyMode {
    #[default]
    SendRaw,
    SendHashed,
    DoNotSend,
}

impl ConfigPrivacyMode {
    pub const ALL: &'static [Self] = &[Self::SendRaw, Self::SendHashed, Self::DoNotSend];

    pub fn label(self) -> &'static str {
        match self {
            Self::SendRaw => "SendRaw",
            Self::SendHashed => "SendHashed",
            Self::DoNotSend => "DoNotSend",
        }
    }

    pub fn to_index(self) -> u32 {
        match self {
            Self::SendRaw => 0,
            Self::SendHashed => 1,
            Self::DoNotSend => 2,
        }
    }

    pub fn from_index(idx: u32) -> Self {
        Self::ALL
            .get(idx as usize)
            .copied()
            .unwrap_or(Self::SendRaw)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigDefaultSection {
    pub profile: String,
    pub media_dirs: Vec<String>,
    pub trusted_domains: Vec<String>,
    pub require_tls: bool,
    pub auto_ready_on_load: bool,
    pub auto_play_when_all_ready: bool,
    pub ready_countdown_secs: u64,
    pub pause_on_leave: bool,
    pub filename_privacy: ConfigPrivacyMode,
    pub filesize_privacy: ConfigPrivacyMode,
}

impl Default for ConfigDefaultSection {
    fn default() -> Self {
        Self {
            profile: "public".to_string(),
            media_dirs: vec!["~/Videos".to_string(), "~/Downloads".to_string()],
            trusted_domains: vec![
                "youtube.com".to_string(),
                "youtu.be".to_string(),
                "twitch.tv".to_string(),
            ],
            require_tls: false,
            auto_ready_on_load: false,
            auto_play_when_all_ready: true,
            ready_countdown_secs: 3,
            pause_on_leave: true,
            filename_privacy: ConfigPrivacyMode::SendRaw,
            filesize_privacy: ConfigPrivacyMode::SendRaw,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigSyncSection {
    pub rewind_threshold: f64,
    pub fastforward_threshold: f64,
    pub slowdown_threshold: f64,
    pub slowdown_reset_threshold: f64,
    pub slowdown_rate: f64,
}

impl Default for ConfigSyncSection {
    fn default() -> Self {
        Self {
            rewind_threshold: 4.0,
            fastforward_threshold: 5.0,
            slowdown_threshold: 1.5,
            slowdown_reset_threshold: 0.1,
            slowdown_rate: 0.95,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigUiSection {
    pub show_hud_on_start: bool,
    pub autohide_hud_on_play: bool,
    pub show_launcher_on_start: bool,
    pub chat_fade_seconds: u64,
    pub chat_max_visible: usize,
    pub use_ime_bar_for_chat: bool,
    pub danmaku_chat: bool,
    pub danmaku_duration_secs: f64,
    pub danmaku_font_size: u32,
    pub danmaku_lanes: usize,
    #[serde(default = "default_chat_shortcut")]
    pub chat_shortcut: String,
}

fn default_chat_shortcut() -> String {
    "Super+c".to_string()
}

impl Default for ConfigUiSection {
    fn default() -> Self {
        Self {
            show_hud_on_start: true,
            autohide_hud_on_play: true,
            show_launcher_on_start: true,
            chat_fade_seconds: 10,
            chat_max_visible: 8,
            use_ime_bar_for_chat: true,
            danmaku_chat: true,
            danmaku_duration_secs: 8.0,
            danmaku_font_size: 28,
            danmaku_lanes: 10,
            chat_shortcut: default_chat_shortcut(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigServerProfile {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub room: String,
    #[serde(default)]
    pub server_password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigPayload {
    pub default: ConfigDefaultSection,
    pub sync: ConfigSyncSection,
    pub ui: ConfigUiSection,
    pub profiles: BTreeMap<String, ConfigServerProfile>,
}

impl Default for ConfigPayload {
    fn default() -> Self {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "public".to_string(),
            ConfigServerProfile {
                host: "syncplay.pl".to_string(),
                port: 8999,
                username: "syncplay_user".to_string(),
                room: "lobby".to_string(),
                server_password: None,
            },
        );
        Self {
            default: ConfigDefaultSection::default(),
            sync: ConfigSyncSection::default(),
            ui: ConfigUiSection::default(),
            profiles,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigPanelRequest {
    pub config_path: String,
    pub config: ConfigPayload,
}

impl Default for ConfigPanelRequest {
    fn default() -> Self {
        Self {
            config_path: "~/.config/syncplay-mpv/config.toml".to_string(),
            config: ConfigPayload::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ConfigPanelResponse {
    Save { config: Box<ConfigPayload> },
    Cancel,
}

pub fn parse_lines(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub fn validate_config_payload(cfg: &ConfigPayload) -> Result<(), String> {
    if cfg.profiles.is_empty() {
        return Err("At least one server profile is required".to_string());
    }
    if !cfg.profiles.contains_key(&cfg.default.profile) {
        return Err(format!(
            "Default profile '{}' does not exist in profiles",
            cfg.default.profile
        ));
    }
    for (name, p) in &cfg.profiles {
        if name.trim().is_empty() {
            return Err("Profile name cannot be empty".to_string());
        }
        if p.host.trim().is_empty() {
            return Err(format!("Profile '{name}' has an empty host"));
        }
        if p.port == 0 {
            return Err(format!("Profile '{name}' has invalid port 0"));
        }
        if p.username.trim().is_empty() {
            return Err(format!("Profile '{name}' has an empty username"));
        }
        if p.room.trim().is_empty() {
            return Err(format!("Profile '{name}' has an empty room"));
        }
    }

    if cfg.default.ready_countdown_secs > 60 {
        return Err("ready_countdown_secs must be at most 60".to_string());
    }

    let s = &cfg.sync;
    for (label, val) in [
        ("rewind_threshold", s.rewind_threshold),
        ("fastforward_threshold", s.fastforward_threshold),
        ("slowdown_threshold", s.slowdown_threshold),
        ("slowdown_reset_threshold", s.slowdown_reset_threshold),
        ("slowdown_rate", s.slowdown_rate),
    ] {
        if !val.is_finite() || val <= 0.0 {
            return Err(format!("{label} must be finite and positive"));
        }
    }
    if s.slowdown_reset_threshold >= s.slowdown_threshold {
        return Err("slowdown_reset_threshold must be less than slowdown_threshold".to_string());
    }
    if !(0.50..=0.99).contains(&s.slowdown_rate) {
        return Err("slowdown_rate must be between 0.50 and 0.99".to_string());
    }

    let u = &cfg.ui;
    if u.chat_fade_seconds < 1 {
        return Err("chat_fade_seconds must be at least 1".to_string());
    }
    if u.chat_max_visible < 1 {
        return Err("chat_max_visible must be at least 1".to_string());
    }
    if !u.danmaku_duration_secs.is_finite() || u.danmaku_duration_secs < 2.0 {
        return Err("danmaku_duration_secs must be at least 2.0".to_string());
    }
    if u.danmaku_font_size < 12 {
        return Err("danmaku_font_size must be at least 12".to_string());
    }
    if u.danmaku_lanes < 1 {
        return Err("danmaku_lanes must be at least 1".to_string());
    }
    validate_chat_shortcut(&u.chat_shortcut)?;

    Ok(())
}

pub fn validate_chat_shortcut(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!(
            "Invalid chat_shortcut `{trimmed}`: empty key segment"
        ));
    }
    let (mods, key_raw) = parts.split_at(parts.len() - 1);
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "alt" | "shift" | "super" | "meta" | "logo" | "win" | "mod4" => {}
            _ => {
                return Err(format!(
                    "Unknown modifier `{m}` in chat_shortcut `{trimmed}`"
                ));
            }
        }
    }
    let key = key_raw[0];
    if matches!(
        key.to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "alt" | "shift" | "super" | "meta" | "logo" | "win" | "mod4"
    ) {
        return Err(format!(
            "chat_shortcut `{trimmed}` must end with a non-modifier key"
        ));
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err(format!("Unsupported trigger key `{key}` in chat_shortcut"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_config_request_and_response_with_cjk() {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "自宅".to_string(),
            ConfigServerProfile {
                host: "home.example.jp".to_string(),
                port: 8999,
                username: "太郎".to_string(),
                room: "アニメ部屋".to_string(),
                server_password: Some("秘密".to_string()),
            },
        );
        let payload = ConfigPayload {
            default: ConfigDefaultSection {
                profile: "自宅".to_string(),
                media_dirs: vec!["~/アニメ".to_string(), "/mnt/videos".to_string()],
                trusted_domains: vec!["youtube.com".to_string()],
                require_tls: true,
                auto_ready_on_load: false,
                auto_play_when_all_ready: true,
                ready_countdown_secs: 3,
                pause_on_leave: false,
                filename_privacy: ConfigPrivacyMode::SendHashed,
                filesize_privacy: ConfigPrivacyMode::DoNotSend,
            },
            sync: ConfigSyncSection::default(),
            ui: ConfigUiSection::default(),
            profiles,
        };
        let req = ConfigPanelRequest {
            config_path: "/home/user/.config/syncplay-mpv/config.toml".to_string(),
            config: payload.clone(),
        };
        let encoded_req = serde_json::to_string(&req).unwrap();
        let decoded_req: ConfigPanelRequest = serde_json::from_str(&encoded_req).unwrap();
        assert_eq!(decoded_req, req);

        let resp = ConfigPanelResponse::Save {
            config: Box::new(payload),
        };
        let encoded_resp = serde_json::to_string(&resp).unwrap();
        let decoded_resp: ConfigPanelResponse = serde_json::from_str(&encoded_resp).unwrap();
        assert_eq!(decoded_resp, resp);
    }

    #[test]
    fn parses_lines_trims_and_skips_empty() {
        assert_eq!(
            parse_lines("  ~/Videos \n\n  /mnt/media  \r\n "),
            vec!["~/Videos".to_string(), "/mnt/media".to_string()]
        );
    }

    #[test]
    fn validates_payload_constraints() {
        let valid = ConfigPayload::default();
        assert!(validate_config_payload(&valid).is_ok());

        let mut missing_default = valid.clone();
        missing_default.default.profile = "nonexistent".to_string();
        assert!(validate_config_payload(&missing_default).is_err());

        let mut bad_sync = valid.clone();
        bad_sync.sync.slowdown_reset_threshold = 2.0;
        bad_sync.sync.slowdown_threshold = 1.5;
        assert!(validate_config_payload(&bad_sync).is_err());

        let mut bad_rate = valid.clone();
        bad_rate.sync.slowdown_rate = 1.2;
        assert!(validate_config_payload(&bad_rate).is_err());

        let mut bad_ui = valid.clone();
        bad_ui.ui.danmaku_font_size = 8;
        assert!(validate_config_payload(&bad_ui).is_err());

        let mut ok_shortcut = valid.clone();
        ok_shortcut.ui.chat_shortcut = "Ctrl+Alt+Space".to_string();
        assert!(validate_config_payload(&ok_shortcut).is_ok());

        let mut empty_shortcut = valid.clone();
        empty_shortcut.ui.chat_shortcut = "".to_string();
        assert!(validate_config_payload(&empty_shortcut).is_ok());

        let mut bad_shortcut = valid;
        bad_shortcut.ui.chat_shortcut = "Super+".to_string();
        assert!(validate_config_payload(&bad_shortcut).is_err());
    }
}
