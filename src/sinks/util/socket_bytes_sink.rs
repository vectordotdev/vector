use std::{
    fmt,
    future::Future,
    io::Error as IoError,
    marker::Unpin,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use bytes::Bytes;
use futures::{Sink, SinkExt, Stream, StreamExt, future::poll_fn, stream::FusedStream};
use pin_project::{pin_project, pinned_drop};
use stream_cancel::Tripwire;
use tokio::{io::AsyncWrite, time::sleep};
use tokio_util::codec::{BytesCodec, FramedWrite};
use vector_lib::{
    finalization::{EventFinalizers, EventStatus},
    internal_event::emit,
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

/// [FramedWrite](https://docs.rs/tokio-util/0.3.1/tokio_util/codec/struct.FramedWrite.html) wrapper.
/// Wrapper acts like [Sink](https://docs.rs/futures/0.3.7/futures/sink/trait.Sink.html) forwarding all
/// calls to `FramedWrite`, but in addition:
/// - Call `shutdown_check` at the start of each buffered batch (on `poll_ready` when the
///   pending count is zero) and on each `poll_flush`, so we can stop sending if the other side
///   disconnected. See [`BytesSink::check_peer`] for how end-of-stream is interpreted.
/// - Flush all data on each `poll_ready` if total number of events in queue more than some limit.
/// - Count event size on each `start_send`.
/// - Ack all sent events on successful `poll_flush` and `poll_close` or on `Drop`.
#[pin_project(PinnedDrop)]
pub struct BytesSink<T>
where
    T: AsyncWrite + Unpin,
{
    #[pin]
    inner: FramedWrite<T, BytesCodec>,
    shutdown_check: Box<dyn Fn(&mut T) -> ShutdownCheck + Send>,
    state: State,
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
            inner: FramedWrite::new(inner, BytesCodec::new()),
            shutdown_check: Box::new(shutdown_check),
            state: State {
                events_total: 0,
                event_bytes: JsonSize::zero(),
                bytes_total: 0,
                socket_mode,
                finalizers: Vec::new(),
            },
            flushed: false,
            peer_write_closed: false,
        }
    }

    /// Runs `shutdown_check`, returning the reason if the peer has closed the connection.
    ///
    /// End-of-stream on the read side is ambiguous: the peer either closed the connection or
    /// only shut down its write half and is still reading. EOF observed before anything was
    /// flushed on this connection is treated as a half-close, since a collector that never
    /// writes may shut down its write half right after accepting, and the sink keeps writing.
    /// EOF observed after data was flushed is treated as the peer closing an established (for
    /// example idle) connection, so the caller reconnects instead of writing into a socket that
    /// would only answer with a reset.
    fn check_peer(self: Pin<&mut Self>) -> Result<Option<&'static str>, IoError> {
        let this = self.project();
        match (this.shutdown_check)(this.inner.get_mut().get_mut()) {
            ShutdownCheck::Error(error) => Err(error),
            ShutdownCheck::Close(_) if *this.peer_write_closed => Ok(None),
            ShutdownCheck::Close(_) if !*this.flushed => {
                debug!(message = "Peer shut down its write half, continuing to send.");
                *this.peer_write_closed = true;
                Ok(None)
            }
            ShutdownCheck::Close(reason) => Ok(Some(reason)),
            ShutdownCheck::Alive => Ok(None),
        }
    }
}

struct State {
    socket_mode: SocketMode,
    events_total: usize,
    event_bytes: JsonSize,
    bytes_total: usize,
    finalizers: Vec<EventFinalizers>,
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

    /// The first `count` queued events, for feeding into the socket.
    pub(crate) fn head(&self, count: usize) -> &[EncodedEvent<Bytes>] {
        &self.events[..count.min(self.events.len())]
    }

    /// Retire the first `count` events, marking them `Delivered`.
    ///
    /// Called after each successful flush so a partially flushed batch does not have to be
    /// resent from the start on the next reconnect.
    pub(crate) fn ack_delivered(&mut self, count: usize) {
        let count = count.min(self.events.len());
        for encoded in self.events.drain(..count) {
            self.encoded_bytes = self.encoded_bytes.saturating_sub(encoded.item.len());
            encoded.finalizers.update_status(EventStatus::Delivered);
        }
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
                if let Some((mut sink, _open_token)) = connection.take() {
                    _ = sink.close().await;
                }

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
        let result = async {
            for encoded in batch.head(chunk_len) {
                // The wire copy carries no finalizers: `PendingBatch` owns them until flushed.
                sink.feed(EncodedEvent {
                    item: encoded.item.clone(),
                    finalizers: EventFinalizers::default(),
                    byte_size: encoded.byte_size,
                    json_byte_size: encoded.json_byte_size,
                })
                .await?;
            }
            sink.flush().await
        }
        .await;

        if let Err(error) = result {
            *flush_chunk = (chunk_len / 2).max(1);
            return Err(error);
        }
        batch.ack_delivered(chunk_len);
        *flush_chunk = flush_chunk.saturating_mul(2).min(MAX_PENDING_ITEMS);
    }
    Ok(())
}

