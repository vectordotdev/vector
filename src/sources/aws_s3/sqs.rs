use std::{
    collections::HashMap,
    future::ready,
    num::NonZeroUsize,
    panic,
    pin::Pin,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use vector_lib::internal_event::{emit, register};

use aws_sdk_s3::{Client as S3Client, operation::get_object::GetObjectError};
use aws_sdk_sqs::{
    Client as SqsClient,
    operation::{
        delete_message_batch::{DeleteMessageBatchError, DeleteMessageBatchOutput},
        receive_message::ReceiveMessageError,
        send_message_batch::{SendMessageBatchError, SendMessageBatchOutput},
    },
    types::{DeleteMessageBatchRequestEntry, Message, SendMessageBatchRequestEntry},
};
use aws_smithy_runtime_api::client::{orchestrator::HttpResponse, result::SdkError};
use aws_types::region::Region;
use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use futures::{FutureExt, Stream, StreamExt, TryFutureExt};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_with::serde_as;
use smallvec::SmallVec;
use snafu::{ResultExt, Snafu};
use tokio::{pin, select};
use tokio_util::codec::FramedRead;
use vector_lib::{
    codecs::decoding::{BoxedFramingError, Deserializer as EventDeserializer, FramingError},
    config::{LegacyKey, LogNamespace, log_schema},
    configurable::configurable_component,
    event::MaybeAsLogMut,
    internal_event::{
        ByteSize, BytesReceived, CountByteSize, InternalEventHandle as _, Protocol, Registered,
    },
    lookup::{PathPrefix, metadata_path, path},
    source_sender::SendError,
};

use super::{BUCKET, METADATA, OBJECT, REGION, TIMESTAMP};
use crate::{
    SourceSender,
    aws::{AwsAuthentication, AwsTimeout},
    codecs::Decoder,
    common::backoff::ExponentialBackoff,
    config::SourceContext,
    event::{BatchNotifier, BatchStatus, EstimatedJsonEncodedSizeOf, Event, LogEvent},
    internal_events::{
        EventsReceived, S3ObjectProcessingFailed, S3ObjectProcessingSucceeded,
        SqsMessageDeleteBatchError, SqsMessageDeletePartialError, SqsMessageDeleteSucceeded,
        SqsMessageProcessingError, SqsMessageProcessingSucceeded, SqsMessageReceiveError,
        SqsMessageReceiveSucceeded, SqsMessageSendBatchError, SqsMessageSentPartialError,
        SqsMessageSentSucceeded, SqsS3EventRecordInvalidEventIgnored, StreamClosedError,
    },
    line_agg::{self, LineAgg},
    shutdown::ShutdownSignal,
    sources::aws_s3::AwsS3Config,
    tls::TlsConfig,
};
use vrl::value::Value;

use super::{NotificationBatch, NotificationParser, S3ObjectReference};

static SUPPORTED_S3_EVENT_VERSION: LazyLock<semver::VersionReq> =
    LazyLock::new(|| semver::VersionReq::parse("~2").unwrap());

/// Configuration for deferring events based on their age.
#[serde_as]
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct DeferredConfig {
    /// The URL of the queue to forward events to when they are older than `max_age_secs`.
    #[configurable(metadata(
        docs::examples = "https://sqs.us-east-2.amazonaws.com/123456789012/MyQueue"
    ))]
    #[configurable(validation(format = "uri"))]
    pub(super) queue_url: String,

    /// Event must have been emitted within the last `max_age_secs` seconds to be processed.
    ///
    /// If the event is older, it is forwarded to the `queue_url` for later processing.
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::examples = 3600))]
    pub(super) max_age_secs: u64,
}

