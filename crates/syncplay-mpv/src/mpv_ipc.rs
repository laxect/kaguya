use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use syncplay_proto::privacy::{is_http_url, sanitize_media_name};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{debug, warn};

#[derive(Debug, Error)]
pub enum MpvError {
    #[error("Failed to spawn or communicate with mpv: {0}")]
    Io(#[from] std::io::Error),
    #[error("Timed out waiting for mpv IPC socket at {0}")]
    SocketTimeout(PathBuf),
    #[error("Could not locate syncplay_ui.lua")]
    LuaScriptNotFound,
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

const EXPECTED_LOAD_TTL: Duration = Duration::from_secs(30);

/// Snapshot of local playback state tracked from `mpv` IPC events.
#[derive(Debug, Clone, Default)]
pub struct LocalPlayback {
    pub paused: bool,
    pub position: f64,
    pub duration: f64,
    pub path: Option<String>,
    pub filename: Option<String>,
    pub file_size: u64,
    pub speed: f64,
    pub seeking: bool,
    pub playlist_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum MpvEvent {
    UserPauseChanged(bool),
    UserSeek(f64),
    FileLoaded {
        path: Option<String>,
        filename: Option<String>,
        duration: f64,
        file_size: u64,
        external_drop: bool,
    },
    MetadataUpdated,
    EofReached,
    UiRequest {
        cmd: String,
        args: Value,
    },
    Disconnected,
}

pub fn media_names_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if is_http_url(a) || is_http_url(b) {
        return false;
    }
    let a_clean = sanitize_media_name(a);
    let b_clean = sanitize_media_name(b);
    !a_clean.is_empty() && a_clean.eq_ignore_ascii_case(&b_clean)
}

#[derive(Debug, Default)]
struct EchoGuard {
    expected_pause: Option<(bool, Instant)>,
    last_reported_pause: Option<bool>,
    seek_suppress_until: Option<Instant>,
    expected_seeks: usize,
    pending_user_seek: bool,
    expected_load_path: Option<(String, Instant)>,
    last_idle_active: Option<bool>,
    last_req_seq: u64,
}

impl EchoGuard {
    fn is_pause_suppressed(&mut self, paused: bool) -> bool {
        if let Some((expected, until)) = self.expected_pause {
            if Instant::now() <= until && expected == paused {
                self.expected_pause = None;
                return true;
            }
            if Instant::now() > until {
                self.expected_pause = None;
            }
        }
        false
    }

    fn take_seek_suppressed(&mut self) -> bool {
        if let Some(until) = self.seek_suppress_until {
            if Instant::now() <= until {
                if self.expected_seeks > 0 {
                    self.expected_seeks -= 1;
                    if self.expected_seeks == 0 {
                        self.seek_suppress_until = None;
                    }
                }
                return true;
            }
            self.expected_seeks = 0;
            self.seek_suppress_until = None;
        }
        false
    }

    fn mark_pending_user_seek(&mut self) {
        self.pending_user_seek = true;
    }

    fn take_pending_user_seek(&mut self) -> bool {
        std::mem::replace(&mut self.pending_user_seek, false)
    }

    fn is_loading_media(&mut self, path_or_entry: &str) -> bool {
        let Some((expected, until)) = &self.expected_load_path else {
            return false;
        };
        if Instant::now() > *until {
            self.expected_load_path = None;
            return false;
        }
        media_names_match(expected, path_or_entry)
    }

    fn take_expected_load_match(&mut self, path: Option<&str>) -> bool {
        let Some((expected, until)) = self.expected_load_path.as_ref() else {
            return false;
        };
        if Instant::now() > *until {
            self.expected_load_path = None;
            return false;
        }
        if path.is_some_and(|actual| media_names_match(actual, expected)) {
            self.expected_load_path = None;
            true
        } else {
            false
        }
    }

    fn clear_expected_load(&mut self) {
        self.expected_load_path = None;
    }
}

#[derive(Debug, Deserialize)]
struct LuaReqPayload {
    seq: u64,
    cmd: String,
    #[serde(default)]
    args: Value,
}

/// Async JSON IPC client connected to a running `mpv` instance.
pub struct MpvIpc {
    writer: tokio::sync::Mutex<OwnedWriteHalf>,
    child: Option<Child>,
    owned_socket_path: Option<PathBuf>,
    guard: Arc<Mutex<EchoGuard>>,
    playback: Arc<Mutex<LocalPlayback>>,
}

impl MpvIpc {
    /// Spawns `mpv` with the bundled `syncplay_ui.lua` script and connects over Unix IPC.
    pub async fn spawn_and_connect(
        media_args: &[String],
        extra_mpv_args: &[String],
    ) -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>), MpvError> {
        let lua_path = resolve_lua_script_path()?;
        let socket_path = build_runtime_socket_path();
        let _ = std::fs::remove_file(&socket_path);

        let mut cmd = Command::new("mpv");
        cmd.arg(format!("--input-ipc-server={}", socket_path.display()))
            .arg(format!("--script={}", lua_path.to_string_lossy()))
            .arg("--idle=yes")
            .arg("--keep-open=always")
            .arg("--force-window=yes")
            .arg("--pause=yes");

        for arg in extra_mpv_args {
            cmd.arg(arg);
        }
        if let Some(first_file) = media_args.first() {
            cmd.arg(first_file);
        }

        cmd.kill_on_drop(true);
        let child = cmd.spawn()?;

        let stream = wait_for_socket(&socket_path, Duration::from_secs(5)).await?;
        let has_initial_media = !media_args.is_empty();
        Self::from_stream(
            stream,
            Some(child),
            Some(socket_path),
            has_initial_media,
            media_args.first().cloned(),
        )
        .await
    }

    /// Attaches to an existing `mpv` Unix IPC socket and loads `syncplay_ui.lua`.
    pub async fn attach(
        socket_path: &Path,
    ) -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>), MpvError> {
        let lua_path = resolve_lua_script_path()?;
        let stream = UnixStream::connect(socket_path).await?;
        let (ipc, rx) = Self::from_stream(stream, None, None, true, None).await?;
        ipc.send_command(json!(["load-script", lua_path.to_string_lossy()]))
            .await?;
        Ok((ipc, rx))
    }

