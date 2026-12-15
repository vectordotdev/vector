use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    pin::Pin,
    sync::{
        Arc, OnceLock, Weak,
        mpsc::{SyncSender, sync_channel},
    },
    time::Duration,
};

use async_stream::stream;
use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use futures::{Stream, StreamExt};
use futures_util::future::OptionFuture;
use rdkafka::{
    ClientConfig, ClientContext, Statistics, TopicPartitionList,
    consumer::{
        BaseConsumer, CommitMode, Consumer, ConsumerContext, Rebalance, StreamConsumer,
        stream_consumer::StreamPartitionQueue,
    },
    error::KafkaError,
    message::{BorrowedMessage, Headers as _, Message},
    types::RDKafkaErrorCode,
};
use serde_with::serde_as;
use snafu::{ResultExt, Snafu};
#[cfg(all(test, feature = "kafka-integration-tests"))]
use tokio::sync::watch;
use tokio::{
    runtime::Handle,
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    task::JoinSet,
    time::Sleep,
};
use tracing::{Instrument, Span};
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::{
        DecoderFramedRead, StreamDecodingError,
        decoding::{DecompressionConfig, Decompressor, DeserializerConfig, FramingConfig},
    },
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    finalizer::OrderedFinalizer,
    internal_event::emit,
    lookup::{OwnedValuePath, lookup_v2::OptionalValuePath, owned_value_path, path},
};
use vrl::value::{Kind, ObjectMap, kind::Collection};

use crate::{
    SourceSender,
    codecs::{Decoder, DecodingConfig},
    config::{LogSchema, SourceConfig, SourceContext, SourceOutput, log_schema},
    event::{BatchNotifier, BatchStatus, Event, Value},
    internal_events::{
        KafkaBytesReceived, KafkaEventsReceived, KafkaOffsetUpdateError,
        KafkaPayloadDecompressionError, KafkaReadError, StreamClosedError,
    },
    kafka,
    serde::{default_decoding, default_framing_message_based},
    shutdown::ShutdownSignal,
};

const MESSAGE_KEY_KEY: &str = "message_key";
const TOPIC_KEY: &str = "topic";
const PARTITION_KEY: &str = "partition";
const OFFSET_KEY: &str = "offset";
const HEADERS_KEY: &str = "headers";
const TIMESTAMP_KEY: &str = "timestamp";

#[derive(Debug, Snafu)]
enum BuildError {
    #[snafu(display("The drain_timeout_ms ({}) must be less than session_timeout_ms ({})", value, session_timeout_ms.as_millis()))]
    InvalidDrainTimeout {
        value: u64,
        session_timeout_ms: Duration,
    },
    #[snafu(display("Could not create Kafka consumer: {}", source))]
    CreateError { source: rdkafka::error::KafkaError },
    #[snafu(display("Could not subscribe to Kafka topics: {}", source))]
    SubscribeError { source: rdkafka::error::KafkaError },
    #[snafu(display("The SASL/OAUTHBEARER token provider cannot be used: {}", reason))]
    InvalidOAuthTokenProviderConfig { reason: &'static str },
}

/// Metrics configuration.
#[configurable_component]
#[derive(Clone, Debug, Default)]
struct Metrics {
    /// Expose topic lag metrics for all topics and partitions. Metric names are `kafka_consumer_lag`.
    pub topic_lag_metric: bool,
}

/// Configuration for the `kafka` source.
#[serde_as]
#[configurable_component(source("kafka", "Collect logs from Apache Kafka."))]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(deny_unknown_fields)]
pub struct KafkaSourceConfig {
    /// A comma-separated list of Kafka bootstrap servers.
    ///
    /// These are the servers in a Kafka cluster that a client should use to bootstrap its connection to the cluster,
    /// allowing discovery of all the other hosts in the cluster.
    ///
    /// Must be in the form of `host:port`, and comma-separated.
    #[configurable(metadata(docs::examples = "10.14.22.123:9092,10.14.23.332:9092"))]
    bootstrap_servers: String,

    /// The Kafka topics names to read events from.
    ///
    /// Regular expression syntax is supported if the topic begins with `^`.
    #[configurable(metadata(
        docs::examples = "^(prefix1|prefix2)-.+",
        docs::examples = "topic-1",
        docs::examples = "topic-2"
    ))]
    topics: Vec<String>,

    /// The consumer group name to be used to consume events from Kafka.
    #[configurable(metadata(docs::examples = "consumer-group-name"))]
    group_id: String,

    /// If offsets for consumer group do not exist, set them using this strategy.
    ///
    /// See the [librdkafka documentation](https://github.com/edenhill/librdkafka/blob/master/CONFIGURATION.md) for the `auto.offset.reset` option for further clarification.
    #[serde(default = "default_auto_offset_reset")]
    #[configurable(metadata(docs::examples = "example_auto_offset_reset_values()"))]
    auto_offset_reset: String,

    /// The Kafka session timeout.
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[configurable(metadata(docs::examples = 5000, docs::examples = 10000))]
    #[serde(default = "default_session_timeout_ms")]
    #[configurable(metadata(docs::human_name = "Session Timeout"))]
    session_timeout_ms: Duration,

    /// Timeout to drain pending acknowledgements during shutdown or a Kafka
    /// consumer group rebalance.
    ///
    /// When Vector shuts down or the Kafka consumer group revokes partitions from this
    /// consumer, wait up to `drain_timeout_ms` for the source to process pending
    /// acknowledgements. Partitions that have not drained by then are stopped, and any
    /// of their acknowledgements still in flight are dropped. Must be less than
    /// `session_timeout_ms` to ensure the consumer is not excluded from the group
    /// during a rebalance.
    ///
    /// Default value is half of `session_timeout_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[configurable(metadata(docs::examples = 2500, docs::examples = 5000))]
    #[configurable(metadata(docs::human_name = "Drain Timeout"))]
    drain_timeout_ms: Option<u64>,

    /// Timeout for network requests.
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[configurable(metadata(docs::examples = 30000, docs::examples = 60000))]
    #[serde(default = "default_socket_timeout_ms")]
    #[configurable(metadata(docs::human_name = "Socket Timeout"))]
    socket_timeout_ms: Duration,

    /// Maximum time the broker may wait to fill the response.
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[configurable(metadata(docs::examples = 50, docs::examples = 100))]
    #[serde(default = "default_fetch_wait_max_ms")]
    #[configurable(metadata(docs::human_name = "Max Fetch Wait Time"))]
    fetch_wait_max_ms: Duration,

    /// The frequency that the consumer offsets are committed (written) to offset storage.
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[serde(default = "default_commit_interval_ms")]
    #[configurable(metadata(docs::examples = 5000, docs::examples = 10000))]
    #[configurable(metadata(docs::human_name = "Commit Interval"))]
    commit_interval_ms: Duration,

    /// Overrides the name of the log field used to add the message key to each event.
    ///
    /// The value is the message key of the Kafka message itself.
    ///
    /// By default, `"message_key"` is used.
    #[serde(default = "default_key_field")]
    #[configurable(metadata(docs::examples = "message_key"))]
    key_field: OptionalValuePath,

    /// Overrides the name of the log field used to add the topic to each event.
    ///
    /// The value is the topic from which the Kafka message was consumed from.
    ///
    /// By default, `"topic"` is used.
    #[serde(default = "default_topic_key")]
    #[configurable(metadata(docs::examples = "topic"))]
    topic_key: OptionalValuePath,

    /// Overrides the name of the log field used to add the partition to each event.
    ///
    /// The value is the partition from which the Kafka message was consumed from.
    ///
    /// By default, `"partition"` is used.
    #[serde(default = "default_partition_key")]
    #[configurable(metadata(docs::examples = "partition"))]
    partition_key: OptionalValuePath,

    /// Overrides the name of the log field used to add the offset to each event.
    ///
    /// The value is the offset of the Kafka message itself.
    ///
    /// By default, `"offset"` is used.
    #[serde(default = "default_offset_key")]
    #[configurable(metadata(docs::examples = "offset"))]
    offset_key: OptionalValuePath,

    /// Overrides the name of the log field used to add the headers to each event.
    ///
    /// The value is the headers of the Kafka message itself.
    ///
    /// By default, `"headers"` is used.
    #[serde(default = "default_headers_key")]
    #[configurable(metadata(docs::examples = "headers"))]
    headers_key: OptionalValuePath,

    /// Advanced options set directly on the underlying `librdkafka` client.
    ///
    /// See the [librdkafka documentation](https://github.com/edenhill/librdkafka/blob/master/CONFIGURATION.md) for details.
    #[configurable(metadata(docs::examples = "example_librdkafka_options()"))]
    #[configurable(metadata(
        docs::additional_props_description = "A librdkafka configuration option."
    ))]
    librdkafka_options: Option<HashMap<String, String>>,

    #[serde(flatten)]
    auth: kafka::KafkaAuthConfig,

    /// Configuration for decompressing message payloads that were compressed by the producer.
    ///
    /// This applies to application-level compression, where the producer compressed each message
    /// payload before sending it. Compression negotiated at the Kafka protocol level is handled
    /// transparently by the underlying client library and does not require this option.
    ///
    /// Payloads are decompressed before `framing` and `decoding` are applied.
    #[configurable(metadata(docs::advanced))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decompression: Option<DecompressionConfig>,

    #[serde(default = "default_framing_message_based")]
    #[derivative(Default(value = "default_framing_message_based()"))]
    framing: FramingConfig,

    #[serde(default = "default_decoding")]
    #[derivative(Default(value = "default_decoding()"))]
    decoding: DeserializerConfig,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,

    #[serde(default)]
    metrics: Metrics,
}

impl KafkaSourceConfig {
    fn keys(&self) -> Keys {
        Keys::from(log_schema(), self)
    }
}

const fn default_session_timeout_ms() -> Duration {
    Duration::from_secs(10) // default in librdkafka
}

const fn default_socket_timeout_ms() -> Duration {
    Duration::from_mins(1) // default in librdkafka
}

const fn default_fetch_wait_max_ms() -> Duration {
    Duration::from_millis(100) // default in librdkafka
}

const fn default_commit_interval_ms() -> Duration {
    Duration::from_secs(5)
}

fn default_auto_offset_reset() -> String {
    "largest".into() // default in librdkafka
}

fn default_key_field() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(MESSAGE_KEY_KEY))
}

fn default_topic_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(TOPIC_KEY))
}

fn default_partition_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(PARTITION_KEY))
}

fn default_offset_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(OFFSET_KEY))
}

fn default_headers_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(HEADERS_KEY))
}

const fn example_auto_offset_reset_values() -> [&'static str; 7] {
    [
        "smallest",
        "earliest",
        "beginning",
        "largest",
        "latest",
        "end",
        "error",
    ]
}

fn example_librdkafka_options() -> HashMap<String, String> {
    HashMap::<_, _>::from_iter([
        ("client.id".to_string(), "${ENV_VAR}".to_string()),
        ("fetch.error.backoff.ms".to_string(), "1000".to_string()),
        ("socket.send.buffer.bytes".to_string(), "100".to_string()),
    ])
}

impl_generate_config_from_default!(KafkaSourceConfig);

