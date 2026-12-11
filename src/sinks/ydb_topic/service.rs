use std::{
    ops::ControlFlow,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures::future::Shared;
use snafu::Snafu;
use tokio::sync::{OnceCell, mpsc, oneshot};

use ydb::{Client, ClientBuilder, TopicWriter, TopicWriterMessage, TopicWriterOptions, YdbError};

use crate::sinks::prelude::*;

/// A batch of encoded events written to the topic as one message each.
#[derive(Clone)]
pub(super) struct YdbTopicRequest {
    /// Shared by every attempt, including a retry after the caller times out.
    pending: Arc<Mutex<Option<SharedReply>>>,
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
    events_byte_size: GroupedCountByteSize,
    bytes_sent: usize,
}

impl DriverResponse for YdbTopicResponse {
    fn event_status(&self) -> EventStatus {
        EventStatus::Delivered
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
            YdbTopicError::Closed => false,
        }
    }
}

// YDB operation status codes (`Ydb.StatusIds.StatusCode`) that indicate a transient failure.
const YDB_STATUS_ABORTED: i32 = 400_040;
const YDB_STATUS_UNAVAILABLE: i32 = 400_050;
const YDB_STATUS_OVERLOADED: i32 = 400_060;
const YDB_STATUS_TIMEOUT: i32 = 400_090;
const YDB_STATUS_BAD_SESSION: i32 = 400_100;
const YDB_STATUS_SESSION_EXPIRED: i32 = 400_150;
const YDB_STATUS_UNDETERMINED: i32 = 400_170;
const YDB_STATUS_SESSION_BUSY: i32 = 400_190;

// gRPC status codes that indicate a transient failure.
const GRPC_CANCELLED: i32 = 1;
const GRPC_UNKNOWN: i32 = 2;
const GRPC_DEADLINE_EXCEEDED: i32 = 4;
const GRPC_RESOURCE_EXHAUSTED: i32 = 8;
const GRPC_ABORTED: i32 = 10;
const GRPC_INTERNAL: i32 = 13;
const GRPC_UNAVAILABLE: i32 = 14;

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
    match error {
        YdbError::TransportDial(_) | YdbError::Transport(_) | YdbError::DeadlineExceeded => true,
        YdbError::TransportGRPCStatus(status) => matches!(
            status.code() as i32,
            GRPC_CANCELLED
                | GRPC_UNKNOWN
                | GRPC_DEADLINE_EXCEEDED
                | GRPC_RESOURCE_EXHAUSTED
                | GRPC_ABORTED
                | GRPC_INTERNAL
                | GRPC_UNAVAILABLE
        ),
        YdbError::YdbStatusError(status) => matches!(
            status.operation_status,
            YDB_STATUS_ABORTED
                | YDB_STATUS_UNAVAILABLE
                | YDB_STATUS_OVERLOADED
                | YDB_STATUS_TIMEOUT
                | YDB_STATUS_BAD_SESSION
                | YDB_STATUS_SESSION_EXPIRED
                | YDB_STATUS_UNDETERMINED
                | YDB_STATUS_SESSION_BUSY
        ),
        // The writer reports a closed or broken write session this way.
        YdbError::Custom(message) => message.contains("writer was closed"),
        _ => false,
    }
}

// The SDK chunks messages by count and can combine separate writes. Limit the
// total encoded data outstanding in the SDK, leaving room below its 64,000,000
// byte gRPC limit for protobuf framing and worst-case gzip expansion.
pub(super) const MAX_WRITE_BYTES: usize = 32 * 1024 * 1024;
const MAX_WRITE_MESSAGES: usize = 1000;

type WriteResult = Result<(), YdbTopicError>;
type SharedReply = Shared<oneshot::Receiver<WriteResult>>;

type ClientFactory = Arc<dyn Fn() -> crate::Result<ClientBuilder> + Send + Sync>;

enum Command {
    Write {
        // The driver owns the payload. A cancelled request waiting in the
        // channel must not retain an entire batch after its retries expire.
        messages: Weak<[Bytes]>,
        reply: oneshot::Sender<WriteResult>,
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
}

impl YdbTopicService {
    pub(super) async fn new(
        factory: impl Fn() -> crate::Result<ClientBuilder> + Send + Sync + 'static,
        options: TopicWriterOptions,
    ) -> crate::Result<Self> {
        Self::new_with_spawn(factory, options, |worker| {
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
        Ok(Self { commands, factory })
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
// tasks on one private runtime. Only final cancellation replaces it, so a
// stalled handshake cannot outlive the session or accumulate across batches.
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
                Command::Write {
                    messages,
                    mut reply,
                } => {
                    let Some(messages) = messages.upgrade() else {
                        continue;
                    };
                    // A retry still owns the shared receiver during backoff.
                    // Only final cancellation discards the SDK's pending data.
                    tokio::select! {
                        biased;
                        () = reply.closed() => return ControlFlow::Continue(()),
                        result = self.write(&messages) => {
                            if result.is_err() {
                                self.writer = None;
                            }
                            _ = reply.send(result);
                        }
                    }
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

    async fn write(&mut self, messages: &[Bytes]) -> WriteResult {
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
            future::try_join_all(acks)
                .await
                .map_err(|source| YdbTopicError::Write { source })?;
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
        let response = {
            let mut slot = pending.lock().expect("YDB request lock poisoned");
            slot.get_or_insert_with(|| {
                let (reply, receiver) = oneshot::channel();
                _ = self.commands.send(Command::Write {
                    messages: Arc::downgrade(&messages),
                    reply,
                });
                receiver.shared()
            })
            .clone()
        };

        Box::pin(async move {
            if let Err(error) = response.await.map_err(|_| YdbTopicError::Closed)? {
                // A failed session needs a new attempt. A timeout only drops
                // this waiter and leaves the shared result intact.
                *pending.lock().expect("YDB request lock poisoned") = None;
                return Err(error);
            }
            Ok(YdbTopicResponse {
                events_byte_size: metadata.into_events_estimated_json_encoded_byte_size(),
                // ComponentBytesSent measures the payload before compression.
                bytes_sent: messages.iter().map(Bytes::len).sum(),
            })
        })
    }
}