    async fn from_stream(
        stream: UnixStream,
        child: Option<Child>,
        owned_socket_path: Option<PathBuf>,
        has_initial_media: bool,
        initial_load_path: Option<String>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>), MpvError> {
        let (reader, writer) = stream.into_split();
        let mut echo_guard = EchoGuard::default();
        if let Some(path) = initial_load_path {
            echo_guard.expected_load_path = Some((path, Instant::now() + EXPECTED_LOAD_TTL));
        }
        let guard = Arc::new(Mutex::new(echo_guard));
        let playback = Arc::new(Mutex::new(LocalPlayback {
            paused: true,
            speed: 1.0,
            ..Default::default()
        }));
        let initial_load_seen = Arc::new(Mutex::new(!has_initial_media));

        let (tx, rx) = mpsc::unbounded_channel();
        spawn_reader_task(
            reader,
            Arc::clone(&guard),
            Arc::clone(&playback),
            Arc::clone(&initial_load_seen),
            tx,
        );

        let ipc = Self {
            writer: tokio::sync::Mutex::new(writer),
            child,
            owned_socket_path,
            guard,
            playback,
        };

        ipc.observe_properties().await?;
        Ok((ipc, rx))
    }

    async fn observe_properties(&self) -> Result<(), MpvError> {
        let props = [
            (1, "pause"),
            (2, "time-pos"),
            (3, "duration"),
            (4, "filename"),
            (5, "path"),
            (6, "file-size"),
            (7, "eof-reached"),
            (8, "speed"),
            (9, "user-data/syncplay/req"),
            (10, "seeking"),
            (11, "idle-active"),
            (12, "playlist"),
        ];
        for (id, prop) in props {
            self.send_command(json!(["observe_property", id, prop]))
                .await?;
        }
        Ok(())
    }

    pub fn snapshot(&self) -> LocalPlayback {
        self.playback.lock().unwrap().clone()
    }

    pub fn is_user_seeking(&self) -> bool {
        self.guard.lock().unwrap().pending_user_seek
    }

    pub fn is_loading_media(&self, path_or_entry: &str) -> bool {
        self.guard.lock().unwrap().is_loading_media(path_or_entry)
    }

    pub fn ipc_socket_path(&self) -> Option<&Path> {
        self.owned_socket_path.as_deref()
    }

    pub async fn set_pause(&self, paused: bool) -> Result<(), MpvError> {
        {
            let mut g = self.guard.lock().unwrap();
            g.expected_pause = Some((paused, Instant::now() + Duration::from_millis(800)));
        }
        self.playback.lock().unwrap().paused = paused;
        self.send_command(json!(["set_property", "pause", paused]))
            .await
    }