impl KafkaSourceConfig {
    /// Builds the source like [`SourceConfig::build`], and answers the consumer's SASL/OAUTHBEARER
    /// token requests with `oauth_token_provider`. With `None`, this is the same as
    /// [`SourceConfig::build`].
    ///
    /// This lets an application that embeds Vector supply the tokens. The source first calls the
    /// provider when it runs, not during this call. See [`kafka::OAuthTokenProvider`].
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is not valid or the consumer cannot be created. With
    /// a provider, it also returns an error if librdkafka would not get every token from the
    /// provider: `security.protocol` must be `sasl_ssl` or `sasl_plaintext`, the SASL mechanism
    /// must be `OAUTHBEARER`, `sasl.oauthbearer.method` must not be `oidc`, and neither
    /// `enable.sasl.oauthbearer.unsecure.jwt` nor `enable_sasl_queue` can be on.
    ///
    /// # Panics
    ///
    /// Panics if it is not called inside a Tokio runtime, because creating the consumer spawns a
    /// task.
    pub fn build_with_oauth_token_provider(
        &self,
        cx: SourceContext,
        oauth_token_provider: Option<Arc<dyn kafka::OAuthTokenProvider>>,
    ) -> crate::Result<super::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);

        let decoder =
            DecodingConfig::new(self.framing.clone(), self.decoding.clone(), log_namespace)
                .build()?;
        let decompressor = self
            .decompression
            .as_ref()
            .map(DecompressionConfig::build)
            .transpose()?;
        let acknowledgements = cx.acknowledgements;

        if let Some(d) = self.drain_timeout_ms {
            snafu::ensure!(
                Duration::from_millis(d) <= self.session_timeout_ms,
                InvalidDrainTimeoutSnafu {
                    value: d,
                    session_timeout_ms: self.session_timeout_ms
                }
            );
        }

        let (consumer, callback_rx) =
            create_consumer(self, acknowledgements, oauth_token_provider)?;

        Ok(Box::pin(kafka_source(
            self.clone(),
            consumer,
            callback_rx,
            decoder,
            decompressor,
            cx.out,
            cx.shutdown,
            false,
            log_namespace,
        )))
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "kafka")]
impl SourceConfig for KafkaSourceConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        self.build_with_oauth_token_provider(cx, None)
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        let keys = self.keys();

        let schema_definition = self
            .decoding
            .schema_definition(log_namespace)
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                Self::NAME,
                keys.timestamp.map(LegacyKey::Overwrite),
                &owned_value_path!(TIMESTAMP_KEY),
                Kind::timestamp(),
                Some(TIMESTAMP_KEY),
            )
            .with_source_metadata(
                Self::NAME,
                keys.topic.clone().map(LegacyKey::Overwrite),
                &owned_value_path!(TOPIC_KEY),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                keys.partition.clone().map(LegacyKey::Overwrite),
                &owned_value_path!(PARTITION_KEY),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                keys.offset.clone().map(LegacyKey::Overwrite),
                &owned_value_path!(OFFSET_KEY),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                keys.headers.clone().map(LegacyKey::Overwrite),
                &owned_value_path!(HEADERS_KEY),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                keys.key_field.map(LegacyKey::Overwrite),
                &owned_value_path!(MESSAGE_KEY_KEY),
                Kind::bytes(),
                None,
            );

        vec![SourceOutput::new_maybe_logs(
            self.decoding.output_type(),
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

#[allow(clippy::too_many_arguments)]
async fn kafka_source(
    config: KafkaSourceConfig,
    consumer: StreamConsumer<KafkaSourceContext>,
    callback_rx: UnboundedReceiver<KafkaCallback>,
    decoder: Decoder,
    decompressor: Option<Decompressor>,
    out: SourceSender,
    shutdown: ShutdownSignal,
    eof: bool,
    log_namespace: LogNamespace,
) -> Result<(), crate::sources::SourceError> {
    let span = info_span!("kafka_source");
    let consumer = Arc::new(consumer);

    consumer
        .context()
        .consumer
        .set(Arc::downgrade(&consumer))
        .expect("Error setting up consumer context.");

    // EOF signal allowing the coordination task to tell the kafka client task when all partitions have reached EOF
    let (eof_tx, eof_rx) = eof.then(oneshot::channel::<()>).unzip();

    let topics: Vec<&str> = config.topics.iter().map(String::as_str).collect();
    if let Err(e) = consumer.subscribe(&topics).context(SubscribeSnafu) {
        error!("{e}");
        return Err(crate::sources::SourceError::from(e));
    }

    let coordination_task = {
        let span = span.clone();
        let consumer = Arc::clone(&consumer);
        let drain_timeout_ms = config
            .drain_timeout_ms
            .map_or(config.session_timeout_ms / 2, Duration::from_millis);
        let consumer_state = ConsumerStateInner::<Consuming>::new(
            config,
            decoder,
            decompressor,
            out,
            log_namespace,
            span,
        );
        crate::spawn_in_current_span(async move {
            coordinate_kafka_callbacks(
                consumer,
                callback_rx,
                consumer_state,
                drain_timeout_ms,
                eof_tx,
            )
            .await;
        })
    };

    let client_task = {
        let consumer = Arc::clone(&consumer);
        tokio::task::spawn_blocking(move || {
            let _enter = span.enter();
            drive_kafka_consumer(consumer, shutdown, eof_rx);
        })
    };

    _ = tokio::join!(client_task, coordination_task);
    consumer.context().commit_consumer_state();

    Ok(())
}

/// `ConsumerStateInner` implements a small struct/enum-based state machine.
///
/// With a `ConsumerStateInner`<Consuming>, the client is able to spawn new tasks
/// when partitions are assigned. When a shutdown signal is received, or
/// partitions are being revoked, the Consuming state is traded for a Draining
/// state (and associated drain deadline future) via the `begin_drain` method
///
/// A `ConsumerStateInner`<Draining> keeps track of partitions that are expected
/// to complete, and also owns the signal that, when dropped, indicates to the
/// client driver task that it is safe to proceed with the rebalance or shutdown.
/// When the drain deadline is reached, the remaining partition tasks are aborted,
/// but the state stays Draining until every one of them has actually ended.
/// Only then is Draining traded in for either a Consuming (after a revoke) or
/// Complete (in the case of shutdown) state, via the `finish_drain` method.
///
/// Waiting for aborted tasks matters: a partition task owns the rdkafka partition
/// queue. If the rebalance were allowed to continue while an aborted task was still
/// being dropped, the partition could be re-assigned and a new queue split off for it
/// before the old queue is gone. Both queues share one librdkafka queue, and dropping
/// the old one removes the wake-up callback the new one relies on, which silently
/// stops consumption of that partition (see vectordotdev/vector#22006).
///
/// A `ConsumerStateInner`<Complete> is the final state, reached after a shutdown
/// signal is received. This can not be traded for another state, and the
/// coordination task should exit when this state is reached.
struct ConsumerStateInner<S> {
    config: KafkaSourceConfig,
    decoder: Decoder,
    decompressor: Option<Decompressor>,
    out: SourceSender,
    log_namespace: LogNamespace,
    consumer_state: S,
}
struct Consuming {
    /// The source's tracing Span used to instrument metrics emitted by consumer tasks
    span: Span,
}
struct Draining {
    /// The rendezvous channel sender from the revoke or shutdown callback. Sending on this channel
    /// indicates to the kafka client task that one or more partitions have been drained, while
    /// closing this channel indicates that all expected partitions have drained, or the drain
    /// timeout has been reached.
    signal: SyncSender<()>,

    /// The set of topic-partition tasks that are required to complete during
    /// the draining phase, populated at the beginning of a rebalance or shutdown.
    /// Partitions that are being revoked, but not being actively consumed
    /// (e.g. due to the consumer task exiting early) should not be included.
    /// The draining phase is considered complete when this set is empty.
    expect_drain: HashSet<TopicPartition>,

    /// Whether the client is shutting down after draining. If set to true,
    /// the `finish_drain` method will return a Complete state, otherwise
    /// a Consuming state.
    shutdown: bool,

    /// Whether the drain deadline has already fired and the remaining partition
    /// tasks have been aborted. The drain then only waits for those tasks to end,
    /// which is not bounded: proceeding without them could re-introduce the stall.
    aborted: bool,

    /// The source's tracing Span used to instrument metrics emitted by consumer tasks
    span: Span,
}
type OptionDeadline = OptionFuture<Pin<Box<Sleep>>>;
enum ConsumerState {
    Consuming(ConsumerStateInner<Consuming>),
    Draining(ConsumerStateInner<Draining>),
    Complete,
}
impl Draining {
    fn new(signal: SyncSender<()>, shutdown: bool, span: Span) -> Self {
        Self {
            signal,
            shutdown,
            expect_drain: HashSet::new(),
            aborted: false,
            span,
        }
    }

    fn is_complete(&self) -> bool {
        self.expect_drain.is_empty()
    }
}

impl<C> ConsumerStateInner<C> {
    #[expect(
        clippy::unused_self,
        reason = "Consuming this state drops its resources as the consumer completes."
    )]
    fn complete(self, _deadline: OptionDeadline) -> (OptionDeadline, ConsumerState) {
        (None.into(), ConsumerState::Complete)
    }
}

impl ConsumerStateInner<Consuming> {
    const fn new(
        config: KafkaSourceConfig,
        decoder: Decoder,
        decompressor: Option<Decompressor>,
        out: SourceSender,
        log_namespace: LogNamespace,
        span: Span,
    ) -> Self {
        Self {
            config,
            decoder,
            decompressor,
            out,
            log_namespace,
            consumer_state: Consuming { span },
        }
    }

    /// Spawn a task on the provided `JoinSet` to consume the kafka `StreamPartitionQueue`, and handle
    /// acknowledgements for the messages consumed Returns a channel sender that can be used to
    /// signal that the consumer should stop and drain pending acknowledgements, and an `AbortHandle`
    /// that can be used to forcefully end the task.
    fn consume_partition(
        &self,
        join_set: &mut JoinSet<(TopicPartition, PartitionConsumerStatus)>,
        tp: TopicPartition,
        consumer: Arc<StreamConsumer<KafkaSourceContext>>,
        p: StreamPartitionQueue<KafkaSourceContext>,
        acknowledgements: bool,
        exit_eof: bool,
    ) -> (oneshot::Sender<()>, tokio::task::AbortHandle) {
        let keys = self.config.keys();
        let decoder = self.decoder.clone();
        let decompressor = self.decompressor.clone();
        let log_namespace = self.log_namespace;
        let mut out = self.out.clone();

        let (end_tx, mut end_signal) = oneshot::channel::<()>();

        let handle = join_set.spawn(async move {
            let mut messages = p.stream();
            let (finalizer, mut ack_stream) = OrderedFinalizer::<FinalizerEntry>::new(None);

            // finalizer is the entry point for new pending acknowledgements;
            // when it is dropped, no new messages will be consumed, and the
            // task will end when it reaches the end of ack_stream
            let mut finalizer = Some(finalizer);

            let mut status = PartitionConsumerStatus::NormalExit;
            #[cfg(all(test, feature = "kafka-integration-tests"))]
            let mut first_send = Some(&consumer.context().test_progress);

            loop {
                tokio::select!(
                    // Make sure to handle the acknowledgement stream before new messages to prevent
                    // unbounded memory growth caused by those acks being handled slower than
                    // incoming messages when the load is high.
                    biased;

                    // is_some() checks prevent polling end_signal after it completes
                    _ = &mut end_signal, if finalizer.is_some() => {
                        finalizer.take();
                    },

                    ack = ack_stream.next() => match ack {
                        Some((status, entry)) => {
                            if status == BatchStatus::Delivered
                                && let Err(error) =  consumer.store_offset(&entry.topic, entry.partition, entry.offset) {
                                    emit(KafkaOffsetUpdateError { error });
                                }
                        }
                        None if finalizer.is_none() => {
                            debug!("Acknowledgement stream complete for partition {}:{}.", &tp.0, tp.1);
                            break
                        }
                        None => {
                            debug!("Acknowledgement stream empty for {}:{}", &tp.0, tp.1);
                        }
                    },

                    message = messages.next(), if finalizer.is_some() => match message {
                        None => unreachable!("MessageStream never calls Ready(None)"),
                        Some(Err(error)) => match error {
                            rdkafka::error::KafkaError::PartitionEOF(partition) if exit_eof => {
                                debug!("EOF for partition {partition}.");
                                status = PartitionConsumerStatus::PartitionEOF;
                                finalizer.take();
                            },
                            _ => emit(KafkaReadError { error }),
                        },
                        Some(Ok(msg)) => {
                            emit(KafkaBytesReceived {
                                byte_size: msg.payload_len(),
                                protocol: "tcp",
                                topic: msg.topic(),
                                partition: msg.partition(),
                            });
                            parse_message(
                                msg, decoder.clone(), decompressor.as_ref(), &keys, &mut out,
                                acknowledgements, &finalizer, log_namespace,
                                #[cfg(all(test, feature = "kafka-integration-tests"))]
                                &mut first_send,
                            ).await;
                        }
                    },
                );
            }
            (tp, status)
        }.instrument(self.consumer_state.span.clone()));
        (end_tx, handle)
    }

    /// Consume self, and return a "Draining" `ConsumerState`, along with a Future
    /// representing a drain deadline, based on `max_drain_ms`
    fn begin_drain(
        self,
        max_drain_ms: Duration,
        sig: SyncSender<()>,
        shutdown: bool,
    ) -> (OptionDeadline, ConsumerStateInner<Draining>) {
        let deadline = Box::pin(tokio::time::sleep(max_drain_ms));

        let draining = ConsumerStateInner {
            config: self.config,
            decoder: self.decoder,
            decompressor: self.decompressor,
            out: self.out,
            log_namespace: self.log_namespace,
            consumer_state: Draining::new(sig, shutdown, self.consumer_state.span),
        };

        (Some(deadline).into(), draining)
    }

    const fn keep_consuming(self, deadline: OptionDeadline) -> (OptionDeadline, ConsumerState) {
        (deadline, ConsumerState::Consuming(self))
    }
}

impl ConsumerStateInner<Draining> {
    /// Mark the given `TopicPartition` as being revoked, adding it to the set of
    /// partitions expected to drain
    fn revoke_partition(&mut self, tp: TopicPartition, end_signal: oneshot::Sender<()>) {
        // Note that if this send() returns Err, it means the task has already
        // ended, but the completion has not been processed yet (otherwise we wouldn't have access to the end_signal),
        // so we should still add it to the "expect to drain" set
        _ = end_signal.send(());
        self.consumer_state.expect_drain.insert(tp);
    }

    /// Add the given `TopicPartition` to the set of known "drained" partitions,
    /// i.e. the consumer has drained the acknowledgement channel, or its task was
    /// aborted and has ended. For a drained partition a signal is sent on the signal
    /// channel, indicating to the client that offsets may be committed. Once tasks have
    /// been aborted no signal is sent anymore: each signal costs the client a synchronous
    /// commit while the rebalance callback is blocked, and the client commits once more
    /// after the drain anyway (in `pre_rebalance` after a revoke, and at the end of
    /// `kafka_source` on shutdown), which covers any offsets stored by these tasks.
    fn partition_drained(&mut self, tp: &TopicPartition) {
        if !self.consumer_state.aborted {
            // This send() will only return Err if the receiver has already been disconnected (i.e. the
            // kafka client task is no longer running)
            _ = self.consumer_state.signal.send(());
        }
        self.consumer_state.expect_drain.remove(tp);
    }

    /// Return true if all expected partitions have drained
    fn is_drain_complete(&self) -> bool {
        self.consumer_state.is_complete()
    }

    /// Finish partition drain mode. Consumes self and the drain deadline
    /// future, and returns a "Consuming" or "Complete" `ConsumerState`
    fn finish_drain(self, deadline: OptionDeadline) -> (OptionDeadline, ConsumerState) {
        if self.consumer_state.shutdown {
            self.complete(deadline)
        } else {
            (
                None.into(),
                ConsumerState::Consuming(ConsumerStateInner {
                    config: self.config,
                    decoder: self.decoder,
                    decompressor: self.decompressor,
                    out: self.out,
                    log_namespace: self.log_namespace,
                    consumer_state: Consuming {
                        span: self.consumer_state.span,
                    },
                }),
            )
        }
    }