/// SQS configuration options.
//
// TODO: It seems awfully likely that we could re-use the existing configuration type for the `aws_sqs` source in some
// way, given the near 100% overlap in configurable values.
#[serde_as]
#[configurable_component]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    /// The URL of the SQS queue to poll for bucket notifications.
    #[configurable(metadata(
        docs::examples = "https://sqs.us-east-2.amazonaws.com/123456789012/MyQueue"
    ))]
    #[configurable(validation(format = "uri"))]
    pub(super) queue_url: String,

    /// Custom endpoint for SQS API requests. Defaults to the top-level `endpoint` if set.
    #[configurable(metadata(docs::examples = "http://localhost:9324"))]
    #[configurable(validation(format = "uri"))]
    pub(super) endpoint: Option<String>,

    /// How long to wait while polling the queue for new messages, in seconds.
    ///
    /// Generally, this should not be changed unless instructed to do so, as if messages are available,
    /// they are always consumed, regardless of the value of `poll_secs`.
    ///
    /// Maps to the SQS `ReceiveMessage` `WaitTimeSeconds` parameter, which is
    /// [capped at 20 seconds by AWS][aws_docs]. Values above 20 are rejected by AWS and result in
    /// silent ingestion failure, so this field is constrained to the same range.
    ///
    /// [aws_docs]: https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_ReceiveMessage.html
    // NOTE: We restrict this to u32 for safe conversion to i32 later.
    // NOTE: This value isn't used as a `Duration` downstream, so we don't bother using `serde_with`
    #[serde(
        default = "default_poll_secs",
        deserialize_with = "crate::common::sqs::deserialize_poll_secs"
    )]
    #[derivative(Default(value = "default_poll_secs()"))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(validation(range(max = 20)))]
    pub(super) poll_secs: u32,

    /// The visibility timeout to use for messages, in seconds.
    ///
    /// This controls how long a message is left unavailable after it is received. If a message is received, and
    /// takes longer than `visibility_timeout_secs` to process and delete the message from the queue, it is made available again for another consumer.
    ///
    /// This can happen if there is an issue between consuming a message and deleting it.
    // NOTE: We restrict this to u32 for safe conversion to i32 later.
    // NOTE: This value isn't used as a `Duration` downstream, so we don't bother using `serde_with`
    #[serde(default = "default_visibility_timeout_secs")]
    #[derivative(Default(value = "default_visibility_timeout_secs()"))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Visibility Timeout"))]
    pub(super) visibility_timeout_secs: u32,

    /// Whether to delete the message once it is processed.
    ///
    /// It can be useful to set this to `false` for debugging or during the initial setup.
    #[serde(default = "default_true")]
    #[derivative(Default(value = "default_true()"))]
    pub(super) delete_message: bool,

    /// Whether to delete non-retryable messages.
    ///
    /// If a message is rejected by the sink and not retryable, it is deleted from the queue.
    #[serde(default = "default_true")]
    #[derivative(Default(value = "default_true()"))]
    pub(super) delete_failed_message: bool,

    /// Number of concurrent tasks to create for polling the queue for messages.
    ///
    /// Defaults to the number of available CPUs on the system.
    ///
    /// Should not typically need to be changed, but it can sometimes be beneficial to raise this
    /// value when there is a high rate of messages being pushed into the queue and the objects
    /// being fetched are small. In these cases, system resources may not be fully utilized without
    /// fetching more messages per second, as the SQS message consumption rate affects the S3 object
    /// retrieval rate.
    #[configurable(metadata(docs::type_unit = "tasks"))]
    #[configurable(metadata(docs::examples = 5))]
    pub(super) client_concurrency: Option<NonZeroUsize>,

    /// Maximum number of messages to poll from SQS in a batch
    ///
    /// Defaults to 10
    ///
    /// Should be set to a smaller value when the files are large to help prevent the ingestion of
    /// one file from causing the other files to exceed the `visibility_timeout`. Valid values are 1 - 10
    // NOTE: We restrict this to u32 for safe conversion to i32 later.
    #[serde(default = "default_max_number_of_messages")]
    #[derivative(Default(value = "default_max_number_of_messages()"))]
    #[configurable(metadata(docs::human_name = "Max Messages"))]
    #[configurable(metadata(docs::examples = 1))]
    pub(super) max_number_of_messages: u32,

    #[serde(default)]
    #[derivative(Default)]
    pub(super) tls_options: Option<TlsConfig>,

    // Client timeout configuration for SQS operations. Take care when configuring these settings
    // to allow enough time for the polling interval configured in `poll_secs`.
    #[derivative(Default)]
    #[serde(default)]
    #[serde(flatten)]
    pub(super) timeout: Option<AwsTimeout>,

    /// Authentication configuration for SQS.
    ///
    /// If not specified, the main `auth` configuration will be used.
    ///
    /// This allows SQS to use different credentials than S3, enabling cross-account scenarios
    /// where the S3 bucket and SQS queue are accessible via different AWS accounts.
    pub(super) auth: Option<AwsAuthentication>,

    /// Configuration for deferring events to another queue based on their age.
    pub(super) deferred: Option<DeferredConfig>,
}

impl Config {
    pub(super) fn endpoint_or(&self, fallback: Option<String>) -> Option<String> {
        self.endpoint.clone().or(fallback)
    }
}

pub(super) struct S3Options {
    pub(super) compression: super::Compression,
    pub(super) request_payer: Option<super::S3RequestPayer>,
}

const fn default_poll_secs() -> u32 {
    15
}

const fn default_visibility_timeout_secs() -> u32 {
    300
}

const fn default_max_number_of_messages() -> u32 {
    10
}

const fn default_true() -> bool {
    true
}

const SOURCE_TYPE: &str = "source_type";
const INGEST_TIMESTAMP: &str = "ingest_timestamp";
const VECTOR: &str = "vector";

#[derive(Debug, Snafu)]
pub(super) enum IngestorNewError {
    #[snafu(display("Invalid value for max_number_of_messages {}", messages))]
    InvalidNumberOfMessages { messages: u32 },
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Snafu)]
pub enum ProcessingError {
    #[snafu(display(
        "Could not parse SQS message with id {} as S3 notification: {}",
        message_id,
        source
    ))]
    InvalidSqsMessage {
        source: serde_json::Error,
        message_id: String,
    },
    #[snafu(display("Could not parse SQS message with id {message_id}: {source}"))]
    MessageParseError {
        source: Box<dyn std::error::Error + Send + Sync>,
        message_id: String,
    },
    #[snafu(display("Age-based deferral requires a notification publication timestamp"))]
    MissingPublicationTimestamp,
    #[snafu(display("Failed to fetch s3://{}/{}: {}", bucket, key, source))]
    GetObject {
        source: SdkError<GetObjectError, HttpResponse>,
        bucket: String,
        key: String,
    },
    #[snafu(display("Failed to read all of s3://{}/{}: {}", bucket, key, source))]
    ReadObject {
        source: Box<dyn FramingError>,
        bucket: String,
        key: String,
    },
    #[snafu(display("Failed to flush all of s3://{}/{}: {}", bucket, key, source))]
    PipelineSend {
        source: vector_lib::source_sender::SendError,
        bucket: String,
        key: String,
    },
    #[snafu(display(
        "Object notification for s3://{}/{} is a bucket in another region: {}",
        bucket,
        key,
        region
    ))]
    WrongRegion {
        region: String,
        bucket: String,
        key: String,
    },
    #[snafu(display("Unsupported S3 event version: {}.", version,))]
    UnsupportedS3EventVersion { version: semver::Version },
    #[snafu(display(
        "Sink reported an error sending events for an s3 object in region {}: s3://{}/{}",
        region,
        bucket,
        key
    ))]
    ErrorAcknowledgement {
        region: String,
        bucket: String,
        key: String,
    },
    #[snafu(display(
        "File s3://{}/{} too old.  Forwarded to deferred queue {}",
        bucket,
        key,
        deferred_queue
    ))]
    FileTooOld {
        bucket: String,
        key: String,
        deferred_queue: String,
    },
}

// Box the large AWS errors so each iterator result stays small.
type ProcessingBatches =
    Box<dyn Iterator<Item = Result<NotificationBatch, Box<ProcessingError>>> + Send>;

pub struct State {
    region: Region,

    s3_client: S3Client,
    s3_options: S3Options,
    sqs_client: SqsClient,