    pub async fn seek_absolute(&self, position: f64) -> Result<(), MpvError> {
        let pos = position.max(0.0);
        {
            let mut g = self.guard.lock().unwrap();
            g.pending_user_seek = false;
            g.expected_seeks += 1;
            g.seek_suppress_until = Some(Instant::now() + Duration::from_secs(2));
        }
        self.playback.lock().unwrap().position = pos;
        self.send_command(json!(["seek", pos, "absolute", "exact"]))
            .await
    }

    pub async fn set_speed(&self, speed: f64) -> Result<(), MpvError> {
        self.playback.lock().unwrap().speed = speed;
        self.send_command(json!(["set_property", "speed", speed]))
            .await
    }

    pub async fn load_file(&self, path_or_url: &str) -> Result<(), MpvError> {
        self.set_pause(true).await?;
        {
            let mut g = self.guard.lock().unwrap();
            g.expected_load_path =
                Some((path_or_url.to_string(), Instant::now() + EXPECTED_LOAD_TTL));
            g.pending_user_seek = false;
            g.expected_seeks = 0;
            g.seek_suppress_until = Some(Instant::now() + Duration::from_millis(900));
        }
        self.playback.lock().unwrap().position = 0.0;
        self.send_command(json!(["loadfile", path_or_url, "replace"]))
            .await
    }

    pub async fn send_ui_state(&self, state: &Value) -> Result<(), MpvError> {
        let json_str = serde_json::to_string(state)?;
        self.send_command(json!([
            "script-message-to",
            "syncplay_ui",
            "state",
            json_str
        ]))
        .await
    }

    pub async fn send_toast(&self, msg: &str) -> Result<(), MpvError> {
        self.send_command(json!(["script-message-to", "syncplay_ui", "toast", msg]))
            .await
    }

    pub async fn send_fallback_input(&self, mode: &str, prompt: &str) -> Result<(), MpvError> {
        self.send_command(json!([
            "script-message-to",
            "syncplay_ui",
            "fallback-input",
            mode,
            prompt
        ]))
        .await
    }

    pub async fn send_command(&self, command: Value) -> Result<(), MpvError> {
        let mut line = serde_json::to_string(&json!({ "command": command }))?;
        line.push('\n');
        let mut writer = self.writer.lock().await;
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = self.send_command(json!(["quit"])).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            let _ = child.kill().await;
        }
        if let Some(sock) = self.owned_socket_path.take() {
            let _ = std::fs::remove_file(sock);
        }
    }
}

impl Drop for MpvIpc {
    fn drop(&mut self) {
        if let Some(sock) = self.owned_socket_path.take() {
            let _ = std::fs::remove_file(sock);
        }
    }
}

fn spawn_reader_task(
    reader: OwnedReadHalf,
    guard: Arc<Mutex<EchoGuard>>,
    playback: Arc<Mutex<LocalPlayback>>,
    initial_load_seen: Arc<Mutex<bool>>,
    tx: mpsc::UnboundedSender<MpvEvent>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(event_name) = val.get("event").and_then(Value::as_str) else {
                continue;
            };

            match event_name {
                "property-change" => {
                    let prop = val.get("name").and_then(Value::as_str).unwrap_or_default();
                    let data = val.get("data").unwrap_or(&Value::Null);
                    handle_property_change(prop, data, &guard, &playback, &tx);
                }
                "seek" => {
                    let mut g = guard.lock().unwrap();
                    if !g.take_seek_suppressed() {
                        g.mark_pending_user_seek();
                    }
                }
                "file-loaded" => {
                    let pb = playback.lock().unwrap().clone();
                    let expected = guard
                        .lock()
                        .unwrap()
                        .take_expected_load_match(pb.path.as_deref().or(pb.filename.as_deref()));
                    let is_initial = {
                        let mut seen = initial_load_seen.lock().unwrap();
                        if !*seen {
                            *seen = true;
                            true
                        } else {
                            false
                        }
                    };
                    let _ = tx.send(MpvEvent::FileLoaded {
                        path: pb.path,
                        filename: pb.filename,
                        duration: pb.duration,
                        file_size: pb.file_size,
                        external_drop: !expected && !is_initial,
                    });
                }
                "end-file" => {
                    if matches!(
                        val.get("reason").and_then(Value::as_str),
                        Some("error" | "unknown")
                    ) {
                        guard.lock().unwrap().clear_expected_load();
                    }
                }
                "shutdown" => {
                    break;
                }
                _ => {}
            }
        }
        let _ = tx.send(MpvEvent::Disconnected);
    });
}

