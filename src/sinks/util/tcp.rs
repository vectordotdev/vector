use std::{
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::{
    SinkExt, Stream, StreamExt, future::poll_fn, stream::BoxStream, task::noop_waker_ref,
};
use snafu::{ResultExt, Snafu};
use tokio::{
    io::{AsyncRead, ReadBuf},
    net::TcpStream,
    time::sleep,
};
use tokio_util::codec::Encoder;
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf, configurable::configurable_component,
    internal_event::emit, json_size::JsonSize,
};

use crate::{
    codecs::Transformer,
    common::backoff::ExponentialBackoff,
    dns,
    event::Event,
    internal_events::{
        ConnectionOpen, OpenGauge, OpenToken, SocketMode, SocketSendError,
        TcpSocketConnectionEstablished, TcpSocketConnectionShutdown,
        TcpSocketOutgoingConnectionError,
    },
    sinks::{
        Healthcheck, VectorSink,
        util::{
            EncodedEvent, SinkBuildError, StreamSink,
            socket_bytes_sink::{
                BytesSink, MAX_PENDING_ITEMS, PendingBatch, ShutdownCheck, is_peer_shutdown_error,
            },
        },
    },
    tcp::TcpKeepaliveConfig,
    tls::{MaybeTlsSettings, MaybeTlsStream, TlsEnableableConfig, TlsError},
};

fn emit_tcp_connection_open(count: usize) {
    emit(ConnectionOpen { count });
}

#[derive(Debug, Snafu)]
enum TcpError {
    #[snafu(display("Connect error: {}", source))]
    ConnectError { source: TlsError },
    #[snafu(display("Unable to resolve DNS: {}", source))]
    DnsError { source: dns::DnsError },
    #[snafu(display("No addresses returned."))]
    NoAddresses,
}

/// A TCP sink.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct TcpSinkConfig {
    /// The address to connect to.
    ///
    /// Both IP address and hostname are accepted formats.
    ///
    /// The address _must_ include a port.
    #[configurable(metadata(docs::examples = "92.12.333.224:5000"))]
    #[configurable(metadata(docs::examples = "https://somehost:5000"))]
    address: String,

    keepalive: Option<TcpKeepaliveConfig>,

    tls: Option<TlsEnableableConfig>,

    /// The size of the socket's send buffer.
    ///
    /// If set, the value of the setting is passed via the `SO_SNDBUF` option.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    #[configurable(metadata(docs::examples = 65536))]
    send_buffer_bytes: Option<usize>,
}

impl TcpSinkConfig {
    #[must_use]
    pub const fn new(
        address: String,
        keepalive: Option<TcpKeepaliveConfig>,
        tls: Option<TlsEnableableConfig>,
        send_buffer_bytes: Option<usize>,
    ) -> Self {
        Self {
            address,
            keepalive,
            tls,
            send_buffer_bytes,
        }
    }

    #[must_use]
    pub const fn from_address(address: String) -> Self {
        Self {
            address,
            keepalive: None,
            tls: None,
            send_buffer_bytes: None,
        }
    }

    /// Parse and validate the configured address, returning the host and port.
    ///
    /// This performs only pure parsing — no DNS resolution and no TLS setup —
    /// so it can run during validation. TLS resolution remains in
    /// [`Self::build`].
    ///
    /// # Errors
    ///
    /// Returns an error if the address is invalid or lacks a host or valid port.
    pub fn parse_address(&self) -> crate::Result<(String, u16)> {
        let uri = self.address.parse::<http::Uri>()?;
        let host = uri.host().ok_or(SinkBuildError::MissingHost)?.to_string();
        let port = uri.port_u16().ok_or(SinkBuildError::MissingPort)?;
        Ok((host, port))
    }

    /// Builds the sink and its healthcheck.
    ///
    /// # Errors
    ///
    /// Returns an error if the address is invalid or TLS configuration fails.
    pub fn build(
        &self,
        transformer: Transformer,
        encoder: impl Encoder<Event, Error = vector_lib::codecs::encoding::Error>
        + Clone
        + Send
        + Sync
        + 'static,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let (host, port) = self.parse_address()?;
        self.build_with_address(host, port, transformer, encoder)
    }