    multiline: Option<line_agg::Config>,

    queue_url: String,
    poll_secs: i32,
    max_number_of_messages: i32,
    client_concurrency: usize,
    visibility_timeout_secs: i32,
    delete_message: bool,
    delete_failed_message: bool,
    decoder: Decoder,

    deferred: Option<DeferredConfig>,
    notification_parser: Option<Arc<dyn NotificationParser>>,
    source_type: &'static str,
}

pub(super) struct Ingestor {
    state: State,
}

impl Ingestor {
    #[allow(
        clippy::cast_possible_wrap,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    pub(super) fn new(
        region: Region,
        sqs_client: SqsClient,
        s3_client: S3Client,
        config: Config,
        s3_options: S3Options,
        multiline: Option<line_agg::Config>,
        decoder: Decoder,
    ) -> Result<Ingestor, IngestorNewError> {
        if config.max_number_of_messages < 1 || config.max_number_of_messages > 10 {
            return Err(IngestorNewError::InvalidNumberOfMessages {
                messages: config.max_number_of_messages,
            });
        }
        let state = State {
            region,

            s3_client,
            s3_options,
            sqs_client,

            multiline,

            queue_url: config.queue_url,
            poll_secs: config.poll_secs as i32,
            max_number_of_messages: config.max_number_of_messages as i32,
            client_concurrency: config
                .client_concurrency
                .map_or_else(vector_lib::num_threads, NonZeroUsize::get),
            visibility_timeout_secs: config.visibility_timeout_secs as i32,
            delete_message: config.delete_message,
            delete_failed_message: config.delete_failed_message,
            decoder,

            deferred: config.deferred,
            notification_parser: None,
            source_type: AwsS3Config::NAME,
        };

        Ok(Ingestor { state })
    }

    pub(super) fn with_notification_parser(
        mut self,
        parser: Arc<dyn NotificationParser>,
        source_type: &'static str,
    ) -> Self {
        self.state.notification_parser = Some(parser);
        self.state.source_type = source_type;
        self
    }

    pub(super) async fn run(
        self,
        cx: SourceContext,
        log_namespace: LogNamespace,
    ) -> Result<(), ()> {
        let acknowledgements = cx.acknowledgements;
        let state = Arc::new(self.state);
        let mut handles = Vec::new();
        for _ in 0..state.client_concurrency {
            let process = IngestorProcess::new(
                Arc::clone(&state),
                cx.out.clone(),
                cx.shutdown.clone(),
                log_namespace,
                acknowledgements,
            );
            let fut = process.run();
            let handle = crate::spawn_in_current_span(fut);
            handles.push(handle);
        }

        // Wait for all of the processes to finish.  If any one of them panics, we resume
        // that panic here to properly shutdown Vector.
        for handle in handles.drain(..) {
            if let Err(e) = handle.await
                && e.is_panic()
            {
                panic::resume_unwind(e.into_panic());
            }
        }

        Ok(())
    }
}

pub struct IngestorProcess {
    state: Arc<State>,
    out: SourceSender,
    shutdown: ShutdownSignal,
    acknowledgements: bool,
    log_namespace: LogNamespace,
    bytes_received: Registered<BytesReceived>,
    events_received: Registered<EventsReceived>,
    backoff: ExponentialBackoff,
}

impl IngestorProcess {
    pub fn new(
        state: Arc<State>,
        out: SourceSender,
        shutdown: ShutdownSignal,
        log_namespace: LogNamespace,
        acknowledgements: bool,
    ) -> Self {
        Self {
            state,
            out,
            shutdown,
            acknowledgements,
            log_namespace,
            bytes_received: register(BytesReceived::from(Protocol::HTTP)),
            events_received: register(EventsReceived),
            backoff: ExponentialBackoff::default().max_delay(Duration::from_secs(30)),
        }
    }