impl State {
    fn ack(&mut self, status: EventStatus) {
        if self.events_total > 0 {
            for finalizer in std::mem::take(&mut self.finalizers) {
                finalizer.update_status(status);
            }

            if status == EventStatus::Delivered {
                emit(SocketEventsSent {
                    mode: self.socket_mode,
                    count: self.events_total as u64,
                    byte_size: self.event_bytes,
                });
                emit(SocketBytesSent {
                    mode: self.socket_mode,
                    byte_size: self.bytes_total,
                });
            }

            self.events_total = 0;
            self.event_bytes = JsonSize::zero();
            self.bytes_total = 0;
        }
    }
}

#[pinned_drop]
impl<T> PinnedDrop for BytesSink<T>
where
    T: AsyncWrite + Unpin,
{
    fn drop(self: Pin<&mut Self>) {
        self.get_mut().state.ack(EventStatus::Dropped);
    }
}

impl<T> Sink<EncodedEvent<Bytes>> for BytesSink<T>
where
    T: AsyncWrite + Unpin,
{
    type Error = <FramedWrite<T, BytesCodec> as Sink<Bytes>>::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.as_mut().project().state.events_total == 0 {
            // Detect peer shutdown before accepting the first item in a new batch so we avoid
            // queuing fresh data while the peer is already gone.
            if let Some(reason) = self.as_mut().check_peer()? {
                // Close the transport only; do not use `BytesSink::poll_close`, which acks
                // `Dropped` and would finalize in-flight events while the TCP sink may reconnect
                // and retry.
                let inner = self.as_mut().project().inner;
                if let Err(error) = ready!(<FramedWrite<T, BytesCodec> as Sink<Bytes>>::poll_close(
                    inner, cx
                )) {
                    return Poll::Ready(Err(error));
                }
                self.as_mut().get_mut().state.ack(EventStatus::Errored);
                return Poll::Ready(Err(peer_shutdown_io_error(reason)));
            }
        }

        if self.as_mut().project().state.events_total >= MAX_PENDING_ITEMS
            && let Err(error) = ready!(self.as_mut().poll_flush(cx))
        {
            return Poll::Ready(Err(error));
        }

        let inner = self.project().inner;
        <FramedWrite<T, BytesCodec> as Sink<Bytes>>::poll_ready(inner, cx)
    }

    fn start_send(self: Pin<&mut Self>, item: EncodedEvent<Bytes>) -> Result<(), Self::Error> {
        let pinned = self.project();
        pinned.state.finalizers.push(item.finalizers);
        pinned.state.events_total += 1;
        pinned.state.event_bytes += item.json_byte_size;
        pinned.state.bytes_total += item.item.len();

        let result = pinned.inner.start_send(item.item);
        if result.is_err() {
            pinned.state.ack(EventStatus::Errored);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if let Some(reason) = self.as_mut().check_peer()? {
            let inner = self.as_mut().project().inner;
            if let Err(error) = ready!(<FramedWrite<T, BytesCodec> as Sink<Bytes>>::poll_close(
                inner, cx
            )) {
                return Poll::Ready(Err(error));
            }
            self.as_mut().get_mut().state.ack(EventStatus::Errored);
            return Poll::Ready(Err(peer_shutdown_io_error(reason)));
        }

        let inner = self.as_mut().project().inner;
        let result = ready!(<FramedWrite<T, BytesCodec> as Sink<Bytes>>::poll_flush(
            inner, cx
        ));
        let this = self.as_mut().get_mut();
        if result.is_ok() && this.state.events_total > 0 {
            this.flushed = true;
        }
        this.state.ack(match result {
            Ok(()) => EventStatus::Delivered,
            Err(_) => EventStatus::Errored,
        });
        Poll::Ready(result)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let inner = self.as_mut().project().inner;
        let result = ready!(<FramedWrite<T, BytesCodec> as Sink<Bytes>>::poll_close(
            inner, cx
        ));
        self.as_mut().get_mut().state.ack(EventStatus::Dropped);
        Poll::Ready(result)
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use bytes::Bytes;
    use vector_lib::event::{BatchNotifier, BatchStatus, EventFinalizer};
    use vector_lib::json_size::JsonSize;

    use super::{
        MAX_PENDING_BYTES, MAX_PENDING_ITEMS, PendingBatch, add_full_jitter,
        is_peer_shutdown_error, peer_shutdown_io_error,
    };
    use crate::{common::backoff::ExponentialBackoff, sinks::util::EncodedEvent};
    use std::time::Duration;

    fn encoded(len: usize) -> EncodedEvent<Bytes> {
        EncodedEvent {
            item: Bytes::from(vec![b'x'; len]),
            finalizers: super::EventFinalizers::default(),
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
        let finalizers = super::EventFinalizers::new(EventFinalizer::new(batch));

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
            finalizers: super::EventFinalizers::new(EventFinalizer::new(batch)),
            ..encoded(MAX_PENDING_BYTES / 2)
        });
        pending.push(EncodedEvent {
            finalizers: super::EventFinalizers::new(EventFinalizer::new(retained_batch)),
            ..encoded(MAX_PENDING_BYTES / 2)
        });
        assert!(pending.is_full());

        pending.ack_delivered(1);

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
    fn pending_batch_head_is_clamped_to_length() {
        let mut pending = PendingBatch::new();
        pending.push(encoded(4));
        assert_eq!(pending.head(MAX_PENDING_ITEMS).len(), 1);
    }
}
