use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{AppConfig, ConfigError, ServerProfile};

#[derive(Debug, Error)]
pub enum LauncherError {
    #[error("Failed to spawn or communicate with syncplay-launcher: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse syncplay-launcher output JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("syncplay-launcher exited with status {0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherProfile {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub room: String,
    #[serde(default)]
    pub server_password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherRequest {
    pub selected_profile: String,
    pub profiles: BTreeMap<String, LauncherProfile>,
    pub require_tls: bool,
    pub show_launcher_on_start: bool,
    pub media_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LauncherResponse {
    Connect {
        profile_name: String,
        host: String,
        port: u16,
        username: String,
        room: String,
        server_password: Option<String>,
        require_tls: bool,
        save_config: bool,
        show_launcher_on_start: bool,
    },
    OpenSettings,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherConnect {
    pub profile_name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub room: String,
    pub server_password: Option<String>,
    pub require_tls: bool,
    pub save_config: bool,
    pub show_launcher_on_start: bool,
}

/// Resolves the `syncplay-launcher` binary path from env, sibling executable, or `PATH`.
pub fn resolve_launcher_binary() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("SYNCPLAY_LAUNCHER") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("syncplay-launcher");
            if sibling.exists() {
                return Some(sibling);
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("syncplay-launcher");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Runs `syncplay-launcher` and returns `Ok(None)` if the binary cannot be found.
pub async fn run_launcher_dialog(
    req: &LauncherRequest,
) -> Result<Option<LauncherResponse>, LauncherError> {
    let Some(bin) = resolve_launcher_binary() else {
        return Ok(None);
    };

    let mut child = Command::new(&bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        let payload = serde_json::to_string(req)?;
        stdin.write_all(payload.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.shutdown().await?;
    }

    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(LauncherError::Failed(output.status.to_string()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout.lines().rev().find(|l| !l.trim().is_empty()) else {
        return Ok(Some(LauncherResponse::Cancel));
    };

    let resp: LauncherResponse = serde_json::from_str(line.trim())?;
    Ok(Some(resp))
}

/// Updates `AppConfig` from a launcher selection and persists `config.toml` if requested.
pub fn apply_launcher_selection(
    config: &mut AppConfig,
    cfg_path: &Path,
    selection: &LauncherConnect,
) -> Result<(), ConfigError> {
    config.profiles.insert(
        selection.profile_name.clone(),
        ServerProfile {
            host: selection.host.clone(),
            port: selection.port,
            username: selection.username.clone(),
            room: selection.room.clone(),
            server_password: selection.server_password.clone(),
        },
    );
    config.default.profile = selection.profile_name.clone();
    config.default.require_tls = selection.require_tls;
    config.ui.show_launcher_on_start = selection.show_launcher_on_start;

    if selection.save_config {
        config.save(cfg_path)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn apply_selection_updates_and_persists_config() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("syncplay_mpv_launcher_{nonce}"));
        let cfg_path = dir.join("config.toml");

        let mut cfg = AppConfig::default();
        let selection = LauncherConnect {
            profile_name: "friends".to_string(),
            host: "sync.example.org".to_string(),
            port: 9001,
            username: "alice".to_string(),
            room: "anime".to_string(),
            server_password: Some("opensesame".to_string()),
            require_tls: true,
            save_config: true,
            show_launcher_on_start: false,
        };

        apply_launcher_selection(&mut cfg, &cfg_path, &selection).unwrap();

        assert_eq!(cfg.default.profile, "friends");
        assert!(cfg.default.require_tls);
        assert!(!cfg.ui.show_launcher_on_start);

        let reloaded = AppConfig::load_or_create(&cfg_path, false).unwrap();
        assert_eq!(reloaded.default.profile, "friends");
        assert!(reloaded.default.require_tls);
        assert!(!reloaded.ui.show_launcher_on_start);
        assert_eq!(reloaded.profiles["friends"].host, "sync.example.org");
        assert_eq!(reloaded.profiles["friends"].port, 9001);
        assert_eq!(
            reloaded.profiles["friends"].server_password.as_deref(),
            Some("opensesame")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