    async fn run(mut self) {
        let shutdown = self.shutdown.clone().fuse();
        pin!(shutdown);

        loop {
            select! {
                _ = &mut shutdown => break,
                result = self.run_once() => {
                    if let Ok(()) = result {
                        // Reset backoff on successful receive
                        self.backoff.reset();
                    } else {
                        let delay = self.backoff.next().expect("backoff never ends");
                        trace!(
                            delay_ms = delay.as_millis(),
                            "`run_once` failed, will retry after delay.",
                        );
                        tokio::time::sleep(delay).await;
                    }
                },
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn run_once(&mut self) -> Result<(), ()> {
        let messages = match self.receive_messages().await {
            Ok(messages) => {
                emit(SqsMessageReceiveSucceeded {
                    count: messages.len(),
                });
                messages
            }
            Err(err) => {
                emit(SqsMessageReceiveError { error: &err });
                return Err(());
            }
        };

        let mut delete_entries = Vec::new();
        let mut deferred_entries = Vec::new();
        for message in messages {
            let receipt_handle = match message.receipt_handle {
                None => {
                    // I don't think this will ever actually happen, but is just an artifact of the
                    // AWS's API predilection for returning nullable values for all response
                    // attributes
                    warn!(message = "Refusing to process message with no receipt_handle.", ?message.message_id);
                    continue;
                }
                Some(ref handle) => handle.to_owned(),
            };

            let message_id = message
                .message_id
                .clone()
                .unwrap_or_else(|| "<unknown>".to_owned());
            match self.handle_sqs_message(message.clone()).await {
                Ok(()) => {
                    emit(SqsMessageProcessingSucceeded {
                        message_id: &message_id,
                    });
                    if self.state.delete_message {
                        trace!(
                            message = "Queued SQS message for deletion.",
                            id = message_id,
                            receipt_handle = receipt_handle,
                        );
                        delete_entries.push(
                            DeleteMessageBatchRequestEntry::builder()
                                .id(message_id.clone())
                                .receipt_handle(receipt_handle)
                                .build()
                                .expect("all required builder params specified"),
                        );
                    }
                }
                Err(err) => {
                    match err {
                        ProcessingError::FileTooOld { .. } => {
                            emit(SqsMessageProcessingSucceeded {
                                message_id: &message_id,
                            });
                            if let Some(deferred) = &self.state.deferred {
                                trace!(
                                    message = "Forwarding message to deferred queue.",
                                    id = message_id,
                                    receipt_handle = receipt_handle,
                                    deferred_queue = deferred.queue_url,
                                );

                                deferred_entries.push(
                                    SendMessageBatchRequestEntry::builder()
                                        .id(message_id.clone())
                                        .message_body(message.body.unwrap_or_default())
                                        .build()
                                        .expect("all required builder params specified"),
                                );
                            }
                            //  maybe delete the message from current queue since we have processed it
                            if self.state.delete_message {
                                trace!(
                                    message = "Queued SQS message for deletion.",
                                    id = message_id,
                                    receipt_handle = receipt_handle,
                                );
                                delete_entries.push(
                                    DeleteMessageBatchRequestEntry::builder()
                                        .id(message_id)
                                        .receipt_handle(receipt_handle)
                                        .build()
                                        .expect("all required builder params specified"),
                                );
                            }
                        }
                        _ => {
                            emit(SqsMessageProcessingError {
                                message_id: &message_id,
                                error: &err,
                            });
                        }
                    }
                }
            }
        }

        // Should consider removing failed deferrals from the delete_entries
        if !deferred_entries.is_empty() {
            let Some(deferred) = &self.state.deferred else {
                warn!("Deferred queue not configured, but received deferred entries.");
                return Ok(());
            };
            let cloned_entries = deferred_entries.clone();
            match self
                .send_messages(deferred_entries, deferred.queue_url.clone())
                .await
            {
                Ok(result) => {
                    if !result.successful.is_empty() {
                        emit(SqsMessageSentSucceeded {
                            message_ids: result.successful,
                        });
                    }

                    if !result.failed.is_empty() {
                        emit(SqsMessageSentPartialError {
                            entries: result.failed,
                        });
                    }
                }
                Err(err) => {
                    emit(SqsMessageSendBatchError {
                        entries: cloned_entries,
                        error: err,
                    });
                }
            }
        }
        if !delete_entries.is_empty() {
            // We need these for a correct error message if the batch fails overall.
            let cloned_entries = delete_entries.clone();
            match self.delete_messages(delete_entries).await {
                Ok(result) => {
                    // Batch deletes can have partial successes/failures, so we have to check
                    // for both cases and emit accordingly.
                    if !result.successful.is_empty() {
                        emit(SqsMessageDeleteSucceeded {
                            message_ids: result.successful,
                        });
                    }

                    if !result.failed.is_empty() {
                        emit(SqsMessageDeletePartialError {
                            entries: result.failed,
                        });
                    }
                }
                Err(err) => {
                    emit(SqsMessageDeleteBatchError {
                        entries: cloned_entries,
                        error: err,
                    });
                }
            }
        }
        Ok(())
    }

    #[allow(
        clippy::result_large_err,
        reason = "Preserve the existing AWS SDK and processing error types"
    )]
    async fn handle_sqs_message(&mut self, message: Message) -> Result<(), ProcessingError> {
        let batches: ProcessingBatches = match &self.state.notification_parser {
            Some(parser) => {
                let message_id = message.message_id.unwrap_or_else(|| "<empty>".to_owned());
                Box::new(
                    parser
                        .parse(message.body.as_deref().unwrap_or_default())
                        .into_iter()
                        .map(move |result| {
                            result.map_err(|source| {
                                Box::new(ProcessingError::MessageParseError {
                                    source,
                                    message_id: message_id.clone(),
                                })
                            })
                        }),
                )
            }
            None => parse_s3_notification(message).map_err(|error| *error)?,
        };

        for batch in batches {
            self.handle_notification_batch(batch.map_err(|error| *error)?)
                .await?;
        }
        Ok(())
    }

    #[allow(
        clippy::result_large_err,
        reason = "Preserve the existing AWS SDK and processing error types"
    )]
    async fn handle_notification_batch(
        &mut self,
        batch: NotificationBatch,
    ) -> Result<(), ProcessingError> {
        for object in &batch.objects {
            if self.state.region.as_ref() != object.region {
                return Err(ProcessingError::WrongRegion {
                    bucket: object.bucket.clone(),
                    key: object.key.clone(),
                    region: object.region.clone(),
                });
            }
        }

        if let Some(deferred) = &self.state.deferred {
            check_notification_age(&batch, deferred, Utc::now()).map_err(|error| *error)?;
        }
        for object in batch.objects {
            self.handle_s3_object(object, self.log_namespace).await?;
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[allow(
        clippy::result_large_err,
        reason = "Preserve the existing AWS SDK and processing error types"
    )]
    async fn handle_s3_object(
        &mut self,
        reference: S3ObjectReference,
        log_namespace: LogNamespace,
    ) -> Result<(), ProcessingError> {
        let download_start = Instant::now();
        let source_type = self.state.source_type;

        let object_result = self
            .state
            .s3_client
            .get_object()
            .bucket(reference.bucket.clone())
            .key(reference.key.clone())
            .set_request_payer(self.state.s3_options.request_payer.map(Into::into))
            .send()
            .await
            .context(GetObjectSnafu {
                bucket: reference.bucket.clone(),
                key: reference.key.clone(),
            });

        let object = object_result?;

        debug!(
            message = "Got S3 object from SQS notification.",
            bucket = reference.bucket,
            key = reference.key,
        );

        let metadata = object.metadata;

        let timestamp = object.last_modified.map(|ts| {
            Utc.timestamp_opt(ts.secs(), ts.subsec_nanos())
                .single()
                .expect("invalid timestamp")
        });

        let (batch, receiver) = BatchNotifier::maybe_new_with_receiver(self.acknowledgements);
        let object_reader = super::s3_object_decoder(
            self.state.s3_options.compression,
            &reference.key,
            object.content_encoding.as_deref(),
            object.content_type.as_deref(),
            object.body,
        )
        .await;

        // Record the read error seen to propagate up later so we avoid ack'ing the SQS
        // message
        //
        // String is used as we cannot clone std::io::Error to take ownership in closure
        //
        // FramedRead likely stops when it gets an i/o error but I found it more clear to
        // show that we `take_while` there hasn't been an error
        //
        // This can result in objects being partially processed before an error, but we
        // prefer duplicate lines over message loss. Future work could include recording
        // the offset of the object that has been read, but this would only be relevant in
        // the case that the same vector instance processes the same message.
        let mut read_error = None;
        let bytes_received = self.bytes_received.clone();
        let events_received = self.events_received.clone();
        let mut decode_error = None;
        let decoder = &self.state.decoder;
        let events: Pin<Box<dyn Stream<Item = Event> + Send>> = if let EventDeserializer::Avro(avro) =
            &decoder.deserializer
            && avro.is_ocf()
        {
            Box::pin(
                super::ocf::stream_ocf(
                    avro.clone(),
                    object_reader,
                    decoder.log_namespace,
                    move |count| bytes_received.emit(ByteSize(count)),
                )
                .filter_map(|result| {
                    ready(
                        result
                            .map_err(|error| {
                                decode_error = Some(BoxedFramingError::from(error));
                            })
                            .ok(),
                    )
                }),
            )
        } else {
            let lines: Box<dyn Stream<Item = Bytes> + Send + Unpin> = Box::new(
                FramedRead::new(object_reader, self.state.decoder.framer.clone())
                    .map(|res| {
                        res.inspect(|bytes| {
                            bytes_received.emit(ByteSize(bytes.len()));
                        })
                        .map_err(|err| {
                            read_error = Some(err);
                        })
                        .ok()
                    })
                    .take_while(|res| ready(res.is_some()))
                    .map(|r| r.expect("validated by take_while")),
            );

            let lines: Box<dyn Stream<Item = Bytes> + Send + Unpin> = match &self.state.multiline {
                Some(config) => Box::new(
                    LineAgg::new(
                        lines.map(|line| ((), line, ())),
                        line_agg::Logic::new(config.clone()),
                    )
                    .map(|aggregated| aggregated.line),
                ),
                None => lines,
            };

            Box::pin(lines.flat_map(|line| {
                let events = match decoder.deserializer_parse(line) {
                    Ok((events, _)) => events,
                    // The decoder reports errors for non-OCF frames.
                    Err(_) => SmallVec::new(),
                };
                futures::stream::iter(events)
            }))
        };

        let mut stream = events.map(|event| {
            let mut event = event.with_batch_notifier_option(&batch);
            if let Some(log_event) = event.maybe_as_log_mut() {
                handle_single_log(
                    log_event,
                    log_namespace,
                    source_type,
                    &reference,
                    metadata.as_ref(),
                    timestamp,
                );
            }
            events_received.emit(CountByteSize(1, event.estimated_json_encoded_size_of()));
            event
        });

        let send_error = match self.out.send_event_stream(&mut stream).await {
            Ok(()) => None,
            Err(SendError::Closed) => {
                let (count, _) = stream.size_hint();
                emit(StreamClosedError { count });
                Some(SendError::Closed)
            }
            Err(SendError::Timeout) => unreachable!("No timeout is configured here"),
        };

        // Up above, `lines` captures `read_error`, and eventually is captured by `stream`,
        // so we explicitly drop it so that we can again utilize `read_error` below.
        drop(stream);
        let read_error = read_error.or(decode_error);

        let bucket = &reference.bucket;
        let duration = download_start.elapsed();

        if read_error.is_some() {
            emit(S3ObjectProcessingFailed { bucket, duration });
        } else {
            emit(S3ObjectProcessingSucceeded { bucket, duration });
        }

        // The BatchNotifier is cloned for each LogEvent in the batch stream, but the last
        // reference must be dropped before the status of the batch is sent to the channel.
        drop(batch);

        if let Some(error) = read_error {
            Err(ProcessingError::ReadObject {
                source: error,
                bucket: reference.bucket.clone(),
                key: reference.key.clone(),
            })
        } else if let Some(error) = send_error {
            Err(ProcessingError::PipelineSend {
                source: error,
                bucket: reference.bucket.clone(),
                key: reference.key.clone(),
            })
        } else {
            match receiver {
                None => Ok(()),
                Some(receiver) => {
                    let result = receiver.await;
                    match result {
                        BatchStatus::Delivered => {
                            debug!(
                                message = "S3 object from SQS delivered.",
                                bucket = reference.bucket,
                                key = reference.key,
                            );
                            Ok(())
                        }
                        BatchStatus::Errored => Err(ProcessingError::ErrorAcknowledgement {
                            bucket: reference.bucket,
                            key: reference.key,
                            region: reference.region,
                        }),
                        BatchStatus::Rejected => {
                            if self.state.delete_failed_message {
                                warn!(
                                    message =
                                        "S3 object from SQS was rejected. Deleting failed message.",
                                    bucket = reference.bucket,
                                    key = reference.key,
                                );
                                Ok(())
                            } else {
                                Err(ProcessingError::ErrorAcknowledgement {
                                    bucket: reference.bucket,
                                    key: reference.key,
                                    region: reference.region,
                                })
                            }
                        }
                    }
                }
            }
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "Preserve the existing AWS SDK and processing error types"
    )]
    async fn receive_messages(
        &mut self,
    ) -> Result<Vec<Message>, SdkError<ReceiveMessageError, HttpResponse>> {
        self.state
            .sqs_client
            .receive_message()
            .queue_url(self.state.queue_url.clone())
            .max_number_of_messages(self.state.max_number_of_messages)
            .visibility_timeout(self.state.visibility_timeout_secs)
            .wait_time_seconds(self.state.poll_secs)
            .send()
            .map_ok(|res| res.messages.unwrap_or_default())
            .await
    }

    #[allow(
        clippy::result_large_err,
        reason = "Preserve the existing AWS SDK and processing error types"
    )]
    async fn delete_messages(
        &mut self,
        entries: Vec<DeleteMessageBatchRequestEntry>,
    ) -> Result<DeleteMessageBatchOutput, SdkError<DeleteMessageBatchError, HttpResponse>> {
        self.state
            .sqs_client
            .delete_message_batch()
            .queue_url(self.state.queue_url.clone())
            .set_entries(Some(entries))
            .send()
            .await
    }

    #[allow(
        clippy::result_large_err,
        reason = "Preserve the existing AWS SDK and processing error types"
    )]
    async fn send_messages(
        &mut self,
        entries: Vec<SendMessageBatchRequestEntry>,
        queue_url: String,
    ) -> Result<SendMessageBatchOutput, SdkError<SendMessageBatchError, HttpResponse>> {
        self.state
            .sqs_client
            .send_message_batch()
            .queue_url(queue_url.clone())
            .set_entries(Some(entries))
            .send()
            .await
    }
}