    /// Build the sink from an already-parsed host and port.
    ///
    /// Used by sinks whose `validate` already parsed the address, so the
    /// parsed value is plumbed through the validated state rather than
    /// re-parsed here. TLS resolution still happens in this method.
    ///
    /// # Errors
    ///
    /// Returns an error if TLS configuration fails.
    pub fn build_with_address(
        &self,
        host: String,
        port: u16,
        transformer: Transformer,
        encoder: impl Encoder<Event, Error = vector_lib::codecs::encoding::Error>
        + Clone
        + Send
        + Sync
        + 'static,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let tls = MaybeTlsSettings::from_config(self.tls.as_ref(), false)?;
        let connector = TcpConnector::new(host, port, self.keepalive, tls, self.send_buffer_bytes);
        let sink = TcpSink::new(connector.clone(), transformer, encoder);

        Ok((
            VectorSink::from_event_streamsink(sink),
            Box::pin(async move { connector.healthcheck().await }),
        ))
    }
}

#[derive(Clone)]
struct TcpConnector {
    host: String,
    port: u16,
    keepalive: Option<TcpKeepaliveConfig>,
    tls: MaybeTlsSettings,
    send_buffer_bytes: Option<usize>,
}

impl TcpConnector {
    const fn new(
        host: String,
        port: u16,
        keepalive: Option<TcpKeepaliveConfig>,
        tls: MaybeTlsSettings,
        send_buffer_bytes: Option<usize>,
    ) -> Self {
        Self {
            host,
            port,
            keepalive,
            tls,
            send_buffer_bytes,
        }
    }

    #[cfg(test)]
    fn from_host_port(host: String, port: u16) -> Self {
        Self::new(host, port, None, None.into(), None)
    }

    fn fresh_backoff() -> ExponentialBackoff {
        // TODO: make configurable
        ExponentialBackoff::default()
    }

    async fn connect(&self) -> Result<MaybeTlsStream<TcpStream>, TcpError> {
        let ip = dns::Resolver
            .lookup_ip(self.host.clone())
            .await
            .context(DnsSnafu)?
            .next()
            .ok_or(TcpError::NoAddresses)?;

        let addr = SocketAddr::new(ip, self.port);
        self.tls
            .connect(&self.host, &addr)
            .await
            .context(ConnectSnafu)
            .map(|mut maybe_tls| {
                if let Some(keepalive) = self.keepalive
                    && let Err(error) = maybe_tls.set_keepalive(keepalive)
                {
                    warn!(message = "Failed configuring TCP keepalive.", %error);
                }

                if let Some(send_buffer_bytes) = self.send_buffer_bytes
                    && let Err(error) = maybe_tls.set_send_buffer_bytes(send_buffer_bytes)
                {
                    warn!(message = "Failed configuring send buffer size on TCP socket.", %error);
                }

                maybe_tls
            })
    }

    async fn connect_backoff(&self) -> MaybeTlsStream<TcpStream> {
        let mut backoff = Self::fresh_backoff();
        loop {
            match self.connect().await {
                Ok(socket) => {
                    emit(TcpSocketConnectionEstablished {
                        peer_addr: socket.peer_addr().ok(),
                    });
                    return socket;
                }
                Err(error) => {
                    emit(TcpSocketOutgoingConnectionError { error });
                    sleep(backoff.next().unwrap()).await;
                }
            }
        }
    }

    async fn healthcheck(&self) -> crate::Result<()> {
        self.connect().await.map(|_| ()).map_err(Into::into)
    }
}

struct TcpSink<E>
where
    E: Encoder<Event, Error = vector_lib::codecs::encoding::Error> + Clone + Send + Sync,
{
    connector: TcpConnector,
    transformer: Transformer,
    encoder: E,
}

