use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::{debug, warn};

use crate::wire::{
    md5_password_hex, ClientMessage, HelloClient, HelloFeatures, HelloServer, RoomRef,
    ServerMessage, PROTOCOL_VERSION, REAL_VERSION,
};

const MAX_WIRE_LINE_BYTES: usize = 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("TLS required by configuration, but server refused STARTTLS")]
    TlsRequired,
    #[error("TLS configuration error: {0}")]
    TlsConfig(String),
    #[error("Server returned error: {0}")]
    ServerError(String),
    #[error("Unexpected server message during handshake: {0}")]
    UnexpectedHandshake(String),
    #[error("Connection closed by server")]
    Closed,
    #[error("Wire frame exceeded maximum size ({MAX_WIRE_LINE_BYTES} bytes)")]
    FrameTooLarge,
    #[error("Handshake timed out")]
    Timeout,
}

/// Configuration for connecting and authenticating to a Syncplay server.
#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub room: String,
    pub server_password: Option<String>,
    pub require_tls: bool,
    pub extra_ca_certs: Vec<CertificateDer<'static>>,
}

/// Bidirectional stream wrapping either plaintext TCP or upgraded `tokio-rustls` TLS.
enum StreamInner {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// Line-oriented Syncplay wire connection.
pub struct SyncplayConnection {
    reader: BufReader<ReadHalf>,
    writer: WriteHalf,
    buffered: VecDeque<ServerMessage>,
    pub tls_active: bool,
}

enum ReadHalf {
    Plain(tokio::net::tcp::OwnedReadHalf),
    Tls(tokio::io::ReadHalf<TlsStream<TcpStream>>),
}

enum WriteHalf {
    Plain(tokio::net::tcp::OwnedWriteHalf),
    Tls(tokio::io::WriteHalf<TlsStream<TcpStream>>),
}

impl AsyncRead for ReadHalf {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(r) => std::pin::Pin::new(r).poll_read(cx, buf),
            Self::Tls(r) => std::pin::Pin::new(r).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WriteHalf {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(w) => std::pin::Pin::new(w).poll_write(cx, buf),
            Self::Tls(w) => std::pin::Pin::new(w).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(w) => std::pin::Pin::new(w).poll_flush(cx),
            Self::Tls(w) => std::pin::Pin::new(w).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(w) => std::pin::Pin::new(w).poll_shutdown(cx),
            Self::Tls(w) => std::pin::Pin::new(w).poll_shutdown(cx),
        }
    }
}

impl SyncplayConnection {
    fn from_stream(stream: StreamInner) -> Self {
        match stream {
            StreamInner::Plain(tcp) => {
                let (r, w) = tcp.into_split();
                Self {
                    reader: BufReader::new(ReadHalf::Plain(r)),
                    writer: WriteHalf::Plain(w),
                    buffered: VecDeque::new(),
                    tls_active: false,
                }
            }
            StreamInner::Tls(tls) => {
                let (r, w) = tokio::io::split(*tls);
                Self {
                    reader: BufReader::new(ReadHalf::Tls(r)),
                    writer: WriteHalf::Tls(w),
                    buffered: VecDeque::new(),
                    tls_active: true,
                }
            }
        }
    }