#[allow(
    clippy::cast_possible_wrap,
    reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
)]
pub(super) fn check_notification_age(
    batch: &NotificationBatch,
    deferred: &DeferredConfig,
    now: DateTime<Utc>,
) -> Result<(), Box<ProcessingError>> {
    if let Some(object) = batch.objects.first() {
        let published_at = batch
            .published_at
            .ok_or(ProcessingError::MissingPublicationTimestamp)?;
        if (now - published_at).num_seconds() > deferred.max_age_secs as i64 {
            return Err(Box::new(ProcessingError::FileTooOld {
                bucket: object.bucket.clone(),
                key: object.key.clone(),
                deferred_queue: deferred.queue_url.clone(),
            }));
        }
    }
    Ok(())
}

// Parse the whole message before any downloads, but validate records as we reach
// them. This preserves delivery of earlier records if a later version is unsupported.
fn parse_s3_notification(message: Message) -> Result<ProcessingBatches, Box<ProcessingError>> {
    let sqs_body = message.body.unwrap_or_default();
    let sqs_body = serde_json::from_str::<SnsNotification>(&sqs_body)
        .map(|notification| notification.message)
        .unwrap_or(sqs_body);
    let s3_event: SqsEvent = serde_json::from_str(&sqs_body).context(InvalidSqsMessageSnafu {
        message_id: message
            .message_id
            .clone()
            .unwrap_or_else(|| "<empty>".to_owned()),
    })?;
    let records = match s3_event {
        SqsEvent::TestEvent(_s3_test_event) => {
            debug!(?message.message_id, message = "Found S3 Test Event.");
            Vec::new()
        }
        SqsEvent::Event(s3_event) => s3_event.records,
    };
    Ok(Box::new(records.into_iter().filter_map(s3_record_batch)))
}

