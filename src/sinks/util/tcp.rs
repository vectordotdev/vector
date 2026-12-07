use std::{
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::{StreamExt, stream::BoxStream, task::noop_waker_ref};
use snafu::{ResultExt, Snafu};
use stream_cancel::Tripwire;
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
        SocketMode, SocketStreamSendError, TcpSocketConnectionEstablished,
        TcpSocketConnectionShutdown, TcpSocketOutgoingConnectionError,
    },
    sinks::{
        Healthcheck, VectorSink,
        util::{
            EncodedEvent, SinkBuildError, StreamSink,
            socket_bytes_sink::{
                BytesSink, ShutdownCheck, is_peer_shutdown_error, run_stream_sink,
            },
        },
    },
    tcp::TcpKeepaliveConfig,
    tls::{MaybeTlsSettings, MaybeTlsStream, TlsEnableableConfig, TlsError},
};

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
        input_detach: Option<Tripwire>,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let (host, port) = self.parse_address()?;
        self.build_with_address(host, port, transformer, encoder, input_detach)
    }

    /// Build the sink from an already-parsed host and port.
    ///
    /// Used by sinks whose `validate` already parsed the address, so the
    /// parsed value is plumbed through the validated state rather than
    /// re-parsed here. TLS resolution still happens in this method.
    ///
    /// `input_detach` is the topology's `SinkContext::input_detach` signal: once it fires the
    /// sink stops retrying failed sends and marks the queued events as errored.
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
        input_detach: Option<Tripwire>,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let tls = MaybeTlsSettings::from_config(self.tls.as_ref(), false)?;
        let connector = TcpConnector::new(host, port, self.keepalive, tls, self.send_buffer_bytes);
        let sink = TcpSink::new(connector.clone(), transformer, encoder, input_detach);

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
    input_detach: Option<Tripwire>,
}

