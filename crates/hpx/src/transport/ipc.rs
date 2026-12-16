//! Framed local-socket transport for colocated gateways.
//!
//! Alloy's `transport-ipc` establishes a JSON-RPC stream over a Unix domain
//! socket or a Windows named pipe. `hpx` keeps the same shape but exposes the
//! framing explicitly, because exchange gateways differ: some speak
//! newline-delimited JSON, others use a 32-bit length prefix.
//!
//! [`IpcTransport`] owns one connected socket. It is intentionally
//! single-owner: callers that need multiplexing run their own request broker
//! and feed frames through [`IpcTransport::send`] / [`IpcTransport::recv`].
//! This keeps the hot path allocation-free and avoids inventing an ID scheme
//! that a venue may not use.

use std::{ffi::OsStr, io, path::PathBuf, time::Duration};

use bytes::{BufMut, Bytes, BytesMut};
use interprocess::local_socket::{
    GenericFilePath, GenericNamespaced, ListenerOptions, Name, ToFsName, ToNsName,
    tokio::{Stream, prelude::*},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

use super::{
    error::{TransportConfigError, TransportError, TransportResult},
    reconnect::{Backoff, BackoffConfig},
};

/// How frames are delimited on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum IpcFraming {
    /// One JSON value per line, terminated by `\n`.
    #[default]
    Newline,
    /// A 32-bit big-endian length followed by the payload.
    LengthPrefixed,
}

/// Configuration for an IPC connection.
#[derive(Clone, Debug)]
pub struct IpcConfig {
    /// Maximum accepted frame payload. Frames larger than this are rejected
    /// before allocating the payload.
    pub max_frame_size: usize,
    /// Wire framing.
    pub framing: IpcFraming,
    /// Timeout for the initial connect.
    pub connect_timeout: Duration,
    /// Reconnect backoff used by [`IpcConnect::connect_with_retry`].
    pub backoff: BackoffConfig,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            max_frame_size: 16 * 1024 * 1024,
            framing: IpcFraming::Newline,
            connect_timeout: Duration::from_secs(5),
            backoff: BackoffConfig {
                initial_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(10),
                factor: 2.0,
                jitter: 0.1,
            },
        }
    }
}

impl IpcConfig {
    /// Create a configuration with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the maximum frame size.
    #[must_use]
    pub const fn max_frame_size(mut self, max: usize) -> Self {
        self.max_frame_size = max;
        self
    }

    /// Set the framing.
    #[must_use]
    pub const fn framing(mut self, framing: IpcFraming) -> Self {
        self.framing = framing;
        self
    }

    /// Set the connect timeout.
    #[must_use]
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Validate the configuration.
    ///
    /// # Errors
    ///
    /// Returns [`TransportConfigError`] when a field is unusable.
    pub fn validate(&self) -> Result<(), TransportConfigError> {
        if self.max_frame_size == 0 {
            return Err(TransportConfigError::NotPositive {
                field: "max_frame_size",
            });
        }
        if self.connect_timeout.is_zero() {
            return Err(TransportConfigError::NotPositive {
                field: "connect_timeout",
            });
        }
        self.backoff.validate()
    }
}

/// A connection request for a local socket or named pipe.
#[derive(Clone, Debug)]
pub struct IpcConnect {
    path: PathBuf,
    config: IpcConfig,
}

