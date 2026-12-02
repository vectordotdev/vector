//! A Redis connection that records when it last received bytes.
//!
//! `redis::aio::ConnectionManager` does not expose its socket, so it cannot tell a large reply that
//! is still arriving from a connection that has stopped delivering anything. This connection owns
//! its socket so that shutdown can wait for an in-flight read only while its reply keeps arriving.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use redis::{
    AsyncConnectionConfig, Cmd, ConnectionAddr, ConnectionInfo, Pipeline, RedisConnectionInfo,
    RedisFuture, RedisResult, Value,
    aio::{ConnectionLike, MultiplexedConnection},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    task::JoinHandle,
    time::Instant,
};

/// When the connection last received bytes from Redis.
#[derive(Clone, Debug)]
pub(super) struct ReadProgress(Arc<Mutex<Instant>>);

impl ReadProgress {
    pub(super) fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    pub(super) fn last_read(&self) -> Instant {
        *self.0.lock().expect("lock is not poisoned")
    }

    pub(super) fn record_read(&self) {
        *self.0.lock().expect("lock is not poisoned") = Instant::now();
    }
}

/// A connection to Redis that reconnects on the next command after the connection fails, and
/// records in `ReadProgress` whenever bytes arrive.
pub(super) struct ProgressConnection {
    info: ConnectionInfo,
    progress: ReadProgress,
    connected: Option<Connected>,
}

impl ProgressConnection {
    /// Connects to Redis, so that an unreachable server is reported when the source is built.
    pub(super) async fn connect(info: ConnectionInfo) -> RedisResult<Self> {
        let progress = ReadProgress::new();
        let connected = Connected::open(&info, &progress).await?;
        Ok(Self {
            info,
            progress,
            connected: Some(connected),
        })
    }

    pub(super) const fn progress(&self) -> &ReadProgress {
        &self.progress
    }

    async fn connection(&mut self) -> RedisResult<&mut MultiplexedConnection> {
        let connected = match self.connected.take() {
            Some(connected) => connected,
            None => Connected::open(&self.info, &self.progress).await?,
        };
        Ok(&mut self.connected.insert(connected).conn)
    }

    /// Drops a connection that cannot be used anymore; the next command opens a new one.
    fn drop_if_broken<T>(&mut self, result: &RedisResult<T>) {
        if let Err(error) = result
            && error.is_unrecoverable_error()
        {
            self.connected = None;
        }
    }
}

impl ConnectionLike for ProgressConnection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        Box::pin(async move {
            let result = self.connection().await?.req_packed_command(cmd).await;
            self.drop_if_broken(&result);
            result
        })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let result = self
                .connection()
                .await?
                .req_packed_commands(cmd, offset, count)
                .await;
            self.drop_if_broken(&result);
            result
        })
    }

    fn get_db(&self) -> i64 {
        self.info.redis.db
    }
}

/// An open connection and the task that drives it.
struct Connected {
    conn: MultiplexedConnection,
    driver: JoinHandle<()>,
}

impl Connected {
    async fn open(info: &ConnectionInfo, progress: &ReadProgress) -> RedisResult<Self> {
        match &info.addr {
            ConnectionAddr::Tcp(host, port) => {
                let stream = TcpStream::connect((host.as_str(), *port)).await?;
                Self::setup(&info.redis, ProgressStream::new(stream, progress)).await
            }
            // A URL cannot carry TLS parameters, so only `insecure` applies. This matches how
            // redis-rs connects with native TLS.
            ConnectionAddr::TcpTls {
                host,
                port,
                insecure,
                ..
            } => {
                let connector = if *insecure {
                    native_tls::TlsConnector::builder()
                        .danger_accept_invalid_certs(true)
                        .danger_accept_invalid_hostnames(true)
                        .use_sni(false)
                        .build()?
                } else {
                    native_tls::TlsConnector::new()?
                };
                let stream = TcpStream::connect((host.as_str(), *port)).await?;
                let stream = tokio_native_tls::TlsConnector::from(connector)
                    .connect(host, ProgressStream::new(stream, progress))
                    .await?;
                Self::setup(&info.redis, stream).await
            }
            #[cfg(unix)]
            ConnectionAddr::Unix(path) => {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Self::setup(&info.redis, ProgressStream::new(stream, progress)).await
            }
            #[cfg(not(unix))]
            ConnectionAddr::Unix(_) => Err((
                redis::ErrorKind::InvalidClientConfig,
                "Cannot connect to unix sockets on this platform",
            )
                .into()),
        }
    }

    async fn setup<S>(info: &RedisConnectionInfo, stream: S) -> RedisResult<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (conn, driver) =
            MultiplexedConnection::new_with_config(info, stream, AsyncConnectionConfig::default())
                .await?;
        Ok(Self {
            conn,
            driver: tokio::spawn(driver),
        })
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        // The driver would otherwise keep the socket open while a reply is still pending.
        self.driver.abort();
    }
}

/// A stream that records in `ReadProgress` whenever it reads bytes.
struct ProgressStream<S> {
    inner: S,
    progress: ReadProgress,
}

impl<S> ProgressStream<S> {
    fn new(inner: S, progress: &ReadProgress) -> Self {
        Self {
            inner,
            progress: progress.clone(),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ProgressStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let filled = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > filled {
            self.progress.record_read();
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ProgressStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