impl<E> TcpSink<E>
where
    E: Encoder<Event, Error = vector_lib::codecs::encoding::Error> + Clone + Send + Sync + 'static,
{
    const SEND_FAILURE_MAX_BACKOFF: Duration = Duration::from_secs(5);

    const fn new(connector: TcpConnector, transformer: Transformer, encoder: E) -> Self {
        Self {
            connector,
            transformer,
            encoder,
        }
    }

    fn fresh_send_failure_backoff() -> ExponentialBackoff {
        ExponentialBackoff::default().max_delay(Self::SEND_FAILURE_MAX_BACKOFF)
    }

    fn add_full_jitter(d: Duration) -> Duration {
        let max_millis = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        if max_millis == 0 {
            return Duration::ZERO;
        }

        let jitter_millis = (rand::random::<u64>() % max_millis) + 1;
        Duration::from_millis(jitter_millis)
    }

    async fn connect(&self) -> BytesSink<MaybeTlsStream<TcpStream>> {
        let stream = self.connector.connect_backoff().await;
        BytesSink::new(stream, Self::shutdown_check, SocketMode::Tcp)
    }

    fn shutdown_check(stream: &mut MaybeTlsStream<TcpStream>) -> ShutdownCheck {
        // Test if the remote has issued a disconnect by calling read(2)
        // with a 1 sized buffer.
        //
        // This can return a proper disconnect error or `Ok(0)`
        // which means the pipe is broken and we should try to reconnect.
        //
        // If this returns `Poll::Pending` we know the connection is still
        // valid and the write will most likely succeed.
        let mut cx = Context::from_waker(noop_waker_ref());
        let mut buf = [0u8; 1];
        let mut buf = ReadBuf::new(&mut buf);
        match Pin::new(stream).poll_read(&mut cx, &mut buf) {
            Poll::Ready(Err(error)) => ShutdownCheck::Error(error),
            Poll::Ready(Ok(())) if buf.filled().is_empty() => {
                // Maybe this is only a sign to close the channel,
                // in which case we should try to flush our buffers
                // before disconnecting.
                ShutdownCheck::Close("ShutdownCheck::Close")
            }
            _ => ShutdownCheck::Alive,
        }
    }
}