fn handle_property_change(
    prop: &str,
    data: &Value,
    guard: &Arc<Mutex<EchoGuard>>,
    playback: &Arc<Mutex<LocalPlayback>>,
    tx: &mpsc::UnboundedSender<MpvEvent>,
) {
    match prop {
        "pause" => {
            if let Some(paused) = data.as_bool() {
                playback.lock().unwrap().paused = paused;
                let mut g = guard.lock().unwrap();
                let suppressed = g.is_pause_suppressed(paused);
                let prev_reported = g.last_reported_pause.replace(paused);
                if prev_reported.is_some() && !suppressed && prev_reported != Some(paused) {
                    let _ = tx.send(MpvEvent::UserPauseChanged(paused));
                }
            }
        }
        "time-pos" => {
            if let Some(pos) = data.as_f64() {
                playback.lock().unwrap().position = pos;
            } else if data.is_null() {
                playback.lock().unwrap().position = 0.0;
            }
        }
        "duration" => {
            if let Some(dur) = data.as_f64() {
                playback.lock().unwrap().duration = dur;
                let _ = tx.send(MpvEvent::MetadataUpdated);
            } else if data.is_null() {
                playback.lock().unwrap().duration = 0.0;
            }
        }
        "filename" => {
            let name = data.as_str().map(ToString::to_string);
            let is_present = name.is_some();
            playback.lock().unwrap().filename = name;
            if is_present {
                let _ = tx.send(MpvEvent::MetadataUpdated);
            }
        }
        "path" => {
            let path = data.as_str().map(ToString::to_string);
            let is_url = path.as_deref().is_some_and(is_http_url);
            playback.lock().unwrap().path = path;
            if is_url {
                let _ = tx.send(MpvEvent::MetadataUpdated);
            }
        }
        "file-size" => {
            if let Some(sz) = data.as_u64() {
                playback.lock().unwrap().file_size = sz;
                let _ = tx.send(MpvEvent::MetadataUpdated);
            } else if data.is_null() {
                playback.lock().unwrap().file_size = 0;
            }
        }
        "eof-reached" => {
            if data.as_bool() == Some(true) {
                let _ = tx.send(MpvEvent::EofReached);
            }
        }
        "speed" => {
            if let Some(sp) = data.as_f64() {
                playback.lock().unwrap().speed = sp;
            }
        }
        "seeking" => {
            if let Some(seeking) = data.as_bool() {
                playback.lock().unwrap().seeking = seeking;
                if !seeking && guard.lock().unwrap().take_pending_user_seek() {
                    let pos = playback.lock().unwrap().position;
                    let _ = tx.send(MpvEvent::UserSeek(pos));
                }
            }
        }
        "idle-active" => {
            if let Some(idle) = data.as_bool() {
                let mut g = guard.lock().unwrap();
                let prev = g.last_idle_active.replace(idle);
                if prev == Some(false) && idle {
                    g.clear_expected_load();
                }
            }
        }
        "playlist" => {
            if let Some(arr) = data.as_array() {
                let paths = arr
                    .iter()
                    .filter_map(|item| {
                        item.get("filename")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    })
                    .collect();
                playback.lock().unwrap().playlist_paths = paths;
            } else if data.is_null() {
                playback.lock().unwrap().playlist_paths.clear();
            }
        }
        "user-data/syncplay/req" => {
            if let Ok(req) = serde_json::from_value::<LuaReqPayload>(data.clone()) {
                let is_fresh = {
                    let mut g = guard.lock().unwrap();
                    if req.seq > g.last_req_seq {
                        g.last_req_seq = req.seq;
                        true
                    } else {
                        false
                    }
                };
                if is_fresh {
                    debug!(seq = req.seq, cmd = %req.cmd, "received Lua UI request");
                    let _ = tx.send(MpvEvent::UiRequest {
                        cmd: req.cmd,
                        args: req.args,
                    });
                }
            } else if !data.is_null() {
                warn!(payload = %data, "unrecognized user-data/syncplay/req payload");
            }
        }
        _ => {}
    }
}

fn build_runtime_socket_path() -> PathBuf {
    static NEXT_SOCKET_ID: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed);
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(format!("syncplay-mpv-{}-{seq}.sock", std::process::id()))
}

