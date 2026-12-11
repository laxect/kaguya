use std::path::PathBuf;

use ashpd::desktop::file_chooser::SelectedFiles;
use thiserror::Error;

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
