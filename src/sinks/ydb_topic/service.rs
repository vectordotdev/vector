use std::{
    mem::discriminant,
    ops::ControlFlow,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use snafu::Snafu;
use tokio::{
    sync::{OnceCell, mpsc, oneshot, watch},
    time::Instant,
};

use ydb::{Client, ClientBuilder, TopicWriter, TopicWriterMessage, TopicWriterOptions, YdbError};
use ydb_grpc::ydb_proto::{
    status_ids::StatusCode,
    topic::stream_write_message::write_response::write_ack::{MessageWriteStatus, Written},
};

use crate::sinks::prelude::*;

/// A batch of encoded events written to the topic as one message each.
#[derive(Clone)]
pub(super) struct YdbTopicRequest {
    /// Shared by every attempt, including a retry after the caller times out.
    pending: Arc<Mutex<Option<watch::Receiver<WriteState>>>>,
    pub(super) messages: Arc<[Bytes]>,
    finalizers: EventFinalizers,
    metadata: RequestMetadata,
}

impl YdbTopicRequest {
    pub(super) fn new(
        messages: Vec<Bytes>,
        finalizers: EventFinalizers,
        metadata: RequestMetadata,
    ) -> Self {
        Self {
            pending: Arc::default(),
            messages: messages.into(),
            finalizers,
            metadata,
        }
    }
}

impl Finalizable for YdbTopicRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        std::mem::take(&mut self.finalizers)
    }
}

impl MetaDescriptive for YdbTopicRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

pub(super) struct YdbTopicResponse {
    status: EventStatus,
    events_byte_size: GroupedCountByteSize,
    bytes_sent: usize,
}

impl DriverResponse for YdbTopicResponse {
    fn event_status(&self) -> EventStatus {
        self.status
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.events_byte_size
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.bytes_sent)
    }
}

#[derive(Clone, Debug, Snafu)]
pub(super) enum YdbTopicError {
    #[snafu(display("Failed to connect to YDB: {error}"))]
    Connect {
        error: Arc<dyn std::error::Error + Send + Sync>,
    },

    #[snafu(display("Failed to create YDB topic writer: {source}"))]
    CreateWriter { source: YdbError },

    #[snafu(display("Failed to write message to YDB topic: {source}"))]
    Write { source: YdbError },

    #[snafu(display("YDB did not confirm a non-transactional write"))]
    Unconfirmed,

    #[snafu(display("The YDB topic writer task has stopped"))]
    Closed,
}

#[derive(Clone, Debug, Default)]
pub(super) struct YdbTopicRetryLogic;

impl RetryLogic for YdbTopicRetryLogic {
    type Error = YdbTopicError;
    type Request = YdbTopicRequest;
    type Response = YdbTopicResponse;

    fn is_retriable_error(&self, error: &Self::Error) -> bool {
        match error {
            YdbTopicError::Connect { error } => error
                .downcast_ref::<YdbError>()
                .is_none_or(is_retriable_connect_error),
            YdbTopicError::CreateWriter { source } | YdbTopicError::Write { source } => {
                is_retriable(source)
            }
            YdbTopicError::Unconfirmed => true,
            YdbTopicError::Closed => false,
        }
    }
}

/// Connecting fails with a generic error when YDB is unreachable, so only
/// errors explicitly reported by the server are treated as permanent.
fn is_retriable_connect_error(error: &YdbError) -> bool {
    match error {
        YdbError::YdbStatusError(_) | YdbError::TransportGRPCStatus(_) => is_retriable(error),
        _ => true,
    }
}

/// Whether a failed write should be retried with a new write session.
///
/// Transient transport and server errors are retried; errors caused by the
/// request itself (bad topic, permissions, unsupported codec) are not.
pub(super) fn is_retriable(error: &YdbError) -> bool {
    use tonic::Code;

    match error {
        YdbError::TransportDial(_) | YdbError::Transport(_) | YdbError::DeadlineExceeded => true,
        YdbError::TransportGRPCStatus(status) => matches!(
            status.code(),
            Code::Cancelled
                | Code::Unknown
                | Code::DeadlineExceeded
                | Code::ResourceExhausted
                | Code::Aborted
                | Code::Internal
                | Code::Unavailable
        ),
        YdbError::YdbStatusError(status) => matches!(
            status.operation_status(),
            Ok(StatusCode::Aborted
                | StatusCode::Unavailable
                | StatusCode::Overloaded
                | StatusCode::Timeout
                | StatusCode::BadSession
                | StatusCode::SessionExpired
                | StatusCode::Undetermined
                | StatusCode::SessionBusy
                | StatusCode::InternalError
                | StatusCode::Cancelled)
        ),
        // A write racing with session shutdown can see a closed queue
        // instead of the underlying error. Retry on a fresh writer.
        YdbError::Custom(message) => matches!(
            message.as_str(),
            "message writer was closed" | "message queue is closed for new messages"
        ),
        _ => false,
    }
}