impl<E> TcpSink<E>
where
    E: Encoder<Event, Error = vector_lib::codecs::encoding::Error> + Clone + Send + Sync + 'static,
{
    const fn new(
        connector: TcpConnector,
        transformer: Transformer,
        encoder: E,
        input_detach: Option<Tripwire>,
    ) -> Self {
        Self {
            connector,
            transformer,
            encoder,
            input_detach,
        }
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
        let mut encoder = self.encoder.clone();
        let input = input.map(|mut event| {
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
        });

        run_stream_sink(
            input,
            self.input_detach.clone(),
            || self.connect(),
            |error| {
                if is_peer_shutdown_error(error) {
                    emit(TcpSocketConnectionShutdown {});
                }
                emit(SocketStreamSendError {
                    mode: SocketMode::Tcp,
                    error,
                });
            },
        )
        .await;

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
        event::{BatchNotifier, BatchStatus, EventArray, LogEvent, MetricValue},
        metrics::Controller,
    };

    use super::*;
    use crate::test_util::{addr::next_addr, trace_init};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn test_sink(
        addr: SocketAddr,
        input_detach: Option<Tripwire>,
    ) -> Box<TcpSink<crate::codecs::Encoder<Framer>>> {
        let mut connector = TcpConnector::from_host_port(addr.ip().to_string(), addr.port());
        // Keep a large event in flight until the reset is observed, rather than allowing the
        // entire event to fit in the kernel's send buffer before the server accepts it.
        connector.send_buffer_bytes = Some(1_024);
        Box::new(TcpSink::new(
            connector,
            Transformer::default(),
            crate::codecs::Encoder::<Framer>::default(),
            input_detach,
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
        let result = sink.write_chunk([Bytes::from_static(b"event\n")]).await;
        drop(sink);

        let mut received = Vec::new();
        timeout(TEST_TIMEOUT, peer.read_to_end(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, b"event\n", "send result: {result:?}");
    }

    #[tokio::test]
    async fn detaching_interrupts_a_stalled_retry() {
        trace_init();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (stalled_tx, stalled_rx) = oneshot::channel();
        let peer = tokio::spawn(async move {
            // Read before resetting so the first attempt fails mid-send rather than while
            // connecting, which `connect_backoff` would retry without the batch ever failing.
            let (mut first, _) = listener.accept().await.unwrap();
            first.read_exact(&mut [0; 1]).await.unwrap();
            reset_connection(first);
            // Accept the retry but never read from it, so the large event can't be written.
            let (stalled, _) = listener.accept().await.unwrap();
            stalled_tx.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(stalled);
        });

        let (batch, batch_status) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from_str_legacy("x".repeat(4 * 1_024 * 1_024)))
            .with_batch_notifier(&batch);
        drop(batch);
        let (trigger, tripwire) = Tripwire::new();
        let input = stream::once(ready(event))
            .chain(stream::pending())
            .take_until_if(tripwire.clone())
            .boxed();
        let task = tokio::spawn(test_sink(addr, Some(tripwire)).run(input));
        timeout(TEST_TIMEOUT, stalled_rx).await.unwrap().unwrap();

        trigger.cancel();
        let detached = timeout(TEST_TIMEOUT, task).await;
        peer.abort();

        assert!(
            detached.is_ok(),
            "a retry stalled on a peer that stopped reading blocked detachment"
        );
        detached.unwrap().unwrap().unwrap();
        assert_eq!(batch_status.await, BatchStatus::Errored);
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
        // A second large event stays queued behind the full batch, so the end of the input can't
        // be observed from the stream itself; only the explicit detach signal can stop retries.
        let backlog = Event::Log(LogEvent::from_str_legacy("y".repeat(4 * 1_024 * 1_024)));
        let (trigger, tripwire) = Tripwire::new();
        // This is the same detachment adapter used by topology::builder when reusing a buffer,
        // which also hands the tripwire to the sink through `SinkContext::input_detach`.
        let input = stream::iter([event, backlog])
            .chain(stream::pending())
            .take_until_if(tripwire.clone())
            .boxed();
        let mut task = tokio::spawn(test_sink(addr, Some(tripwire)).run(input));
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
    async fn detaching_errors_the_unsent_rest_of_an_event_array() {
        trace_init();
        Controller::get().unwrap().reset();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (retry_tx, retry_rx) = oneshot::channel();
        let peer = tokio::spawn(async move {
            reset_connection(listener.accept().await.unwrap().0);
            reset_connection(listener.accept().await.unwrap().0);
            retry_tx.send(()).unwrap();
            loop {
                reset_connection(listener.accept().await.unwrap().0);
            }
        });

        // The first event fills the pending batch on its own, so the second one is still inside
        // the production `EventArray` adapter, which has already taken the whole array from the
        // buffer, when the input is detached.
        let (sent_batch, sent_status) = BatchNotifier::new_with_receiver();
        let (unsent_batch, unsent_status) = BatchNotifier::new_with_receiver();
        let array = EventArray::Logs(vec![
            LogEvent::from_str_legacy("x".repeat(4 * 1_024 * 1_024))
                .with_batch_notifier(&sent_batch),
            LogEvent::from_str_legacy("unsent").with_batch_notifier(&unsent_batch),
        ]);
        drop((sent_batch, unsent_batch));

        let (trigger, tripwire) = Tripwire::new();
        let input = stream::once(ready(array))
            .chain(stream::pending())
            .take_until_if(tripwire.clone());
        let sink = VectorSink::from_event_streamsink(*test_sink(addr, Some(tripwire)));
        let task = tokio::spawn(sink.run(input));
        timeout(TEST_TIMEOUT, retry_rx).await.unwrap().unwrap();

        trigger.cancel();
        timeout(TEST_TIMEOUT, task).await.unwrap().unwrap().unwrap();
        peer.abort();

        assert_eq!(sent_status.await, BatchStatus::Errored);
        // Dropping the event without a status would report it as delivered.
        assert_eq!(unsent_status.await, BatchStatus::Errored);
        // One event was queued in the batch and one was drained from the input.
        assert_eq!(counter_value("component_discarded_events_total"), 2.0);
    }

    #[tokio::test]
    async fn input_is_not_polled_after_it_ends() {
        trace_init();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (batch, batch_status) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from_str_legacy("event")).with_batch_notifier(&batch);
        drop(batch);

        // Detach right after the first event is handed out, so the same collection pass sees the
        // input end with a partial batch. `take_until_if` panics if it is polled again after
        // returning `None`, so the sink must not poll its input once it has ended.
        let (trigger, tripwire) = Tripwire::new();
        let input = stream::once(async move {
            trigger.cancel();
            event
        })
        .chain(stream::pending())
        .take_until_if(tripwire)
        .boxed();

        let receive = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.unwrap();
            bytes
        };
        let (result, received) = timeout(TEST_TIMEOUT, async {
            tokio::join!(test_sink(addr, None).run(input), receive)
        })
        .await
        .unwrap();

        result.unwrap();
        assert_eq!(received, b"event\n");
        assert_eq!(batch_status.await, BatchStatus::Delivered);
    }

    #[tokio::test]
    async fn input_ending_during_retry_still_delivers() {
        trace_init();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (batch, batch_status) = BatchNotifier::new_with_receiver();
        let payload = "x".repeat(4 * 1_024 * 1_024);
        let event = Event::Log(LogEvent::from_str_legacy(&payload)).with_batch_notifier(&batch);
        drop(batch);

        // The input ends normally (as on shutdown) while the sink is backing off after the first
        // reset. Without a detach, the queued event must still be delivered on reconnect.
        let input = stream::once(ready(event))
            .chain(
                stream::once(tokio::time::sleep(Duration::from_millis(50)))
                    .filter_map(|()| ready(None)),
            )
            .boxed();
        let (_trigger, tripwire) = Tripwire::new();

        let receive = async {
            reset_connection(listener.accept().await.unwrap().0);
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.unwrap();
            bytes
        };
        let (result, received) = timeout(TEST_TIMEOUT, async {
            tokio::join!(test_sink(addr, Some(tripwire)).run(input), receive)
        })
        .await
        .unwrap();

        result.unwrap();
        assert_eq!(received.len(), payload.len() + 1);
        assert_eq!(batch_status.await, BatchStatus::Delivered);
    }

    #[tokio::test]
    async fn successful_retry_counts_delivery_once() {
        trace_init();
        Controller::get().unwrap().reset();

        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(addr).await.unwrap();
        let (batch, batch_status) = BatchNotifier::new_with_receiver();
        let payload = "x".repeat(4 * 1_024 * 1_024);
        let event = Event::Log(LogEvent::from_str_legacy(&payload)).with_batch_notifier(&batch);
        let json_bytes = u32::try_from(event.estimated_json_encoded_size_of().get()).unwrap();
        drop(batch);

        let receive = async {
            reset_connection(listener.accept().await.unwrap().0);
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.unwrap();
            bytes
        };
        let (result, received) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                test_sink(addr, None).run(stream::iter([event]).boxed()),
                receive
            )
        })
        .await
        .unwrap();

        result.unwrap();
        assert_eq!(received.len(), payload.len() + 1);
        assert_eq!(&received[..payload.len()], payload.as_bytes());
        assert_eq!(received.last(), Some(&b'\n'));
        assert_eq!(batch_status.await, BatchStatus::Delivered);
        assert!(counter_value("component_errors_total") >= 1.0);
        assert_eq!(counter_value("component_discarded_events_total"), 0.0);
        assert_eq!(counter_value("component_sent_events_total"), 1.0);
        assert_eq!(
            counter_value("component_sent_event_bytes_total"),
            f64::from(json_bytes)
        );
        assert_eq!(
            counter_value("component_sent_bytes_total"),
            f64::from(u32::try_from(received.len()).unwrap())
        );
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
                test_sink(addr, None).run(stream::iter([event]).boxed()),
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
}
