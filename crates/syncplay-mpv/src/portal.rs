use std::path::PathBuf;

use ashpd::desktop::file_chooser::SelectedFiles;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::zbus::export::futures_util::StreamExt;
use ashpd::WindowIdentifier;
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::config::{parse_chat_shortcut, ParsedShortcut};

pub const CHAT_SHORTCUT_ID: &str = "open_chat";

#[derive(Debug, Error)]
pub enum PortalError {
    #[error("xdg-desktop-portal file chooser failed: {0}")]
    Ashpd(#[from] ashpd::Error),
}

/// Opens the native desktop portal file chooser (e.g. KDE Plasma portal) for adding media files.
pub async fn pick_media_files() -> Result<Vec<PathBuf>, PortalError> {
    let response = SelectedFiles::open_file()
        .title("Add Files to Syncplay Shared Playlist")
        .accept_label("Add")
        .modal(true)
        .multiple(true)
        .send()
        .await?
        .response()?;

    let mut paths = Vec::new();
    for uri in response.uris() {
        if let Ok(path) = uri.to_file_path() {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn has_desktop_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

async fn bind_global_chat_shortcut(
    parsed: &ParsedShortcut,
    force_rebind: bool,
) -> Result<
    (
        ashpd::desktop::Session<'static, GlobalShortcuts<'static>>,
        GlobalShortcuts<'static>,
    ),
    ashpd::Error,
> {
    let portal = GlobalShortcuts::new().await?;
    let session = portal.create_session().await?;

    let mut needs_bind = force_rebind;
    if !needs_bind {
        match portal.list_shortcuts(&session).await {
            Ok(req) => match req.response() {
                Ok(list) => {
                    let existing = list.shortcuts().iter().find(|s| s.id() == CHAT_SHORTCUT_ID);
                    match existing {
                        None => needs_bind = true,
                        Some(shortcut) => {
                            let desc = shortcut.trigger_description().trim();
                            if !desc.is_empty() && !parsed.matches_portal_trigger_desc(desc) {
                                needs_bind = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    debug!(error = %err, "GlobalShortcuts list_shortcuts response failed; attempting bind");
                    needs_bind = true;
                }
            },
            Err(err) => {
                debug!(error = %err, "GlobalShortcuts list_shortcuts failed; attempting bind");
                needs_bind = true;
            }
        }
    }

    if needs_bind {
        let new_shortcut = NewShortcut::new(CHAT_SHORTCUT_ID, "Open Syncplay chat input")
            .preferred_trigger(Some(parsed.xdg_trigger.as_str()));
        match portal
            .bind_shortcuts(&session, &[new_shortcut], &WindowIdentifier::default())
            .await
        {
            Ok(req) => match req.response() {
                Ok(bound) => {
                    let trigger = bound
                        .shortcuts()
                        .iter()
                        .find(|s| s.id() == CHAT_SHORTCUT_ID)
                        .map(|s| s.trigger_description().to_string())
                        .unwrap_or_default();
                    info!(
                        shortcut = %parsed.canonical,
                        portal_trigger = %trigger,
                        "registered XDG GlobalShortcuts chat hotkey"
                    );
                }
                Err(err) => {
                    warn!(error = %err, "GlobalShortcuts bind_shortcuts canceled or rejected");
                }
            },
            Err(err) => {
                warn!(error = %err, "GlobalShortcuts bind_shortcuts request failed");
            }
        }
    } else {
        info!(
            shortcut = %parsed.canonical,
            "using existing XDG GlobalShortcuts chat hotkey binding"
        );
    }

    Ok((session, portal))
}

/// Supervises the system-wide XDG Desktop Portal `GlobalShortcuts` session for opening chat.
pub async fn global_shortcut_supervisor(
    mut shortcut_rx: watch::Receiver<String>,
    trigger_tx: mpsc::UnboundedSender<()>,
) {
    let mut force_rebind = false;

    loop {
        let raw = shortcut_rx.borrow_and_update().clone();
        if !has_desktop_session() {
            debug!("no desktop display detected; skipping XDG GlobalShortcuts registration");
            if shortcut_rx.changed().await.is_err() {
                return;
            }
            continue;
        }

        let parsed = match parse_chat_shortcut(&raw) {
            Ok(Some(p)) => p,
            Ok(None) => {
                debug!("global chat shortcut disabled (empty configuration)");
                if shortcut_rx.changed().await.is_err() {
                    return;
                }
                force_rebind = true;
                continue;
            }
            Err(err) => {
                warn!(error = %err, shortcut = %raw, "invalid configured global chat shortcut");
                if shortcut_rx.changed().await.is_err() {
                    return;
                }
                force_rebind = true;
                continue;
            }
        };

        let (session, portal) = match bind_global_chat_shortcut(&parsed, force_rebind).await {
            Ok(res) => res,
            Err(err) => {
                info!(
                    error = %err,
                    "XDG GlobalShortcuts portal unavailable; falling back to in-mpv keybinding"
                );
                if shortcut_rx.changed().await.is_err() {
                    return;
                }
                force_rebind = true;
                continue;
            }
        };
        force_rebind = false;

        let Ok(activated_stream) = portal.receive_activated().await else {
            warn!("failed to subscribe to GlobalShortcuts Activated signal");
            let _ = session.close().await;
            if shortcut_rx.changed().await.is_err() {
                return;
            }
            force_rebind = true;
            continue;
        };

        let session_path = serde_json::to_value(&session)
            .ok()
            .and_then(|v| v.as_str().map(ToString::to_string));

        let mut activated = std::pin::pin!(activated_stream);
        loop {
            tokio::select! {
                maybe_ev = activated.next() => {
                    match maybe_ev {
                        Some(ev) => {
                            let same_session = session_path
                                .as_deref()
                                .is_none_or(|p| p == ev.session_handle().as_str());
                            if same_session && ev.shortcut_id() == CHAT_SHORTCUT_ID {
                                let _ = trigger_tx.send(());
                            }
                        }
                        None => break,
                    }
                }
                changed = shortcut_rx.changed() => {
                    let _ = session.close().await;
                    if changed.is_err() {
                        return;
                    }
                    force_rebind = true;
                    break;
                }
            }
        }
    }
}
