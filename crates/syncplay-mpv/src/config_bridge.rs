use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::AppConfig;

#[derive(Debug, Error)]
pub enum ConfigBridgeError {
    #[error("Failed to spawn or communicate with syncplay-config: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse syncplay-config output JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("syncplay-config exited with status {0}")]
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigPanelRequest {
    pub config_path: String,
    pub config: AppConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ConfigPanelResponse {
    Save { config: Box<AppConfig> },
    Cancel,
}

/// Resolves the `syncplay-config` binary path from env, sibling executable, or `PATH`.
pub fn resolve_config_binary() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("SYNCPLAY_CONFIG") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("syncplay-config");
            if sibling.exists() {
                return Some(sibling);
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("syncplay-config");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Runs `syncplay-config` and returns `Ok(None)` if the binary cannot be found.
pub async fn run_config_dialog(
    cfg_path: &Path,
    config: &AppConfig,
) -> Result<Option<ConfigPanelResponse>, ConfigBridgeError> {
    let Some(bin) = resolve_config_binary() else {
        return Ok(None);
    };

    let req = ConfigPanelRequest {
        config_path: cfg_path.display().to_string(),
        config: config.clone(),
    };

    let mut child = Command::new(&bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        let payload = serde_json::to_string(&req)?;
        stdin.write_all(payload.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.shutdown().await?;
    }

    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(ConfigBridgeError::Failed(output.status.to_string()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout.lines().rev().find(|l| !l.trim().is_empty()) else {
        return Ok(Some(ConfigPanelResponse::Cancel));
    };

    let resp: ConfigPanelResponse = serde_json::from_str(line.trim())?;
    Ok(Some(resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_panel_request_and_response_roundtrip_with_app_config() {
        let cfg = AppConfig::default();
        let req = ConfigPanelRequest {
            config_path: "/tmp/config.toml".to_string(),
            config: cfg.clone(),
        };
        let req_json = serde_json::to_string(&req).unwrap();
        let decoded_req: ConfigPanelRequest = serde_json::from_str(&req_json).unwrap();
        assert_eq!(decoded_req.config_path, "/tmp/config.toml");
        assert_eq!(decoded_req.config.default.profile, cfg.default.profile);
        assert_eq!(
            decoded_req.config.ui.autohide_hud_on_play,
            cfg.ui.autohide_hud_on_play
        );

        let resp = ConfigPanelResponse::Save {
            config: Box::new(cfg),
        };
        let resp_json = serde_json::to_string(&resp).unwrap();
        let decoded_resp: ConfigPanelResponse = serde_json::from_str(&resp_json).unwrap();
        match decoded_resp {
            ConfigPanelResponse::Save { config } => {
                assert_eq!(config.default.profile, "public");
            }
            ConfigPanelResponse::Cancel => panic!("expected Save variant"),
        }
    }
}
