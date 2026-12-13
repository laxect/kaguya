use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Parser;
use syncplay_mpv::app::{self, RunOptions};
use syncplay_mpv::config::{AppConfig, ConfigError};
use syncplay_mpv::config_bridge::{run_config_dialog, ConfigPanelResponse};
use syncplay_mpv::launcher_bridge::{
    apply_launcher_selection, run_launcher_dialog, LauncherConnect, LauncherProfile,
    LauncherRequest, LauncherResponse,
};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "syncplay-mpv",
    version,
    about = "Single-window Syncplay client running directly inside mpv with Wayland IME overlay"
)]
struct Cli {
    /// Media files or stream URLs to play and queue
    #[arg(value_name = "FILES")]
    files: Vec<String>,

    /// Path to TOML config file (defaults to ~/.config/syncplay-mpv/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Server profile name from config.toml
    #[arg(long, short = 'P')]
    profile: Option<String>,

    /// Override server hostname (or host:port)
    #[arg(long)]
    host: Option<String>,

    /// Override server port
    #[arg(long)]
    port: Option<u16>,

    /// Override Syncplay room name
    #[arg(long, short = 'r')]
    room: Option<String>,

    /// Override Syncplay username
    #[arg(long, short = 'u')]
    username: Option<String>,

    /// Override Syncplay server password
    #[arg(long)]
    password: Option<String>,

    /// Require STARTTLS and abort if server refuses TLS
    #[arg(long)]
    require_tls: bool,

    /// Allow plaintext even if config sets require_tls = true
    #[arg(long, conflicts_with = "require_tls")]
    no_tls_required: bool,

    /// Always show the startup server/room launcher dialog before launching mpv
    #[arg(long)]
    launcher: bool,

    /// Skip the startup server/room launcher dialog and connect directly
    #[arg(long, conflicts_with = "launcher")]
    no_launcher: bool,

    /// Disable spawning the GTK4 Wayland IME input bar
    #[arg(long)]
    no_ime_bar: bool,

    /// Attach to an existing mpv Unix IPC socket instead of spawning mpv
    #[arg(long)]
    ipc_socket: Option<PathBuf>,

    /// Extra argument passed through to spawned mpv (repeatable)
    #[arg(long = "mpv-arg")]
    mpv_args: Vec<String>,

    /// Open the GTK4 settings/config panel, save config.toml, and exit
    #[arg(long)]
    settings: bool,
}

struct ResolvedConnection {
    profile_name: String,
    host: String,
    port: u16,
    room: String,
    username: String,
    server_password: Option<String>,
    require_tls: bool,
}