// The SDK chunks messages by count and can combine separate writes. Limit the
// total encoded data outstanding in the SDK, leaving room below its 64,000,000
// byte gRPC limit for protobuf framing and worst-case gzip expansion.
pub(super) const MAX_WRITE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_WRITE_MESSAGES: usize = 1000;

type WriteResult = Result<(), YdbTopicError>;

/// The SDK checks the sequence number against the outstanding message, but
/// returns Ok even for a missing status or an unrecognized skip reason.
pub(super) fn confirms_write<S>(status: &S) -> bool
where
    S: From<Option<MessageWriteStatus>> + std::fmt::Debug,
{
    // ydb 0.19 exposes the ACK only as a return type. Its public protobuf
    // conversion lets us compare the Written variant without inspecting its
    // offset, depending on enum layout, or allocating on the normal path.
    let written = S::from(Some(MessageWriteStatus::Written(Written::default())));
    if discriminant(status) == discriminant(&written) {
        return true;
    }

    // There is no public accessor for the nested skip reason. Only accept
    // this exact duplicate acknowledgement. If its representation changes,
    // fail closed and retry. The SDK conversion test guards upgrades.
    format!("{status:?}") == "Skipped(AlreadyWritten)"
}

// Keep the most recent progress (or the final result) while Tower backs off.
// Dropping the last receiver also cancels a stale session on the writer thread.
enum WriteState {
    Pending(Instant),
    Finished(WriteResult),
}

// The SDK matches acknowledgements against the front of its send queue.
// Enqueue the whole group first, then observe each result in sequence.
async fn wait_for_acks<S>(
    acks: impl IntoIterator<Item = impl Future<Output = ydb::YdbResult<S>>>,
    reply: &watch::Sender<WriteState>,
) -> WriteResult
where
    S: From<Option<MessageWriteStatus>> + std::fmt::Debug,
{
    for ack in acks {
        let status = ack
            .await
            .map_err(|source| YdbTopicError::Write { source })?;
        if !confirms_write(&status) {
            return Err(YdbTopicError::Unconfirmed);
        }
        // Only a retry reads the timestamp. Wake the waiting request once,
        // when the entire batch finishes, even for large groups.
        reply.send_if_modified(|state| {
            *state = WriteState::Pending(Instant::now());
            false
        });
    }
    Ok(())
}

type ClientFactory = Arc<dyn Fn() -> crate::Result<ClientBuilder> + Send + Sync>;