    const fn keep_draining(self, deadline: OptionDeadline) -> (OptionDeadline, ConsumerState) {
        (deadline, ConsumerState::Draining(self))
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
async fn coordinate_kafka_callbacks(
    consumer: Arc<StreamConsumer<KafkaSourceContext>>,
    mut callbacks: UnboundedReceiver<KafkaCallback>,
    consumer_state: ConsumerStateInner<Consuming>,
    max_drain_ms: Duration,
    mut eof: Option<oneshot::Sender<()>>,
) {
    let mut drain_deadline: OptionFuture<_> = None.into();
    let mut consumer_state = ConsumerState::Consuming(consumer_state);

    // A oneshot channel is used for each consumed partition, so that we can
    // signal to that task to stop consuming, drain pending acks, and exit
    let mut end_signals: HashMap<TopicPartition, oneshot::Sender<()>> = HashMap::new();

    // The set of consumer tasks, each consuming a specific partition. The task
    // is both consuming the messages (passing them to the output stream) _and_
    // processing the corresponding acknowledgement stream. A consumer task
    // should completely drain its acknowledgement stream after receiving an end signal
    let mut partition_consumers: JoinSet<(TopicPartition, PartitionConsumerStatus)> =
        JoinSet::default();

    // Handles that will let us end any consumer task that exceeds a drain deadline
    let mut abort_handles: HashMap<TopicPartition, tokio::task::AbortHandle> = HashMap::new();

    // Maps a consumer task id back to its partition, so that a task that ended without
    // returning a value (aborted or panicked) can still be accounted for.
    let mut task_partitions: HashMap<tokio::task::Id, TopicPartition> = HashMap::new();

    let exit_eof = eof.is_some();

    while let ConsumerState::Consuming(_) | ConsumerState::Draining(_) = consumer_state {
        tokio::select! {
            Some(result) = partition_consumers.join_next_with_id(), if !partition_consumers.is_empty() => {
                #[cfg(all(test, feature = "kafka-integration-tests"))]
                let cancelled = result.as_ref().is_err_and(tokio::task::JoinError::is_cancelled);
                let (task_id, finished_partition, status) = match result {
                    Ok((task_id, (tp, status))) => (task_id, tp, status),
                    Err(join_error) => {
                        if let Some(tp) = task_partitions.get(&join_error.id()) {
                            if join_error.is_cancelled() {
                                debug!(message = "Partition consumer task was aborted.", topic = %tp.0, partition = tp.1);
                            } else {
                                error!(
                                    message = "Partition consumer task ended unexpectedly.",
                                    topic = %tp.0,
                                    partition = tp.1,
                                    error = %join_error,
                                );
                            }
                            (join_error.id(), tp.clone(), PartitionConsumerStatus::NormalExit)
                        } else {
                            error!(message = "Unknown partition consumer task ended.", error = %join_error);
                            continue;
                        }
                    },
                };
                debug!("Partition consumer finished for {}:{}", &finished_partition.0, finished_partition.1);
                task_partitions.remove(&task_id);
                #[cfg(all(test, feature = "kafka-integration-tests"))]
                consumer.context().test_progress.send_modify(|progress| {
                    progress.assigned_tasks.remove(&task_id);
                    progress.sending_tasks.remove(&task_id);
                    progress.abort_count += usize::from(cancelled);
                });
                // Only clean up the handles if they belong to this task and not to a newer
                // consumer task for the same partition. If this task ended on its own, the
                // end_signal for it will still be in here.
                if abort_handles.get(&finished_partition).is_some_and(|handle| handle.id() == task_id) {
                    abort_handles.remove(&finished_partition);
                    end_signals.remove(&finished_partition);
                }

                (drain_deadline, consumer_state) = match consumer_state {
                    ConsumerState::Complete => unreachable!("Partition consumer finished after completion."),
                    ConsumerState::Draining(mut state) => {
                        state.partition_drained(&finished_partition);

                        if state.is_drain_complete() {
                            debug!("All expected partitions have drained.");
                            state.finish_drain(drain_deadline)
                        } else {
                            state.keep_draining(drain_deadline)
                        }
                    },
                    ConsumerState::Consuming(state) => {
                        // If we are here, it is likely because the consumer
                        // tasks are set up to exit upon reaching the end of the
                        // partition.
                        if !exit_eof {
                            debug!("Partition consumer task finished, while not in draining mode.");
                        }
                        state.keep_consuming(drain_deadline)
                    },
                };

                // PartitionConsumerStatus differentiates between a task that exited after
                // being signaled to end, and one that reached the end of its partition and
                // was configured to exit. After the last such task ends, we signal the kafka
                // driver task to shut down the main consumer too. Note this is only used in tests.
                if exit_eof && status == PartitionConsumerStatus::PartitionEOF && partition_consumers.is_empty() {
                    debug!("All partitions have exited or reached EOF.");
                    let _ = eof.take().map(|e| e.send(()));
                }
            },
            Some(callback) = callbacks.recv() => match callback {
                KafkaCallback::PartitionsAssigned(mut assigned_partitions, done) => match consumer_state {
                    ConsumerState::Complete => unreachable!("Partition assignment received after completion."),
                    ConsumerState::Draining(_) => error!("Partition assignment received while draining revoked partitions, maybe an invalid assignment."),
                    ConsumerState::Consuming(ref consumer_state) => {
                        let acks = consumer.context().acknowledgements;
                        for tp in assigned_partitions.drain(0..) {
                            let topic = tp.0.as_str();
                            let partition = tp.1;
                            match consumer.split_partition_queue(topic, partition) { Some(pq) => {
                                debug!("Consuming partition {}:{}.", &tp.0, tp.1);
                                let (end_tx, handle) = consumer_state.consume_partition(&mut partition_consumers, tp.clone(), Arc::clone(&consumer), pq, acks, exit_eof);
                                task_partitions.insert(handle.id(), tp.clone());
                                abort_handles.insert(tp.clone(), handle);
                                end_signals.insert(tp, end_tx);
                            } _ => {
                                warn!("Failed to get queue for assigned partition {}:{}.", &tp.0, tp.1);
                            }}
                        }
                        #[cfg(all(test, feature = "kafka-integration-tests"))]
                        consumer.context().report_test_assignment(&end_signals, &abort_handles);
                        // ensure this is retained until all individual queues are set up
                        drop(done);
                    }
                },
                KafkaCallback::PartitionsRevoked(mut revoked_partitions, drain) => (drain_deadline, consumer_state) = match consumer_state {
                    ConsumerState::Complete => unreachable!("Partitions revoked after completion."),
                    ConsumerState::Draining(d) => {
                        // NB: This would only happen if the task driving the kafka client (i.e. rebalance handlers)
                        // is not handling shutdown signals, and a revoke happens during a shutdown drain; otherwise
                        // this is unreachable code.
                        warn!("Kafka client is already draining revoked partitions.");
                        d.keep_draining(drain_deadline)
                    },
                    ConsumerState::Consuming(state) => {
                        let (deadline, mut state) = state.begin_drain(max_drain_ms, drain, false);

                        for tp in revoked_partitions.drain(0..) {
                            match end_signals.remove(&tp) { Some(end) => {
                                debug!("Revoking partition {}:{}", &tp.0, tp.1);
                                state.revoke_partition(tp, end);
                            } _ => {
                                debug!("Consumer task for partition {}:{} already finished.", &tp.0, tp.1);
                            }}
                        }

                        #[cfg(all(test, feature = "kafka-integration-tests"))]
                        consumer.context().report_test_assignment(&end_signals, &abort_handles);
                        state.keep_draining(deadline)
                    }
                },
                KafkaCallback::ShuttingDown(drain) => (drain_deadline, consumer_state) = match consumer_state {
                    ConsumerState::Complete => unreachable!("Shutdown received after completion."),
                    // Shutting down is just like a full assignment revoke, but we also close the
                    // callback channels, since we don't expect additional assignments or rebalances
                    ConsumerState::Draining(state) => {
                        // NB: This would only happen if the task driving the kafka client is
                        // not handling shutdown signals; otherwise this is unreachable code
                        error!("Kafka client handled a shutdown signal while a rebalance was in progress.");
                        callbacks.close();
                        state.keep_draining(drain_deadline)
                    },
                    ConsumerState::Consuming(state) => {
                        callbacks.close();
                        let (deadline, mut state) = state.begin_drain(max_drain_ms, drain, true);
                        if let Ok(tpl) = consumer.assignment() {
                            tpl.elements()
                                .iter()
                                .for_each(|el| {

                                let tp: TopicPartition = (el.topic().into(), el.partition());
                                match end_signals.remove(&tp) { Some(end) => {
                                    debug!("Shutting down and revoking partition {}:{}", &tp.0, tp.1);
                                    state.revoke_partition(tp, end);
                                } _ => {
                                    debug!("Consumer task for partition {}:{} already finished.", &tp.0, tp.1);
                                }}
                            });
                        }
                        // If shutdown was initiated by partition EOF mode, the drain phase
                        // will already be complete and would time out if not accounted for here
                        if state.is_drain_complete() {
                            state.finish_drain(deadline)
                        } else {
                            state.keep_draining(deadline)
                        }
                    }
                },
            },

            Some(()) = &mut drain_deadline => (drain_deadline, consumer_state) = match consumer_state {
                ConsumerState::Complete => unreachable!("Drain deadline received after completion."),
                ConsumerState::Consuming(state) => {
                    warn!("A drain deadline fired outside of draining mode.");
                    state.keep_consuming(None.into())
                },
                ConsumerState::Draining(mut draining) if !draining.consumer_state.aborted => {
                    debug!("Acknowledgement drain deadline reached. Aborting consumer tasks for revoked partitions.");
                    // Abort the tasks that did not drain in time. They are still expected to
                    // finish: the JoinSet reports each aborted task once its future (and the
                    // partition queue it owns) has actually been dropped, and only then may the
                    // rebalance or shutdown proceed. Every partition still expected to drain has a
                    // task that has not been reaped yet, so its abort handle must be present.
                    draining.consumer_state.expect_drain.retain(|tp| {
                        if let Some(handle) = abort_handles.get(tp) {
                            handle.abort();
                            true
                        } else {
                            error!(message = "Partition expected to drain has no consumer task.", topic = %tp.0, partition = tp.1);
                            false
                        }
                    });
                    draining.consumer_state.aborted = true;
                    if draining.is_drain_complete() {
                        draining.finish_drain(None.into())
                    } else {
                        // Aborted tasks end at their next await point, so this should be quick.
                        // The timer is only re-armed to make an unexpectedly long wait visible.
                        draining.keep_draining(Some(Box::pin(tokio::time::sleep(max_drain_ms))).into())
                    }
                }
                ConsumerState::Draining(draining) => {
                    // Continuing without the aborted tasks would re-open the race this drain
                    // protects against, so keep waiting for them and make the delay visible.
                    warn!(
                        message = "Still waiting for aborted partition consumer tasks to end.",
                        partitions = ?draining.consumer_state.expect_drain,
                    );
                    draining.keep_draining(Some(Box::pin(tokio::time::sleep(max_drain_ms))).into())
                }
            },
        }
    }
}

fn drive_kafka_consumer(
    consumer: Arc<StreamConsumer<KafkaSourceContext>>,
    mut shutdown: ShutdownSignal,
    eof: Option<oneshot::Receiver<()>>,
) {
    Handle::current().block_on(async move {
        let mut eof: OptionFuture<_> = eof.into();
        let mut stream = consumer.stream();
        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    consumer.context().shutdown();
                    break
                },

                Some(_) = &mut eof => {
                    consumer.context().shutdown();
                    break
                },

                // NB: messages are not received on this thread, however we poll
                // the consumer to serve client callbacks, such as rebalance notifications
                message = stream.next() => match message {
                    None => unreachable!("MessageStream never returns Ready(None)"),
                    Some(Err(error)) => emit(KafkaReadError { error }),
                    Some(Ok(_msg)) => {
                        unreachable!("Messages are consumed in dedicated tasks for each partition.")
                    }
                },
            }
        }
    });
}

#[allow(
    clippy::ref_option,
    reason = "Keep optional batch notifiers consistent with the event finalization API. https://github.com/vectordotdev/vector/issues/23659"
)]
#[allow(clippy::too_many_arguments)]
async fn parse_message(
    msg: BorrowedMessage<'_>,
    decoder: Decoder,
    decompressor: Option<&Decompressor>,
    keys: &'_ Keys,
    out: &mut SourceSender,
    acknowledgements: bool,
    finalizer: &Option<OrderedFinalizer<FinalizerEntry>>,
    log_namespace: LogNamespace,
    #[cfg(all(test, feature = "kafka-integration-tests"))] first_send: &mut Option<
        &watch::Sender<ConsumerProgress>,
    >,
) {
    if let Some((count, stream)) = parse_stream(&msg, decoder, decompressor, keys, log_namespace) {
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let mut stream = stream.map(|event| {
            #[cfg(all(test, feature = "kafka-integration-tests"))]
            if let Some(progress) = first_send.take() {
                progress.send_if_modified(|state| state.sending_tasks.insert(tokio::task::id()));
            }
            // All acknowledgements flow through the normal Finalizer stream so
            // that they can be handled in one place, but are only tied to the
            // batch when acknowledgements are enabled
            if acknowledgements {
                event.with_batch_notifier(&batch)
            } else {
                event
            }
        });
        if out.send_event_stream(&mut stream).await.is_err() {
            emit(StreamClosedError { count });
        } else {
            // Drop stream to avoid borrowing `msg`: "[...] borrow might be used
            // here, when `stream` is dropped and runs the destructor [...]".
            drop(stream);
            if let Some(f) = finalizer.as_ref() {
                f.add(msg.into(), receiver);
            }
        }
    }
}

// Turn the received message into a stream of parsed events.
fn parse_stream<'a>(
    msg: &BorrowedMessage<'a>,
    decoder: Decoder,
    decompressor: Option<&Decompressor>,
    keys: &'a Keys,
    log_namespace: LogNamespace,
) -> Option<(usize, impl Stream<Item = Event> + 'a + use<'a>)> {
    let payload = msg.payload()?; // skip messages with empty payload

    let rmsg = ReceivedMessage::from(msg);

    let payload = match decompressor {
        Some(decompressor) => match decompressor.decompress(payload) {
            Ok(decompressed) => Bytes::from(decompressed),
            Err(error) => {
                emit(KafkaPayloadDecompressionError {
                    error: &error,
                    topic: msg.topic(),
                    partition: msg.partition(),
                    offset: msg.offset(),
                });
                // Skip messages that cannot be decompressed, but still return an (empty) stream to commit the offset.
                // Decompression failures are generally deterministic, so redelivery doesn't help.
                return Some((0, futures::stream::empty().boxed()));
            }
        },
        None => Bytes::copy_from_slice(payload),
    };

    let payload_len = payload.len();
    let payload = Cursor::new(payload);

    let mut stream = DecoderFramedRead::with_capacity(payload, decoder, payload_len);
    let (count, _) = stream.size_hint();
    let stream = stream! {
        while let Some(result) = stream.next().await {
            match result {
                Ok((events, _byte_size)) => {
                    emit(KafkaEventsReceived {
                        count: events.len(),
                        byte_size: events.estimated_json_encoded_size_of(),
                        topic: &rmsg.topic,
                        partition: rmsg.partition,
                    });
                    for mut event in events {
                        rmsg.apply(keys, &mut event, log_namespace);
                        yield event;
                    }
                },
                Err(error) => {
                    // Error is logged by `codecs::Decoder`, no further handling
                    // is needed here.
                    if !error.can_continue() {
                        break;
                    }
                }
            }
        }
    }
    .boxed();
    Some((count, stream))
}