fn resolve_connection(config: &AppConfig, cli: &Cli) -> Result<ResolvedConnection, ConfigError> {
    let (profile_name, profile) = config.active_profile(cli.profile.as_deref())?;

    let (host, port_from_host) = if let Some(h) = &cli.host {
        if let Some((h_part, p_part)) = h.rsplit_once(':') {
            if let Ok(parsed_port) = p_part.parse::<u16>() {
                (h_part.to_string(), Some(parsed_port))
            } else {
                (h.clone(), None)
            }
        } else {
            (h.clone(), None)
        }
    } else {
        (profile.host, None)
    };

    let port = cli.port.or(port_from_host).unwrap_or(profile.port);
    let room = cli.room.clone().unwrap_or(profile.room);
    let username = cli.username.clone().unwrap_or(profile.username);
    let server_password = cli.password.clone().or(profile.server_password);

    let require_tls = if cli.require_tls {
        true
    } else if cli.no_tls_required {
        false
    } else {
        config.default.require_tls
    };

    Ok(ResolvedConnection {
        profile_name,
        host,
        port,
        room,
        username,
        server_password,
        require_tls,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let cfg_path = cli
        .config
        .clone()
        .unwrap_or_else(AppConfig::default_config_path);
    let mut config = AppConfig::load_or_create(&cfg_path, true)?;

    if cli.settings {
        match run_config_dialog(&cfg_path, &config).await? {
            Some(ConfigPanelResponse::Save { config: updated }) => {
                updated.save(&cfg_path)?;
            }
            Some(ConfigPanelResponse::Cancel) => {}
            None => {
                return Err("syncplay-config binary not found".into());
            }
        }
        return Ok(());
    }

    let resolved = resolve_connection(&config, &cli)?;
    let mut profile_name = resolved.profile_name;
    let mut host = resolved.host;
    let mut port = resolved.port;
    let mut room = resolved.room;
    let mut username = resolved.username;
    let mut server_password = resolved.server_password;
    let mut require_tls = resolved.require_tls;

    let has_gui =
        std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
    let should_show_launcher = cli.launcher
        || (!cli.no_launcher
            && config.ui.show_launcher_on_start
            && cli.ipc_socket.is_none()
            && has_gui);

    if should_show_launcher {
        loop {
            let mut profiles: BTreeMap<String, LauncherProfile> = config
                .profiles
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        LauncherProfile {
                            host: v.host.clone(),
                            port: v.port,
                            username: v.username.clone(),
                            room: v.room.clone(),
                            server_password: v.server_password.clone(),
                        },
                    )
                })
                .collect();

            // Pre-populate the selected profile with any CLI overrides.
            profiles.insert(
                profile_name.clone(),
                LauncherProfile {
                    host: host.clone(),
                    port,
                    username: username.clone(),
                    room: room.clone(),
                    server_password: server_password.clone(),
                },
            );

            let req = LauncherRequest {
                selected_profile: profile_name.clone(),
                profiles,
                require_tls,
                show_launcher_on_start: config.ui.show_launcher_on_start,
                media_files: cli.files.clone(),
            };

            match run_launcher_dialog(&req).await {
                Ok(Some(LauncherResponse::Cancel)) => {
                    info!("launcher canceled by user; exiting");
                    return Ok(());
                }
                Ok(Some(LauncherResponse::OpenSettings)) => {
                    match run_config_dialog(&cfg_path, &config).await {
                        Ok(Some(ConfigPanelResponse::Save { config: updated })) => {
                            if let Err(err) = updated.save(&cfg_path) {
                                warn!(error = %err, "failed to save configuration");
                            }
                            config = *updated;
                            let next = resolve_connection(&config, &cli)?;
                            profile_name = next.profile_name;
                            host = next.host;
                            port = next.port;
                            room = next.room;
                            username = next.username;
                            server_password = next.server_password;
                            require_tls = next.require_tls;
                        }
                        Ok(Some(ConfigPanelResponse::Cancel)) => {}
                        Ok(None) => {
                            warn!("syncplay-config binary not found");
                        }
                        Err(err) => {
                            warn!(error = %err, "syncplay-config failed");
                        }
                    }
                    continue;
                }
                Ok(Some(LauncherResponse::Connect {
                    profile_name: next_profile,
                    host: next_host,
                    port: next_port,
                    username: next_username,
                    room: next_room,
                    server_password: next_password,
                    require_tls: next_tls,
                    save_config,
                    show_launcher_on_start,
                })) => {
                    let selection = LauncherConnect {
                        profile_name: next_profile.clone(),
                        host: next_host.clone(),
                        port: next_port,
                        username: next_username.clone(),
                        room: next_room.clone(),
                        server_password: next_password.clone(),
                        require_tls: next_tls,
                        save_config,
                        show_launcher_on_start,
                    };
                    if let Err(err) = apply_launcher_selection(&mut config, &cfg_path, &selection) {
                        warn!(error = %err, "failed to save launcher configuration");
                    }
                    profile_name = next_profile;
                    host = next_host;
                    port = next_port;
                    username = next_username;
                    room = next_room;
                    server_password = next_password;
                    require_tls = next_tls;
                    break;
                }
                Ok(None) => {
                    warn!("syncplay-launcher binary not found; connecting directly");
                    break;
                }
                Err(err) => {
                    warn!(error = %err, "syncplay-launcher failed; connecting directly");
                    break;
                }
            }
        }
    }

    let use_ime_bar = !cli.no_ime_bar && config.ui.use_ime_bar_for_chat;

    let opts = RunOptions {
        config,
        config_path: cfg_path,
        profile_name,
        host,
        port,
        username,
        room,
        server_password,
        require_tls,
        use_ime_bar,
        ipc_socket: cli.ipc_socket,
        media_args: cli.files,
        extra_mpv_args: cli.mpv_args,
        extra_ca_certs: Vec::new(),
    };

    app::run(opts).await
}