    /// Sends a [`ClientMessage`] as a CRLF-terminated JSON line.
    pub async fn send(&mut self, msg: &ClientMessage) -> Result<(), ProtoError> {
        let line = msg.to_wire_line()?;
        debug!(wire = %line.trim_end(), "syncplay -> server");
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    /// Reads the next [`ServerMessage`], draining any pre-`Hello` buffered messages first.
    pub async fn recv(&mut self) -> Result<Option<ServerMessage>, ProtoError> {
        if let Some(msg) = self.buffered.pop_front() {
            return Ok(Some(msg));
        }
        self.recv_wire().await
    }

    async fn recv_wire(&mut self) -> Result<Option<ServerMessage>, ProtoError> {
        let mut buf = String::new();
        loop {
            buf.clear();
            let read = self.reader.read_line(&mut buf).await?;
            if read == 0 {
                return Ok(None);
            }
            if buf.len() > MAX_WIRE_LINE_BYTES {
                return Err(ProtoError::FrameTooLarge);
            }
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            debug!(wire = %trimmed, "syncplay <- server");
            let msg = ServerMessage::from_wire_line(trimmed)?;
            return Ok(Some(msg));
        }
    }

    /// Gracefully shuts down the write half.
    pub async fn shutdown(&mut self) -> Result<(), ProtoError> {
        self.writer.shutdown().await?;
        Ok(())
    }
}

/// Reads exactly one `\n`-terminated UTF-8 line directly from `TcpStream` without
/// over-reading buffered bytes, so an immediate STARTTLS upgrade receives the exact TLS ClientHello/ServerHello boundary.
async fn read_pre_tls_line(stream: &mut TcpStream) -> Result<String, ProtoError> {
    let mut bytes = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(ProtoError::Closed);
        }
        bytes.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if bytes.len() > MAX_WIRE_LINE_BYTES {
            return Err(ProtoError::FrameTooLarge);
        }
    }
    String::from_utf8(bytes)
        .map_err(|e| ProtoError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

#[allow(deprecated)]
fn build_tls_connector(
    extra_ca_certs: &[CertificateDer<'static>],
) -> Result<TlsConnector, ProtoError> {
    let mut root_store = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for err in native.errors {
        warn!(error = %err, "non-fatal error loading native root certificate");
    }
    for cert in native.certs {
        let _ = root_store.add(cert);
    }
    for cert in extra_ca_certs {
        root_store
            .add(cert.clone())
            .map_err(|e| ProtoError::TlsConfig(e.to_string()))?;
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ProtoError::TlsConfig(e.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(TlsConnector::from(Arc::new(config)))
}

/// Connects to the Syncplay server, negotiates opportunistic STARTTLS, completes `Hello`,
/// and immediately requests the room user list (`{"List": null}`).
pub async fn connect_and_handshake(
    cfg: &ConnectConfig,
) -> Result<(SyncplayConnection, HelloServer), ProtoError> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, connect_and_handshake_inner(cfg))
        .await
        .map_err(|_| ProtoError::Timeout)?
}

async fn connect_and_handshake_inner(
    cfg: &ConnectConfig,
) -> Result<(SyncplayConnection, HelloServer), ProtoError> {
    let mut tcp = TcpStream::connect((cfg.host.as_str(), cfg.port)).await?;
    let _ = tcp.set_nodelay(true);

    // 1. Opportunistic STARTTLS probe
    let start_tls_line = ClientMessage::start_tls().to_wire_line()?;
    tcp.write_all(start_tls_line.as_bytes()).await?;
    tcp.flush().await?;

    let tls_reply_line = read_pre_tls_line(&mut tcp).await?;
    let tls_reply = ServerMessage::from_wire_line(&tls_reply_line)?;

    let stream = match tls_reply {
        ServerMessage::Tls(tls) if tls.start_tls.eq_ignore_ascii_case("true") => {
            let connector = build_tls_connector(&cfg.extra_ca_certs)?;
            let server_name = ServerName::try_from(cfg.host.clone()).map_err(|e| {
                ProtoError::TlsConfig(format!("invalid server name {}: {e}", cfg.host))
            })?;
            let tls_stream = connector.connect(server_name, tcp).await?;
            StreamInner::Tls(Box::new(tls_stream))
        }
        ServerMessage::Tls(tls) if tls.start_tls.eq_ignore_ascii_case("false") => {
            if cfg.require_tls {
                return Err(ProtoError::TlsRequired);
            }
            StreamInner::Plain(tcp)
        }
        ServerMessage::Error(err) => {
            if cfg.require_tls {
                return Err(ProtoError::TlsRequired);
            }
            warn!(server_error = %err.message, "STARTTLS rejected, falling back to plaintext");
            StreamInner::Plain(tcp)
        }
        other => {
            return Err(ProtoError::UnexpectedHandshake(format!("{other:?}")));
        }
    };

    let mut conn = SyncplayConnection::from_stream(stream);

    // 2. Hello handshake
    let password = cfg
        .server_password
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(md5_password_hex);

    let hello = ClientMessage::Hello(HelloClient {
        username: cfg.username.clone(),
        password,
        room: RoomRef {
            name: cfg.room.clone(),
            password: None,
        },
        version: PROTOCOL_VERSION.to_string(),
        realversion: REAL_VERSION.to_string(),
        features: HelloFeatures::client_defaults(),
    });
    conn.send(&hello).await?;

    let server_hello = loop {
        match conn.recv_wire().await? {
            Some(ServerMessage::Hello(h)) => break h,
            Some(ServerMessage::Error(e)) => return Err(ProtoError::ServerError(e.message)),
            Some(other) => {
                // Real Syncplay servers may emit Set/ready broadcasts before Hello.
                conn.buffered.push_back(other);
            }
            None => return Err(ProtoError::Closed),
        }
    };

    // 3. Immediately request room/user list
    conn.send(&ClientMessage::list_request()).await?;

    Ok((conn, server_hello))
}