impl IpcConnect {
    /// Create an IPC connection request for `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            config: IpcConfig::default(),
        }
    }

    /// Use a custom configuration.
    #[must_use]
    pub fn with_config(mut self, config: IpcConfig) -> Self {
        self.config = config;
        self
    }

    /// The target path.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Whether this address is local. Always true for IPC.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        true
    }

    /// Connect once.
    ///
    /// # Errors
    ///
    /// Returns a typed transport error when the name is invalid, the socket is
    /// missing, or the connect timeout elapses.
    pub async fn connect(&self) -> TransportResult<IpcTransport> {
        IpcTransport::connect(&self.path, &self.config).await
    }

    /// Connect with capped exponential backoff.
    ///
    /// The retry budget is made explicit: `max_attempts = None` retries until
    /// the connection succeeds or the caller drops the future. A successful
    /// connect resets the backoff.
    ///
    /// # Errors
    ///
    /// Returns the last connect error once `max_attempts` is exhausted.
    pub async fn connect_with_retry(
        &self,
        max_attempts: Option<u32>,
    ) -> TransportResult<IpcTransport> {
        let mut backoff: Backoff = self.config.backoff.build();
        let mut attempt = 0_u32;
        loop {
            match self.connect().await {
                Ok(transport) => return Ok(transport),
                Err(err) => {
                    if let Some(max) = max_attempts
                        && attempt >= max
                    {
                        return Err(err);
                    }
                    let delay = backoff.next().unwrap_or(self.config.backoff.max_delay);
                    attempt = attempt.saturating_add(1);
                    tracing::warn!(attempt, delay = ?delay, error = %err, "IPC connect failed; retrying");
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

/// One connected IPC stream.
#[derive(Debug)]
pub struct IpcTransport {
    reader: BufReader<tokio::io::ReadHalf<Stream>>,
    writer: tokio::io::WriteHalf<Stream>,
    config: IpcConfig,
    scratch: BytesMut,
}

impl IpcTransport {
    /// Connect to `path` with `config`.
    ///
    /// # Errors
    ///
    /// Returns a typed transport error when the name is invalid, the socket is
    /// missing, or the connect timeout elapses.
    pub async fn connect(path: &std::path::Path, config: &IpcConfig) -> TransportResult<Self> {
        config.validate()?;
        let name = to_name(path.as_os_str()).map_err(TransportError::io)?;
        let stream = timeout(config.connect_timeout, Stream::connect(name))
            .await
            .map_err(|_| TransportError::timeout(config.connect_timeout))??;
        let (reader, writer) = tokio::io::split(stream);
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            config: config.clone(),
            scratch: BytesMut::with_capacity(8 * 1024),
        })
    }

    /// The active configuration.
    #[must_use]
    pub fn config(&self) -> &IpcConfig {
        &self.config
    }

    /// Send one payload using the configured framing.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::CapacityExceeded`] for an oversized payload
    /// and [`TransportError::Io`] for a write failure.
    pub async fn send(&mut self, payload: &[u8]) -> TransportResult<()> {
        if payload.len() > self.config.max_frame_size {
            return Err(TransportError::capacity_exceeded(format!(
                "IPC frame of {} bytes exceeds the {} byte limit",
                payload.len(),
                self.config.max_frame_size
            )));
        }
        match self.config.framing {
            IpcFraming::Newline => {
                if payload.contains(&b'\n') {
                    return Err(TransportError::protocol_error(
                        "newline-framed IPC payload contains a literal newline",
                    ));
                }
                self.writer.write_all(payload).await?;
                self.writer.write_all(b"\n").await?;
            }
            IpcFraming::LengthPrefixed => {
                let len = u32::try_from(payload.len()).map_err(|_| {
                    TransportError::capacity_exceeded("IPC frame length does not fit in u32")
                })?;
                let mut header = [0_u8; 4];
                header.copy_from_slice(&len.to_be_bytes());
                self.writer.write_all(&header).await?;
                self.writer.write_all(payload).await?;
            }
        }
        self.writer.flush().await?;
        Ok(())
    }

    /// Receive one payload.
    ///
    /// Returns `Ok(None)` on a clean EOF. A frame larger than
    /// [`IpcConfig::max_frame_size`] is rejected before allocating the body.
    ///
    /// # Errors
    ///
    /// Returns a typed transport error for I/O failures, invalid length
    /// prefixes, or oversized frames.
    pub async fn recv(&mut self) -> TransportResult<Option<Bytes>> {
        match self.config.framing {
            IpcFraming::Newline => self.recv_newline().await,
            IpcFraming::LengthPrefixed => self.recv_length_prefixed().await,
        }
    }

    async fn recv_newline(&mut self) -> TransportResult<Option<Bytes>> {
        self.scratch.clear();
        loop {
            let mut byte = [0_u8; 1];
            match self.reader.read_exact(&mut byte).await {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return if self.scratch.is_empty() {
                        Ok(None)
                    } else {
                        Err(TransportError::protocol_error(
                            "IPC stream ended in the middle of a newline frame",
                        ))
                    };
                }
                Err(err) => return Err(TransportError::io(err)),
            }
            if byte[0] == b'\n' {
                return Ok(Some(Bytes::copy_from_slice(&self.scratch)));
            }
            if self.scratch.len() >= self.config.max_frame_size {
                return Err(TransportError::capacity_exceeded(format!(
                    "IPC newline frame exceeds the {} byte limit",
                    self.config.max_frame_size
                )));
            }
            self.scratch.put_u8(byte[0]);
        }
    }

    async fn recv_length_prefixed(&mut self) -> TransportResult<Option<Bytes>> {
        let mut header = [0_u8; 4];
        match self.reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(err) => return Err(TransportError::io(err)),
        }
        let len = u32::from_be_bytes(header) as usize;
        if len > self.config.max_frame_size {
            return Err(TransportError::capacity_exceeded(format!(
                "IPC frame of {len} bytes exceeds the {} byte limit",
                self.config.max_frame_size
            )));
        }
        let mut payload = BytesMut::with_capacity(len);
        payload.resize(len, 0);
        self.reader.read_exact(&mut payload).await?;
        Ok(Some(payload.freeze()))
    }

    /// Close the write half.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the shutdown cannot be delivered.
    pub async fn close(mut self) -> TransportResult<()> {
        self.writer.shutdown().await?;
        Ok(())
    }
}

