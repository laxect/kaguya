use std::path::PathBuf;
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum BarCommand<'a> {
    Show {
        mode: &'a str,
        prompt: &'a str,
        initial: &'a str,
    },
    Hide,
    Quit,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum RawBarEvent {
    Ready,
    Submit { mode: String, text: String },
    Cancel { mode: String },
}

#[derive(Debug, Clone)]
pub enum ImeEvent {
    Submit { mode: String, text: String },
    Cancel { mode: String },
    Exited,
}

/// Manages the warm `syncplay-ime-bar` child process over `stdin`/`stdout` JSON lines.
pub struct ImeBridge {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    available: bool,
}

impl ImeBridge {
    /// Spawns `syncplay-ime-bar` if Wayland is active, enabled, and the binary is found.
    pub async fn spawn_if_enabled(enabled: bool) -> (Self, mpsc::UnboundedReceiver<ImeEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();

        if !enabled {
            return (Self::disabled(), rx);
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            debug!("WAYLAND_DISPLAY unset; skipping syncplay-ime-bar");
            return (Self::disabled(), rx);
        }

        let Some(bin) = resolve_ime_bar_binary() else {
            warn!("syncplay-ime-bar binary not found; falling back to mp.input");
            return (Self::disabled(), rx);
        };

        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        match cmd.spawn() {
            Ok(mut child) => {
                let stdin = child.stdin.take();
                let stdout = child.stdout.take();
                if let Some(stdout) = stdout {
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stdout).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<RawBarEvent>(trimmed) {
                                Ok(RawBarEvent::Ready) => {
                                    info!("syncplay-ime-bar warm overlay ready");
                                }
                                Ok(RawBarEvent::Submit { mode, text }) => {
                                    let _ = tx.send(ImeEvent::Submit { mode, text });
                                }
                                Ok(RawBarEvent::Cancel { mode }) => {
                                    let _ = tx.send(ImeEvent::Cancel { mode });
                                }
                                Err(err) => {
                                    warn!(error = %err, line = %trimmed, "invalid JSON from syncplay-ime-bar");
                                }
                            }
                        }
                        let _ = tx.send(ImeEvent::Exited);
                    });
                }

                (
                    Self {
                        child: Some(child),
                        stdin,
                        available: true,
                    },
                    rx,
                )
            }
            Err(err) => {
                warn!(bin = %bin.display(), error = %err, "failed to start syncplay-ime-bar");
                (Self::disabled(), rx)
            }
        }
    }

    fn disabled() -> Self {
        Self {
            child: None,
            stdin: None,
            available: false,
        }
    }

    pub fn is_available(&self) -> bool {
        self.available && self.stdin.is_some()
    }

    pub fn mark_exited(&mut self) {
        self.available = false;
        self.stdin = None;
    }

    pub async fn show(&mut self, mode: &str, prompt: &str, initial: &str) -> bool {
        self.send_cmd(&BarCommand::Show {
            mode,
            prompt,
            initial,
        })
        .await
    }

    pub async fn hide(&mut self) -> bool {
        self.send_cmd(&BarCommand::Hide).await
    }

    pub async fn shutdown(&mut self) {
        let _ = self.send_cmd(&BarCommand::Quit).await;
        self.stdin = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }

    async fn send_cmd(&mut self, cmd: &BarCommand<'_>) -> bool {
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        let Ok(mut line) = serde_json::to_string(cmd) else {
            return false;
        };
        line.push('\n');
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            self.mark_exited();
            return false;
        }
        true
    }
}

fn resolve_ime_bar_binary() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("SYNCPLAY_IME_BAR") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("syncplay-ime-bar");
            if sibling.exists() {
                return Some(sibling);
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("syncplay-ime-bar");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }

    None
}