#[async_trait]
impl<E> StreamSink<Event> for TcpSink<E>
where
    E: Encoder<Event, Error = vector_lib::codecs::encoding::Error>
        + Clone
        + Send
        + Sync
        + Sync
        + 'static,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        // We need [Peekable](https://docs.rs/futures/0.3.6/futures/stream/struct.Peekable.html) for initiating
        // connection only when we have something to send.
        let mut encoder = self.encoder.clone();
        let mut input = input
            .map(|mut event| {
                let byte_size = event.size_of();
                let json_byte_size = event.estimated_json_encoded_size_of();
                let finalizers = event.metadata_mut().take_finalizers();
                self.transformer.transform(&mut event);
                let mut bytes = BytesMut::new();

                // Errors are handled by `Encoder`.
                if encoder.encode(event, &mut bytes).is_ok() {
                    let item = bytes.freeze();
                    EncodedEvent {
                        item,
                        finalizers,
                        byte_size,
                        json_byte_size,
                    }
                } else {
                    EncodedEvent::new(Bytes::new(), 0, JsonSize::zero())
                }
            })
            .peekable();

        // Keep queued events in memory until a flush succeeds. If the connection fails after
        // partially writing bytes, we resend the unflushed events on reconnect (at-least-once).
        let mut pending_batch = PendingBatch::new();
        let mut connection: Option<(BytesSink<MaybeTlsStream<TcpStream>>, OpenToken<fn(usize)>)> =
            None;
        let mut send_failure_backoff = Self::fresh_send_failure_backoff();
        let mut flush_chunk = MAX_PENDING_ITEMS;

        loop {
            if pending_batch.is_empty() {
                poll_fn(|cx| {
                    let mut input = Pin::new(&mut input);
                    loop {
                        if pending_batch.is_full() {
                            return Poll::Ready(());
                        }
                        match input.as_mut().poll_peek(cx) {
                            Poll::Pending => {
                                return if pending_batch.is_empty() {
                                    Poll::Pending
                                } else {
                                    Poll::Ready(())
                                };
                            }
                            Poll::Ready(None) => return Poll::Ready(()),
                            Poll::Ready(Some(_)) => match input.as_mut().poll_next(cx) {
                                Poll::Ready(Some(item)) => pending_batch.push(item),
                                Poll::Ready(None) => return Poll::Ready(()),
                                Poll::Pending => {
                                    return if pending_batch.is_empty() {
                                        Poll::Pending
                                    } else {
                                        Poll::Ready(())
                                    };
                                }
                            },
                        }
                    }
                })
                .await;

                if pending_batch.is_empty() {
                    if let Some((mut sink, _open_token)) = connection.take()
                        && let Err(error) = sink.close().await
                    {
                        emit(SocketSendError {
                            mode: SocketMode::Tcp,
                            error
                        });
                    }
                    break;
                }
            }

            if connection.is_none() {
                let sink = self.connect().await;
                let open_token = OpenGauge::new().open(emit_tcp_connection_open as fn(usize));
                connection = Some((sink, open_token));
            }

            // Flush in chunks and retire each chunk as soon as it lands. A peer that closes the
            // connection at a fixed record or byte boundary would otherwise make every reconnect
            // restart from the first event, resending the same prefix forever without the suffix
            // ever being attempted.
            let mut send_error = None;
            while !pending_batch.is_empty() {
                let chunk_len = flush_chunk.min(pending_batch.len());
                let chunk_result: std::io::Result<()> = async {
                    let (sink, _open_token) = connection
                        .as_mut()
                        .expect("connection should be initialized before send");
                    for enc in pending_batch.head(chunk_len) {
                        let wire = EncodedEvent {
                            item: enc.item.clone(),
                            finalizers: Default::default(),
                            byte_size: enc.byte_size,
                            json_byte_size: enc.json_byte_size,
                        };
                        sink.feed(wire).await?;
                    }
                    sink.flush().await
                }
                .await;

                match chunk_result {
                    Ok(()) => {
                        pending_batch.ack_delivered(chunk_len);
                        // Ramp back up so a transient failure does not permanently cap throughput.
                        flush_chunk = flush_chunk.saturating_mul(2).min(MAX_PENDING_ITEMS);
                    }
                    Err(error) => {
                        // Halve the unit of work so a peer limit smaller than the current chunk
                        // converges on a size that fits instead of failing indefinitely.
                        flush_chunk = (chunk_len / 2).max(1);
                        send_error = Some(error);
                        break;
                    }
                }
            }

            match send_error {
                None => send_failure_backoff.reset(),
                Some(error) => {
                    if is_peer_shutdown_error(&error) {
                        emit(TcpSocketConnectionShutdown {});
                    }
                    emit(SocketSendError {
                        mode: SocketMode::Tcp,
                        error
                    });
                    if let Some((mut sink, _open_token)) = connection.take() {
                        _ = sink.close().await;
                    }

                    if let Some(delay) = send_failure_backoff.next() {
                        sleep(Self::add_full_jitter(delay)).await;
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::{future::ready, time::Duration};

    use futures::stream;
    use socket2::SockRef;
    use stream_cancel::{StreamExt as _, Tripwire};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
        time::timeout,
    };
    use vector_lib::{
        codecs::encoding::Framer,
        event::{BatchNotifier, BatchStatus, LogEvent, MetricValue},
        metrics::Controller,
    };

    use super::*;
    use crate::test_util::{addr::next_addr, trace_init};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn test_sink(addr: SocketAddr) -> Box<TcpSink<crate::codecs::Encoder<Framer>>> {
        let mut connector = TcpConnector::from_host_port(addr.ip().to_string(), addr.port());
        // Keep a large event in flight until the reset is observed, rather than allowing the
        // entire event to fit in the kernel's send buffer before the server accepts it.
        connector.send_buffer_bytes = Some(1_024);
        Box::new(TcpSink::new(
            connector,
            Transformer::default(),
            crate::codecs::Encoder::<Framer>::default(),
        ))
    }

    fn reset_connection(socket: TcpStream) {
        SockRef::from(&socket)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(socket);
    }

    fn counter_value(name: &str) -> f64 {
        Controller::get()
            .unwrap()
            .capture_metrics()
            .iter()
            .filter(|metric| metric.name() == name)
            .filter_map(|metric| match metric.value() {
                MetricValue::Counter { value } => Some(*value),
                _ => None,
            })
            .sum()
    }

    #[tokio::test]
    async fn half_closed_peer_receives_pending_event() {
        trace_init();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let connector = TcpConnector::from_host_port(addr.ip().to_string(), addr.port());
        let (client, accepted) = tokio::join!(connector.connect(), listener.accept());
        let mut client = client.unwrap();
        let (mut peer, _) = accepted.unwrap();

        // A collector can close its write half while continuing to receive events. Wait until
        // the client's read side actually observes EOF before handing it to BytesSink.
        peer.shutdown().await.unwrap();
        assert_eq!(
            timeout(TEST_TIMEOUT, client.read(&mut [0; 1]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        // Verify the other direction is still usable on this exact connection.
        client.write_all(b"probe\n").await.unwrap();
        let mut probe = [0; 6];
        timeout(TEST_TIMEOUT, peer.read_exact(&mut probe))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&probe, b"probe\n");

        let mut sink = BytesSink::new(
            client,
            TcpSink::<crate::codecs::Encoder<Framer>>::shutdown_check,
            SocketMode::Tcp,
        );
        let result = sink
            .send(EncodedEvent::new(
                Bytes::from_static(b"event\n"),
                0,
                JsonSize::zero(),
            ))
            .await;
        drop(sink);

        let mut received = Vec::new();
        timeout(TEST_TIMEOUT, peer.read_to_end(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, b"event\n", "send result: {result:?}");
    }

    #[tokio::test]
    async fn retrying_sink_observes_input_detachment() {
        trace_init();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (retry_tx, retry_rx) = oneshot::channel();
        let peer = tokio::spawn(async move {
            reset_connection(listener.accept().await.unwrap().0);
            // The second connection proves the first send failed and the batch is being retried.
            reset_connection(listener.accept().await.unwrap().0);
            retry_tx.send(()).unwrap();
            loop {
                reset_connection(listener.accept().await.unwrap().0);
            }
        });

        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from_str_legacy("x".repeat(4 * 1_024 * 1_024)))
            .with_batch_notifier(&batch);
        drop(batch);
        let (trigger, tripwire) = Tripwire::new();
        // This is the same detachment adapter used by topology::builder when reusing a buffer.
        let input = stream::once(ready(event))
            .chain(stream::pending())
            .take_until_if(tripwire)
            .boxed();
        let mut task = tokio::spawn(test_sink(addr).run(input));
        timeout(TEST_TIMEOUT, retry_rx).await.unwrap().unwrap();

        trigger.cancel();
        let detached = timeout(TEST_TIMEOUT, &mut task).await;
        if detached.is_err() {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
        peer.abort();
        assert!(peer.await.unwrap_err().is_cancelled());

        assert!(
            detached.is_ok(),
            "sink kept retrying the old destination after its input was detached"
        );
        detached.unwrap().unwrap().unwrap();
        assert_eq!(receiver.await, BatchStatus::Errored);
    }

    #[tokio::test]
    async fn successful_retry_does_not_report_discarded_events() {
        trace_init();
        Controller::get().unwrap().reset();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let payload = "x".repeat(4 * 1_024 * 1_024);
        let event = Event::Log(LogEvent::from_str_legacy(&payload)).with_batch_notifier(&batch);
        drop(batch);

        let receive = async {
            reset_connection(listener.accept().await.unwrap().0);
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            socket.read_to_end(&mut received).await.unwrap();
            received
        };
        let (result, received) = timeout(TEST_TIMEOUT, async {
            tokio::join!(test_sink(addr).run(stream::iter([event]).boxed()), receive)
        })
        .await
        .unwrap();

        result.unwrap();
        assert_eq!(received.len(), payload.len() + 1);
        assert_eq!(&received[..payload.len()], payload.as_bytes());
        assert_eq!(received.last(), Some(&b'\n'));
        assert_eq!(receiver.await, BatchStatus::Delivered);
        assert!(counter_value("component_errors_total") >= 1.0);
        assert_eq!(counter_value("component_discarded_events_total"), 0.0);
    }

    #[tokio::test]
    async fn flush_does_not_wait_for_peer_to_read() {
        trace_init();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from_str_legacy("event")).with_batch_notifier(&batch);
        drop(batch);

        let (result, accepted) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                test_sink(addr).run(stream::iter([event]).boxed()),
                listener.accept()
            )
        })
        .await
        .unwrap();
        result.unwrap();
        let (peer, _) = accepted.unwrap();

        // Nothing has read from the peer, yet the source already sees Delivered. Resetting
        // this connection discards the unread data after the sink's retry queue has emptied.
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
        reset_connection(peer);
    }

    #[tokio::test]
    async fn healthcheck() {
        trace_init();

        let (_guard, addr) = next_addr();
        let _listener = TcpListener::bind(&addr).await.unwrap();
        let good = TcpConnector::from_host_port(addr.ip().to_string(), addr.port());
        assert!(good.healthcheck().await.is_ok());

        let (_guard, addr) = next_addr();
        let bad = TcpConnector::from_host_port(addr.ip().to_string(), addr.port());
        assert!(bad.healthcheck().await.is_err());
    }

    #[test]
    fn send_failure_jitter_stays_bounded() {
        let max = Duration::from_millis(500);
        let mut backoff = ExponentialBackoff::from_millis(2)
            .factor(250)
            .max_delay(max);

        for _ in 0..32 {
            let delay =
                TcpSink::<crate::codecs::Encoder<()>>::add_full_jitter(backoff.next().unwrap());
            assert!(delay > Duration::ZERO);
            assert!(delay <= max);
        }
    }
}