#[derive(Clone, Debug)]
struct Keys {
    timestamp: Option<OwnedValuePath>,
    key_field: Option<OwnedValuePath>,
    topic: Option<OwnedValuePath>,
    partition: Option<OwnedValuePath>,
    offset: Option<OwnedValuePath>,
    headers: Option<OwnedValuePath>,
}

impl Keys {
    fn from(schema: &LogSchema, config: &KafkaSourceConfig) -> Self {
        Self {
            timestamp: schema.timestamp_key().cloned(),
            key_field: config.key_field.path.clone(),
            topic: config.topic_key.path.clone(),
            partition: config.partition_key.path.clone(),
            offset: config.offset_key.path.clone(),
            headers: config.headers_key.path.clone(),
        }
    }
}

struct ReceivedMessage {
    timestamp: Option<DateTime<Utc>>,
    key: Value,
    headers: ObjectMap,
    topic: String,
    partition: i32,
    offset: i64,
}

impl ReceivedMessage {
    fn from(msg: &BorrowedMessage<'_>) -> Self {
        // Extract timestamp from kafka message
        let timestamp = msg
            .timestamp()
            .to_millis()
            .and_then(|millis| Utc.timestamp_millis_opt(millis).latest());

        let key = msg
            .key()
            .map_or(Value::Null, |key| Value::from(Bytes::from(key.to_owned())));

        let mut headers_map = ObjectMap::new();
        if let Some(headers) = msg.headers() {
            for header in headers.iter() {
                if let Some(value) = header.value {
                    headers_map.insert(
                        header.key.into(),
                        Value::from(Bytes::from(value.to_owned())),
                    );
                }
            }
        }

        Self {
            timestamp,
            key,
            headers: headers_map,
            topic: msg.topic().to_string(),
            partition: msg.partition(),
            offset: msg.offset(),
        }
    }

    fn apply(&self, keys: &Keys, event: &mut Event, log_namespace: LogNamespace) {
        if let Event::Log(log) = event {
            match log_namespace {
                LogNamespace::Vector => {
                    // We'll only use this function in Vector namespaces because we don't want
                    // "timestamp" to be set automatically in legacy namespaces. In legacy
                    // namespaces, the "timestamp" field corresponds to the Kafka message, not the
                    // timestamp when the event was processed.
                    log_namespace.insert_standard_vector_source_metadata(
                        log,
                        KafkaSourceConfig::NAME,
                        Utc::now(),
                    );
                }
                LogNamespace::Legacy => {
                    if let Some(source_type_key) = log_schema().source_type_key_target_path() {
                        log.insert(source_type_key, KafkaSourceConfig::NAME);
                    }
                }
            }

            log_namespace.insert_source_metadata(
                KafkaSourceConfig::NAME,
                log,
                keys.key_field.as_ref().map(LegacyKey::Overwrite),
                path!(MESSAGE_KEY_KEY),
                self.key.clone(),
            );

            log_namespace.insert_source_metadata(
                KafkaSourceConfig::NAME,
                log,
                keys.timestamp.as_ref().map(LegacyKey::Overwrite),
                path!(TIMESTAMP_KEY),
                self.timestamp,
            );

            log_namespace.insert_source_metadata(
                KafkaSourceConfig::NAME,
                log,
                keys.topic.as_ref().map(LegacyKey::Overwrite),
                path!(TOPIC_KEY),
                self.topic.clone(),
            );

            log_namespace.insert_source_metadata(
                KafkaSourceConfig::NAME,
                log,
                keys.partition.as_ref().map(LegacyKey::Overwrite),
                path!(PARTITION_KEY),
                self.partition,
            );

            log_namespace.insert_source_metadata(
                KafkaSourceConfig::NAME,
                log,
                keys.offset.as_ref().map(LegacyKey::Overwrite),
                path!(OFFSET_KEY),
                self.offset,
            );

            log_namespace.insert_source_metadata(
                KafkaSourceConfig::NAME,
                log,
                keys.headers.as_ref().map(LegacyKey::Overwrite),
                path!(HEADERS_KEY),
                self.headers.clone(),
            );
        }
    }
}

#[derive(Debug, Eq, PartialEq, Hash)]
struct FinalizerEntry {
    topic: String,
    partition: i32,
    offset: i64,
}

impl<'a> From<BorrowedMessage<'a>> for FinalizerEntry {
    fn from(msg: BorrowedMessage<'a>) -> Self {
        Self {
            topic: msg.topic().into(),
            partition: msg.partition(),
            offset: msg.offset(),
        }
    }
}

fn create_consumer(
    config: &KafkaSourceConfig,
    acknowledgements: bool,
    oauth_token_provider: Option<Arc<dyn kafka::OAuthTokenProvider>>,
) -> crate::Result<(
    StreamConsumer<KafkaSourceContext>,
    UnboundedReceiver<KafkaCallback>,
)> {
    let mut client_config = ClientConfig::new();
    client_config
        .set("group.id", &config.group_id)
        .set("bootstrap.servers", &config.bootstrap_servers)
        .set("auto.offset.reset", &config.auto_offset_reset)
        .set(
            "session.timeout.ms",
            config.session_timeout_ms.as_millis().to_string(),
        )
        .set(
            "socket.timeout.ms",
            config.socket_timeout_ms.as_millis().to_string(),
        )
        .set(
            "fetch.wait.max.ms",
            config.fetch_wait_max_ms.as_millis().to_string(),
        )
        .set("enable.partition.eof", "false")
        .set("enable.auto.commit", "true")
        .set(
            "auto.commit.interval.ms",
            config.commit_interval_ms.as_millis().to_string(),
        )
        .set("enable.auto.offset.store", "false")
        .set("statistics.interval.ms", "1000")
        .set("client.id", "vector");

    config.auth.apply(&mut client_config)?;

    if let Some(librdkafka_options) = &config.librdkafka_options {
        for (key, value) in librdkafka_options {
            client_config.set(key.as_str(), value.as_str());
        }
    }

    if oauth_token_provider.is_some() {
        check_oauth_token_provider_config(&client_config)?;
    }

    let (callbacks, callback_rx) = mpsc::unbounded_channel();
    let consumer = client_config
        .create_with_context::<_, StreamConsumer<_>>(KafkaSourceContext::new(
            config.metrics.topic_lag_metric,
            acknowledgements,
            callbacks,
            Span::current(),
            oauth_token_provider,
        ))
        .context(CreateSnafu)?;

    Ok((consumer, callback_rx))
}

/// Checks that librdkafka gets every SASL/OAUTHBEARER token of a client with `client_config` from
/// the token provider, instead of making a token itself or not using SASL/OAUTHBEARER.
fn check_oauth_token_provider_config(client_config: &ClientConfig) -> Result<(), BuildError> {
    // librdkafka ignores leading white space and case in enum values.
    let is_one_of = |key: &str, values: &[&str]| {
        let option = client_config.get(key).unwrap_or_default().trim_start();
        values
            .iter()
            .any(|value| option.eq_ignore_ascii_case(value))
    };
    snafu::ensure!(
        is_one_of("security.protocol", &["sasl_ssl", "sasl_plaintext"]),
        InvalidOAuthTokenProviderConfigSnafu {
            reason: "`security.protocol` must be `sasl_ssl` or `sasl_plaintext`"
        }
    );
    // librdkafka removes leading C `isspace` characters from string options, and then matches the
    // mechanism name exactly. `sasl.mechanism` is an alias of `sasl.mechanisms`, and librdkafka
    // gets the options in no fixed order, so check both.
    let mechanisms = ["sasl.mechanism", "sasl.mechanisms"].map(|key| client_config.get(key));
    snafu::ensure!(
        mechanisms.iter().any(Option::is_some)
            && mechanisms.iter().flatten().all(|mechanism| {
                mechanism.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
                    == "OAUTHBEARER"
            }),
        InvalidOAuthTokenProviderConfigSnafu {
            reason: "the SASL mechanism must be `OAUTHBEARER`"
        }
    );
    snafu::ensure!(
        !is_one_of("sasl.oauthbearer.method", &["oidc"]),
        InvalidOAuthTokenProviderConfigSnafu {
            reason: "with `sasl.oauthbearer.method=oidc`, librdkafka gets its own tokens"
        }
    );
    // librdkafka reads `true`, `t`, and `1` as true.
    snafu::ensure!(
        !is_one_of("enable.sasl.oauthbearer.unsecure.jwt", &["true", "t", "1"]),
        InvalidOAuthTokenProviderConfigSnafu {
            reason: "with `enable.sasl.oauthbearer.unsecure.jwt`, librdkafka makes the first \
                     token itself, without a signature"
        }
    );
    // This hidden librdkafka option sends token requests to a separate SASL queue, and
    // rust-rdkafka never polls that queue.
    snafu::ensure!(
        !is_one_of("enable_sasl_queue", &["true", "t", "1"]),
        InvalidOAuthTokenProviderConfigSnafu {
            reason: "with `enable_sasl_queue`, token requests go to a queue that the source does \
                     not poll"
        }
    );
    Ok(())
}

type TopicPartition = (String, i32);

/// Status returned by partition consumer tasks, allowing the coordination task
/// to differentiate between a consumer exiting normally (after receiving an end
/// signal) and exiting when it reaches the end of a partition
#[derive(PartialEq)]
enum PartitionConsumerStatus {
    NormalExit,
    PartitionEOF,
}

enum KafkaCallback {
    PartitionsAssigned(Vec<TopicPartition>, SyncSender<()>),
    PartitionsRevoked(Vec<TopicPartition>, SyncSender<()>),
    ShuttingDown(SyncSender<()>),
}

#[cfg(all(test, feature = "kafka-integration-tests"))]
#[derive(Debug, Default)]
struct ConsumerProgress {
    abort_count: usize,
    assigned_tasks: HashSet<tokio::task::Id>,
    sending_tasks: HashSet<tokio::task::Id>,
}

struct KafkaSourceContext {
    acknowledgements: bool,
    stats: kafka::KafkaStatisticsContext,

    #[cfg(all(test, feature = "kafka-integration-tests"))]
    test_progress: watch::Sender<ConsumerProgress>,

    /// A callback channel used to coordinate between the main consumer task and the acknowledgement task
    callbacks: UnboundedSender<KafkaCallback>,

    /// A weak reference to the consumer, so that we can commit offsets during a rebalance operation
    consumer: OnceLock<Weak<StreamConsumer<KafkaSourceContext>>>,
}

impl KafkaSourceContext {
    fn new(
        expose_lag_metrics: bool,
        acknowledgements: bool,
        callbacks: UnboundedSender<KafkaCallback>,
        span: Span,
        oauth_token_provider: Option<Arc<dyn kafka::OAuthTokenProvider>>,
    ) -> Self {
        Self {
            stats: kafka::KafkaStatisticsContext {
                expose_lag_metrics,
                span,
                oauth_token_provider,
            },
            acknowledgements,
            #[cfg(all(test, feature = "kafka-integration-tests"))]
            test_progress: watch::channel(ConsumerProgress::default()).0,
            consumer: OnceLock::default(),
            callbacks,
        }
    }

    #[cfg(all(test, feature = "kafka-integration-tests"))]
    fn report_test_assignment(
        &self,
        end_signals: &HashMap<TopicPartition, oneshot::Sender<()>>,
        abort_handles: &HashMap<TopicPartition, tokio::task::AbortHandle>,
    ) {
        self.test_progress.send_modify(|progress| {
            progress.assigned_tasks = end_signals
                .keys()
                .filter_map(|tp| abort_handles.get(tp))
                .map(tokio::task::AbortHandle::id)
                .collect();
        });
    }

    fn shutdown(&self) {
        let (send, rendezvous) = sync_channel(0);
        if self
            .callbacks
            .send(KafkaCallback::ShuttingDown(send))
            .is_ok()
        {
            while rendezvous.recv().is_ok() {
                self.commit_consumer_state();
            }
        }
    }

    /// Emit a `PartitionsAssigned` callback with the topic-partitions to be consumed,
    /// and block until confirmation is received that a stream and consumer for
    /// each topic-partition has been set up. This function blocks until the
    /// rendezvous channel sender is dropped by the callback handler.
    fn consume_partitions(&self, tpl: &TopicPartitionList) {
        let (send, rendezvous) = sync_channel(0);
        self.callbacks
            .send(KafkaCallback::PartitionsAssigned(
                tpl.elements()
                    .iter()
                    .map(|tp| (tp.topic().into(), tp.partition()))
                    .collect(),
                send,
            ))
            .ok();

        while rendezvous.recv().is_ok() {
            // no-op: wait for partition assignment handler to complete
        }
    }

    /// Emit a `PartitionsRevoked` callback and block until confirmation is
    /// received that acknowledgements have been processed for each of them.
    /// The rendezvous channel used in the callback can send multiple times to
    /// signal individual partitions completing. This function blocks until the
    /// sender is dropped by the callback handler.
    fn revoke_partitions(&self, tpl: &TopicPartitionList) {
        let (send, rendezvous) = sync_channel(0);
        self.callbacks
            .send(KafkaCallback::PartitionsRevoked(
                tpl.elements()
                    .iter()
                    .map(|tp| (tp.topic().into(), tp.partition()))
                    .collect(),
                send,
            ))
            .ok();

        while rendezvous.recv().is_ok() {
            self.commit_consumer_state();
        }
    }

