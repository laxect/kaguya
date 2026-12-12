use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use syncplay_proto::privacy::is_http_url;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use url::Url;
use walkdir::WalkDir;

const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "webm", "avi", "mov", "flv", "wmv", "m4v", "ts", "m2ts", "ogm", "ogv", "mp3",
    "flac", "opus", "ogg", "m4a", "wav",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedMedia {
    LocalFile(PathBuf),
    TrustedUrl(String),
    UntrustedUrl(String),
    Missing,
}

/// Indexes local media directories and resolves shared playlist entries safely.
pub struct MediaIndex {
    media_dirs: Vec<PathBuf>,
    trusted_domains: Vec<String>,
    explicit_files: HashMap<String, PathBuf>,
    exact_map: HashMap<String, PathBuf>,
    lower_map: HashMap<String, PathBuf>,
    watch_tx: Option<mpsc::UnboundedSender<()>>,
    _watcher: Option<RecommendedWatcher>,
}

impl MediaIndex {
    pub fn new(
        media_dirs: Vec<PathBuf>,
        trusted_domains: Vec<String>,
        watch_tx: Option<mpsc::UnboundedSender<()>>,
    ) -> Self {
        let mut index = Self {
            media_dirs,
            trusted_domains: trusted_domains
                .into_iter()
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .collect(),
            explicit_files: HashMap::new(),
            exact_map: HashMap::new(),
            lower_map: HashMap::new(),
            watch_tx: watch_tx.clone(),
            _watcher: None,
        };
        index.rescan();
        if let Some(tx) = watch_tx {
            index.start_watcher(tx);
        }
        index
    }

    pub fn update_media_dirs(&mut self, media_dirs: Vec<PathBuf>, trusted_domains: Vec<String>) {
        self.media_dirs = media_dirs;
        self.trusted_domains = trusted_domains
            .into_iter()
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        self.rescan();
        if let Some(tx) = self.watch_tx.clone() {
            self.start_watcher(tx);
        }
    }

    /// Registers an explicitly chosen local file (from CLI or KDE portal) even if outside `media_dirs`.
    pub fn register_explicit_file(&mut self, path: &Path) {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let owned_path = path.to_path_buf();
            self.explicit_files
                .insert(name.to_string(), owned_path.clone());
            self.exact_map.insert(name.to_string(), owned_path.clone());
            self.lower_map.insert(name.to_ascii_lowercase(), owned_path);
        }
    }

    /// Scans `media_dirs` recursively and rebuilds the filename index.
    pub fn rescan(&mut self) {
        self.exact_map.clear();
        self.lower_map.clear();

        let mut seen_dirs = HashSet::new();
        for dir in &self.media_dirs {
            if !dir.exists() || !seen_dirs.insert(dir.clone()) {
                continue;
            }
            for entry in WalkDir::new(dir).follow_links(true).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                if !has_media_extension(path) {
                    continue;
                }
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    self.exact_map
                        .entry(name.to_string())
                        .or_insert_with(|| path.to_path_buf());
                    self.lower_map
                        .entry(name.to_ascii_lowercase())
                        .or_insert_with(|| path.to_path_buf());
                }
            }
        }

        for (name, path) in &self.explicit_files {
            if path.exists() {
                self.exact_map.insert(name.clone(), path.clone());
                self.lower_map
                    .insert(name.to_ascii_lowercase(), path.clone());
            }
        }

        debug!(
            count = self.exact_map.len(),
            "media directory scan complete"
        );
    }

    fn start_watcher(&mut self, tx: mpsc::UnboundedSender<()>) {
        let watcher_res = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if res.is_ok() {
                let _ = tx.send(());
            }
        });

        match watcher_res {
            Ok(mut watcher) => {
                for dir in &self.media_dirs {
                    if dir.exists() {
                        if let Err(err) = watcher.watch(dir, RecursiveMode::Recursive) {
                            warn!(dir = %dir.display(), error = %err, "failed to watch media_dir");
                        }
                    }
                }
                self._watcher = Some(watcher);
            }
            Err(err) => {
                warn!(error = %err, "failed to initialize media directory watcher");
            }
        }
    }

    /// Resolves a shared playlist item to a local path, trusted URL, untrusted URL, or missing.
    pub fn resolve_entry(&self, entry: &str) -> ResolvedMedia {
        if is_http_url(entry) {
            if self.is_trusted_url(entry) {
                return ResolvedMedia::TrustedUrl(entry.to_string());
            } else {
                return ResolvedMedia::UntrustedUrl(entry.to_string());
            }
        }

        let candidate_path = Path::new(entry);
        if candidate_path.is_absolute() && candidate_path.exists() {
            return ResolvedMedia::LocalFile(candidate_path.to_path_buf());
        }

        let basename = candidate_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(entry);

        if let Some(p) = self.exact_map.get(basename) {
            return ResolvedMedia::LocalFile(p.clone());
        }
        if let Some(p) = self.lower_map.get(&basename.to_ascii_lowercase()) {
            return ResolvedMedia::LocalFile(p.clone());
        }
        ResolvedMedia::Missing
    }

    pub fn is_available(&self, entry: &str) -> bool {
        matches!(
            self.resolve_entry(entry),
            ResolvedMedia::LocalFile(_) | ResolvedMedia::TrustedUrl(_)
        )
    }

    fn is_trusted_url(&self, raw_url: &str) -> bool {
        let Ok(url) = Url::parse(raw_url) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        self.trusted_domains
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
    }
}

fn has_media_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    MEDIA_EXTENSIONS.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn indexes_media_dirs_and_validates_trusted_domains() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("syncplay_mpv_idx_{nonce}"));
        let sub = tmp.join("Series");
        fs::create_dir_all(&sub).unwrap();
        let ep1 = sub.join("Episode_01.mkv");
        fs::write(&ep1, b"fake").unwrap();

        let index = MediaIndex::new(
            vec![tmp.clone()],
            vec!["youtube.com".to_string(), "youtu.be".to_string()],
            None,
        );

        // Exact and case-insensitive match
        assert_eq!(
            index.resolve_entry("Episode_01.mkv"),
            ResolvedMedia::LocalFile(ep1.clone())
        );
        assert_eq!(
            index.resolve_entry("episode_01.mkv"),
            ResolvedMedia::LocalFile(ep1)
        );
        assert_eq!(index.resolve_entry("missing.mkv"), ResolvedMedia::Missing);

        // Domain allowlist
        assert_eq!(
            index.resolve_entry("https://www.youtube.com/watch?v=123"),
            ResolvedMedia::TrustedUrl("https://www.youtube.com/watch?v=123".to_string())
        );
        assert_eq!(
            index.resolve_entry("https://evil.example.com/video.mp4"),
            ResolvedMedia::UntrustedUrl("https://evil.example.com/video.mp4".to_string())
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
