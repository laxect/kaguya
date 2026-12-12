use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use syncplay_proto::privacy::PrivacyMode;
use syncplay_proto::sync_engine::SyncConfig;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error accessing config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse TOML config: {0}")]
    TomlParse(#[from] toml::de::Error),
    #[error("Failed to serialize TOML config: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("Profile `{0}` not found in configuration")]
    UnknownProfile(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultSection {
    pub profile: String,
    pub media_dirs: Vec<String>,
    pub trusted_domains: Vec<String>,
    pub require_tls: bool,
    pub auto_ready_on_load: bool,
    pub auto_play_when_all_ready: bool,
    pub ready_countdown_secs: u64,
    pub pause_on_leave: bool,
    pub filename_privacy: PrivacyMode,
    pub filesize_privacy: PrivacyMode,
}

impl Default for DefaultSection {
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
            filename_privacy: PrivacyMode::SendRaw,
            filesize_privacy: PrivacyMode::SendRaw,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSection {
    pub show_hud_on_start: bool,
    #[serde(default = "default_true")]
    pub autohide_hud_on_play: bool,
    #[serde(default = "default_true")]
    pub show_launcher_on_start: bool,
    pub chat_fade_seconds: u64,
    pub chat_max_visible: usize,
    pub use_ime_bar_for_chat: bool,
    #[serde(default = "default_true")]
    pub danmaku_chat: bool,
    #[serde(default = "default_danmaku_duration")]
    pub danmaku_duration_secs: f64,
    #[serde(default = "default_danmaku_font_size")]
    pub danmaku_font_size: u32,
    #[serde(default = "default_danmaku_lanes")]
    pub danmaku_lanes: usize,
}

fn default_true() -> bool {
    true
}

fn default_danmaku_duration() -> f64 {
    8.0
}

fn default_danmaku_font_size() -> u32 {
    28
}

fn default_danmaku_lanes() -> usize {
    10
}

impl Default for UiSection {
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
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerProfile {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub username: String,
    #[serde(default = "default_room")]
    pub room: String,
    #[serde(default)]
    pub server_password: Option<String>,
}

fn default_port() -> u16 {
    8999
}

fn default_room() -> String {
    "lobby".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub default: DefaultSection,
    pub sync: SyncConfig,
    pub ui: UiSection,
    pub profiles: BTreeMap<String, ServerProfile>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let username = std::env::var("USER")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "syncplay_user".to_string());
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "public".to_string(),
            ServerProfile {
                host: "syncplay.pl".to_string(),
                port: 8999,
                username,
                room: "lobby".to_string(),
                server_password: None,
            },
        );
        Self {
            default: DefaultSection::default(),
            sync: SyncConfig::default(),
            ui: UiSection::default(),
            profiles,
        }
    }
}

impl AppConfig {
    /// Returns the default config path (`~/.config/syncplay-mpv/config.toml`).
    pub fn default_config_path() -> PathBuf {
        if let Some(proj) = ProjectDirs::from("", "", "syncplay-mpv") {
            proj.config_dir().join("config.toml")
        } else {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".config/syncplay-mpv/config.toml")
        }
    }

    /// Loads config from `path` (or creates a documented default on first run if `create_if_missing`).
    pub fn load_or_create(path: &Path, create_if_missing: bool) -> Result<Self, ConfigError> {
        if !path.exists() {
            let cfg = Self::default();
            if create_if_missing {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let raw = cfg.to_documented_toml()?;
                fs::write(path, raw)?;
            }
            return Ok(cfg);
        }

        let content = fs::read_to_string(path)?;
        let parsed: Self = toml::from_str(&content)?;
        Ok(parsed)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let raw = self.to_documented_toml()?;
        fs::write(path, raw)?;
        Ok(())
    }

    pub fn to_documented_toml(&self) -> Result<String, ConfigError> {
        let body = toml::to_string_pretty(self)?;
        Ok(format!(
            "# syncplay-mpv configuration\n# filename_privacy / filesize_privacy: SendRaw | SendHashed | DoNotSend\n\n{body}"
        ))
    }

    /// Resolves the active [`ServerProfile`].
    pub fn active_profile(
        &self,
        override_name: Option<&str>,
    ) -> Result<(String, ServerProfile), ConfigError> {
        let name = override_name.unwrap_or(&self.default.profile);
        self.profiles
            .get(name)
            .cloned()
            .map(|p| (name.to_string(), p))
            .ok_or_else(|| ConfigError::UnknownProfile(name.to_string()))
    }

    /// Expands `~/` prefixes in `media_dirs`.
    pub fn expanded_media_dirs(&self) -> Vec<PathBuf> {
        self.default
            .media_dirs
            .iter()
            .map(|d| expand_tilde(d))
            .collect()
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_cleanly() {
        let cfg = AppConfig::default();
        let toml_text = cfg.to_documented_toml().unwrap();
        let parsed: AppConfig = toml::from_str(&toml_text).unwrap();
        assert_eq!(parsed.default.profile, "public");
        assert_eq!(parsed.profiles["public"].host, "syncplay.pl");
        assert_eq!(parsed.profiles["public"].port, 8999);
        assert!(!parsed.default.auto_ready_on_load);
        assert!(parsed.default.auto_play_when_all_ready);
        assert_eq!(parsed.default.ready_countdown_secs, 3);
        assert!(parsed.ui.autohide_hud_on_play);
        assert!((parsed.sync.slowdown_rate - 0.95).abs() < 1e-6);
    }

    #[test]
    fn loads_sample_config_from_plan() {
        let raw = r#"
[default]
profile = "public"
media_dirs = ["~/Videos", "~/Downloads"]
trusted_domains = ["youtube.com", "youtu.be", "twitch.tv"]
require_tls = false
auto_ready_on_load = true
pause_on_leave = true
filename_privacy = "SendRaw"
filesize_privacy = "SendHashed"

[sync]
rewind_threshold = 4.0
fastforward_threshold = 5.0
slowdown_threshold = 1.5
slowdown_reset_threshold = 0.1
slowdown_rate = 0.95

[ui]
show_hud_on_start = true
chat_fade_seconds = 10
chat_max_visible = 8
use_ime_bar_for_chat = true

[profiles.public]
host = "syncplay.pl"
port = 8999
username = "gyara"
room = "lobby"
"#;
        let parsed: AppConfig = toml::from_str(raw).unwrap();
        assert_eq!(parsed.default.filesize_privacy, PrivacyMode::SendHashed);
        assert!(parsed.default.auto_play_when_all_ready);
        assert_eq!(parsed.default.ready_countdown_secs, 3);
        assert_eq!(parsed.profiles["public"].username, "gyara");
        assert!(parsed.ui.autohide_hud_on_play);
    }
}