    fn commit_consumer_state(&self) {
        if let Some(consumer) = self
            .consumer
            .get()
            .expect("Consumer reference was not initialized.")
            .upgrade()
        {
            match consumer.commit_consumer_state(CommitMode::Sync) {
                Ok(()) | Err(KafkaError::ConsumerCommit(RDKafkaErrorCode::NoOffset)) => {
                    /* Success, or nothing to do - yay \0/ */
                }
                Err(error) => emit(KafkaOffsetUpdateError { error }),
            }
        }
    }
}

impl ClientContext for KafkaSourceContext {
    // librdkafka sends SASL/OAUTHBEARER token requests to the context only when it does not use its
    // built-in OIDC support. With `sasl.oauthbearer.method=oidc`, `rd_kafka_sasl_oauthbearer_init`
    // marks the refresh as internal (`RD_KAFKA_OP_F_FORCE_CB`), so librdkafka refreshes tokens on
    // its own background thread and never calls `generate_oauth_token`. With
    // `enable.sasl.oauthbearer.unsecure.jwt`, librdkafka makes the first token itself, and its
    // refresh requests get an error without a provider (with the constant off, rust-rdkafka drops
    // them). The sink context keeps the default `false`.
    const ENABLE_REFRESH_OAUTH_TOKEN: bool = true;

    fn stats(&self, statistics: Statistics) {
        self.stats.stats(statistics);
    }

    fn generate_oauth_token(
        &self,
        oauthbearer_config: Option<&str>,
    ) -> Result<kafka::OAuthToken, Box<dyn std::error::Error>> {
        self.stats.generate_oauth_token(oauthbearer_config)
    }
}

