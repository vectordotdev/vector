use std::{
    fmt,
    future::Future,
    io::{Error as IoError, IoSlice},
    marker::Unpin,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures::{SinkExt, Stream, StreamExt, future::poll_fn, stream::FusedStream};
use stream_cancel::Tripwire;
use tokio::{io::AsyncWrite, time::sleep};
use tokio_util::codec::{BytesCodec, FramedWrite};
use vector_lib::{
    finalization::EventStatus,
    internal_event::{
        ByteSize, InternalEventHandle, Registered, SinkNetworkBytesSent, emit, register,
    },
    json_size::JsonSize,
};

use super::EncodedEvent;
use crate::{
    common::backoff::ExponentialBackoff,
    internal_events::{
        ConnectionOpen, OpenGauge, OpenToken, SocketBytesSent, SocketEventsSent, SocketMode,
        SocketStreamEventsDiscarded,
    },
};

pub(crate) const MAX_PENDING_ITEMS: usize = 1_000;

/// Cap on the total encoded size retained in a [`PendingBatch`].
///
/// [`MAX_PENDING_ITEMS`] alone does not bound memory: a single encoded event can be arbitrarily
/// large, so an item-only cap lets a batch of big log records grow without limit while the remote
/// is unavailable.
pub(crate) const MAX_PENDING_BYTES: usize = 4 * 1_024 * 1_024;

pub enum ShutdownCheck {
    Error(IoError),
    Close(&'static str),
    Alive,
}

/// Counts completed writes rather than buffered events or acknowledgements. A partial write is
/// still network traffic when a later write/flush fails. TLS streams expose plaintext payload
/// sizes here; record that approximation without claiming to include TLS or TCP overhead.
struct NetworkWriter<T> {
    inner: T,
    bytes_sent: Registered<SinkNetworkBytesSent>,
}

impl<T: AsyncWrite + Unpin> AsyncWrite for NetworkWriter<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = result {
            this.bytes_sent.emit(ByteSize(written));
        }
        result
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, IoError>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(written)) = result {
            this.bytes_sent.emit(ByteSize(written));
        }
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[derive(Debug)]
struct PeerShutdownError {
    reason: &'static str,
}

impl fmt::Display for PeerShutdownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason)
    }
}

impl std::error::Error for PeerShutdownError {}

pub(crate) fn peer_shutdown_io_error(reason: &'static str) -> IoError {
    IoError::new(
        std::io::ErrorKind::ConnectionAborted,
        PeerShutdownError { reason },
    )
}

pub(crate) fn is_peer_shutdown_error(error: &IoError) -> bool {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<PeerShutdownError>())
        .is_some()
}

/// A buffered stream writer with a transport-specific peer shutdown check.
pub struct BytesSink<T> {
    inner: FramedWrite<NetworkWriter<T>, BytesCodec>,
    shutdown_check: Box<dyn Fn(&mut T) -> ShutdownCheck + Send>,
    socket_mode: SocketMode,
    /// Whether any event has been flushed on this connection.
    flushed: bool,
    /// Whether the peer is known to have shut down only its write half.
    peer_write_closed: bool,
}