enum Command {
    Write {
        // The driver owns the payload. A cancelled request waiting in the
        // channel must not retain an entire batch after its retries expire.
        messages: Weak<[Bytes]>,
        reply: watch::Sender<WriteState>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// A single task owns the long-lived write session. Each logical request
/// keeps its queue position and its result across Tower timeouts. Once the
/// driver drops the last attempt, the worker can cancel the write.
#[derive(Clone)]
pub(super) struct YdbTopicService {
    commands: mpsc::UnboundedSender<Command>,
    factory: ClientFactory,
    timeout: Duration,
}

impl YdbTopicService {
    pub(super) async fn new(
        factory: impl Fn() -> crate::Result<ClientBuilder> + Send + Sync + 'static,
        options: TopicWriterOptions,
        timeout: Duration,
    ) -> crate::Result<Self> {
        Self::new_with_spawn(factory, options, timeout, |worker| {
            std::thread::Builder::new()
                .name("vector-ydb".into())
                .spawn(worker)?;
            Ok(())
        })
        .await
    }

    pub(super) async fn new_with_spawn(
        factory: impl Fn() -> crate::Result<ClientBuilder> + Send + Sync + 'static,
        options: TopicWriterOptions,
        timeout: Duration,
        spawn_thread: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> crate::Result<Self> {
        let factory: ClientFactory = Arc::new(factory);
        let (commands, receiver) = mpsc::unbounded_channel();
        let writer_factory = Arc::clone(&factory);
        let (started, ready) = oneshot::channel();
        let span = tracing::Span::current();
        // On spawn failure the async caller drops the closure. Construct the
        // runtime on the worker so it is never dropped in an async context.
        spawn_thread(Box::new(move || {
            let _guard = span.enter();
            match writer_runtime() {
                Ok(runtime) => {
                    if started.send(Ok(())).is_ok() {
                        run_writer(runtime, receiver, &writer_factory, &options);
                    }
                }
                Err(error) => {
                    _ = started.send(Err(error));
                }
            }
        }))?;
        // A failed I/O driver must still reject startup or configuration reload.
        ready.await??;
        Ok(Self {
            commands,
            factory,
            timeout,
        })
    }

    /// The healthcheck runs independently of the write session.
    pub(super) async fn client(&self) -> crate::Result<Client> {
        Ok((self.factory)()?.build().await?)
    }

    /// Gracefully closes the write session, if any.
    ///
    /// Dropping a `TopicWriter` aborts its background tasks, so it is stopped
    /// explicitly once the sink has no more requests in flight.
    pub(super) async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Command::Shutdown { reply }).is_ok() {
            _ = done.await;
        }
    }
}

fn writer_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

// The SDK spawns a detached reconnect task that can stay inside the
// StreamWrite handshake after its caller is dropped. Keep all SDK writer
// tasks on one private runtime. Restart it on cancellation or timeout so a
// stalled handshake or a failed token refresh cannot poison the next attempt.
fn run_writer(
    mut runtime: tokio::runtime::Runtime,
    mut commands: mpsc::UnboundedReceiver<Command>,
    factory: &ClientFactory,
    options: &TopicWriterOptions,
) {
    loop {
        let task = WriterTask {
            factory: Arc::clone(factory),
            options: options.clone(),
            client: OnceCell::new(),
            writer: None,
        };
        let result = runtime.block_on(task.run(&mut commands));
        runtime.shutdown_background();
        if let ControlFlow::Break(reply) = result {
            if let Some(reply) = reply {
                _ = reply.send(());
            }
            return;
        }
        runtime = match writer_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                error!(message = "Failed to restart YDB writer runtime.", %error);
                return;
            }
        };
    }
}

struct WriterTask {
    factory: ClientFactory,
    client: OnceCell<Client>,
    options: TopicWriterOptions,
    writer: Option<TopicWriter>,
}

impl WriterTask {
    async fn run(
        mut self,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) -> ControlFlow<Option<oneshot::Sender<()>>> {
        while let Some(command) = commands.recv().await {
            match command {
                Command::Write { messages, reply } => {
                    let Some(messages) = messages.upgrade() else {
                        continue;
                    };
                    let result = tokio::select! {
                        biased;
                        () = reply.closed() => return ControlFlow::Continue(()),
                        result = self.write(&messages, &reply) => result,
                    };
                    if result.is_err() {
                        // A rejected write invalidates the writer, but should
                        // not restart discovery and authentication. A stalled
                        // retry cancels the entire runtime via reply.closed().
                        self.writer = None;
                    }
                    _ = reply.send(WriteState::Finished(result));
                }
                Command::Shutdown { reply } => {
                    self.stop().await;
                    return ControlFlow::Break(Some(reply));
                }
            }
        }
        self.stop().await;
        ControlFlow::Break(None)
    }

    async fn write(
        &mut self,
        messages: &[Bytes],
        reply: &watch::Sender<WriteState>,
    ) -> WriteResult {
        let writer = if let Some(writer) = &self.writer {
            writer
        } else {
            let writer = self
                .client
                .get_or_try_init(|| async {
                    Ok::<_, crate::Error>((self.factory)()?.build().await?)
                })
                .await
                .map_err(|error| YdbTopicError::Connect {
                    error: error.into(),
                })?
                .topic_client()
                .create_writer_with_params(self.options.clone())
                .await
                .map_err(|source| YdbTopicError::CreateWriter { source })?;
            self.writer.insert(writer)
        };

        // Drain each group before adding more data. The SDK can split this
        // group but cannot pack messages from two groups into one RPC.
        let mut remaining = messages;
        while !remaining.is_empty() {
            let (group, rest) = split_write(remaining);
            let mut acks = Vec::with_capacity(group.len());
            for body in group {
                let ack = writer
                    .write_with_ack_future(TopicWriterMessage::new(body.to_vec()))
                    .await
                    .map_err(|source| YdbTopicError::Write { source })?;
                acks.push(ack);
            }
            wait_for_acks(acks, reply).await?;
            remaining = rest;
        }
        Ok(())
    }