async fn wait_for_socket(path: &Path, timeout: Duration) -> Result<UnixStream, MpvError> {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(path).await {
            Ok(stream) => return Ok(stream),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(_) => return Err(MpvError::SocketTimeout(path.to_path_buf())),
        }
    }
}

/// Locates `syncplay_ui.lua` via env override, package share path, or repository layout.
pub fn resolve_lua_script_path() -> Result<PathBuf, MpvError> {
    if let Some(env_path) = std::env::var_os("SYNCPLAY_MPV_LUA") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Ok(p);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let packaged = bin_dir.join("../share/syncplay-mpv/syncplay_ui.lua");
            if packaged.exists() {
                return Ok(packaged);
            }
        }
    }

    let repo_local = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../mpv/syncplay_ui.lua"
    ));
    if repo_local.exists() {
        return Ok(repo_local);
    }

    let cwd_local = PathBuf::from("mpv/syncplay_ui.lua");
    if cwd_local.exists() {
        return Ok(cwd_local);
    }

    Err(MpvError::LuaScriptNotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_guard_consumes_expected_seeks_and_tracks_user_seek() {
        let mut g = EchoGuard {
            expected_seeks: 2,
            seek_suppress_until: Some(Instant::now() + Duration::from_secs(2)),
            ..Default::default()
        };

        assert!(g.take_seek_suppressed());
        assert_eq!(g.expected_seeks, 1);
        assert!(g.seek_suppress_until.is_some());

        assert!(g.take_seek_suppressed());
        assert_eq!(g.expected_seeks, 0);
        assert!(g.seek_suppress_until.is_none());

        assert!(!g.take_seek_suppressed());
        g.mark_pending_user_seek();
        assert!(g.pending_user_seek);
        assert!(g.take_pending_user_seek());
        assert!(!g.pending_user_seek);
        assert!(!g.take_pending_user_seek());
    }

    #[test]
    fn pause_property_change_ignores_initial_and_duplicate_values() {
        let guard = Arc::new(Mutex::new(EchoGuard::default()));
        let playback = Arc::new(Mutex::new(LocalPlayback {
            paused: true,
            ..Default::default()
        }));
        let (tx, mut rx) = mpsc::unbounded_channel();

        // Initial observe_property snapshot does not emit UserPauseChanged.
        handle_property_change("pause", &json!(true), &guard, &playback, &tx);
        assert!(playback.lock().unwrap().paused);
        assert!(rx.try_recv().is_err());

        // Duplicate snapshot with the same value emits nothing.
        handle_property_change("pause", &json!(true), &guard, &playback, &tx);
        assert!(rx.try_recv().is_err());

        // Programmatic pause change is suppressed via expected_pause.
        guard.lock().unwrap().expected_pause =
            Some((false, Instant::now() + Duration::from_secs(1)));
        handle_property_change("pause", &json!(false), &guard, &playback, &tx);
        assert!(!playback.lock().unwrap().paused);
        assert!(rx.try_recv().is_err());

        // Real user pause toggle (false -> true) emits UserPauseChanged(true).
        handle_property_change("pause", &json!(true), &guard, &playback, &tx);
        assert!(playback.lock().unwrap().paused);
        assert!(matches!(
            rx.try_recv(),
            Ok(MpvEvent::UserPauseChanged(true))
        ));

        // Real user unpause (true -> false) emits UserPauseChanged(false).
        handle_property_change("pause", &json!(false), &guard, &playback, &tx);
        assert!(!playback.lock().unwrap().paused);
        assert!(matches!(
            rx.try_recv(),
            Ok(MpvEvent::UserPauseChanged(false))
        ));
    }

    #[test]
    fn null_property_changes_clear_stale_playback_metadata() {
        let guard = Arc::new(Mutex::new(EchoGuard::default()));
        let playback = Arc::new(Mutex::new(LocalPlayback {
            position: 123.4,
            duration: 1440.0,
            file_size: 987_654,
            filename: Some("ep01.mkv".to_string()),
            path: Some("/tmp/ep01.mkv".to_string()),
            ..Default::default()
        }));
        let (tx, _rx) = mpsc::unbounded_channel();

        handle_property_change("time-pos", &Value::Null, &guard, &playback, &tx);
        handle_property_change("duration", &Value::Null, &guard, &playback, &tx);
        handle_property_change("file-size", &Value::Null, &guard, &playback, &tx);

        let snap = playback.lock().unwrap();
        assert_eq!(snap.position, 0.0);
        assert_eq!(snap.duration, 0.0);
        assert_eq!(snap.file_size, 0);
    }

    #[test]
    fn echo_guard_tracks_in_flight_load_and_preserves_on_mismatch() {
        let mut g = EchoGuard {
            expected_load_path: Some((
                "/anime/Series/ep02.mkv".to_string(),
                Instant::now() + Duration::from_secs(5),
            )),
            ..Default::default()
        };

        assert!(g.is_loading_media("/anime/Series/ep02.mkv"));
        assert!(g.is_loading_media("ep02.mkv"));
        assert!(g.is_loading_media("EP02.MKV"));
        assert!(!g.is_loading_media("ep01.mkv"));
        assert!(!g.is_loading_media("https://example.com/ep02.mkv"));

        // Mismatched file-loaded must NOT clear the in-flight expected_load_path.
        assert!(!g.take_expected_load_match(Some("/anime/Series/ep01.mkv")));
        assert!(g.is_loading_media("ep02.mkv"));

        // Matching file-loaded (including case-insensitive local basename) consumes expected_load_path.
        assert!(g.take_expected_load_match(Some("/anime/Series/EP02.MKV")));
        assert!(!g.is_loading_media("ep02.mkv"));

        // URL matching is exact and distinguishes different URLs or basename-only strings.
        g.expected_load_path = Some((
            "https://example.com/watch?v=123".to_string(),
            Instant::now() + Duration::from_secs(5),
        ));
        assert!(g.is_loading_media("https://example.com/watch?v=123"));
        assert!(!g.is_loading_media("https://example.com/watch?v=456"));
        assert!(!g.is_loading_media("watch?v=123"));
        assert!(g.take_expected_load_match(Some("https://example.com/watch?v=123")));
        assert!(!g.is_loading_media("https://example.com/watch?v=123"));

        // clear_expected_load resets any active load expectation.
        g.expected_load_path = Some((
            "ep03.mkv".to_string(),
            Instant::now() + Duration::from_secs(5),
        ));
        g.clear_expected_load();
        assert!(!g.is_loading_media("ep03.mkv"));
    }

    #[test]
    fn property_changes_handle_idle_active_playlist_and_metadata_events() {
        let guard = Arc::new(Mutex::new(EchoGuard {
            expected_load_path: Some((
                "/anime/ep01.mkv".to_string(),
                Instant::now() + Duration::from_secs(30),
            )),
            ..Default::default()
        }));
        let playback = Arc::new(Mutex::new(LocalPlayback::default()));
        let (tx, mut rx) = mpsc::unbounded_channel();

        // Initial idle-active = true snapshot does NOT clear seeded expected_load_path.
        handle_property_change("idle-active", &json!(true), &guard, &playback, &tx);
        assert!(guard.lock().unwrap().is_loading_media("ep01.mkv"));

        // Transition false -> true clears expected_load_path.
        handle_property_change("idle-active", &json!(false), &guard, &playback, &tx);
        assert!(guard.lock().unwrap().is_loading_media("ep01.mkv"));
        handle_property_change("idle-active", &json!(true), &guard, &playback, &tx);
        assert!(!guard.lock().unwrap().is_loading_media("ep01.mkv"));

        // playlist property populates playlist_paths and clears on null.
        handle_property_change(
            "playlist",
            &json!([
                {"filename": "/anime/ep01.mkv", "current": true},
                {"filename": "/anime/ep02.mkv"}
            ]),
            &guard,
            &playback,
            &tx,
        );
        assert_eq!(
            playback.lock().unwrap().playlist_paths,
            vec!["/anime/ep01.mkv", "/anime/ep02.mkv"]
        );
        handle_property_change("playlist", &Value::Null, &guard, &playback, &tx);
        assert!(playback.lock().unwrap().playlist_paths.is_empty());

        // filename = null clears filename without emitting MetadataUpdated.
        handle_property_change("filename", &Value::Null, &guard, &playback, &tx);
        assert!(playback.lock().unwrap().filename.is_none());
        assert!(rx.try_recv().is_err());

        // HTTP path emits MetadataUpdated, local path does not.
        handle_property_change("path", &json!("/anime/ep01.mkv"), &guard, &playback, &tx);
        assert!(rx.try_recv().is_err());
        handle_property_change(
            "path",
            &json!("https://example.com/anime/ep01.mkv"),
            &guard,
            &playback,
            &tx,
        );
        assert!(matches!(rx.try_recv(), Ok(MpvEvent::MetadataUpdated)));
    }
}