impl<T> BytesSink<T>
where
    T: AsyncWrite + Unpin,
{
    pub(crate) fn new(
        inner: T,
        shutdown_check: impl Fn(&mut T) -> ShutdownCheck + Send + 'static,
        socket_mode: SocketMode,
    ) -> Self {
        Self {
            inner: FramedWrite::new(
                NetworkWriter {
                    inner,
                    bytes_sent: register(SinkNetworkBytesSent {
                        protocol: socket_mode.as_str().into(),
                    }),
                },
                BytesCodec::new(),
            ),
            shutdown_check: Box::new(shutdown_check),
            socket_mode,
            flushed: false,
            peer_write_closed: false,
        }
    }
    /// Checks whether the peer has closed the connection.
    ///
    /// End-of-stream on the read side is ambiguous: the peer either closed the connection or
    /// only shut down its write half and is still reading. EOF observed before anything was
    /// flushed on this connection is treated as a half-close, since a collector that never
    /// writes may shut down its write half right after accepting, and the sink keeps writing.
    /// EOF observed after data was flushed is treated as the peer closing an established (for
    /// example idle) connection, so the caller reconnects instead of writing into a socket that
    /// would only answer with a reset.
    fn check_peer(&mut self) -> Result<(), IoError> {
        match (self.shutdown_check)(&mut self.inner.get_mut().inner) {
            ShutdownCheck::Error(error) => Err(error),
            ShutdownCheck::Close(_) if self.peer_write_closed => Ok(()),
            ShutdownCheck::Close(_) if !self.flushed => {
                debug!(message = "Peer shut down its write half, continuing to send.");
                self.peer_write_closed = true;
                Ok(())
            }
            ShutdownCheck::Close(reason) => Err(peer_shutdown_io_error(reason)),
            ShutdownCheck::Alive => Ok(()),
        }
    }

    /// Writes one nonempty chunk of already framed records.
    pub(super) async fn write_chunk(
        &mut self,
        frames: impl IntoIterator<Item = Bytes>,
    ) -> Result<(), IoError> {
        self.check_peer()?;
        for frame in frames {
            self.inner.feed(frame).await?;
        }
        poll_fn(|cx| {
            self.check_peer()?;
            SinkExt::<Bytes>::poll_flush_unpin(&mut self.inner, cx)
        })
        .await?;
        self.flushed = true;
        Ok(())
    }

    async fn close(&mut self) -> Result<(), IoError> {
        SinkExt::<Bytes>::close(&mut self.inner).await
    }
}

/// In-memory resend queue for socket stream sinks.
///
/// Bounded by both event count ([`MAX_PENDING_ITEMS`]) and total encoded size
/// ([`MAX_PENDING_BYTES`]) so that large records cannot pin an unbounded amount of memory while
/// the remote is unreachable.
///
/// If a sink task is cancelled while events are buffered here, we mark them
/// `Errored` so batch-level acks do not default to `Delivered`.
#[derive(Default)]
pub(crate) struct PendingBatch {
    events: Vec<EncodedEvent<Bytes>>,
    encoded_bytes: usize,
}

impl PendingBatch {
    pub(crate) const fn new() -> Self {
        Self {
            events: Vec::new(),
            encoded_bytes: 0,
        }
    }