    async fn stop(&mut self) {
        if let Some(writer) = self.writer.take() {
            // All writes have already been acknowledged. A reconnect during
            // shutdown must not keep the sink alive indefinitely.
            match tokio::time::timeout(Duration::from_secs(5), writer.stop()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!(message = "Failed to close YDB topic writer.", %error),
                Err(_) => warn!(message = "Timed out closing YDB topic writer."),
            }
        }
    }
}

/// The encoder has already rejected individual messages over the limit.
pub(super) fn split_write(messages: &[Bytes]) -> (&[Bytes], &[Bytes]) {
    let mut size = 0;
    let count = messages
        .iter()
        .take(MAX_WRITE_MESSAGES)
        .take_while(|body| {
            size += body.len();
            size <= MAX_WRITE_BYTES
        })
        .count();
    debug_assert!(count > 0);
    messages.split_at(count)
}

impl Service<YdbTopicRequest> for YdbTopicService {
    type Response = YdbTopicResponse;
    type Error = YdbTopicError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: YdbTopicRequest) -> Self::Future {
        let YdbTopicRequest {
            pending,
            messages,
            metadata,
            ..
        } = request;
        // Register synchronously in driver order. Tower clones the request
        // before calling the service, so even an unpolled attempt owns a slot.
        let mut response = {
            let mut slot = pending.lock().expect("YDB request lock poisoned");
            // Only retry a stalled write after Tower's timeout and backoff.
            // Reuse a late ACK, even if it arrived after the timeout.
            if slot.as_ref().is_some_and(|rx| {
                matches!(&*rx.borrow(), WriteState::Pending(since) if since.elapsed() >= self.timeout)
            }) {
                *slot = None;
            }
            slot.get_or_insert_with(|| {
                let (reply, receiver) = watch::channel(WriteState::Pending(Instant::now()));
                _ = self.commands.send(Command::Write {
                    messages: Arc::downgrade(&messages),
                    reply,
                });
                receiver
            })
            .clone()
        };

        Box::pin(async move {
            let result = loop {
                if let WriteState::Finished(result) = &*response.borrow_and_update() {
                    break result.clone();
                }
                response
                    .changed()
                    .await
                    .map_err(|_| YdbTopicError::Closed)?;
            };
            let status = if let Err(error) = result {
                *pending.lock().expect("YDB request lock poisoned") = None;
                if YdbTopicRetryLogic.is_retriable_error(&error) {
                    return Err(error);
                }
                // Report a permanent rejection through the driver response. Only
                // transient errors should be eligible for upstream redelivery.
                error!(message = "YDB rejected the write request.", %error, internal_log_rate_limit = true);
                EventStatus::Rejected
            } else {
                EventStatus::Delivered
            };
            Ok(YdbTopicResponse {
                status,
                events_byte_size: metadata.into_events_estimated_json_encoded_byte_size(),
                // ComponentBytesSent measures the payload before compression.
                bytes_sent: messages.iter().map(Bytes::len).sum(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_ack_refreshes_progress_before_the_group_finishes() {
        let start = Instant::now();
        let (reply, progress) = watch::channel(WriteState::Pending(start));
        let (first, first_rx) = oneshot::channel();
        let (last, last_rx) = oneshot::channel();
        let acks = [first_rx, last_rx].map(|ack| async move { ack.await.unwrap() });
        let mut group = std::pin::pin!(wait_for_acks(acks, &reply));
        assert!(futures::poll!(&mut group).is_pending());

        tokio::time::advance(Duration::from_secs(1)).await;
        let written = Some(MessageWriteStatus::Written(Written::default()));
        first.send(Ok(written)).unwrap();
        assert!(futures::poll!(&mut group).is_pending());
        assert!(matches!(*progress.borrow(), WriteState::Pending(t) if t > start));
        assert!(!progress.has_changed().unwrap());

        last.send(Err(YdbError::DeadlineExceeded)).unwrap();
        assert!(matches!(group.await, Err(YdbTopicError::Write { .. })));
    }
}
