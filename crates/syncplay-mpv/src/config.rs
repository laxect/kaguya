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
    #[serde(default = "default_chat_shortcut")]
    pub chat_shortcut: String,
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

fn default_chat_shortcut() -> String {
    "Super+c".to_string()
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
            chat_shortcut: default_chat_shortcut(),
        }
    }
}

/// Normalized representation of a user-configured shortcut across config, XDG Portal, and `mpv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShortcut {
    pub canonical: String,
    pub xdg_trigger: String,
    pub mpv_binding: String,
}

impl ParsedShortcut {
    /// Checks whether an XDG portal `trigger_description` likely refers to this shortcut.
    pub fn matches_portal_trigger_desc(&self, desc: &str) -> bool {
        let normalized = desc.trim().replace(", ", "+").replace(',', "+");
        parse_chat_shortcut(&normalized)
            .ok()
            .flatten()
            .is_some_and(|p| p.canonical == self.canonical)
    }
}

/// Parses a human-readable shortcut specification (such as `"Super+c"` or `"Ctrl+Alt+Space"`).
/// Returns `Ok(None)` when empty (disabled).
pub fn parse_chat_shortcut(raw: &str) -> Result<Option<ParsedShortcut>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!("Invalid shortcut `{trimmed}`: empty key segment"));
    }

    let (mods, key_raw) = parts.split_at(parts.len() - 1);
    let key_raw = key_raw[0];

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_mod = false;

    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "super" | "meta" | "logo" | "win" | "mod4" => super_mod = true,
            _ => return Err(format!("Unknown shortcut modifier `{m}` in `{trimmed}`")),
        }
    }

    if matches!(
        key_raw.to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "alt" | "shift" | "super" | "meta" | "logo" | "win" | "mod4"
    ) {
        return Err(format!(
            "Shortcut `{trimmed}` must end with a non-modifier key"
        ));
    }

    let (display_key, xdg_key, mpv_key) = normalize_trigger_key(key_raw)?;

    let mut canonical_parts: Vec<String> = Vec::new();
    let mut xdg_parts: Vec<String> = Vec::new();
    let mut mpv_parts: Vec<String> = Vec::new();

    if ctrl {
        canonical_parts.push("Ctrl".to_string());
        xdg_parts.push("CTRL".to_string());
        mpv_parts.push("Ctrl".to_string());
    }
    if alt {
        canonical_parts.push("Alt".to_string());
        xdg_parts.push("ALT".to_string());
        mpv_parts.push("Alt".to_string());
    }
    if shift {
        canonical_parts.push("Shift".to_string());
        xdg_parts.push("SHIFT".to_string());
        mpv_parts.push("Shift".to_string());
    }
    if super_mod {
        canonical_parts.push("Super".to_string());
        xdg_parts.push("LOGO".to_string());
        mpv_parts.push("Meta".to_string());
    }

    canonical_parts.push(display_key);
    xdg_parts.push(xdg_key);
    mpv_parts.push(mpv_key);

    Ok(Some(ParsedShortcut {
        canonical: canonical_parts.join("+"),
        xdg_trigger: xdg_parts.join("+"),
        mpv_binding: mpv_parts.join("+"),
    }))
}

fn normalize_trigger_key(raw: &str) -> Result<(String, String, String), String> {
    if raw.chars().count() == 1 {
        let ch = raw.chars().next().unwrap();
        if ch.is_ascii_alphanumeric() {
            let lower = ch.to_ascii_lowercase().to_string();
            return Ok((lower.clone(), lower.clone(), lower));
        }
    }

    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "space" => Ok(("Space".into(), "space".into(), "SPACE".into())),
        "return" | "enter" => Ok(("Return".into(), "Return".into(), "ENTER".into())),
        "tab" => Ok(("Tab".into(), "Tab".into(), "TAB".into())),
        "escape" | "esc" => Ok(("Escape".into(), "Escape".into(), "ESC".into())),
        "backspace" | "bs" => Ok(("BackSpace".into(), "BackSpace".into(), "BS".into())),
        "comma" | "," => Ok(("comma".into(), "comma".into(), ",".into())),
        "period" | "." => Ok(("period".into(), "period".into(), ".".into())),
        "slash" | "/" => Ok(("slash".into(), "slash".into(), "/".into())),
        "minus" | "-" => Ok(("minus".into(), "minus".into(), "-".into())),
        "equal" | "=" => Ok(("equal".into(), "equal".into(), "=".into())),
        "plus" => Ok(("plus".into(), "plus".into(), "+".into())),
        _ => {
            if let Some(rest) = lower.strip_prefix('f') {
                if let Ok(n) = rest.parse::<u8>() {
                    if (1..=12).contains(&n) {
                        let fn_key = format!("F{n}");
                        return Ok((fn_key.clone(), fn_key.clone(), fn_key));
                    }
                }
            }
            if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_graphic()) {
                Ok((raw.to_string(), raw.to_string(), raw.to_string()))
            } else {
                Err(format!("Unsupported shortcut trigger key `{raw}`"))
            }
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
        assert_eq!(parsed.ui.chat_shortcut, "Super+c");
        assert!((parsed.sync.slowdown_rate - 0.95).abs() < 1e-6);
    }

    #[test]
    fn parses_chat_shortcuts_to_xdg_and_mpv_formats() {
        let p = parse_chat_shortcut("Super+c").unwrap().unwrap();
        assert_eq!(p.canonical, "Super+c");
        assert_eq!(p.xdg_trigger, "LOGO+c");
        assert_eq!(p.mpv_binding, "Meta+c");
        assert!(p.matches_portal_trigger_desc("Meta+C"));
        assert!(p.matches_portal_trigger_desc("SUPER, C"));
        assert!(p.matches_portal_trigger_desc("LOGO+c"));
        assert!(!p.matches_portal_trigger_desc("Ctrl+c"));

        let p2 = parse_chat_shortcut("meta+C").unwrap().unwrap();
        assert_eq!(p2, p);

        let p3 = parse_chat_shortcut("Ctrl+Alt+Space").unwrap().unwrap();
        assert_eq!(p3.canonical, "Ctrl+Alt+Space");
        assert_eq!(p3.xdg_trigger, "CTRL+ALT+space");
        assert_eq!(p3.mpv_binding, "Ctrl+Alt+SPACE");

        let p4 = parse_chat_shortcut("Shift+F2").unwrap().unwrap();
        assert_eq!(p4.canonical, "Shift+F2");
        assert_eq!(p4.xdg_trigger, "SHIFT+F2");
        assert_eq!(p4.mpv_binding, "Shift+F2");

        assert_eq!(parse_chat_shortcut("   ").unwrap(), None);
        assert!(parse_chat_shortcut("Super+").is_err());
        assert!(parse_chat_shortcut("Super").is_err());
        assert!(parse_chat_shortcut("UnknownMod+c").is_err());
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