fn s3_record_batch(
    record: S3EventRecord,
) -> Option<Result<NotificationBatch, Box<ProcessingError>>> {
    let event_version: semver::Version = record.event_version.into();
    if !SUPPORTED_S3_EVENT_VERSION.matches(&event_version) {
        return Some(Err(Box::new(ProcessingError::UnsupportedS3EventVersion {
            version: event_version,
        })));
    }
    if record.event_name.kind != "ObjectCreated" {
        emit(SqsS3EventRecordInvalidEventIgnored {
            bucket: &record.s3.bucket.name,
            key: &record.s3.object.key,
            kind: &record.event_name.kind,
            name: &record.event_name.name,
        });
        return None;
    }
    Some(Ok(NotificationBatch::new(
        vec![S3ObjectReference::new(
            record.s3.bucket.name,
            record.s3.object.key,
            record.aws_region,
        )],
        Some(record.event_time),
    )))
}

fn handle_single_log(
    log: &mut LogEvent,
    log_namespace: LogNamespace,
    source_type: &'static str,
    reference: &S3ObjectReference,
    metadata: Option<&HashMap<String, String>>,
    timestamp: Option<DateTime<Utc>>,
) {
    log_namespace.insert_source_metadata(
        AwsS3Config::NAME,
        log,
        Some(LegacyKey::Overwrite(path!(BUCKET))),
        path!(BUCKET),
        Value::from(reference.bucket.clone()),
    );

    log_namespace.insert_source_metadata(
        AwsS3Config::NAME,
        log,
        Some(LegacyKey::Overwrite(path!(OBJECT))),
        path!(OBJECT),
        Value::from(reference.key.clone()),
    );
    log_namespace.insert_source_metadata(
        AwsS3Config::NAME,
        log,
        Some(LegacyKey::Overwrite(path!(REGION))),
        path!(REGION),
        Value::from(reference.region.clone()),
    );

    if let Some(metadata) = metadata {
        for (key, value) in metadata {
            log_namespace.insert_source_metadata(
                AwsS3Config::NAME,
                log,
                Some(LegacyKey::Overwrite(path!(key))),
                path!(METADATA, key.as_str()),
                value.clone(),
            );
        }
    }

    log_namespace.insert_vector_metadata(
        log,
        log_schema().source_type_key(),
        path!(SOURCE_TYPE),
        Value::from_static_str(source_type),
    );

    // This handles the transition from the original timestamp logic. Originally the
    // `timestamp_key` was populated by the `last_modified` time on the object, falling
    // back to calling `now()`.
    match log_namespace {
        LogNamespace::Vector => {
            if let Some(timestamp) = timestamp {
                log.insert(metadata_path!(AwsS3Config::NAME, TIMESTAMP), timestamp);
            }

            log.insert(metadata_path!(VECTOR, INGEST_TIMESTAMP), Utc::now());
        }
        LogNamespace::Legacy => {
            if let Some(timestamp_key) = log_schema().timestamp_key() {
                log.try_insert(
                    (PathPrefix::Event, timestamp_key),
                    timestamp.unwrap_or_else(Utc::now),
                );
            }
        }
    }
}

// https://docs.aws.amazon.com/sns/latest/dg/sns-sqs-as-subscriber.html
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SnsNotification {
    pub message: String,
    pub timestamp: DateTime<Utc>,
}