    pub(crate) const fn len(&self) -> usize {
        self.events.len()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Whether collection should stop because either bound has been reached.
    ///
    /// The byte bound is checked after the fact so that a single event larger than
    /// [`MAX_PENDING_BYTES`] is still collected rather than stalling the sink forever.
    pub(crate) const fn is_full(&self) -> bool {
        self.events.len() >= MAX_PENDING_ITEMS || self.encoded_bytes >= MAX_PENDING_BYTES
    }

    pub(crate) fn push(&mut self, encoded: EncodedEvent<Bytes>) {
        self.encoded_bytes = self.encoded_bytes.saturating_add(encoded.item.len());
        self.events.push(encoded);
    }

    /// The first `count` frames. Their finalizers stay in the batch until the flush succeeds.
    fn frames(&self, count: usize) -> impl ExactSizeIterator<Item = Bytes> {
        self.events
            .iter()
            .take(count)
            .map(|event| event.item.clone())
    }

    /// Retire the first `count` events, marking them `Delivered`.
    ///
    /// Called after each successful flush so a partially flushed batch does not have to be
    /// resent from the start on the next reconnect.
    pub(crate) fn ack_delivered(&mut self, count: usize, mode: SocketMode) {
        let count = count.min(self.events.len());
        if count == 0 {
            return;
        }
        let mut json_bytes = JsonSize::zero();
        let mut wire_bytes = 0;
        for encoded in self.events.drain(..count) {
            json_bytes += encoded.json_byte_size;
            wire_bytes += encoded.item.len();
            encoded.finalizers.update_status(EventStatus::Delivered);
        }
        self.encoded_bytes = self.encoded_bytes.saturating_sub(wire_bytes);
        emit(SocketEventsSent {
            mode,
            count: count as u64,
            byte_size: json_bytes,
        });
        emit(SocketBytesSent {
            mode,
            byte_size: wire_bytes,
        });
    }
}

impl Drop for PendingBatch {
    fn drop(&mut self) {
        if self.events.is_empty() {
            return;
        }
        emit(SocketStreamEventsDiscarded {
            count: self.events.len(),
        });
        for encoded in self.events.drain(..) {
            encoded.finalizers.update_status(EventStatus::Errored);
        }
    }
}

const SEND_FAILURE_MAX_BACKOFF: Duration = Duration::from_secs(5);

fn fresh_send_failure_backoff() -> ExponentialBackoff {
    ExponentialBackoff::default().max_delay(SEND_FAILURE_MAX_BACKOFF)
}

fn add_full_jitter(d: Duration) -> Duration {
    let max_millis = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    if max_millis == 0 {
        return Duration::ZERO;
    }

    let jitter_millis = (rand::random::<u64>() % max_millis) + 1;
    Duration::from_millis(jitter_millis)
}

fn emit_connection_open(count: usize) {
    emit(ConnectionOpen { count });
}

type Connection<T> = (BytesSink<T>, OpenToken<fn(usize)>);

/// Drives a connection-oriented socket sink until its input ends.
///
/// Encoded events are collected into a bounded [`PendingBatch`] and written over a connection
/// that is opened lazily, only once there is something to send. Events are marked delivered
/// once the chunk containing them has been flushed to the socket. On a send failure the
/// connection is dropped and the unflushed events are resent on a new connection after a
/// jittered backoff, so failures the sink observes locally do not lose events. A successful
/// flush only means the kernel accepted the bytes: if the peer resets the connection before
/// reading them, they are lost, so delivery to the destination remains best effort.
///
/// `connect` must establish a connection, retrying internally until it succeeds. `on_error` is
/// called for every send or close failure; events are not counted as discarded at that point
/// because they remain queued for retry.
///
/// The end of the input does not stop retries: queued events are still delivered once the
/// destination recovers. Only `input_detach` (see `SinkContext::input_detach`) does. When it
/// fires while the sink is connecting, waiting to retry, or resending a batch that already
/// failed, the sink stops and marks the queued events errored instead of retrying against a
/// destination that is being reconfigured, so a configuration reload is not blocked by a
/// failing destination. A first attempt to send a batch is left to finish.
pub(crate) async fn run_stream_sink<S, T, C, F, E>(
    input: S,
    input_detach: Option<Tripwire>,
    mut connect: C,
    mut on_error: E,
) where
    S: Stream<Item = EncodedEvent<Bytes>> + Unpin,
    T: AsyncWrite + Unpin,
    C: FnMut() -> F,
    F: Future<Output = BytesSink<T>>,
    E: FnMut(&IoError),
{
    // A batch collected when the input ends is still sent before the next collection pass, so
    // the input may be polled again after it returned `None`. Fuse it: streams such as the
    // topology's `take_until_if` detach adapter panic when polled after completion.
    let mut input = input.fuse();
    let mut detached = Box::pin(wait_detached(input_detach));
    let mut pending_batch = PendingBatch::new();
    let mut connection: Option<Connection<T>> = None;
    let mut send_failure_backoff = fresh_send_failure_backoff();
    let mut flush_chunk = MAX_PENDING_ITEMS;
    // Whether the queued batch has already failed at least once.
    let mut retrying = false;

    loop {
        if pending_batch.is_empty() {
            fill_batch(&mut input, &mut pending_batch).await;

            if pending_batch.is_empty() {
                if let Some((mut sink, _open_token)) = connection.take()
                    && let Err(error) = sink.close().await
                {
                    on_error(&error);
                }
                break;
            }
        }

        if connection.is_none() {
            // `connect` retries until it succeeds, which never happens while the destination
            // refuses connections.
            tokio::select! {
                sink = connect() => connection = Some((sink, open_connection_gauge())),
                () = &mut detached => {
                    discard_detached(&mut input, &pending_batch).await;
                    break;
                }
            }
        }
        let (sink, _open_token) = connection
            .as_mut()
            .expect("connection should be initialized before send");

        let send = send_pending(sink, &mut pending_batch, &mut flush_chunk);
        let result = if retrying {
            // A retry can stall indefinitely on a peer that accepts the connection but stops
            // reading. A first attempt is not interrupted, so a reload does not cut short a
            // send to a healthy destination.
            tokio::select! {
                result = send => Some(result),
                () = &mut detached => None,
            }
        } else {
            Some(send.await)
        };
        let Some(result) = result else {
            discard_detached(&mut input, &pending_batch).await;
            break;
        };

        match result {
            Ok(()) => {
                send_failure_backoff.reset();
                retrying = false;
            }
            Err(error) => {
                retrying = true;
                on_error(&error);
                // Closing would flush the failed chunk again. Replay it on a fresh connection.
                connection = None;

                if let Some(delay) = send_failure_backoff.next() {
                    tokio::select! {
                        () = sleep(add_full_jitter(delay)) => {}
                        () = &mut detached => {
                            discard_detached(&mut input, &pending_batch).await;
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn open_connection_gauge() -> OpenToken<fn(usize)> {
    OpenGauge::new().open(emit_connection_open as fn(usize))
}

/// Resolves once the topology detaches the sink's input; never resolves otherwise.
async fn wait_detached(input_detach: Option<Tripwire>) {
    // The tripwire resolves to `false` when its trigger is disabled rather than fired, for
    // example when the sink is shut down normally.
    if let Some(tripwire) = input_detach
        && tripwire.await
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// Discards the events the input still yields after it was detached, then logs the discard.
///
/// The detach adapter sits upstream of the conversion from event arrays to events, so the rest
/// of an array already taken from the buffer is still yielded after detachment. Those events
/// were neither sent nor returned to the buffer, and dropping them without a status would report
/// them as delivered. Mark each one errored and release it immediately rather than queueing it,
/// so a large array does not keep its encoded payloads in memory. The queued batch is marked
/// errored when it is dropped. Once the rest of the array is used up, the detached input ends,
/// so this does not wait.
async fn discard_detached<S>(input: &mut S, pending_batch: &PendingBatch)
where
    S: FusedStream<Item = EncodedEvent<Bytes>> + Unpin,
{
    let drained = poll_fn(|cx| {
        let mut drained = 0;
        while let Poll::Ready(Some(item)) = Pin::new(&mut *input).poll_next(cx) {
            item.finalizers.update_status(EventStatus::Errored);
            drained += 1;
        }
        Poll::Ready(drained)
    })
    .await;
    if drained > 0 {
        emit(SocketStreamEventsDiscarded { count: drained });
    }
    debug!(
        message = "Input detached while retrying, discarding queued events.",
        count = pending_batch.len() + drained,
    );
}

/// Collects ready events into `batch` until it is full or the input has nothing ready.
///
/// Waits for at least one event unless the input has ended.
async fn fill_batch<S>(input: &mut S, batch: &mut PendingBatch)
where
    S: Stream<Item = EncodedEvent<Bytes>> + Unpin,
{
    poll_fn(|cx| {
        loop {
            if batch.is_full() {
                return Poll::Ready(());
            }
            match Pin::new(&mut *input).poll_next(cx) {
                Poll::Ready(Some(item)) => batch.push(item),
                Poll::Pending if batch.is_empty() => return Poll::Pending,
                Poll::Ready(None) | Poll::Pending => return Poll::Ready(()),
            }
        }
    })
    .await;
}

/// Writes the pending batch in chunks, retiring each chunk as soon as it has been flushed.
///
/// A peer that closes the connection at a fixed record or byte boundary would otherwise make
/// every reconnect restart from the first event, resending the same prefix forever without the
/// suffix ever being attempted. The chunk size halves after a failure so a peer limit smaller
/// than the current chunk converges on a size that fits, and doubles back after each success so
/// a transient failure does not permanently cap throughput.
async fn send_pending<T>(
    sink: &mut BytesSink<T>,
    batch: &mut PendingBatch,
    flush_chunk: &mut usize,
) -> Result<(), IoError>
where
    T: AsyncWrite + Unpin,
{
    while !batch.is_empty() {
        let chunk_len = (*flush_chunk).min(batch.len());
        if let Err(error) = sink.write_chunk(batch.frames(chunk_len)).await {
            *flush_chunk = (chunk_len / 2).max(1);
            return Err(error);
        }
        batch.ack_delivered(chunk_len, sink.socket_mode);
        *flush_chunk = flush_chunk.saturating_mul(2).min(MAX_PENDING_ITEMS);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Ready, ready},
        io,
        time::Duration,
    };

    use bytes::Bytes;
    use futures::{StreamExt as _, stream, stream::BoxStream};
    use stream_cancel::{StreamExt as _, Trigger, Tripwire};
    use tokio::{
        io::{AsyncReadExt as _, AsyncWrite, DuplexStream, duplex},
        sync::mpsc,
        time::timeout,
    };
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_test::io::Builder;
    use vector_lib::{
        event::{BatchNotifier, BatchStatus, EventArray, EventFinalizer, LogEvent, MetricValue},
        finalization::EventFinalizers,
        json_size::JsonSize,
        metrics::Controller,
    };

    use super::{
        BytesSink, MAX_PENDING_BYTES, MAX_PENDING_ITEMS, PendingBatch, ShutdownCheck, SocketMode,
        add_full_jitter, is_peer_shutdown_error, peer_shutdown_io_error, run_stream_sink,
    };
    use crate::{
        common::backoff::ExponentialBackoff,
        event::{Event, Finalizable as _},
        internal_events::SocketStreamSendError,
        sinks::{
            VectorSink,
            util::{EncodedEvent, StreamSink},
        },
        test_util::trace_init,
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    // The retry uses a different transport from the one that fails the first write.
    type TestWriter = Box<dyn AsyncWrite + Send + Unpin>;

    fn connection(writer: impl AsyncWrite + Send + Unpin + 'static) -> BytesSink<TestWriter> {
        BytesSink::new(Box::new(writer), |_| ShutdownCheck::Alive, SocketMode::Tcp)
    }

    fn reset_connection() -> BytesSink<TestWriter> {
        // Accept a byte first so a successful retry must replay the whole record.
        connection(
            Builder::new()
                .write(b"r")
                .write_error(io::ErrorKind::ConnectionReset.into())
                .build(),
        )
    }

    fn retry_connections(
        retry_writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> impl FnMut() -> Ready<BytesSink<TestWriter>> {
        let mut connections = [reset_connection(), connection(retry_writer)].into_iter();
        move || ready(connections.next().expect("unexpected extra connection"))
    }

    fn record(finalizers: EventFinalizers) -> EncodedEvent<Bytes> {
        EncodedEvent {
            item: Bytes::from_static(b"record\n"),
            finalizers,
            byte_size: 7,
            json_byte_size: JsonSize::new(11),
        }
    }

    fn report_reset(error: &io::Error) {
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        vector_lib::internal_event::emit(SocketStreamSendError {
            mode: SocketMode::Tcp,
            error,
        });
    }

    async fn detach_after_retry_starts(peer: &mut DuplexStream, trigger: Trigger) {
        // The retry can write at most two bytes of the record: one initially and one
        // after this read. Keep the peer alive so the remaining bytes stay blocked.
        let mut byte = [0];
        peer.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"r");
        trigger.cancel();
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

    #[tokio::test(start_paused = true)]
    async fn retry_after_input_ends_counts_delivery_once() {
        trace_init();
        Controller::get().unwrap().reset();

        let (batch, mut status) = BatchNotifier::new_with_receiver();
        let (sender, input) = mpsc::channel(2);
        for data in [b"record\n", b"second\n"] {
            sender
                .try_send(EncodedEvent {
                    item: Bytes::from_static(data),
                    ..record(EventFinalizers::new(EventFinalizer::new(batch.clone())))
                })
                .unwrap();
        }
        drop(batch);

        let mut sender = Some(sender);
        let retry_writer = Builder::new().write(b"record\nsecond\n").build();
        timeout(
            TEST_TIMEOUT,
            run_stream_sink(
                ReceiverStream::new(input),
                None,
                retry_connections(retry_writer),
                |error| {
                    report_reset(error);
                    assert!(matches!(
                        status.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ));
                    drop(sender.take().expect("expected a single failed write"));
                },
            ),
        )
        .await
        .expect("normal EOF must allow retry to finish");

        assert_eq!(status.try_recv(), Ok(BatchStatus::Delivered));
        assert!((counter_value("component_errors_total") - 1.0).abs() < f64::EPSILON);
        assert!(counter_value("component_discarded_events_total").abs() < f64::EPSILON);
        assert!((counter_value("component_sent_events_total") - 2.0).abs() < f64::EPSILON);
        assert!((counter_value("component_sent_event_bytes_total") - 22.0).abs() < f64::EPSILON);
        assert!((counter_value("component_sent_bytes_total") - 14.0).abs() < f64::EPSILON);
        // The failed connection accepted one byte before reset; the retry accepted all 14.
        // Network accounting includes both attempts, while legacy accounting counts delivery once.
        assert!((counter_value("component_sent_network_bytes_total") - 15.0).abs() < f64::EPSILON);
    }

    #[tokio::test(start_paused = true)]
    async fn detaching_interrupts_a_stalled_retry() {
        let (batch, mut status) = BatchNotifier::new_with_receiver();
        let event = record(EventFinalizers::new(EventFinalizer::new(batch)));
        let (trigger, detach) = Tripwire::new();
        let input = stream::iter([event])
            .chain(stream::pending())
            .take_until_if(detach.clone());
        let (writer, mut peer) = duplex(1);

        timeout(TEST_TIMEOUT, async {
            tokio::join!(
                run_stream_sink(input, Some(detach), retry_connections(writer), report_reset),
                detach_after_retry_starts(&mut peer, trigger),
            );
        })
        .await
        .expect("detachment must interrupt the blocked retry write");
        assert_eq!(status.try_recv(), Ok(BatchStatus::Errored));
    }

    #[tokio::test(start_paused = true)]
    async fn detaching_during_backoff_leaves_the_input_backlog_unread() {
        let (batch, mut status) = BatchNotifier::new_with_receiver();
        let events = (0..MAX_PENDING_ITEMS)
            .map(|_| record(EventFinalizers::new(EventFinalizer::new(batch.clone()))))
            .collect::<Vec<_>>();
        drop(batch);
        let (trigger, detach) = Tripwire::new();
        let input = stream::iter(events)
            .chain(stream::poll_fn(|_| {
                panic!("the old sink polled the backlog")
            }))
            .take_until_if(detach.clone());
        let mut first = Some(reset_connection());
        let mut trigger = Some(trigger);

        timeout(
            TEST_TIMEOUT,
            run_stream_sink(
                input,
                Some(detach),
                || ready(first.take().expect("detachment must prevent a reconnect")),
                |error| {
                    report_reset(error);
                    trigger.take().unwrap().cancel();
                },
            ),
        )
        .await
        .expect("detachment must interrupt retry backoff");
        assert_eq!(status.try_recv(), Ok(BatchStatus::Errored));
    }

    struct TestStreamSink {
        writer: DuplexStream,
        detach: Tripwire,
    }

    #[async_trait::async_trait]
    impl StreamSink<Event> for TestStreamSink {
        async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
            run_stream_sink(
                input.map(|mut event| record(event.take_finalizers())),
                Some(self.detach),
                retry_connections(self.writer),
                report_reset,
            )
            .await;
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn detaching_errors_the_unsent_rest_of_an_event_array() {
        trace_init();
        Controller::get().unwrap().reset();

        let (queued_batch, mut queued_status) = BatchNotifier::new_with_receiver();
        let (suffix_batch, mut suffix_status) = BatchNotifier::new_with_receiver();
        let mut logs = (0..MAX_PENDING_ITEMS)
            .map(|_| LogEvent::from_str_legacy("queued").with_batch_notifier(&queued_batch))
            .collect::<Vec<_>>();
        // The array adapter still owns this event when the retry queue reaches its cap.
        logs.push(LogEvent::from_str_legacy("suffix").with_batch_notifier(&suffix_batch));
        drop((queued_batch, suffix_batch));

        let (trigger, detach) = Tripwire::new();
        let input = stream::iter([EventArray::Logs(logs)])
            .chain(stream::pending())
            .take_until_if(detach.clone());
        let (writer, mut peer) = duplex(1);
        let sink = VectorSink::from_event_streamsink(TestStreamSink { writer, detach });

        timeout(TEST_TIMEOUT, async {
            let (result, ()) = tokio::join!(
                sink.run(input),
                detach_after_retry_starts(&mut peer, trigger),
            );
            result.unwrap();
        })
        .await
        .expect("detachment must release the queued events and the array suffix");
        assert_eq!(queued_status.try_recv(), Ok(BatchStatus::Errored));
        assert_eq!(suffix_status.try_recv(), Ok(BatchStatus::Errored));
        let expected_discarded = f64::from(u32::try_from(MAX_PENDING_ITEMS + 1).unwrap());
        assert!(
            (counter_value("component_discarded_events_total") - expected_discarded).abs()
                < f64::EPSILON
        );
    }

    fn encoded(len: usize) -> EncodedEvent<Bytes> {
        EncodedEvent {
            item: Bytes::from(vec![b'x'; len]),
            finalizers: EventFinalizers::default(),
            byte_size: len,
            json_byte_size: JsonSize::zero(),
        }
    }

    #[test]
    fn detects_typed_peer_shutdown_error() {
        let error = peer_shutdown_io_error("ShutdownCheck::Close");
        assert!(is_peer_shutdown_error(&error));
    }

    #[test]
    fn ignores_non_peer_shutdown_error() {
        let error = io::Error::other("not peer shutdown");
        assert!(!is_peer_shutdown_error(&error));
    }

    #[test]
    fn pending_batch_drop_marks_finalizers_errored() {
        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let finalizers = EventFinalizers::new(EventFinalizer::new(batch));

        {
            let mut pending = PendingBatch::new();
            pending.push(EncodedEvent {
                item: Bytes::from_static(b"test"),
                finalizers,
                byte_size: 0,
                json_byte_size: JsonSize::zero(),
            });
        }

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Errored));
    }

    #[test]
    fn pending_batch_is_full_on_byte_bound_before_item_bound() {
        let mut pending = PendingBatch::new();
        let chunk = MAX_PENDING_BYTES / 4;

        for _ in 0..4 {
            assert!(!pending.is_full());
            pending.push(encoded(chunk));
        }

        assert!(pending.is_full());
        assert!(pending.len() < MAX_PENDING_ITEMS);
    }

    #[test]
    fn pending_batch_always_accepts_one_oversized_event() {
        let mut pending = PendingBatch::new();
        assert!(!pending.is_full());
        pending.push(encoded(MAX_PENDING_BYTES * 2));
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn pending_batch_ack_delivered_retires_only_the_flushed_prefix() {
        let (batch, mut delivered) = BatchNotifier::new_with_receiver();
        let (retained_batch, mut retained) = BatchNotifier::new_with_receiver();

        let mut pending = PendingBatch::new();
        pending.push(EncodedEvent {
            finalizers: EventFinalizers::new(EventFinalizer::new(batch)),
            ..encoded(MAX_PENDING_BYTES / 2)
        });
        pending.push(EncodedEvent {
            finalizers: EventFinalizers::new(EventFinalizer::new(retained_batch)),
            ..encoded(MAX_PENDING_BYTES / 2)
        });
        assert!(pending.is_full());

        pending.ack_delivered(1, super::SocketMode::Tcp);

        assert_eq!(delivered.try_recv(), Ok(BatchStatus::Delivered));
        assert_eq!(pending.len(), 1);
        // The freed bytes are returned to the budget so collection can resume.
        assert!(!pending.is_full());
        // The unflushed event stays queued and unfinalized, ready for the next chunk.
        assert!(retained.try_recv().is_err());
    }

    #[test]
    fn send_failure_jitter_stays_bounded() {
        let max = Duration::from_millis(500);
        let mut backoff = ExponentialBackoff::from_millis(2)
            .factor(250)
            .max_delay(max);

        for _ in 0..32 {
            let delay = add_full_jitter(backoff.next().unwrap());
            assert!(delay > Duration::ZERO);
            assert!(delay <= max);
        }
    }

    #[test]
    fn pending_batch_frames_are_clamped_to_length() {
        let mut pending = PendingBatch::new();
        pending.push(encoded(4));
        assert_eq!(pending.frames(MAX_PENDING_ITEMS).len(), 1);
    }
}

#[cfg(test)]
mod network_writer_tests {
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::test_util::{metrics::counter_value_with_tags, trace_init};

    struct FailingWriter {
        wrote: bool,
        used_vectored: bool,
    }

    impl AsyncWrite for FailingWriter {
        fn poll_write_vectored(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            _bufs: &[IoSlice<'_>],
        ) -> Poll<Result<usize, IoError>> {
            let this = self.get_mut();
            this.used_vectored = true;
            Pin::new(this).poll_write(cx, &[])
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<Result<usize, IoError>> {
            let this = self.get_mut();
            if this.wrote {
                Poll::Ready(Err(IoError::other("connection reset")))
            } else {
                this.wrote = true;
                Poll::Ready(Ok(3))
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
            Poll::Ready(Err(IoError::other("flush failed")))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn network_writer_counts_partial_vectored_write_even_when_delivery_fails() {
        trace_init();
        let protocol = "network_vectored_writer_failure";
        let mut writer = NetworkWriter {
            inner: FailingWriter {
                wrote: false,
                used_vectored: false,
            },
            bytes_sent: register(SinkNetworkBytesSent {
                protocol: protocol.into(),
            }),
        };
        assert!(writer.is_write_vectored());
        // Three accepted bytes span both buffers, not just the first IoSlice.
        let buffers = [IoSlice::new(b"ab"), IoSlice::new(b"cdef")];
        assert_eq!(writer.write_vectored(&buffers).await.unwrap(), 3);
        assert!(writer.inner.used_vectored, "must forward vectored writes");
        assert!(
            writer
                .write_vectored(&[IoSlice::new(b"def")])
                .await
                .is_err()
        );
        assert!(writer.flush().await.is_err());
        assert_eq!(
            counter_value_with_tags(
                "component_sent_network_bytes_total",
                &[("protocol", protocol)],
            )
            .to_bits(),
            3.0_f64.to_bits(),
        );
        assert_eq!(
            counter_value_with_tags("component_sent_bytes_total", &[("protocol", protocol)])
                .to_bits(),
            0.0_f64.to_bits(),
        );
    }

    #[tokio::test]
    async fn network_writer_counts_partial_write_even_when_delivery_fails() {
        trace_init();
        let protocol = "network_writer_failure";
        let counter = || {
            counter_value_with_tags(
                "component_sent_network_bytes_total",
                &[("protocol", protocol)],
            )
        };
        let before = counter();
        let mut writer = NetworkWriter {
            inner: FailingWriter {
                wrote: false,
                used_vectored: false,
            },
            bytes_sent: register(SinkNetworkBytesSent {
                protocol: protocol.into(),
            }),
        };
        assert!(writer.write_all(b"some data").await.is_err());
        assert!(writer.flush().await.is_err());
        assert_eq!((counter() - before).to_bits(), 3.0_f64.to_bits());
        assert_eq!(
            counter_value_with_tags("component_sent_bytes_total", &[("protocol", protocol)])
                .to_bits(),
            0.0_f64.to_bits(),
        );
    }
}