/// Create a listening socket for tests and local gateway mocks.
///
/// The name follows the same path/namespace rules as [`IpcConnect`].
///
/// # Errors
///
/// Returns an I/O error when the listener cannot be created.
pub fn listen(
    path: &std::path::Path,
) -> TransportResult<interprocess::local_socket::tokio::Listener> {
    let name = to_name(path.as_os_str()).map_err(TransportError::io)?;
    ListenerOptions::new()
        .name(name)
        .create_tokio()
        .map_err(TransportError::io)
}

fn to_name(path: &OsStr) -> io::Result<Name<'_>> {
    if cfg!(windows) && !path.as_encoded_bytes().starts_with(br"\\.\pipe\") {
        path.to_ns_name::<GenericNamespaced>()
    } else {
        path.to_fs_name::<GenericFilePath>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_invalid_values() {
        let config = IpcConfig::new().max_frame_size(0);
        assert!(config.validate().is_err());

        let config = IpcConfig::new().connect_timeout(Duration::ZERO);
        assert!(config.validate().is_err());
    }

    #[tokio::test]
    async fn newline_roundtrip_and_eof() {
        let path = socket_path("newline");
        let listener = listen(&path).expect("listen");
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let (mut reader, mut writer) = tokio::io::split(stream);
            let mut buf = [0_u8; 64];
            let n = reader.read(&mut buf).await.expect("read");
            writer.write_all(&buf[..n]).await.expect("echo");
            writer.shutdown().await.expect("shutdown");
        });

        let mut client = IpcConnect::new(&path).connect().await.expect("connect");
        client.send(b"hello").await.expect("send");
        assert_eq!(
            client.recv().await.expect("recv"),
            Some(Bytes::from_static(b"hello"))
        );
        assert!(client.recv().await.expect("eof").is_none());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn length_prefixed_roundtrip() {
        let path = socket_path("length");
        let listener = listen(&path).expect("listen");
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let (mut reader, mut writer) = tokio::io::split(stream);
            let mut header = [0_u8; 4];
            reader.read_exact(&mut header).await.expect("header");
            let len = u32::from_be_bytes(header) as usize;
            let mut body = vec![0_u8; len];
            reader.read_exact(&mut body).await.expect("body");
            writer.write_all(&header).await.expect("echo header");
            writer.write_all(&body).await.expect("echo body");
            writer.shutdown().await.expect("shutdown");
        });

        let config = IpcConfig::new().framing(IpcFraming::LengthPrefixed);
        let mut client = IpcConnect::new(&path)
            .with_config(config)
            .connect()
            .await
            .expect("connect");
        client.send(b"payload").await.expect("send");
        assert_eq!(
            client.recv().await.expect("recv"),
            Some(Bytes::from_static(b"payload"))
        );
        assert!(client.recv().await.expect("eof").is_none());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected_before_allocation() {
        let path = socket_path("max");
        let listener = listen(&path).expect("listen");
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let (mut reader, mut writer) = tokio::io::split(stream);
            let mut header = [0_u8; 4];
            reader.read_exact(&mut header).await.expect("header");
            // Respond with a frame larger than the client limit.
            writer.write_all(&[0, 0, 0, 8]).await.expect("header");
            writer.write_all(b"12345678").await.expect("body");
            writer.shutdown().await.expect("shutdown");
        });

        let config = IpcConfig::new()
            .framing(IpcFraming::LengthPrefixed)
            .max_frame_size(4);
        let mut client = IpcConnect::new(&path)
            .with_config(config)
            .connect()
            .await
            .expect("connect");
        client.send(b"req").await.expect("send");
        let err = client.recv().await.expect_err("must reject");
        assert!(matches!(err, TransportError::CapacityExceeded { .. }));
        server.await.expect("server");
        let _ = std::fs::remove_file(path);
    }

    fn socket_path(name: &str) -> std::path::PathBuf {
        #[cfg(unix)]
        {
            let path =
                std::env::temp_dir().join(format!("hpx-ipc-{name}-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            path
        }
        #[cfg(windows)]
        {
            // Named pipes are namespaced, not filesystem paths.
            std::path::PathBuf::from(format!("hpx-ipc-{name}-{}", std::process::id()))
        }
    }
}

#[async_trait::async_trait]
impl super::connect::TransportConnect for IpcConnect {
    type Transport = IpcTransport;

    fn is_local(&self) -> bool {
        true
    }

    async fn connect(&self) -> TransportResult<Self::Transport> {
        Self::connect(self).await
    }
}
