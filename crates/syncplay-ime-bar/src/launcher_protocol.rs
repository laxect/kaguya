use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const PUBLIC_SERVERS: &[(&str, &str)] = &[
    ("Custom...", ""),
    ("syncplay.pl:8999 (Public)", "syncplay.pl:8999"),
    ("syncplay.pl:8998 (Public)", "syncplay.pl:8998"),
    ("syncplay.pl:8997 (Public)", "syncplay.pl:8997"),
    ("syncplay.pl:8996 (Public)", "syncplay.pl:8996"),
    ("syncplay.pl:8995 (Public)", "syncplay.pl:8995"),
];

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
    #[serde(default)]
    pub require_tls: bool,
    #[serde(default = "default_true")]
    pub show_launcher_on_start: bool,
    #[serde(default)]
    pub media_files: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl Default for LauncherRequest {
    fn default() -> Self {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "public".to_string(),
            LauncherProfile {
                host: "syncplay.pl".to_string(),
                port: 8999,
                username: "syncplay_user".to_string(),
                room: "lobby".to_string(),
                server_password: None,
            },
        );
        Self {
            selected_profile: "public".to_string(),
            profiles,
            require_tls: false,
            show_launcher_on_start: true,
            media_files: Vec::new(),
        }
    }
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

/// Parses `host:port`, bare `host` (using `default_port`), or `[ipv6]:port`.
pub fn parse_host_port(raw: &str, default_port: u16) -> Result<(String, u16), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Server address cannot be empty".to_string());
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, after_bracket)) = rest.split_once(']') else {
            return Err("Invalid IPv6 bracket syntax".to_string());
        };
        let host = host.trim();
        if host.is_empty() {
            return Err("Server host cannot be empty".to_string());
        }
        if after_bracket.is_empty() {
            return Ok((host.to_string(), default_port));
        }
        let Some(port_str) = after_bracket.strip_prefix(':') else {
            return Err("Expected ':port' after ']'".to_string());
        };
        let port = parse_port(port_str)?;
        return Ok((host.to_string(), port));
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if host.contains(':') {
            return Err("Wrap IPv6 addresses in brackets, e.g. [::1]:8999".to_string());
        }
        let host = host.trim();
        if host.is_empty() {
            return Err("Server host cannot be empty".to_string());
        }
        let port = parse_port(port_str)?;
        return Ok((host.to_string(), port));
    }

    Ok((trimmed.to_string(), default_port))
}

fn parse_port(raw: &str) -> Result<u16, String> {
    let port: u16 = raw
        .trim()
        .parse()
        .map_err(|_| format!("Invalid port number: '{}'", raw.trim()))?;
    if port == 0 {
        return Err("Port must be between 1 and 65535".to_string());
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_port_variants() {
        assert_eq!(
            parse_host_port("syncplay.pl:8998", 8999).unwrap(),
            ("syncplay.pl".to_string(), 8998)
        );
        assert_eq!(
            parse_host_port("example.com", 8999).unwrap(),
            ("example.com".to_string(), 8999)
        );
        assert_eq!(
            parse_host_port("[::1]:9000", 8999).unwrap(),
            ("::1".to_string(), 9000)
        );
        assert_eq!(
            parse_host_port("[2001:db8::1]", 8999).unwrap(),
            ("2001:db8::1".to_string(), 8999)
        );
        assert!(parse_host_port("", 8999).is_err());
        assert!(parse_host_port("syncplay.pl:0", 8999).is_err());
        assert!(parse_host_port("syncplay.pl:abc", 8999).is_err());
        assert!(parse_host_port(":8999", 8999).is_err());
    }

    #[test]
    fn roundtrips_launcher_request_and_response_with_cjk() {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "自宅".to_string(),
            LauncherProfile {
                host: "home.example.jp".to_string(),
                port: 8999,
                username: "太郎".to_string(),
                room: "アニメ部屋".to_string(),
                server_password: Some("secret".to_string()),
            },
        );
        let req = LauncherRequest {
            selected_profile: "自宅".to_string(),
            profiles,
            require_tls: true,
            show_launcher_on_start: false,
            media_files: vec!["第01話.mkv".to_string()],
        };
        let encoded_req = serde_json::to_string(&req).unwrap();
        let decoded_req: LauncherRequest = serde_json::from_str(&encoded_req).unwrap();
        assert_eq!(decoded_req, req);

        let resp = LauncherResponse::Connect {
            profile_name: "自宅".to_string(),
            host: "home.example.jp".to_string(),
            port: 8999,
            username: "太郎".to_string(),
            room: "アニメ部屋".to_string(),
            server_password: Some("secret".to_string()),
            require_tls: true,
            save_config: true,
            show_launcher_on_start: false,
        };
        let encoded_resp = serde_json::to_string(&resp).unwrap();
        let decoded_resp: LauncherResponse = serde_json::from_str(&encoded_resp).unwrap();
        assert_eq!(decoded_resp, resp);
    }
}
