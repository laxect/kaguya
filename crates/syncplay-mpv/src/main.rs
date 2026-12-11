use std::path::PathBuf;

use clap::Parser;
use syncplay_mpv::app::{self, RunOptions};
use syncplay_mpv::config::AppConfig;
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

    /// Disable spawning the GTK4 Wayland IME input bar
    #[arg(long)]
    no_ime_bar: bool,

    /// Attach to an existing mpv Unix IPC socket instead of spawning mpv
    #[arg(long)]
    ipc_socket: Option<PathBuf>,

    /// Extra argument passed through to spawned mpv (repeatable)
    #[arg(long = "mpv-arg")]
    mpv_args: Vec<String>,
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
    let config = AppConfig::load_or_create(&cfg_path, true)?;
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
        (profile.host.clone(), None)
    };

    let port = cli.port.or(port_from_host).unwrap_or(profile.port);
    let room = cli.room.unwrap_or(profile.room);
    let username = cli.username.unwrap_or(profile.username);
    let server_password = cli.password.or(profile.server_password);

    let require_tls = if cli.require_tls {
        true
    } else if cli.no_tls_required {
        false
    } else {
        config.default.require_tls
    };

    let use_ime_bar = !cli.no_ime_bar && config.ui.use_ime_bar_for_chat;

    let opts = RunOptions {
        config,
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
