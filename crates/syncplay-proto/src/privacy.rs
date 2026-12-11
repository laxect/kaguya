use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::wire::{FileInfo, FileSize};

/// Privacy setting controlling how filenames and file sizes are shared with peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PrivacyMode {
    #[default]
    SendRaw,
    SendHashed,
    DoNotSend,
}

impl PrivacyMode {
    /// Cycles through `SendRaw -> SendHashed -> DoNotSend -> SendRaw`.
    pub fn next(self) -> Self {
        match self {
            Self::SendRaw => Self::SendHashed,
            Self::SendHashed => Self::DoNotSend,
            Self::DoNotSend => Self::SendRaw,
        }
    }

    /// Short human-readable label for the HUD and menus.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SendRaw => "SendRaw",
            Self::SendHashed => "SendHashed",
            Self::DoNotSend => "DoNotSend",
        }
    }
}

/// Local media metadata extracted from `mpv` / filesystem.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalMediaFile {
    pub name: String,
    pub duration: f64,
    pub size: u64,
}

/// Comparison result between the local loaded media and a peer's loaded media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileMatchStatus {
    Match,
    NameMismatch,
    SizeMismatch,
    Unknown,
}

/// Computes Syncplay's 12-character truncated lowercase SHA-256 hex digest (`hashStr`).
pub fn hash_str_12(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let full = hex::encode(digest);
    full[..12].to_string()
}

/// Returns `true` if `s` looks like an HTTP(S) stream URL rather than a local filesystem path.
pub fn is_http_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// Extracts a safe filename (basename only for local paths; full URL for HTTP/HTTPS).
pub fn sanitize_media_name(raw_name_or_path: &str) -> String {
    if is_http_url(raw_name_or_path) {
        return raw_name_or_path.to_string();
    }
    Path::new(raw_name_or_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_name_or_path)
        .to_string()
}

/// Encodes a filename or stream URL according to the configured [`PrivacyMode`].
pub fn encode_filename(raw_name_or_url: &str, mode: PrivacyMode) -> String {
    let clean = sanitize_media_name(raw_name_or_url);
    match mode {
        PrivacyMode::SendRaw => clean,
        PrivacyMode::SendHashed => {
            if clean.is_empty() {
                String::new()
            } else {
                hash_str_12(&clean)
            }
        }
        PrivacyMode::DoNotSend => String::new(),
    }
}

/// Encodes a file byte size according to the configured [`PrivacyMode`].
pub fn encode_filesize(bytes: u64, mode: PrivacyMode) -> FileSize {
    match mode {
        PrivacyMode::SendRaw => FileSize::Bytes(bytes),
        PrivacyMode::SendHashed => FileSize::Hashed(hash_str_12(&bytes.to_string())),
        PrivacyMode::DoNotSend => FileSize::Bytes(0),
    }
}

/// Builds an outbound [`FileInfo`] applying the configured filename and filesize privacy modes.
pub fn encode_file_info(
    local: &LocalMediaFile,
    filename_mode: PrivacyMode,
    filesize_mode: PrivacyMode,
) -> FileInfo {
    FileInfo {
        name: Some(encode_filename(&local.name, filename_mode)),
        duration: Some(local.duration),
        size: Some(encode_filesize(local.size, filesize_mode)),
    }
}

/// Compares the local media file with a peer's [`FileInfo`], accounting for hashed values.
pub fn files_match(local: Option<&LocalMediaFile>, remote: Option<&FileInfo>) -> FileMatchStatus {
    let (Some(local), Some(remote)) = (local, remote) else {
        return FileMatchStatus::Unknown;
    };

    let Some(remote_name) = remote.name.as_deref() else {
        return FileMatchStatus::Unknown;
    };

    if remote_name.is_empty() {
        return FileMatchStatus::Unknown;
    }

    let local_clean = sanitize_media_name(&local.name);
    let local_hashed = hash_str_12(&local_clean);
    let name_matches = remote_name == local_clean || remote_name == local_hashed;

    if !name_matches {
        return FileMatchStatus::NameMismatch;
    }

    match &remote.size {
        None => FileMatchStatus::Match,
        Some(FileSize::Bytes(0)) => FileMatchStatus::Match,
        Some(FileSize::Bytes(sz)) => {
            if *sz == local.size || local.size == 0 {
                FileMatchStatus::Match
            } else {
                FileMatchStatus::SizeMismatch
            }
        }
        Some(FileSize::Hashed(h)) => {
            if h.is_empty() || local.size == 0 || *h == hash_str_12(&local.size.to_string()) {
                FileMatchStatus::Match
            } else {
                FileMatchStatus::SizeMismatch
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_path_and_preserve_url() {
        assert_eq!(
            encode_filename("/home/user/Anime/ep01.mkv", PrivacyMode::SendRaw),
            "ep01.mkv"
        );
        assert_eq!(
            encode_filename("https://example.com/watch?v=123", PrivacyMode::SendRaw),
            "https://example.com/watch?v=123"
        );
    }

    #[test]
    fn hashed_filename_and_size_are_12_hex_chars() {
        let h_name = encode_filename("/tmp/ep01.mkv", PrivacyMode::SendHashed);
        assert_eq!(h_name.len(), 12);
        assert!(h_name.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(h_name, hash_str_12("ep01.mkv"));

        let h_size = encode_filesize(734_003_200, PrivacyMode::SendHashed);
        match h_size {
            FileSize::Hashed(ref s) => {
                assert_eq!(s.len(), 12);
                assert_eq!(s, &hash_str_12("734003200"));
            }
            _ => panic!("expected hashed size"),
        }
    }

    #[test]
    fn do_not_send_modes() {
        assert_eq!(encode_filename("ep01.mkv", PrivacyMode::DoNotSend), "");
        assert_eq!(
            encode_filesize(12345, PrivacyMode::DoNotSend),
            FileSize::Bytes(0)
        );
    }

    #[test]
    fn match_works_across_raw_and_hashed_peers() {
        let local = LocalMediaFile {
            name: "ep01.mkv".to_string(),
            duration: 1440.0,
            size: 1000,
        };
        let remote_hashed = FileInfo {
            name: Some(hash_str_12("ep01.mkv")),
            duration: Some(1440.0),
            size: Some(FileSize::Hashed(hash_str_12("1000"))),
        };
        assert_eq!(
            files_match(Some(&local), Some(&remote_hashed)),
            FileMatchStatus::Match
        );

        let remote_wrong_size = FileInfo {
            name: Some("ep01.mkv".to_string()),
            duration: Some(1440.0),
            size: Some(FileSize::Bytes(999)),
        };
        assert_eq!(
            files_match(Some(&local), Some(&remote_wrong_size)),
            FileMatchStatus::SizeMismatch
        );

        let remote_wrong_name = FileInfo {
            name: Some("ep02.mkv".to_string()),
            duration: Some(1440.0),
            size: Some(FileSize::Bytes(1000)),
        };
        assert_eq!(
            files_match(Some(&local), Some(&remote_wrong_name)),
            FileMatchStatus::NameMismatch
        );
    }
}