// https://docs.aws.amazon.com/AmazonS3/latest/userguide/how-to-enable-disable-notification-intro.html
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum SqsEvent {
    Event(S3Event),
    TestEvent(S3TestEvent),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct S3TestEvent {
    pub service: String,
    pub event: S3EventName,
    pub bucket: String,
}

// https://docs.aws.amazon.com/AmazonS3/latest/dev/notification-content-structure.html
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct S3Event {
    pub records: Vec<S3EventRecord>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct S3EventRecord {
    pub event_version: S3EventVersion,
    pub event_source: String,
    pub aws_region: String,
    pub event_name: S3EventName,
    pub event_time: DateTime<Utc>,

    pub s3: S3Message,
}

#[derive(Clone, Debug)]
pub struct S3EventVersion {
    pub major: u64,
    pub minor: u64,
}

impl From<S3EventVersion> for semver::Version {
    fn from(v: S3EventVersion) -> semver::Version {
        semver::Version::new(v.major, v.minor, 0)
    }
}

// https://docs.aws.amazon.com/AmazonS3/latest/dev/notification-content-structure.html
// <major>.<minor>
impl<'de> Deserialize<'de> for S3EventVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;

        let s = String::deserialize(deserializer)?;

        let mut parts = s.splitn(2, '.');

        let major = parts
            .next()
            .ok_or_else(|| D::Error::custom("Missing major version number"))?
            .parse::<u64>()
            .map_err(D::Error::custom)?;

        let minor = parts
            .next()
            .ok_or_else(|| D::Error::custom("Missing minor version number"))?
            .parse::<u64>()
            .map_err(D::Error::custom)?;

        Ok(S3EventVersion { major, minor })
    }
}

impl Serialize for S3EventVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{}.{}", self.major, self.minor))
    }
}

#[derive(Clone, Debug)]
pub struct S3EventName {
    pub kind: String,
    pub name: String,
}

// https://docs.aws.amazon.com/AmazonS3/latest/dev/NotificationHowTo.html#supported-notification-event-types
//
// we could use enums here, but that seems overly brittle as deserialization would break if they
// add new event types or names
impl<'de> Deserialize<'de> for S3EventName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;

        let s = String::deserialize(deserializer)?;

        let mut parts = s.splitn(2, ':');

        let kind = parts
            .next()
            .ok_or_else(|| D::Error::custom("Missing event kind"))?
            .parse::<String>()
            .map_err(D::Error::custom)?;

        let name = parts
            .next()
            .ok_or_else(|| D::Error::custom("Missing event name"))?
            .parse::<String>()
            .map_err(D::Error::custom)?;

        Ok(S3EventName { kind, name })
    }
}

impl Serialize for S3EventName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{}:{}", self.kind, self.name))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct S3Message {
    pub bucket: S3Bucket,
    pub object: S3Object,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct S3Bucket {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct S3Object {
    // S3ObjectKeys are URL encoded
    // https://docs.aws.amazon.com/AmazonS3/latest/userguide/notification-content-structure.html
    #[serde(with = "urlencoded_string")]
    pub key: String,
}

mod urlencoded_string {
    use percent_encoding::{percent_decode, utf8_percent_encode};

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<String, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        use serde::de::Error;

        serde::de::Deserialize::deserialize(deserializer).and_then(|s: &[u8]| {
            let decoded = if s.contains(&b'+') {
                // AWS encodes spaces as `+` rather than `%20`, so we first need to handle this.
                let s = s
                    .iter()
                    .map(|c| if *c == b'+' { b' ' } else { *c })
                    .collect::<Vec<_>>();
                percent_decode(&s).decode_utf8().map(Into::into)
            } else {
                percent_decode(s).decode_utf8().map(Into::into)
            };

            decoded
                .map_err(|err| D::Error::custom(format!("error url decoding S3 object key: {err}")))
        })
    }

    pub(super) fn serialize<S>(s: &str, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::ser::Serializer,
    {
        serializer.serialize_str(
            &utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).collect::<String>(),
        )
    }
}

#[test]
fn test_key_deserialize() {
    let value = serde_json::from_str(r#"{"key": "noog+nork"}"#).unwrap();
    assert_eq!(
        S3Object {
            key: "noog nork".to_string(),
        },
        value
    );

    let value = serde_json::from_str(r#"{"key": "noog%2bnork"}"#).unwrap();
    assert_eq!(
        S3Object {
            key: "noog+nork".to_string(),
        },
        value
    );
}

#[test]
fn test_s3_testevent() {
    let value: S3TestEvent = serde_json::from_str(
        r#"{
        "Service":"Amazon S3",
        "Event":"s3:TestEvent",
        "Time":"2014-10-13T15:57:02.089Z",
        "Bucket":"bucketname",
        "RequestId":"5582815E1AEA5ADF",
        "HostId":"8cLeGAmw098X5cv4Zkwcmo8vvZa3eH3eKxsPzbB9wrR+YstdA6Knx4Ip8EXAMPLE"
     }"#,
    )
    .unwrap();

    assert_eq!(value.service, "Amazon S3".to_string());
    assert_eq!(value.bucket, "bucketname".to_string());
    assert_eq!(value.event.kind, "s3".to_string());
    assert_eq!(value.event.name, "TestEvent".to_string());
}

#[test]
fn test_s3_sns_testevent() {
    let sns_value: SnsNotification = serde_json::from_str(
        r#"{
        "Type" : "Notification",
        "MessageId" : "63a3f6b6-d533-4a47-aef9-fcf5cf758c76",
        "TopicArn" : "arn:aws:sns:us-west-2:123456789012:MyTopic",
        "Subject" : "Testing publish to subscribed queues",
        "Message" : "{\"Bucket\":\"bucketname\",\"Event\":\"s3:TestEvent\",\"HostId\":\"8cLeGAmw098X5cv4Zkwcmo8vvZa3eH3eKxsPzbB9wrR+YstdA6Knx4Ip8EXAMPLE\",\"RequestId\":\"5582815E1AEA5ADF\",\"Service\":\"Amazon S3\",\"Time\":\"2014-10-13T15:57:02.089Z\"}",
        "Timestamp" : "2012-03-29T05:12:16.901Z",
        "SignatureVersion" : "1",
        "Signature" : "EXAMPLEnTrFPa3...",
        "SigningCertURL" : "https://sns.us-west-2.amazonaws.com/SimpleNotificationService-f3ecfb7224c7233fe7bb5f59f96de52f.pem",
        "UnsubscribeURL" : "https://sns.us-west-2.amazonaws.com/?Action=Unsubscribe&SubscriptionArn=arn:aws:sns:us-west-2:123456789012:MyTopic:c7fe3a54-ab0e-4ec2-88e0-db410a0f2bee"
     }"#,
    ).unwrap();

    assert_eq!(
        sns_value.timestamp,
        DateTime::parse_from_rfc3339("2012-03-29T05:12:16.901Z")
            .unwrap()
            .to_utc()
    );

    let value: S3TestEvent = serde_json::from_str(sns_value.message.as_ref()).unwrap();

    assert_eq!(value.service, "Amazon S3".to_string());
    assert_eq!(value.bucket, "bucketname".to_string());
    assert_eq!(value.event.kind, "s3".to_string());
    assert_eq!(value.event.name, "TestEvent".to_string());
}