impl ConsumerContext for KafkaSourceContext {
    fn pre_rebalance(&self, _base_consumer: &BaseConsumer<Self>, rebalance: &Rebalance) {
        match rebalance {
            Rebalance::Assign(tpl) => self.consume_partitions(tpl),

            Rebalance::Revoke(tpl) => {
                self.revoke_partitions(tpl);
                self.commit_consumer_state();
            }

            Rebalance::Error(message) => {
                error!("Error during Kafka consumer group rebalance: {message}.");
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::{sync::Mutex, time::Instant};

    use vector_lib::{lookup::OwnedTargetPath, schema::Definition};

    use super::*;

    pub(super) fn kafka_host() -> String {
        std::env::var("KAFKA_HOST").unwrap_or_else(|_| "localhost".into())
    }
    fn kafka_port() -> u16 {
        let port = std::env::var("KAFKA_PORT").unwrap_or_else(|_| "9091".into());
        port.parse().expect("Invalid port number")
    }

    pub(super) fn kafka_address() -> String {
        format!("{}:{}", kafka_host(), kafka_port())
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<KafkaSourceConfig>();
    }

    #[test]
    fn parses_decompression_config() {
        let config: KafkaSourceConfig = toml::from_str(
            r#"
            bootstrap_servers = "localhost:9092"
            topics = ["topic"]
            group_id = "group"

            [decompression]
            algorithm = "zstd"
            dictionary_path = "/etc/vector/compression.dict"
            "#,
        )
        .unwrap();

        let decompression = config.decompression.expect("decompression should be set");
        assert_eq!(
            decompression.algorithm,
            vector_lib::codecs::DecompressionAlgorithm::Zstd
        );
        assert_eq!(
            decompression.dictionary_path,
            Some(std::path::PathBuf::from("/etc/vector/compression.dict"))
        );
    }

    #[test]
    fn decompression_config_is_optional() {
        let config: KafkaSourceConfig = toml::from_str(
            r#"
            bootstrap_servers = "localhost:9092"
            topics = ["topic"]
            group_id = "group"
            "#,
        )
        .unwrap();
        assert!(config.decompression.is_none());
    }

    pub(super) fn make_config(
        topic: &str,
        group: &str,
        log_namespace: LogNamespace,
        librdkafka_options: Option<HashMap<String, String>>,
    ) -> KafkaSourceConfig {
        KafkaSourceConfig {
            bootstrap_servers: kafka_address(),
            topics: vec![topic.into()],
            group_id: group.into(),
            auto_offset_reset: "beginning".into(),
            session_timeout_ms: Duration::from_secs(6),
            commit_interval_ms: Duration::from_millis(1),
            librdkafka_options,
            key_field: default_key_field(),
            topic_key: default_topic_key(),
            partition_key: default_partition_key(),
            offset_key: default_offset_key(),
            headers_key: default_headers_key(),
            socket_timeout_ms: Duration::from_mins(1),
            fetch_wait_max_ms: Duration::from_millis(100),
            log_namespace: Some(log_namespace == LogNamespace::Vector),
            ..Default::default()
        }
    }

    #[test]
    fn test_output_schema_definition_vector_namespace() {
        let definitions = make_config("topic", "group", LogNamespace::Vector, None)
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        assert_eq!(
            definitions,
            Some(
                Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                    .with_meaning(OwnedTargetPath::event_root(), "message")
                    .with_metadata_field(
                        &owned_value_path!("kafka", "timestamp"),
                        Kind::timestamp(),
                        Some("timestamp")
                    )
                    .with_metadata_field(
                        &owned_value_path!("kafka", "message_key"),
                        Kind::bytes(),
                        None
                    )
                    .with_metadata_field(&owned_value_path!("kafka", "topic"), Kind::bytes(), None)
                    .with_metadata_field(
                        &owned_value_path!("kafka", "partition"),
                        Kind::bytes(),
                        None
                    )
                    .with_metadata_field(&owned_value_path!("kafka", "offset"), Kind::bytes(), None)
                    .with_metadata_field(
                        &owned_value_path!("kafka", "headers"),
                        Kind::object(Collection::empty().with_unknown(Kind::bytes())),
                        None
                    )
                    .with_metadata_field(
                        &owned_value_path!("vector", "ingest_timestamp"),
                        Kind::timestamp(),
                        None
                    )
                    .with_metadata_field(
                        &owned_value_path!("vector", "source_type"),
                        Kind::bytes(),
                        None
                    )
            )
        );
    }

    #[test]
    fn test_output_schema_definition_legacy_namespace() {
        let definitions = make_config("topic", "group", LogNamespace::Legacy, None)
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        assert_eq!(
            definitions,
            Some(
                Definition::new_with_default_metadata(Kind::json(), [LogNamespace::Legacy])
                    .unknown_fields(Kind::undefined())
                    .with_event_field(
                        &owned_value_path!("message"),
                        Kind::bytes(),
                        Some("message")
                    )
                    .with_event_field(
                        &owned_value_path!("timestamp"),
                        Kind::timestamp(),
                        Some("timestamp")
                    )
                    .with_event_field(&owned_value_path!("message_key"), Kind::bytes(), None)
                    .with_event_field(&owned_value_path!("topic"), Kind::bytes(), None)
                    .with_event_field(&owned_value_path!("partition"), Kind::bytes(), None)
                    .with_event_field(&owned_value_path!("offset"), Kind::bytes(), None)
                    .with_event_field(
                        &owned_value_path!("headers"),
                        Kind::object(Collection::empty().with_unknown(Kind::bytes())),
                        None
                    )
                    .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
            )
        );
    }

    #[tokio::test]
    async fn consumer_create_ok() {
        let config = make_config("topic", "group", LogNamespace::Legacy, None);
        assert!(create_consumer(&config, true, None).is_ok());
    }

    #[tokio::test]
    async fn consumer_create_incorrect_auto_offset_reset() {
        let config = KafkaSourceConfig {
            auto_offset_reset: "incorrect-auto-offset-reset".to_string(),
            ..make_config("topic", "group", LogNamespace::Legacy, None)
        };
        assert!(create_consumer(&config, true, None).is_err());
    }

    fn librdkafka_options(options: &[(&str, &str)]) -> HashMap<String, String> {
        options
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// Returns a token that expires in one hour.
    fn test_token() -> kafka::OAuthToken {
        kafka::OAuthToken {
            token: "test-token".to_owned(),
            principal_name: "test-principal".to_owned(),
            lifetime_ms: Utc::now().timestamp_millis() + 3_600_000,
        }
    }

    /// A token provider that records whether each token request got a token.
    #[derive(Default)]
    struct RecordingTokenProvider {
        has_token: bool,
        answers: Mutex<Vec<bool>>,
    }

    impl RecordingTokenProvider {
        fn with_token() -> Arc<Self> {
            Arc::new(Self {
                has_token: true,
                ..Default::default()
            })
        }

        fn without_token() -> Arc<Self> {
            Arc::default()
        }

        fn answers(&self) -> Vec<bool> {
            self.answers.lock().unwrap().clone()
        }
    }

    impl kafka::OAuthTokenProvider for RecordingTokenProvider {
        fn token(
            &self,
            _oauthbearer_config: Option<&str>,
        ) -> Result<kafka::OAuthToken, vector_lib::Error> {
            self.answers.lock().unwrap().push(self.has_token);
            if self.has_token {
                Ok(test_token())
            } else {
                Err("no token yet".into())
            }
        }
    }

    fn source_context(
        oauth_token_provider: Option<Arc<dyn kafka::OAuthTokenProvider>>,
    ) -> KafkaSourceContext {
        let (callbacks, _callback_rx) = mpsc::unbounded_channel();
        KafkaSourceContext::new(false, false, callbacks, Span::none(), oauth_token_provider)
    }

    #[test]
    fn only_the_source_context_receives_oauth_token_requests() {
        const {
            assert!(<KafkaSourceContext as ClientContext>::ENABLE_REFRESH_OAUTH_TOKEN);
            assert!(!<kafka::KafkaStatisticsContext as ClientContext>::ENABLE_REFRESH_OAUTH_TOKEN);
        };
    }

    #[test]
    fn source_context_answers_token_requests_with_the_provider() {
        type Answer = Result<kafka::OAuthToken, vector_lib::Error>;
        let answer = |provider: Option<Arc<dyn kafka::OAuthTokenProvider>>| {
            source_context(provider)
                .generate_oauth_token(Some("principal=test"))
                .map_err(|error| error.to_string())
        };

        let provider = |oauthbearer_config: Option<&str>| -> Answer {
            assert_eq!(oauthbearer_config, Some("principal=test"));
            Ok(test_token())
        };
        let token = answer(Some(Arc::new(provider))).unwrap();
        assert_eq!(token.token, "test-token");

        // librdkafka reports each of these errors as an authentication error and asks again.
        let panics = |_: Option<&str>| -> Answer { panic!("secret") };
        let fails_without_a_message = |_: Option<&str>| -> Answer { Err(String::new().into()) };
        // librdkafka would copy these tokens into its error message.
        let returns = |token: &'static str| -> Option<Arc<dyn kafka::OAuthTokenProvider>> {
            Some(Arc::new(move |_: Option<&str>| -> Answer {
                Ok(kafka::OAuthToken {
                    token: token.to_owned(),
                    ..test_token()
                })
            }))
        };
        // The smallest expiry time that overflows when librdkafka converts it to microseconds.
        let expires_out_of_range = |_: Option<&str>| -> Answer {
            Ok(kafka::OAuthToken {
                token: "secret".to_owned(),
                lifetime_ms: i64::MAX / 1_000 + 1,
                ..test_token()
            })
        };
        let cases: [(Option<Arc<dyn kafka::OAuthTokenProvider>>, &str); 6] = [
            (None, "method=oidc` in `librdkafka_options`"),
            (Some(Arc::new(panics)), "panicked"),
            (
                Some(Arc::new(fails_without_a_message)),
                "without an error message",
            ),
            (returns("secret\u{7f}"), "at byte 6"),
            (returns("secret\u{e9}"), "at byte 6"),
            (Some(Arc::new(expires_out_of_range)), "out of range"),
        ];
        for (provider, expected) in cases {
            let error = answer(provider).err().expect("an error");
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }

    fn librdkafka_has_feature(feature: &str) -> bool {
        ClientConfig::new()
            .create_native_config()
            .and_then(|config| config.get("builtin.features"))
            .is_ok_and(|features| features.split(',').any(|name| name == feature))
    }

    /// Creates a consumer that uses SASL/OAUTHBEARER with `options`, and whose source context
    /// answers token requests with `oauth_token_provider`. Nothing listens on its bootstrap server.
    fn oauth_consumer(
        options: &[(&str, &str)],
        oauth_token_provider: Option<Arc<dyn kafka::OAuthTokenProvider>>,
    ) -> BaseConsumer<KafkaSourceContext> {
        let mut client_config = ClientConfig::new();
        client_config
            .set("bootstrap.servers", "127.0.0.1:1")
            .set("group.id", "oauth-test")
            .set("security.protocol", "sasl_plaintext")
            .set("sasl.mechanism", "OAUTHBEARER");
        for (key, value) in options {
            client_config.set(*key, *value);
        }
        client_config
            .create_with_context(source_context(oauth_token_provider))
            .unwrap()
    }

    /// Polls `consumer` until `done` returns `true` or `timeout` passes, and returns the errors
    /// that the polls returned.
    fn poll_until(
        consumer: &BaseConsumer<KafkaSourceContext>,
        timeout: Duration,
        done: impl Fn(&[KafkaError]) -> bool,
    ) -> Vec<KafkaError> {
        let mut errors = Vec::new();
        let deadline = Instant::now() + timeout;
        while !done(&errors) && Instant::now() < deadline {
            if let Some(Err(error)) = consumer.poll(Duration::from_millis(100)) {
                errors.push(error);
            }
        }
        errors
    }

    #[test]
    fn token_request_errors_are_authentication_errors() {
        // Without built-in OIDC, librdkafka asks the source context for the first token at the
        // first poll. Before the source context received token requests, a client without a token
        // waited and reported no error.
        let is_authentication_error = |errors: &[KafkaError]| {
            errors
                .iter()
                .any(|error| error.rdkafka_error_code() == Some(RDKafkaErrorCode::Authentication))
        };
        let provider = RecordingTokenProvider::without_token();
        let consumer = oauth_consumer(&[], Some(Arc::clone(&provider) as _));
        let errors = poll_until(&consumer, Duration::from_secs(10), is_authentication_error);
        assert!(is_authentication_error(&errors), "{errors:?}");
        assert_eq!(provider.answers(), [false]);
    }

    // With `sasl.oauthbearer.method=oidc`, librdkafka gets and refreshes tokens on its own thread
    // and never asks the client context, so the source context does not change how it works. The
    // test above is the control. This test catches a librdkafka update that changes that.
    #[test]
    fn builtin_oidc_never_asks_the_source_context_for_a_token() {
        if !librdkafka_has_feature("oidc") {
            #[expect(clippy::print_stderr, reason = "Report why the test is skipped.")]
            {
                eprintln!("skipped: librdkafka was built without its built-in OIDC support");
            }
            return;
        }

        let provider = RecordingTokenProvider::without_token();
        let consumer = oauth_consumer(
            &[
                ("sasl.oauthbearer.method", "oidc"),
                ("sasl.oauthbearer.client.id", "vector"),
                ("sasl.oauthbearer.client.secret", "unused"),
                (
                    "sasl.oauthbearer.token.endpoint.url",
                    "http://127.0.0.1:1/token",
                ),
            ],
            Some(Arc::clone(&provider) as _),
        );
        // Without built-in OIDC, the request arrives at the first poll.
        poll_until(&consumer, Duration::from_secs(2), |_| false);
        assert_eq!(provider.answers(), Vec::<bool>::new());
    }

    #[tokio::test]
    async fn source_asks_the_token_provider_when_it_runs() {
        let provider = RecordingTokenProvider::with_token();
        let config = KafkaSourceConfig {
            bootstrap_servers: "127.0.0.1:1".to_owned(),
            ..make_config(
                "topic",
                "group",
                LogNamespace::Legacy,
                Some(librdkafka_options(&[
                    ("security.protocol", "sasl_plaintext"),
                    ("sasl.mechanism", "OAUTHBEARER"),
                ])),
            )
        };
        let (trigger_shutdown, shutdown, shutdown_done) = ShutdownSignal::new_wired();
        let mut cx = SourceContext::new_test(SourceSender::new_test().0, None);
        cx.shutdown = shutdown;

        // Building the source creates the consumer but does not poll it, so librdkafka does not
        // ask for a token yet.
        let source = config
            .build_with_oauth_token_provider(cx, Some(Arc::clone(&provider) as _))
            .unwrap();
        assert_eq!(provider.answers(), Vec::<bool>::new());

        // The running source polls the consumer, and librdkafka asks for the first token.
        let source = tokio::spawn(source);
        tokio::time::timeout(Duration::from_secs(10), async {
            while provider.answers().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the running source should ask for a token");
        assert_eq!(provider.answers(), [true]);

        drop(trigger_shutdown);
        tokio::time::timeout(Duration::from_secs(10), source)
            .await
            .expect("the source should shut down")
            .unwrap()
            .unwrap();
        shutdown_done.await;
    }

    #[tokio::test]
    async fn token_provider_requires_a_config_that_asks_it_for_tokens() {
        const SASL: (&str, &str) = ("security.protocol", "sasl_plaintext");
        const OAUTHBEARER: (&str, &str) = ("sasl.mechanism", "OAUTHBEARER");
        const MECHANISM: Option<&str> = Some("`OAUTHBEARER`");

        for (options, rejected_for) in [
            // Without `sasl` or `tls`, `security.protocol` is `plaintext`.
            (vec![OAUTHBEARER], Some("`security.protocol`")),
            // Without a mechanism, librdkafka uses `GSSAPI`.
            (vec![SASL], MECHANISM),
            // librdkafka matches the mechanism name exactly.
            (vec![SASL, ("sasl.mechanisms", "oauthbearer")], MECHANISM),
            // `sasl.mechanism` is an alias of `sasl.mechanisms`.
            (
                vec![SASL, OAUTHBEARER, ("sasl.mechanisms", "PLAIN")],
                MECHANISM,
            ),
            // librdkafka ignores leading white space and case in enum values.
            (
                vec![SASL, OAUTHBEARER, ("sasl.oauthbearer.method", " OIDC")],
                Some("librdkafka gets its own tokens"),
            ),
            (
                vec![
                    SASL,
                    OAUTHBEARER,
                    ("enable.sasl.oauthbearer.unsecure.jwt", "true"),
                ],
                Some("`enable.sasl.oauthbearer.unsecure.jwt`"),
            ),
            (
                vec![SASL, OAUTHBEARER, ("enable_sasl_queue", "true")],
                Some("`enable_sasl_queue`"),
            ),
            // Accepted. librdkafka removes leading C `isspace` characters, which include vertical
            // tab, from the mechanism.
            (
                vec![
                    SASL,
                    ("sasl.mechanism", " OAUTHBEARER"),
                    ("sasl.mechanisms", "\x0bOAUTHBEARER"),
                ],
                None,
            ),
            // Accepted. librdkafka matches `security.protocol` without case. This leaves
            // `sasl.oauthbearer.method` unset, because a librdkafka build without OIDC support
            // rejects the option with any value.
            (
                vec![
                    ("security.protocol", "SASL_PLAINTEXT"),
                    ("sasl.mechanisms", "OAUTHBEARER"),
                    ("enable.sasl.oauthbearer.unsecure.jwt", "false"),
                ],
                None,
            ),
        ] {
            let config = make_config(
                "topic",
                "group",
                LogNamespace::Legacy,
                Some(librdkafka_options(&options)),
            );
            let error = create_consumer(&config, false, Some(RecordingTokenProvider::with_token()))
                .err()
                .map(|error| error.to_string());
            match (error, rejected_for) {
                (None, None) => {}
                (Some(error), Some(reason)) if error.contains(reason) => {}
                (error, _) => panic!("{options:?}: {error:?}"),
            }
        }
    }
}

#[cfg(feature = "kafka-integration-tests")]
#[cfg(test)]
mod integration_test {
    use std::time::Duration;

    use chrono::{DateTime, SubsecRound, Utc};
    use futures::Stream;
    use futures_util::stream::FuturesUnordered;
    use rdkafka::{
        Offset, TopicPartitionList,
        admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
        client::DefaultClientContext,
        config::{ClientConfig, FromClientConfig},
        consumer::BaseConsumer,
        message::{Header, OwnedHeaders},
        producer::{FutureProducer, FutureRecord},
        util::Timeout,
    };
    use stream_cancel::{Trigger, Tripwire};
    use tokio::time::sleep;
    use vector_lib::event::EventStatus;
    use vrl::{event_path, value};

    use super::{test::*, *};
    use crate::{
        SourceSender,
        event::{EventArray, EventContainer},
        shutdown::ShutdownSignal,
        test_util::{collect_n, components::assert_source_compliance, random_string, trace_init},
    };

    const KEY: &str = "my key";
    const TEXT: &str = "my message";
    const HEADER_KEY: &str = "my header";
    const HEADER_VALUE: &str = "my header value";

    fn message_indices(events: &[Event]) -> HashSet<usize> {
        events
            .iter()
            .map(|event| {
                let key = event.as_log()["message_key"].to_string_lossy();
                key.strip_prefix(&format!("{KEY} "))
                    .expect("message_key should have the expected prefix")
                    .parse()
                    .expect("message_key suffix should be the message index")
            })
            .collect()
    }

    fn message_offsets(events: &[Event]) -> HashSet<(i64, i64)> {
        events
            .iter()
            .map(|event| {
                let log = event.as_log();
                let partition = log["partition"].to_string_lossy().parse().expect(
                    "partition should be an integer, since it was pulled from a `sources::kafka::Keys.partition` field",
                );
                let offset = log["offset"].to_string_lossy().parse().expect(
                    "offset should be an integer, since it was pulled from a `sources::kafka::Keys.offset` field",
                );
                (partition, offset)
            })
            .collect()
    }

    fn kafka_test_topic() -> String {
        std::env::var("KAFKA_TEST_TOPIC")
            .unwrap_or_else(|_| format!("test-topic-{}", random_string(10)))
    }
    fn kafka_max_bytes() -> String {
        std::env::var("KAFKA_MAX_BYTES").unwrap_or_else(|_| "1024".into())
    }

    fn client_config<T: FromClientConfig>(group: Option<&str>) -> T {
        let mut client = ClientConfig::new();
        client.set("bootstrap.servers", kafka_address());
        client.set("produce.offset.report", "true");
        client.set("message.timeout.ms", "5000");
        client.set("auto.commit.interval.ms", "1");
        if let Some(group) = group {
            client.set("group.id", group);
        }
        client.create().expect("Producer creation error")
    }

    async fn send_events(topic: String, partitions: i32, count: usize) -> DateTime<Utc> {
        let now = Utc::now();
        let timestamp = now.timestamp_millis();

        let producer: &FutureProducer = &client_config(None);
        let topic_name = topic.as_ref();

        create_topic(topic_name, partitions).await;

        (0..count)
            .map(|i| async move {
                let text = format!("{TEXT} {i:03}");
                let key = format!("{KEY} {i}");
                let record = FutureRecord::to(topic_name)
                    .payload(&text)
                    .key(&key)
                    .timestamp(timestamp)
                    .headers(OwnedHeaders::new().insert(Header {
                        key: HEADER_KEY,
                        value: Some(HEADER_VALUE),
                    }));
                if let Err(error) = producer.send(record, Timeout::Never).await {
                    panic!("Cannot send event to Kafka: {error:?}");
                }
            })
            .collect::<FuturesUnordered<_>>()
            .collect::<Vec<_>>()
            .await;

        now
    }

    async fn send_to_test_topic(partitions: i32, count: usize) -> (String, String, DateTime<Utc>) {
        let topic = kafka_test_topic();
        let group_id = format!("test-group-{}", random_string(10));

        let sent_at = send_events(topic.clone(), partitions, count).await;

        (topic, group_id, sent_at)
    }

    #[tokio::test]
    async fn consumes_event_with_acknowledgements() {
        send_receive(true, |_| false, 10, LogNamespace::Legacy).await;
    }

    #[tokio::test]
    async fn consumes_event_with_acknowledgements_vector_namespace() {
        send_receive(true, |_| false, 10, LogNamespace::Vector).await;
    }

    #[tokio::test]
    async fn consumes_event_without_acknowledgements() {
        send_receive(false, |_| false, 10, LogNamespace::Legacy).await;
    }

    #[tokio::test]
    async fn consumes_event_without_acknowledgements_vector_namespace() {
        send_receive(false, |_| false, 10, LogNamespace::Vector).await;
    }

    #[tokio::test]
    async fn handles_one_negative_acknowledgement() {
        send_receive(true, |n| n == 2, 10, LogNamespace::Legacy).await;
    }

    #[tokio::test]
    async fn handles_one_negative_acknowledgement_vector_namespace() {
        send_receive(true, |n| n == 2, 10, LogNamespace::Vector).await;
    }

    #[tokio::test]
    async fn handles_permanent_negative_acknowledgement() {
        send_receive(true, |n| n >= 2, 2, LogNamespace::Legacy).await;
    }

    #[tokio::test]
    async fn handles_permanent_negative_acknowledgement_vector_namespace() {
        send_receive(true, |n| n >= 2, 2, LogNamespace::Vector).await;
    }

    fn train_test_dictionary() -> Vec<u8> {
        let samples: Vec<Vec<u8>> = (0..100)
            .map(|i| format!("{TEXT} sample {i:04}").into_bytes())
            .collect();
        zstd::dict::from_samples(&samples, 4 * 1024).expect("failed to train dictionary")
    }

    fn write_test_dictionary(dictionary: &[u8]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("failed to create dictionary file");
        std::fs::write(file.path(), dictionary).expect("failed to write dictionary");
        file
    }

    /// Produces `count` messages whose payloads are compressed with `dictionary`, except for the
    /// message at `corrupt_index`, whose payload is not valid zstd data.
    async fn send_dictionary_compressed_events(
        topic: &str,
        dictionary: &[u8],
        count: usize,
        corrupt_index: usize,
    ) {
        create_topic(topic, 1).await;

        let mut compressor = zstd::bulk::Compressor::with_dictionary(3, dictionary)
            .expect("failed to create compressor");
        let producer: &FutureProducer = &client_config(None);
        for i in 0..count {
            let text = format!("{TEXT} {i:03}");
            let payload = if i == corrupt_index {
                b"definitely not zstd".to_vec()
            } else {
                compressor
                    .compress(text.as_bytes())
                    .expect("failed to compress payload")
            };
            let key = format!("{KEY} {i}");
            let record = FutureRecord::to(topic).payload(&payload).key(&key);
            if let Err(error) = producer.send(record, Timeout::Never).await {
                panic!("Cannot send event to Kafka: {error:?}");
            }
        }
    }

    #[tokio::test]
    async fn consumes_zstd_dictionary_compressed_payloads() {
        const SEND_COUNT: usize = 5;
        const CORRUPT_INDEX: usize = 2;

        let topic = format!("test-topic-{}", random_string(10));
        let group_id = format!("test-group-{}", random_string(10));

        let dictionary = train_test_dictionary();
        let dictionary_file = write_test_dictionary(&dictionary);

        let mut config = make_config(&topic, &group_id, LogNamespace::Legacy, None);
        config.decompression = Some(DecompressionConfig {
            algorithm: vector_lib::codecs::DecompressionAlgorithm::Zstd,
            dictionary_path: Some(dictionary_file.path().to_path_buf()),
        });

        // Produce messages whose payloads are compressed with the dictionary, plus one corrupt
        // payload that must be skipped without stalling the partition.
        send_dictionary_compressed_events(&topic, &dictionary, SEND_COUNT, CORRUPT_INDEX).await;

        let events = assert_source_compliance(&["protocol", "topic", "partition"], async move {
            let (tx, rx) = SourceSender::new_test_errors(|_| false);
            let (trigger_shutdown, shutdown_done) =
                spawn_kafka(tx, config, false, false, LogNamespace::Legacy);
            let events = collect_n(rx, SEND_COUNT - 1).await;
            tokio::task::yield_now().await;
            drop(trigger_shutdown);
            shutdown_done.await;

            events
        })
        .await;

        assert_eq!(events.len(), SEND_COUNT - 1);
        let messages: HashSet<String> = events
            .iter()
            .map(|event| {
                event.as_log()[log_schema().message_key().unwrap().to_string()]
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let expected: HashSet<String> = (0..SEND_COUNT)
            .filter(|i| *i != CORRUPT_INDEX)
            .map(|i| format!("{TEXT} {i:03}"))
            .collect();
        assert_eq!(messages, expected);
    }

    #[allow(
        clippy::cast_possible_wrap,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[tokio::test]
    async fn advances_offset_past_poison_messages() {
        const SEND_COUNT: usize = 5;

        let topic = format!("test-topic-{}", random_string(10));
        let group_id = format!("test-group-{}", random_string(10));

        let dictionary = train_test_dictionary();
        let dictionary_file = write_test_dictionary(&dictionary);

        let mut opts = HashMap::new();
        opts.insert("enable.partition.eof".into(), "true".into());
        let mut config = make_config(&topic, &group_id, LogNamespace::Legacy, Some(opts));
        config.decompression = Some(DecompressionConfig {
            algorithm: vector_lib::codecs::DecompressionAlgorithm::Zstd,
            dictionary_path: Some(dictionary_file.path().to_path_buf()),
        });

        // Corrupt message is last on the partition to ensure a later good message doesn't commit past it.
        send_dictionary_compressed_events(&topic, &dictionary, SEND_COUNT, SEND_COUNT - 1).await;

        let events = assert_source_compliance(&["protocol", "topic", "partition"], async move {
            let (tx, rx) = SourceSender::new_test_errors(|_| false);
            let (trigger_shutdown, shutdown_done) =
                spawn_kafka(tx, config, true, true, LogNamespace::Legacy);
            // With `eof` enabled the source exits by itself once the partition is fully consumed.
            let events = rx.collect::<Vec<Event>>().await;
            drop(trigger_shutdown);
            shutdown_done.await;

            events
        })
        .await;

        assert_eq!(events.len(), SEND_COUNT - 1);
        assert_eq!(
            fetch_tpl_offset(&group_id, &topic, 0),
            Offset::from_raw(SEND_COUNT as i64)
        );
    }

    #[allow(
        clippy::cast_possible_wrap,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn send_receive(
        acknowledgements: bool,
        error_at: impl Fn(usize) -> bool,
        receive_count: usize,
        log_namespace: LogNamespace,
    ) {
        const SEND_COUNT: usize = 10;

        let topic = format!("test-topic-{}", random_string(10));
        let group_id = format!("test-group-{}", random_string(10));
        let config = make_config(&topic, &group_id, log_namespace, None);

        let now = send_events(topic.clone(), 1, 10).await;

        let events = assert_source_compliance(&["protocol", "topic", "partition"], async move {
            let (tx, rx) = SourceSender::new_test_errors(error_at);
            let (trigger_shutdown, shutdown_done) =
                spawn_kafka(tx, config, acknowledgements, false, log_namespace);
            let events = collect_n(rx, SEND_COUNT).await;
            // Yield to the finalization task to let it collect the
            // batch status receivers before signalling the shutdown.
            tokio::task::yield_now().await;
            drop(trigger_shutdown);
            shutdown_done.await;

            events
        })
        .await;

        let offset = fetch_tpl_offset(&group_id, &topic, 0);
        assert_eq!(offset, Offset::from_raw(receive_count as i64));

        assert_eq!(events.len(), SEND_COUNT);
        for (i, event) in events.into_iter().enumerate() {
            if let LogNamespace::Legacy = log_namespace {
                assert_eq!(
                    event.as_log()[log_schema().message_key().unwrap().to_string()],
                    format!("{TEXT} {i:03}").into()
                );
                assert_eq!(event.as_log()["message_key"], format!("{KEY} {i}").into());
                assert_eq!(
                    event.as_log()[log_schema().source_type_key().unwrap().to_string()],
                    "kafka".into()
                );
                assert_eq!(
                    event.as_log()[log_schema().timestamp_key().unwrap().to_string()],
                    now.trunc_subsecs(3).into()
                );
                assert_eq!(event.as_log()["topic"], topic.clone().into());
                assert!(event.as_log().contains(event_path!("partition")));
                assert!(event.as_log().contains(event_path!("offset")));
                let mut expected_headers = ObjectMap::new();
                expected_headers.insert(HEADER_KEY.into(), Value::from(HEADER_VALUE));
                assert_eq!(event.as_log()["headers"], Value::from(expected_headers));
            } else {
                let meta = event.as_log().metadata().value();

                assert_eq!(
                    meta.get(path!("vector", "source_type")).unwrap(),
                    &value!(KafkaSourceConfig::NAME)
                );
                assert!(
                    meta.get(path!("vector", "ingest_timestamp"))
                        .unwrap()
                        .is_timestamp()
                );

                assert_eq!(event.as_log().value(), &value!(format!("{TEXT} {i:03}")));
                assert_eq!(
                    meta.get(path!("kafka", "message_key")).unwrap(),
                    &value!(format!("{KEY} {i}"))
                );

                assert_eq!(
                    meta.get(path!("kafka", "timestamp")).unwrap(),
                    &value!(now.trunc_subsecs(3))
                );
                assert_eq!(
                    meta.get(path!("kafka", "topic")).unwrap(),
                    &value!(topic.clone())
                );
                assert!(meta.get(path!("kafka", "partition")).unwrap().is_integer(),);
                assert!(meta.get(path!("kafka", "offset")).unwrap().is_integer(),);

                let mut expected_headers = ObjectMap::new();
                expected_headers.insert(HEADER_KEY.into(), Value::from(HEADER_VALUE));
                assert_eq!(
                    meta.get(path!("kafka", "headers")).unwrap(),
                    &Value::from(expected_headers)
                );
            }
        }
    }

    fn make_rand_config() -> (String, String, KafkaSourceConfig) {
        let topic = format!("test-topic-{}", random_string(10));
        let group_id = format!("test-group-{}", random_string(10));
        let config = make_config(&topic, &group_id, LogNamespace::Legacy, None);
        (topic, group_id, config)
    }

    fn delay_pipeline(
        id: usize,
        delay: Duration,
        status: EventStatus,
    ) -> (SourceSender, impl Stream<Item = EventArray> + Unpin) {
        let (pipe, recv) = SourceSender::new_test_sender_with_options(100, None);
        let recv = recv.into_stream();
        let recv = recv.then(move |item| async move {
            let mut events = item.events;
            events.iter_logs_mut().for_each(|log| {
                log.insert(event_path!("pipeline_id"), id.to_string());
            });
            sleep(delay).await;
            events.iter_events_mut().for_each(|mut event| {
                let metadata = event.metadata_mut();
                metadata.update_status(status);
                metadata.update_sources();
            });
            events
        });
        (pipe, Box::pin(recv))
    }

    fn spawn_kafka(
        out: SourceSender,
        config: KafkaSourceConfig,
        acknowledgements: bool,
        eof: bool,
        log_namespace: LogNamespace,
    ) -> (Trigger, Tripwire) {
        let (trigger, done, _) =
            spawn_kafka_with_progress(out, config, acknowledgements, eof, log_namespace);
        (trigger, done)
    }

    fn spawn_kafka_with_progress(
        out: SourceSender,
        config: KafkaSourceConfig,
        acknowledgements: bool,
        eof: bool,
        log_namespace: LogNamespace,
    ) -> (Trigger, Tripwire, watch::Receiver<ConsumerProgress>) {
        let (trigger_shutdown, shutdown, shutdown_done) = ShutdownSignal::new_wired();

        let decoder = DecodingConfig::new(
            config.framing.clone(),
            config.decoding.clone(),
            log_namespace,
        )
        .build()
        .unwrap();

        let decompressor = config
            .decompression
            .as_ref()
            .map(DecompressionConfig::build)
            .transpose()
            .unwrap();

        let (consumer, callback_rx) = create_consumer(&config, acknowledgements, None).unwrap();
        let progress = consumer.context().test_progress.subscribe();

        tokio::spawn(kafka_source(
            config,
            consumer,
            callback_rx,
            decoder,
            decompressor,
            out,
            shutdown,
            eof,
            log_namespace,
        ));
        (trigger_shutdown, shutdown_done, progress)
    }

    fn fetch_tpl_offset(group_id: &str, topic: &str, partition: i32) -> Offset {
        let client: BaseConsumer = client_config(Some(group_id));
        client.subscribe(&[topic]).expect("Subscribing failed");

        let mut tpl = TopicPartitionList::new();
        tpl.add_partition(topic, partition);
        client
            .committed_offsets(tpl, Duration::from_secs(1))
            .expect("Getting committed offsets failed")
            .find_partition(topic, partition)
            .expect("Missing topic/partition")
            .offset()
    }

    async fn create_topic(topic: &str, partitions: i32) {
        let client: AdminClient<DefaultClientContext> = client_config(None);
        let topic_results = client
            .create_topics(
                [&NewTopic {
                    name: topic,
                    num_partitions: partitions,
                    replication: TopicReplication::Fixed(1),
                    config: vec![],
                }],
                &AdminOptions::default(),
            )
            .await
            .expect("create_topics failed");

        for result in topic_results {
            if let Err((topic, err)) = result
                && err != rdkafka::types::RDKafkaErrorCode::TopicAlreadyExists
            {
                panic!("Creating a topic failed: {:?}", (topic, err))
            }
        }
    }

    // Failure timeline:
    // - Topic exists on multiple partitions
    // - Consumer A connects to topic, is assigned both partitions
    // - Consumer A receives some messages
    // - Consumer B connects to topic
    // - Consumer A has one partition revoked (rebalance)
    // - Consumer B is assigned a partition
    // - Consumer A stores an order on the revoked partition
    // - Consumer B skips receiving messages?
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "Preserve the existing numeric representation of these protocol fixtures. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[ignore = "This fixture does not reliably trigger a rebalance"]
    #[tokio::test]
    async fn handles_rebalance() {
        // The test plan here is to:
        // - Set up one source instance, feeding into a pipeline that delays acks.
        // - Wait a bit, and set up a second source instance. This should cause a rebalance.
        // - Wait further until all events will have been pulled down.
        // - Verify that all events are captured by the two sources, and that offsets are set right, etc.

        // However this test, as written, does not actually cause the
        // conditions required to test this. We have had external
        // validation that the sink behaves properly on rebalance
        // events.  This test also requires the insertion of a small
        // delay into the source to guarantee the timing, which is not
        // suitable for production code.

        const NEVENTS: usize = 200;
        const DELAY: u64 = 100;

        let (topic, group_id, config) = make_rand_config();
        create_topic(&topic, 2).await;

        let _send_start = send_events(topic.clone(), 1, NEVENTS).await;

        let (tx, rx1) = delay_pipeline(1, Duration::from_millis(200), EventStatus::Delivered);
        let (trigger_shutdown1, shutdown_done1) =
            spawn_kafka(tx, config.clone(), true, false, LogNamespace::Legacy);
        let events1 = tokio::spawn(collect_n(rx1, NEVENTS));

        sleep(Duration::from_secs(1)).await;

        let (tx, rx2) = delay_pipeline(2, Duration::from_millis(DELAY), EventStatus::Delivered);
        let (trigger_shutdown2, shutdown_done2) =
            spawn_kafka(tx, config, true, false, LogNamespace::Legacy);
        let events2 = tokio::spawn(collect_n(rx2, NEVENTS));

        sleep(Duration::from_secs(5)).await;

        drop(trigger_shutdown1);
        let events1 = events1.await.unwrap();
        shutdown_done1.await;

        sleep(Duration::from_secs(5)).await;

        drop(trigger_shutdown2);
        let events2 = events2.await.unwrap();
        shutdown_done2.await;

        sleep(Duration::from_secs(1)).await;

        assert_ne!(events1, [] as [vector_lib::event::EventArray; 0]);
        assert_ne!(events2, [] as [vector_lib::event::EventArray; 0]);

        match fetch_tpl_offset(&group_id, &topic, 0) {
            Offset::Offset(offset) => {
                assert!((offset as isize - events1.len() as isize).abs() <= 1);
            }
            o => panic!("Invalid offset for partition 0 {o:?}"),
        }

        match fetch_tpl_offset(&group_id, &topic, 1) {
            Offset::Offset(offset) => {
                assert!((offset as isize - events2.len() as isize).abs() <= 1);
            }
            o => panic!("Invalid offset for partition 0 {o:?}"),
        }

        let mut all_events = events1
            .into_iter()
            .chain(events2.into_iter())
            .flat_map(map_logs)
            .collect::<Vec<String>>();
        all_events.sort();

        // Assert they are all in sequential order and no dupes, TODO
    }

    #[tokio::test]
    async fn drains_acknowledgements_at_shutdown() {
        // 1. Send N events (if running against a pre-populated kafka topic, use send_count=0 and expect_count=expected number of messages; otherwise just set send_count)
        let send_count: usize = std::env::var("KAFKA_SEND_COUNT")
            .unwrap_or_else(|_| "125000".into())
            .parse()
            .expect("Number of messages to send to kafka.");
        let expect_count: usize = std::env::var("KAFKA_EXPECT_COUNT")
            .unwrap_or_else(|_| format!("{send_count}"))
            .parse()
            .expect("Number of messages to expect consumers to process.");
        let delay_ms: u64 = std::env::var("KAFKA_SHUTDOWN_DELAY")
            .unwrap_or_else(|_| "2000".into())
            .parse()
            .expect("Number of milliseconds before shutting down first consumer.");

        let (topic, group_id, _) = send_to_test_topic(1, send_count).await;

        // 2. Run the kafka source to read some of the events
        // 3. Send a shutdown signal (at some point before all events are read)
        let mut opts = HashMap::new();
        // Set options to get partition EOF notifications, and fetch data in small/configurable size chunks
        opts.insert("enable.partition.eof".into(), "true".into());
        opts.insert("fetch.message.max.bytes".into(), kafka_max_bytes());
        let events1 = {
            let config = make_config(&topic, &group_id, LogNamespace::Legacy, Some(opts.clone()));
            let (tx, rx) = SourceSender::new_test_errors(|_| false);
            let (trigger_shutdown, shutdown_done) =
                spawn_kafka(tx, config, true, false, LogNamespace::Legacy);
            let (events, ()) = tokio::join!(rx.collect::<Vec<Event>>(), async move {
                sleep(Duration::from_millis(delay_ms)).await;
                drop(trigger_shutdown);
            });
            shutdown_done.await;
            events
        };

        debug!("Consumer group.id: {}", &group_id);
        debug!(
            "First consumer read {} of {expect_count} messages.",
            events1.len()
        );

        // 4. Run the kafka source again to finish reading the events
        let events2 = {
            let config = make_config(&topic, &group_id, LogNamespace::Legacy, Some(opts));
            let (tx, rx) = SourceSender::new_test_errors(|_| false);
            let (trigger_shutdown, shutdown_done) =
                spawn_kafka(tx, config, true, true, LogNamespace::Legacy);
            let events = rx.collect::<Vec<Event>>().await;
            drop(trigger_shutdown);
            shutdown_done.await;
            events
        };

        debug!(
            "Second consumer read {} of {expect_count} messages.",
            events2.len()
        );

        // 5. Total number of events processed should equal the number sent
        let total = events1.len() + events2.len();
        assert_ne!(
            events1.len(),
            0,
            "First batch of events should be non-zero (increase KAFKA_SHUTDOWN_DELAY?)"
        );
        assert_ne!(
            events2.len(),
            0,
            "Second batch of events should be non-zero (decrease KAFKA_SHUTDOWN_DELAY or increase KAFKA_SEND_COUNT?) "
        );
        assert_eq!(total, expect_count);
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn consume_with_rebalance(rebalance_strategy: String) {
        // 1. Send N events (if running against a pre-populated kafka topic, use send_count=0 and expect_count=expected number of messages; otherwise just set send_count)
        // A larger backlog gives the later consumers a bigger margin against being starved
        // (see the `events3` assertion below) as CI runners get faster at draining the topic.
        let send_count: usize = std::env::var("KAFKA_SEND_COUNT")
            .unwrap_or_else(|_| "500000".into())
            .parse()
            .expect("Number of messages to send to kafka.");
        let expect_count: usize = std::env::var("KAFKA_EXPECT_COUNT")
            .unwrap_or_else(|_| format!("{send_count}"))
            .parse()
            .expect("Number of messages to expect consumers to process.");
        let delay_ms: u64 = std::env::var("KAFKA_CONSUMER_DELAY")
            .unwrap_or_else(|_| "2000".into())
            .parse()
            .expect("Number of milliseconds before shutting down first consumer.");

        let (topic, group_id, _) = send_to_test_topic(6, send_count).await;
        debug!("Topic: {}", &topic);
        debug!("Consumer group.id: {}", &group_id);

        // 2. Run the kafka source to read some of the events
        // 3. Start 2nd & 3rd consumers using the same group.id, triggering rebalance events
        let mut kafka_options = HashMap::new();
        kafka_options.insert("enable.partition.eof".into(), "true".into());
        kafka_options.insert("fetch.message.max.bytes".into(), kafka_max_bytes());
        kafka_options.insert("partition.assignment.strategy".into(), rebalance_strategy);
        let config1 = make_config(
            &topic,
            &group_id,
            LogNamespace::Legacy,
            Some(kafka_options.clone()),
        );
        let config2 = config1.clone();
        let config3 = config1.clone();
        let config4 = config1.clone();

        let (events1, events2, events3) = tokio::join!(
            async move {
                let (tx, rx) = SourceSender::new_test_errors(|_| false);
                let (_trigger_shutdown, _shutdown_done) =
                    spawn_kafka(tx, config1, true, true, LogNamespace::Legacy);

                rx.collect::<Vec<Event>>().await
            },
            async move {
                sleep(Duration::from_millis(delay_ms)).await;
                let (tx, rx) = SourceSender::new_test_errors(|_| false);
                let (_trigger_shutdown, _shutdown_done) =
                    spawn_kafka(tx, config2, true, true, LogNamespace::Legacy);

                rx.collect::<Vec<Event>>().await
            },
            async move {
                sleep(Duration::from_millis(delay_ms * 2)).await;
                let (tx, rx) = SourceSender::new_test_errors(|_| false);
                let (_trigger_shutdown, _shutdown_done) =
                    spawn_kafka(tx, config3, true, true, LogNamespace::Legacy);

                rx.collect::<Vec<Event>>().await
            }
        );

        let unconsumed = async move {
            let (tx, rx) = SourceSender::new_test_errors(|_| false);
            let (_trigger_shutdown, _shutdown_done) =
                spawn_kafka(tx, config4, true, true, LogNamespace::Legacy);

            rx.collect::<Vec<Event>>().await
        }
        .await;

        debug!(
            "First consumer read {} of {expect_count} messages.",
            events1.len()
        );

        debug!(
            "Second consumer read {} of {expect_count} messages.",
            events2.len()
        );
        debug!(
            "Third consumer read {} of {expect_count} messages.",
            events3.len()
        );

        // 5. Total number of events processed should equal the number sent
        let total = events1.len() + events2.len() + events3.len();
        assert_ne!(
            events1.len(),
            0,
            "First batch of events should be non-zero (increase delay?)"
        );
        assert_ne!(
            events2.len(),
            0,
            "Second batch of events should be non-zero (decrease delay or increase KAFKA_SEND_COUNT?) "
        );
        assert_ne!(
            events3.len(),
            0,
            "Third batch of events should be non-zero (decrease delay or increase KAFKA_SEND_COUNT?) "
        );
        assert_eq!(
            unconsumed.len(),
            0,
            "The first set of consumers should consume and ack all messages."
        );
        // Kafka only guarantees at-least-once delivery: a partition revoked mid-rebalance
        // can be re-read by the consumer it's reassigned to before the prior consumer's
        // offset commit lands, so `total` may legitimately exceed `expect_count` if some
        // messages were delivered more than once.
        assert!(
            total >= expect_count,
            "Consumers should not lose any messages: got {total}, expected at least {expect_count}"
        );
        // Duplicates alone could mask a real drop behind an inflated `total`, so also check
        // that every message was seen by at least one consumer. When we produced the messages
        // ourselves via `send_events` (their `message_key` is `"{KEY} {index}"`), we can check
        // this by index. A pre-populated topic (`send_count == 0`, see above) can contain
        // arbitrary records, so instead we check the number of distinct Kafka
        // `(partition, offset)` pairs seen: since each source record has a unique offset,
        // duplicates can't inflate that count the way they inflate `total`, so it must equal
        // `expect_count` exactly for no message to have been lost.
        if send_count > 0 {
            let received: HashSet<usize> = message_indices(&events1)
                .into_iter()
                .chain(message_indices(&events2))
                .chain(message_indices(&events3))
                .collect();
            let missing: Vec<usize> = (0..expect_count)
                .filter(|i| !received.contains(i))
                .collect();
            assert!(
                missing.is_empty(),
                "Consumers should not lose any messages: got {total} events covering {}/{expect_count} indices, missing: {missing:?}",
                received.len(),
            );
        } else {
            let received: HashSet<(i64, i64)> = message_offsets(&events1)
                .into_iter()
                .chain(message_offsets(&events2))
                .chain(message_offsets(&events3))
                .collect();
            assert_eq!(
                received.len(),
                expect_count,
                "Consumers should not lose any messages: got {total} events covering only {}/{expect_count} unique offsets",
                received.len(),
            );
        }
    }

    #[tokio::test]
    async fn drains_acknowledgements_during_rebalance_default_assignments() {
        // the default, eager rebalance strategies generally result in more revocations
        consume_with_rebalance("range,roundrobin".into()).await;
    }
    #[tokio::test]
    async fn drains_acknowledgements_during_rebalance_sticky_assignments() {
        // Cooperative rebalance strategies generally result in fewer revokes,
        // as only reassigned partitions are revoked
        consume_with_rebalance("cooperative-sticky".into()).await;
    }

    async fn wait_for_consumer_progress(
        progress: &mut watch::Receiver<ConsumerProgress>,
        condition: impl FnMut(&ConsumerProgress) -> bool,
        message: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(30), progress.wait_for(condition))
            .await
            .expect(message)
            .expect("Source stopped before reaching the expected consumer state.");
    }

    async fn rebalance_with_blocked_peer(
        config: &KafkaSourceConfig,
        progress_a: &mut watch::Receiver<ConsumerProgress>,
        partition_count: usize,
    ) {
        // With A's output unpolled, each sending task has a pending send or acknowledgement.
        wait_for_consumer_progress(
            progress_a,
            |progress| {
                progress.assigned_tasks.len() == partition_count
                    && progress.assigned_tasks.is_subset(&progress.sending_tasks)
            },
            "Source A did not start sending from every partition before the rebalance.",
        )
        .await;
        let abort_count = progress_a.borrow_and_update().abort_count;
        let (tx_b, _rx_b) = SourceSender::new_test_sender_with_options(1, None);
        let (trigger_b, done_b, mut progress_b) =
            spawn_kafka_with_progress(tx_b, config.clone(), true, false, LogNamespace::Legacy);
        wait_for_consumer_progress(
            progress_a,
            |progress| progress.abort_count > abort_count,
            "Source A did not abort a partition task while B was in the group.",
        )
        .await;
        wait_for_consumer_progress(
            &mut progress_b,
            |progress| !progress.assigned_tasks.is_empty(),
            "Source B was not assigned any partitions after A's aborted drain.",
        )
        .await;
        drop(trigger_b);
        tokio::time::timeout(Duration::from_secs(30), done_b)
            .await
            .expect("Source B did not shut down after its rebalance.");
    }

    async fn collect_offsets(
        rx: &mut (impl Stream<Item = EventArray> + Unpin),
        received: &mut HashSet<(i64, i64)>,
        expected: usize,
        deadline: Duration,
    ) {
        let deadline = tokio::time::Instant::now() + deadline;
        while received.len() < expected {
            match tokio::time::timeout_at(deadline, rx.next()).await {
                Ok(Some(events)) => {
                    let events: Vec<Event> = events.into_events().collect();
                    received.extend(message_offsets(&events));
                }
                Ok(None) => panic!("Source output closed unexpectedly."),
                Err(_) => break,
            }
        }
    }

    /// Checks consumption after an aborted drain and reassignment (#22006).
    async fn consume_after_aborted_drain(rebalance_strategy: String) {
        const PARTITIONS: i32 = 4;
        const INITIAL_COUNT: usize = 2000;
        const FOLLOW_UP_COUNT: usize = 400;
        const REBALANCES: usize = 2;
        let partition_count = usize::try_from(PARTITIONS).unwrap();

        trace_init();

        let topic = format!("test-topic-{}", random_string(10));
        let group_id = format!("test-group-{}", random_string(10));
        send_events(topic.clone(), PARTITIONS, INITIAL_COUNT).await;

        let mut kafka_options = HashMap::new();
        kafka_options.insert("partition.assignment.strategy".into(), rebalance_strategy);
        let mut config = make_config(&topic, &group_id, LogNamespace::Legacy, Some(kafka_options));
        config.drain_timeout_ms = Some(100);

        let (tx_a, rx_a) = SourceSender::new_test_sender_with_options(1, None);
        let (_trigger_a, _done_a, mut progress_a) =
            spawn_kafka_with_progress(tx_a, config.clone(), true, false, LogNamespace::Legacy);
        for _ in 0..REBALANCES {
            rebalance_with_blocked_peer(&config, &mut progress_a, partition_count).await;
        }
        wait_for_consumer_progress(
            &mut progress_a,
            |progress| progress.assigned_tasks.len() == partition_count,
            "Source A was not reassigned every partition after B left.",
        )
        .await;

        let mut rx_a = rx_a
            .into_stream()
            .map(|mut item| {
                item.events.iter_events_mut().for_each(|mut event| {
                    let metadata = event.metadata_mut();
                    metadata.update_status(EventStatus::Delivered);
                    metadata.update_sources();
                });
                item.events
            })
            .boxed();
        let mut received: HashSet<(i64, i64)> = HashSet::new();
        collect_offsets(
            &mut rx_a,
            &mut received,
            INITIAL_COUNT,
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(
            received.len(),
            INITIAL_COUNT,
            "Source A did not deliver the initial messages after the rebalances."
        );
        // Let empty partition streams park so the follow-up batch tests their wake-ups.
        sleep(Duration::from_secs(1)).await;
        let initial_high_offsets: HashMap<i64, i64> =
            received.iter().fold(HashMap::new(), |mut acc, (p, o)| {
                acc.entry(*p)
                    .and_modify(|h| *h = (*h).max(*o))
                    .or_insert(*o);
                acc
            });

        let expect_offsets = INITIAL_COUNT + FOLLOW_UP_COUNT;
        send_events(topic.clone(), PARTITIONS, FOLLOW_UP_COUNT).await;
        collect_offsets(
            &mut rx_a,
            &mut received,
            expect_offsets,
            Duration::from_secs(30),
        )
        .await;

        let stuck: Vec<i64> = (0..i64::from(PARTITIONS))
            .filter(|p| {
                let high = received
                    .iter()
                    .filter(|(partition, _)| partition == p)
                    .map(|(_, offset)| *offset)
                    .max();
                high <= initial_high_offsets.get(p).copied()
            })
            .collect();
        assert_eq!(
            received.len(),
            expect_offsets,
            "Source A stopped consuming after the rebalance: received {} of {} unique offsets, \
             partitions without follow-up messages: {stuck:?}",
            received.len(),
            expect_offsets
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consumes_after_aborted_drain_default_assignments() {
        consume_after_aborted_drain("range,roundrobin".into()).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consumes_after_aborted_drain_sticky_assignments() {
        consume_after_aborted_drain("cooperative-sticky".into()).await;
    }

    fn map_logs(events: EventArray) -> impl Iterator<Item = String> {
        events.into_events().map(|event| {
            let log = event.into_log();
            format!(
                "{} {} {} {}",
                log["message"].to_string_lossy(),
                log["topic"].to_string_lossy(),
                log["partition"].to_string_lossy(),
                log["offset"].to_string_lossy(),
            )
        })
    }
}