#[test]
fn sqs_endpoint_override() {
    let config: Config = serde_yaml::from_str(indoc::indoc! {r#"
        queue_url: "http://localhost:9324/queue/test"
        endpoint: "http://localhost:9324"
    "#})
    .unwrap();
    let shared = Some("http://localhost:9000".to_owned());
    assert_eq!(
        config.endpoint_or(shared).as_deref(),
        Some("http://localhost:9324")
    );
}

#[test]
fn parse_sqs_config() {
    let config: Config = serde_yaml::from_str(
        r#"queue_url: "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
"#,
    )
    .unwrap();
    assert_eq!(
        config.queue_url,
        "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
    );
    assert!(config.deferred.is_none());
    assert_eq!(config.endpoint_or(None), None);
    let shared = Some("http://localhost:9000".to_owned());
    assert_eq!(config.endpoint_or(shared.clone()), shared);

    let config: Config = serde_yaml::from_str(indoc::indoc! {r#"
        queue_url: "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
        deferred:
          queue_url: "https://sqs.us-east-1.amazonaws.com/123456789012/MyDeferredQueue"
          max_age_secs: 3600
    "#})
    .unwrap();
    assert_eq!(
        config.queue_url,
        "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
    );
    let Some(deferred) = config.deferred else {
        panic!("Expected deferred config");
    };
    assert_eq!(
        deferred.queue_url,
        "https://sqs.us-east-1.amazonaws.com/123456789012/MyDeferredQueue"
    );
    assert_eq!(deferred.max_age_secs, 3600);

    let test: Result<Config, serde_yaml::Error> = serde_yaml::from_str(indoc::indoc! {r#"
        queue_url: "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
        deferred:
          max_age_secs: 3600
    "#});
    assert!(test.is_err());

    let test: Result<Config, serde_yaml::Error> = serde_yaml::from_str(indoc::indoc! {r#"
        queue_url: "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
        deferred:
          queue_url: "https://sqs.us-east-1.amazonaws.com/123456789012/MyDeferredQueue"
    "#});
    assert!(test.is_err());
}

#[test]
fn parse_sqs_config_with_custom_auth() {
    let config: Config = toml::from_str(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
            [auth]
            access_key_id = "AKIAIOSFODNN7EXAMPLE"
            secret_access_key = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
        "#,
    )
    .unwrap();
    assert_eq!(
        config.queue_url,
        "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
    );
    assert!(config.auth.is_some());

    // Verify the auth was parsed correctly
    match config.auth.unwrap() {
        AwsAuthentication::AccessKey {
            access_key_id,
            secret_access_key,
            ..
        } => {
            assert_eq!(access_key_id.inner(), "AKIAIOSFODNN7EXAMPLE");
            assert_eq!(
                secret_access_key.inner(),
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
            );
        }
        _ => panic!("Expected AccessKey auth variant"),
    }
}

#[test]
fn parse_sqs_config_with_assume_role() {
    let config: Config = toml::from_str(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
            [auth]
            assume_role = "arn:aws:iam::123456789012:role/SQSRole"
            external_id = "external123"
        "#,
    )
    .unwrap();
    assert_eq!(
        config.queue_url,
        "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
    );
    assert!(config.auth.is_some());

    // Verify role assumption was parsed correctly
    match config.auth.unwrap() {
        AwsAuthentication::Role {
            assume_role,
            external_id,
            ..
        } => {
            assert_eq!(assume_role, "arn:aws:iam::123456789012:role/SQSRole");
            assert_eq!(external_id, Some("external123".to_string()));
        }
        _ => panic!("Expected Role auth variant"),
    }
}

#[test]
fn parse_sqs_config_without_auth_uses_default() {
    let config: Config = toml::from_str(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
        "#,
    )
    .unwrap();
    assert_eq!(
        config.queue_url,
        "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
    );
    // Auth should be None, allowing fallback to main auth
    assert!(config.auth.is_none());
}

#[test]
fn parse_poll_secs() {
    let config: Config = toml::from_str(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
        "#,
    )
    .unwrap();
    assert_eq!(config.poll_secs, 15);

    let config: Config = toml::from_str(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
            poll_secs = 0
        "#,
    )
    .unwrap();
    assert_eq!(config.poll_secs, 0);

    let config: Config = toml::from_str(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
            poll_secs = 20
        "#,
    )
    .unwrap();
    assert_eq!(config.poll_secs, 20);

    let err = toml::from_str::<Config>(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
            poll_secs = 21
        "#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("an integer between 0 and 20"));

    let err = toml::from_str::<Config>(
        r#"
            queue_url = "https://sqs.us-east-1.amazonaws.com/123456789012/MyQueue"
            poll_secs = -1
        "#,
    );
    assert!(err.is_err());
}
