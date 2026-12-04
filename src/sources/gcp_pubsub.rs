use std::{
    error::Error as _,
    future::Future,
    pin::Pin,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use vector_lib::internal_event::{emit, register};

use chrono::DateTime;
use derivative::Derivative;
use futures::{FutureExt, Stream, StreamExt, TryFutureExt, stream, stream::FuturesUnordered};
use http::uri::{InvalidUri, Uri};
use hyper_util::{client::legacy::Builder, rt::TokioExecutor};
use serde_with::serde_as;
use snafu::{ResultExt, Snafu};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Request, Status, body::Body as TonicBody, metadata::MetadataValue};
use vector_http::{GrpcTransport, Http2Client};
use vector_lib::{
    byte_size_of::ByteSizeOf,
    codecs::decoding::{DeserializerConfig, FramingConfig},
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    finalizer::UnorderedFinalizer,
    internal_event::{
        ByteSize, BytesReceived, EventsReceived, InternalEventHandle as _, Protocol, Registered,
    },
    lookup::owned_value_path,
};
use vrl::{
    path,
    value::{Kind, kind::Collection},
};

use crate::{
    SourceSender,
    codecs::{Decoder, DecodingConfig},
    config::{DataType, SourceAcknowledgementsConfig, SourceConfig, SourceContext, SourceOutput},
    event::{BatchNotifier, BatchStatus, Event, MaybeAsLogMut, Value},
    gcp::{GcpAuthConfig, GcpAuthenticator, PUBSUB_URL, Scope},
    internal_events::{
        GcpPubsubConnectError, GcpPubsubReceiveError, GcpPubsubStreamingPullError,
        StreamClosedError,
    },
    serde::{default_decoding, default_framing_message_based},
    shutdown::ShutdownSignal,
    sources::util,
    tls::{TlsConfig, TlsSettings},
};

const MIN_ACK_DEADLINE_SECS: u64 = 10;
const MAX_ACK_DEADLINE_SECS: u64 = 600;
const TIMESTAMP_KEY: &str = "timestamp";
const ATTRIBUTES_KEY: &str = "attributes";
const MESSAGE_ID_KEY: &str = "message_id";

// We use a bounded channel for the acknowledgement ID communication
// between the request stream and receiver. During benchmark runs,
// this channel had only a single element over 80% of the time and
// rarely went over 8 elements. Having it too small does not introduce
// deadlocks, as the worst case is slightly less efficient ack
// processing.
const ACK_QUEUE_SIZE: usize = 8;

type Finalizer = UnorderedFinalizer<Vec<String>>;

// https://github.com/hyperium/tonic/issues/1350
#[allow(clippy::missing_const_for_fn)]
#[allow(warnings, unreachable_pub, clippy::clone_on_ref_ptr)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/google.pubsub.v1.rs"));

    use vector_lib::ByteSizeOf;

    impl ByteSizeOf for StreamingPullResponse {
        fn allocated_bytes(&self) -> usize {
            self.received_messages.size_of()
        }
    }

    impl ByteSizeOf for ReceivedMessage {
        fn allocated_bytes(&self) -> usize {
            self.ack_id.size_of() + self.message.as_ref().map_or(0, ByteSizeOf::size_of)
        }
    }

    impl ByteSizeOf for PubsubMessage {
        fn allocated_bytes(&self) -> usize {
            self.data.len()
                + self.message_id.len()
                + self.ordering_key.len()
                + self.attributes.size_of()
        }
    }
}

#[derive(Debug, Snafu)]
pub(crate) enum PubsubError {
    #[snafu(display("Invalid endpoint URI: {}", source))]
    Uri { source: InvalidUri },
    #[snafu(display(
        "`ack_deadline_secs` is outside the valid range of {} to {}",
        MIN_ACK_DEADLINE_SECS,
        MAX_ACK_DEADLINE_SECS
    ))]
    InvalidAckDeadline,
}

static CLIENT_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// Configuration for the `gcp_pubsub` source.
#[serde_as]
#[configurable_component(source(
    "gcp_pubsub",
    "Fetch observability events from GCP's Pub/Sub messaging system."
))]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(deny_unknown_fields)]
pub struct PubsubConfig {
    /// The project name from which to pull logs.
    #[configurable(metadata(docs::examples = "my-log-source-project"))]
    pub project: String,

    /// The subscription within the project which is configured to receive logs.
    #[configurable(metadata(docs::examples = "my-vector-source-subscription"))]
    pub subscription: String,

    /// The endpoint from which to pull data.
    #[configurable(metadata(docs::examples = "https://us-central1-pubsub.googleapis.com"))]
    #[serde(default = "default_endpoint")]
    pub endpoint: String,

    #[serde(flatten)]
    pub auth: GcpAuthConfig,

    pub tls: Option<TlsConfig>,

    /// The maximum number of concurrent stream connections to open at once.
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: usize,

    /// The number of messages in a response to mark a stream as
    /// "busy". This is used to determine if more streams should be
    /// started.
    ///
    /// The GCP Pub/Sub servers send responses with 100 or more messages when
    /// the subscription is busy.
    #[serde(default = "default_full_response")]
    pub full_response_size: usize,

    /// How often to poll the currently active streams to see if they
    /// are all busy and so open a new stream.
    #[serde(default = "default_poll_time")]
    #[serde_as(as = "serde_with::DurationSecondsWithFrac<f64>")]
    #[configurable(metadata(docs::human_name = "Poll Time"))]
    pub poll_time_seconds: Duration,

    /// The acknowledgement deadline, in seconds, to use for this stream.
    ///
    /// Messages that are not acknowledged when this deadline expires may be retransmitted.
    #[serde(default = "default_ack_deadline")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[configurable(metadata(docs::human_name = "Acknowledgement Deadline"))]
    pub ack_deadline_secs: Duration,

    /// The acknowledgement deadline, in seconds, to use for this stream.
    ///
    /// Messages that are not acknowledged when this deadline expires may be retransmitted.
    #[configurable(
        deprecated = "This option has been deprecated, use `ack_deadline_secs` instead."
    )]
    pub ack_deadline_seconds: Option<u16>,

    /// The amount of time, in seconds, to wait between retry attempts after an error.
    #[serde(default = "default_retry_delay")]
    #[serde_as(as = "serde_with::DurationSecondsWithFrac<f64>")]
    #[configurable(metadata(docs::human_name = "Retry Delay"))]
    pub retry_delay_secs: Duration,

    /// The amount of time, in seconds, to wait between retry attempts after an error.
    #[configurable(
        deprecated = "This option has been deprecated, use `retry_delay_secs` instead."
    )]
    pub retry_delay_seconds: Option<f64>,

    /// The amount of time, in seconds, with no received activity
    /// before sending a keepalive request. If this is set larger than
    /// `60`, you may see periodic errors sent from the server.
    #[serde(default = "default_keepalive")]
    #[serde_as(as = "serde_with::DurationSecondsWithFrac<f64>")]
    #[configurable(metadata(docs::human_name = "Keepalive"))]
    pub keepalive_secs: Duration,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    pub log_namespace: Option<bool>,

    #[serde(default = "default_framing_message_based")]
    #[derivative(Default(value = "default_framing_message_based()"))]
    pub framing: FramingConfig,

    #[serde(default = "default_decoding")]
    #[derivative(Default(value = "default_decoding()"))]
    pub decoding: DeserializerConfig,

    #[serde(default, deserialize_with = "crate::serde::bool_or_struct")]
    pub acknowledgements: SourceAcknowledgementsConfig,
}

fn default_endpoint() -> String {
    PUBSUB_URL.to_string()
}

const fn default_ack_deadline() -> Duration {
    Duration::from_mins(10)
}

const fn default_retry_delay() -> Duration {
    Duration::from_secs(1)
}

const fn default_keepalive() -> Duration {
    Duration::from_mins(1)
}

const fn default_max_concurrency() -> usize {
    10
}

const fn default_full_response() -> usize {
    100
}

const fn default_poll_time() -> Duration {
    Duration::from_secs(2)
}

#[async_trait::async_trait]
#[typetag::serde(name = "gcp_pubsub")]
impl SourceConfig for PubsubConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<crate::sources::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);
        let ack_deadline_secs = match self.ack_deadline_seconds {
            None => self.ack_deadline_secs,
            Some(ads) => {
                warn!(
                    "The `ack_deadline_seconds` setting is deprecated, use `ack_deadline_secs` instead."
                );
                Duration::from_secs(u64::from(ads))
            }
        };
        if !(MIN_ACK_DEADLINE_SECS..=MAX_ACK_DEADLINE_SECS).contains(&ack_deadline_secs.as_secs()) {
            return Err(PubsubError::InvalidAckDeadline.into());
        }

        let retry_delay_secs = match self.retry_delay_seconds {
            None => self.retry_delay_secs,
            Some(rds) => {
                warn!(
                    "The `retry_delay_seconds` setting is deprecated, use `retry_delay_secs` instead."
                );
                Duration::from_secs_f64(rds)
            }
        };

        let auth = self.auth.build(Scope::PubSub).await?;

        let mut uri: Uri = self.endpoint.parse().context(UriSnafu)?;
        auth.apply_uri(&mut uri);

        let protocol = uri
            .scheme()
            .map_or(Protocol::HTTP, |scheme| Protocol(scheme.to_string().into()));

        let mut tls_config = self.tls.clone().unwrap_or_default();
        // Preserve Tonic's default ALPN while honoring an explicit protocol list.
        tls_config
            .alpn_protocols
            .get_or_insert_with(|| vec!["h2".to_owned()]);
        // Pub/Sub's configured CAs supplement system roots, as they did with Tonic.
        let tls = TlsSettings::from_options(Some(&tls_config))?.with_system_roots();
        let mut builder = Builder::new(TokioExecutor::new());
        builder.http2_max_header_list_size(vector_common::constants::HTTP2_MAX_HEADER_LIST_SIZE);
        let client = Http2Client::new(tls.into(), &cx.proxy, builder)?;

        let token_generator = auth.spawn_regenerate_token();

        let source = PubsubSource {
            client,
            origin: uri,
            auth,
            token_generator,
            subscription: format!(
                "projects/{}/subscriptions/{}",
                self.project, self.subscription
            ),
            decoder: DecodingConfig::new(
                self.framing.clone(),
                self.decoding.clone(),
                log_namespace,
            )
            .build()?,
            acknowledgements: cx.do_acknowledgements(self.acknowledgements),
            shutdown: cx.shutdown,
            out: cx.out,
            ack_deadline_secs,
            retry_delay: retry_delay_secs,
            keepalive: self.keepalive_secs,
            concurrency: Arc::default(),
            full_response_size: self.full_response_size,
            log_namespace,
            bytes_received: register(BytesReceived::from(protocol)),
            events_received: register(EventsReceived),
        }
        .run_all(self.max_concurrency, self.poll_time_seconds)
        .map_err(|error| {
            error!(message = "Source failed.", %error);
            crate::sources::SourceError::from(error)
        });
        Ok(Box::pin(source))
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        let schema_definition = self
            .decoding
            .schema_definition(log_namespace)
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                PubsubConfig::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(TIMESTAMP_KEY))),
                &owned_value_path!(TIMESTAMP_KEY),
                Kind::timestamp().or_undefined(),
                Some(TIMESTAMP_KEY),
            )
            .with_source_metadata(
                PubsubConfig::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(ATTRIBUTES_KEY))),
                &owned_value_path!(ATTRIBUTES_KEY),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())),
                None,
            )
            .with_source_metadata(
                PubsubConfig::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(MESSAGE_ID_KEY))),
                &owned_value_path!(MESSAGE_ID_KEY),
                Kind::bytes(),
                None,
            );

        vec![SourceOutput::new_maybe_logs(
            DataType::Log,
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

impl_generate_config_from_default!(PubsubConfig);

#[derive(Clone)]
struct PubsubSource {
    client: Http2Client<TonicBody>,
    origin: Uri,
    auth: GcpAuthenticator,
    token_generator: watch::Receiver<()>,
    subscription: String,
    decoder: Decoder,
    acknowledgements: bool,
    ack_deadline_secs: Duration,
    shutdown: ShutdownSignal,
    out: SourceSender,
    retry_delay: Duration,
    keepalive: Duration,
    // The current concurrency is shared across all tasks. It is used
    // by the streams to avoid shutting down the last stream, which
    // would result in repeatedly re-opening the stream on idle.
    concurrency: Arc<AtomicUsize>,
    full_response_size: usize,
    log_namespace: LogNamespace,
    bytes_received: Registered<BytesReceived>,
    events_received: Registered<EventsReceived>,
}

enum State {
    RetryNow,
    RetryDelay,
    Shutdown,
}

impl PubsubSource {
    async fn run_all(mut self, max_concurrency: usize, poll_time: Duration) -> crate::Result<()> {
        let mut tasks = FuturesUnordered::new();

        loop {
            self.concurrency.store(tasks.len(), Ordering::Relaxed);
            tokio::select! {
                _ = &mut self.shutdown => break,
                _ = tasks.next() => {
                    if tasks.is_empty() {
                        // Either no tasks were started or a race
                        // condition resulted in the last task
                        // exiting. Start up a new stream immediately.
                        self.start_one(&tasks);
                    }

                },
                () = tokio::time::sleep(poll_time) => {
                    // If all of the tasks are marked as busy, start
                    // up a new one.
                    if tasks.len() < max_concurrency
                        && tasks.iter().all(|task| task.busy_flag.load(Ordering::Relaxed))
                    {
                        self.start_one(&tasks);
                    }
                }
            }
        }

        // Wait for all active streams to exit on shutdown
        while tasks.next().await.is_some() {}

        Ok(())
    }

    fn start_one(&self, tasks: &FuturesUnordered<Task>) {
        info!(message = "Starting stream.", concurrency = tasks.len() + 1);
        // The `busy_flag` is used to monitor the status of a
        // stream. It will start marked as idle to prevent the above
        // scan from spinning up too many at once. When a stream
        // receives "full" batches, it will mark itself as busy, and
        // when it has an idle interval it will mark itself as not
        // busy.
        let busy_flag = Arc::new(AtomicBool::new(false));
        let task = crate::spawn_in_current_span(self.clone().run(Arc::clone(&busy_flag)));
        tasks.push(Task { task, busy_flag });
    }

    async fn run(mut self, busy_flag: Arc<AtomicBool>) {
        loop {
            match self.run_once(&busy_flag).await {
                State::RetryNow => debug!("Retrying immediately."),
                State::RetryDelay => {
                    info!(
                        timeout_secs = self.retry_delay.as_secs_f64(),
                        "Retrying after timeout."
                    );
                    tokio::select! {
                        biased;
                        _ = &mut self.shutdown => break,
                        () = tokio::time::sleep(self.retry_delay) => {}
                    }
                }
                State::Shutdown => break,
            }
        }
    }

    async fn run_once(&mut self, busy_flag: &Arc<AtomicBool>) -> State {
        let mut client = proto::subscriber_client::SubscriberClient::with_origin(
            GrpcTransport(self.client.clone()),
            self.origin.clone(),
        )
        // Tonic added a default of 4MB in 0.9. This replaces the old behavior.
        .max_decoding_message_size(usize::MAX);

        let (ack_ids_sender, ack_ids_receiver) = mpsc::channel(ACK_QUEUE_SIZE);

        // Handle shutdown during startup, the streaming pull doesn't
        // start if there is no data in the subscription.
        let mut request = Request::new(self.request_stream(ack_ids_receiver));
        if let Some(token) = self.auth.make_token() {
            let Ok(authorization) = MetadataValue::try_from(&token) else {
                emit(GcpPubsubStreamingPullError {
                    error: Status::new(
                        Code::FailedPrecondition,
                        "Invalid token text returned by GCP",
                    ),
                });
                return State::RetryDelay;
            };
            request
                .metadata_mut()
                .insert("authorization", authorization);
        }
        debug!("Starting streaming pull.");
        let stream = tokio::select! {
            _ = &mut self.shutdown => return State::Shutdown,
            result = client.streaming_pull(request) => match result {
                Ok(stream) => stream,
                Err(error) => {
                    // The pooled transport connects on the first request, not at construction.
                    if is_connect_error(&error) {
                        emit(GcpPubsubConnectError { error });
                    } else {
                        emit(GcpPubsubStreamingPullError { error });
                    }
                    return State::RetryDelay;
                }
            }
        };
        let mut stream = stream.into_inner();

        // Close the finalizer explicitly after stopping reception. Passing it the shutdown
        // signal can discard batches queued just before shutdown instead of finalizing them.
        let (finalizer, mut ack_stream) = Finalizer::maybe_new(self.acknowledgements, None);
        let mut pending_acks = 0;

        let shutdown_token = loop {
            tokio::select! {
                biased;
                receipts = ack_stream.next() => match receipts {
                    Some((status, receipts)) => {
                        pending_acks -= 1;
                        if status == BatchStatus::Delivered {
                            ack_ids_sender
                                .send(receipts)
                                .await
                                .unwrap_or_else(|_| unreachable!("request stream never closes"));
                        }
                    }
                    None => return State::Shutdown,
                },
                token = &mut self.shutdown => break token,
                response = stream.next() => match response {
                    Some(Ok(response)) => {
                        self.handle_response(
                            response,
                            &finalizer,
                            &ack_ids_sender,
                            &mut pending_acks,
                            busy_flag,
                        ).await;
                    }
                    Some(Err(error)) => return translate_error(error),
                    None => return State::RetryNow,
                },
                _ = self.token_generator.changed() => {
                    debug!("New authentication token generated, restarting stream.");
                    return State::RetryNow;
                },
                () = tokio::time::sleep(self.keepalive) => {
                    if pending_acks == 0 {
                        // No pending acks, and no new data, so drop
                        // this stream if we aren't the only active
                        // one.
                        if self.concurrency.load(Ordering::Relaxed) > 1 {
                            info!("Shutting down inactive stream.");
                            return State::Shutdown;
                        }
                        // Otherwise, mark this stream as idle.
                        busy_flag.store(false, Ordering::Relaxed);
                    }
                    // GCP Pub/Sub likes to time out connections after
                    // about 75 seconds of inactivity. To forestall
                    // the resulting error, send an empty array of
                    // acknowledgement IDs to the request stream if no
                    // other activity has happened. This will result
                    // in a new request with empty fields, effectively
                    // a keepalive.
                    ack_ids_sender
                        .send(Vec::new())
                        .await
                        .unwrap_or_else(|_| unreachable!("request stream never closes"));
                }
            }
        };

        // Keep shutdown incomplete while draining so the coordinator can still enforce its
        // deadline if downstream finalization or RPC completion stalls.
        Self::finish_stream(finalizer, ack_stream, ack_ids_sender, stream).await;
        drop(shutdown_token);
        State::Shutdown
    }

    async fn finish_stream(
        finalizer: Option<Finalizer>,
        mut ack_stream: impl Stream<Item = (BatchStatus, Vec<String>)> + Unpin,
        ack_ids_sender: mpsc::Sender<Vec<String>>,
        mut stream: tonic::Streaming<proto::StreamingPullResponse>,
    ) {
        if let Some(finalizer) = finalizer {
            drop(finalizer);
            while let Some((status, receipts)) = ack_stream.next().await {
                if status == BatchStatus::Delivered {
                    ack_ids_sender
                        .send(receipts)
                        .await
                        .unwrap_or_else(|_| unreachable!("request stream never closes"));
                }
            }
        }

        // Half-close the request stream and wait for the RPC to finish. Dropping the response
        // immediately can reset the HTTP/2 stream before its queued acknowledgements are sent.
        drop(ack_ids_sender);
        while let Some(response) = stream.next().await {
            if let Err(error) = response {
                emit(GcpPubsubReceiveError { error });
                break;
            }
        }
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn request_stream(
        &self,
        ack_ids: mpsc::Receiver<Vec<String>>,
    ) -> impl Stream<Item = proto::StreamingPullRequest> + 'static + use<> {
        let subscription = self.subscription.clone();
        let client_id = CLIENT_ID.clone();
        let stream_ack_deadline_seconds = self.ack_deadline_secs.as_secs() as i32;
        let ack_ids = ReceiverStream::new(ack_ids).ready_chunks(ACK_QUEUE_SIZE);

        stream::once(async move {
            // These fields are only valid on the first request in the
            // stream, and so must not be repeated below.
            proto::StreamingPullRequest {
                subscription,
                client_id,
                stream_ack_deadline_seconds,
                ..Default::default()
            }
        })
        .chain(ack_ids.map(|chunks| {
            // These "requests" serve only to send updates about
            // acknowledgements to the server. None of the above
            // fields need to be repeated and, in fact, will cause
            // an stream error and cancellation if they are
            // present.
            proto::StreamingPullRequest {
                ack_ids: chunks.into_iter().flatten().collect(),
                ..Default::default()
            }
        }))
    }

    #[allow(
        clippy::ref_option,
        reason = "Keep optional batch notifiers consistent with the event finalization API. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn handle_response(
        &mut self,
        response: proto::StreamingPullResponse,
        finalizer: &Option<Finalizer>,
        ack_ids: &mpsc::Sender<Vec<String>>,
        pending_acks: &mut usize,
        busy_flag: &Arc<AtomicBool>,
    ) {
        if response.received_messages.len() >= self.full_response_size {
            busy_flag.store(true, Ordering::Relaxed);
        }
        self.bytes_received.emit(ByteSize(response.size_of()));

        let (batch, notifier) = BatchNotifier::maybe_new_with_receiver(self.acknowledgements);
        let (events, ids) = self.parse_messages(response.received_messages, batch);

        let count = events.len();
        match self.out.send_batch(events).await {
            Err(_) => emit(StreamClosedError { count }),
            Ok(()) => match notifier {
                None => ack_ids
                    .send(ids)
                    .await
                    .unwrap_or_else(|_| unreachable!("request stream never closes")),
                Some(notifier) => {
                    finalizer
                        .as_ref()
                        .expect("Finalizer must have been set up for acknowledgements")
                        .add(ids, notifier);
                    *pending_acks += 1;
                }
            },
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "Keep the batch notifier alive until all decoded events have been collected."
    )]
    fn parse_messages(
        &self,
        response: Vec<proto::ReceivedMessage>,
        batch: Option<BatchNotifier>,
    ) -> (Vec<Event>, Vec<String>) {
        let mut ack_ids = Vec::with_capacity(response.len());
        let events = response
            .into_iter()
            .filter_map(|received| {
                ack_ids.push(received.ack_id);
                received
                    .message
                    .map(|message| self.parse_message(message, &batch))
            })
            .flatten()
            .collect();
        (events, ack_ids)
    }

    #[allow(
        clippy::ref_option,
        reason = "Keep optional batch notifiers consistent with the event finalization API. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[allow(
        clippy::cast_sign_loss,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn parse_message<'a>(
        &'a self,
        message: proto::PubsubMessage,
        batch: &'a Option<BatchNotifier>,
    ) -> impl Iterator<Item = Event> + 'a {
        let attributes = Value::Object(
            message
                .attributes
                .into_iter()
                .map(|(key, value)| (key.into(), Value::from(value)))
                .collect(),
        );
        let log_namespace = self.log_namespace;
        util::decode_message(
            self.decoder.clone(),
            "gcp_pubsub",
            &message.data,
            message.publish_time.map(|dt| {
                DateTime::from_timestamp(dt.seconds, dt.nanos as u32).expect("invalid timestamp")
            }),
            batch,
            log_namespace,
            &self.events_received,
        )
        .map(move |mut event| {
            if let Some(log) = event.maybe_as_log_mut() {
                log_namespace.insert_source_metadata(
                    PubsubConfig::NAME,
                    log,
                    Some(LegacyKey::Overwrite(path!(MESSAGE_ID_KEY))),
                    path!(MESSAGE_ID_KEY),
                    message.message_id.clone(),
                );
                log_namespace.insert_source_metadata(
                    PubsubConfig::NAME,
                    log,
                    Some(LegacyKey::Overwrite(path!(ATTRIBUTES_KEY))),
                    path!(ATTRIBUTES_KEY),
                    attributes.clone(),
                );
            }
            event
        })
    }
}

fn translate_error(error: tonic::Status) -> State {
    // GCP occasionally issues a connection reset
    // in the middle of the streaming pull. This
    // reset is not technically an error, so we
    // want to retry immediately, but it is
    // reported to us as an error from the
    // underlying library (`tonic`).
    if is_reset(&error) {
        debug!("Stream reset by server.");
        State::RetryNow
    } else {
        emit(GcpPubsubReceiveError { error });
        State::RetryDelay
    }
}

/// Connection failures now arrive through the first streaming pull's status.
fn is_connect_error(error: &Status) -> bool {
    let mut source = error.source();
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<hyper_util::client::legacy::Error>() {
            return error.is_connect();
        }
        source = error.source();
    }
    false
}

/// Find the HTTP/2 reset through Tonic and transport error wrappers.
fn is_reset(error: &Status) -> bool {
    let mut source = error.source();
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<h2::Error>() {
            return error.is_remote() && error.is_reset();
        }
        source = error.source();
    }
    false
}

struct Task {
    task: tokio::task::JoinHandle<()>,
    busy_flag: Arc<AtomicBool>,
}

impl Drop for Task {
    // Dropping a `JoinHandle` detaches its task. Abort instead, so a forced shutdown that drops
    // the source also stops streams still waiting on finalization or the RPC to finish.
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Future for Task {
    type Output = Result<(), tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Self::Output> {
        self.task.poll_unpin(ctx)
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Buf as _, Bytes, BytesMut};
    use prost::Message as _;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
        task::JoinHandle,
        time::timeout,
    };
    use vector_lib::{lookup::OwnedTargetPath, schema::Definition};

    use super::*;
    use crate::{
        shutdown::SourceShutdownCoordinator,
        tls::{
            MaybeTlsSettings, TEST_PEM_CA_PATH, TEST_PEM_CRT_PATH, TEST_PEM_KEY_PATH,
            TlsEnableableConfig,
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<PubsubConfig>();
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = PubsubConfig {
            log_namespace: Some(true),
            ..Default::default()
        };

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition =
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_meaning(OwnedTargetPath::event_root(), "message")
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("gcp_pubsub", "timestamp"),
                    Kind::timestamp().or_undefined(),
                    Some("timestamp"),
                )
                .with_metadata_field(
                    &owned_value_path!("gcp_pubsub", "attributes"),
                    Kind::object(Collection::empty().with_unknown(Kind::bytes())),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("gcp_pubsub", "message_id"),
                    Kind::bytes(),
                    None,
                );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let config = PubsubConfig::default();

        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [LogNamespace::Legacy],
        )
        .with_event_field(
            &owned_value_path!("message"),
            Kind::bytes(),
            Some("message"),
        )
        .with_event_field(
            &owned_value_path!("timestamp"),
            Kind::timestamp().or_undefined(),
            Some("timestamp"),
        )
        .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
        .with_event_field(
            &owned_value_path!("attributes"),
            Kind::object(Collection::empty().with_unknown(Kind::bytes())),
            None,
        )
        .with_event_field(&owned_value_path!("message_id"), Kind::bytes(), None);

        assert_eq!(definitions, Some(expected_definition));
    }

    fn test_config(endpoint: String) -> PubsubConfig {
        PubsubConfig {
            project: "project".into(),
            subscription: "subscription".into(),
            endpoint,
            auth: GcpAuthConfig {
                skip_authentication: true,
                ..Default::default()
            },
            max_concurrency: 1,
            full_response_size: default_full_response(),
            poll_time_seconds: default_poll_time(),
            ack_deadline_secs: default_ack_deadline(),
            retry_delay_secs: Duration::from_hours(1),
            keepalive_secs: default_keepalive(),
            ..Default::default()
        }
    }

    /// Serves streaming pulls and resets each stream once the source acknowledges its first
    /// response, then signals.
    async fn serve_streams(
        tls: MaybeTlsSettings,
    ) -> (String, mpsc::UnboundedReceiver<Option<Vec<u8>>>) {
        let scheme = if tls.is_tls() { "https" } else { "http" };
        let mut listener = tls.bind(&"127.0.0.1:0".parse().unwrap()).await.unwrap();
        let endpoint = format!("{scheme}://{}", listener.local_addr().unwrap());
        let (ready, streams) = mpsc::unbounded_channel();
        crate::spawn_in_current_span(async move {
            while let Ok(mut socket) = listener.accept().await {
                let ready = ready.clone();
                crate::spawn_in_current_span(async move {
                    if socket.handshake().await.is_err() {
                        return;
                    }
                    let alpn = socket
                        .ssl_stream()
                        .and_then(|stream| stream.ssl().selected_alpn_protocol())
                        .map(<[u8]>::to_vec);
                    let Ok(mut connection) = h2::server::handshake(socket).await else {
                        return;
                    };
                    while let Some(Ok((request, mut respond))) = connection.accept().await {
                        let ready = ready.clone();
                        let alpn = alpn.clone();
                        crate::spawn_in_current_span(async move {
                            let mut requests = request.into_body();
                            requests.data().await.unwrap().unwrap();
                            let response = http::Response::builder()
                                .header("content-type", "application/grpc")
                                .body(())
                                .unwrap();
                            let mut stream = respond.send_response(response, false).unwrap();
                            // An empty `StreamingPullResponse`.
                            stream
                                .send_data(Bytes::from_static(&[0; 5]), false)
                                .unwrap();
                            // The acknowledgement shows the source is in its receive loop.
                            requests.data().await.unwrap().unwrap();
                            stream.send_reset(h2::Reason::INTERNAL_ERROR);
                            _ = ready.send(alpn);
                            while let Some(Ok(_)) = requests.data().await {}
                        });
                    }
                });
            }
        });
        (endpoint, streams)
    }

    #[tokio::test]
    async fn remote_stream_reset_retries_immediately() {
        let (endpoint, mut streams) = serve_streams(MaybeTlsSettings::Raw(())).await;
        let (out, _events) = SourceSender::new_test();
        let source = test_config(endpoint)
            .build(SourceContext::new_test(out, None))
            .await
            .unwrap();
        let source = crate::spawn_in_current_span(source);
        // The second stream starts well before the one-hour retry delay.
        for _ in 0..2 {
            timeout(Duration::from_secs(10), streams.recv())
                .await
                .unwrap()
                .unwrap();
        }
        source.abort();
    }

    #[rstest::rstest]
    #[case::server_name(Some(true), Some(true), Some("localhost"), None)]
    #[case::hostname_verification(Some(true), Some(false), None, None)]
    #[case::certificate_verification(Some(false), Some(true), Some("localhost"), None)]
    #[case::configured_alpn(Some(true), Some(true), Some("localhost"), Some("pubsub-test"))]
    #[tokio::test]
    async fn streaming_pull_uses_tls_settings(
        #[case] verify_certificate: Option<bool>,
        #[case] verify_hostname: Option<bool>,
        #[case] server_name: Option<&str>,
        #[case] alpn: Option<&str>,
    ) {
        let protocol = alpn.unwrap_or("h2");
        let tls = MaybeTlsSettings::from_config(
            Some(&TlsEnableableConfig {
                enabled: Some(true),
                options: TlsConfig {
                    crt_file: Some(TEST_PEM_CRT_PATH.into()),
                    key_file: Some(TEST_PEM_KEY_PATH.into()),
                    alpn_protocols: Some(vec![protocol.to_owned()]),
                    ..Default::default()
                },
            }),
            true,
        )
        .unwrap();
        let (endpoint, mut streams) = serve_streams(tls).await;
        let mut config = test_config(endpoint);
        config.tls = Some(TlsConfig {
            ca_file: (verify_certificate != Some(false)).then(|| TEST_PEM_CA_PATH.into()),
            verify_certificate,
            verify_hostname,
            server_name: server_name.map(str::to_owned),
            alpn_protocols: alpn.map(|protocol| vec![protocol.to_owned()]),
            ..Default::default()
        });
        let (out, _events) = SourceSender::new_test();
        let source = config
            .build(SourceContext::new_test(out, None))
            .await
            .unwrap();
        let source = crate::spawn_in_current_span(source);
        // The peer has received an acknowledgement, not just a TLS handshake.
        let negotiated = timeout(Duration::from_secs(10), streams.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(negotiated.as_deref(), Some(protocol.as_bytes()));
        source.abort();
    }

    #[tokio::test]
    async fn streaming_pull_uses_source_proxy() {
        let (proxy, mut streams) = serve_streams(MaybeTlsSettings::Raw(())).await;
        let (out, _events) = SourceSender::new_test();
        let mut cx = SourceContext::new_test(out, None);
        cx.proxy.http = Some(proxy);
        let source = test_config("http://pubsub.invalid/".into())
            .build(cx)
            .await
            .unwrap();
        let source = crate::spawn_in_current_span(source);
        timeout(Duration::from_secs(10), streams.recv())
            .await
            .unwrap()
            .unwrap();
        source.abort();
    }

    // Real TLS I/O cannot advance with Tokio's paused clock. Auto-advancing the
    // timeout can otherwise expire before the operating system services the retry.
    #[tokio::test]
    async fn connection_failures_keep_error_event_and_retry_delay() {
        use crate::test_util::components::{COMPONENT_TESTS_ERROR, init_test};
        use tokio::{io::AsyncReadExt as _, time::Instant};

        init_test();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("https://{}", listener.local_addr().unwrap());
        let (attempts, mut received) = mpsc::unbounded_channel();
        let server = crate::spawn_in_current_span(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                // Abort TLS after the client hello. Each attempt must use the delayed retry path.
                socket.read_u8().await.unwrap();
                attempts.send(Instant::now()).unwrap();
            }
        });
        let (out, _events) = SourceSender::new_test();
        let mut config = test_config(endpoint);
        config.retry_delay_secs = Duration::from_secs(5);
        let source = config
            .build(SourceContext::new_test(out, None))
            .await
            .unwrap();
        let source = crate::spawn_in_current_span(source);
        let first = received.recv().await.unwrap();
        let second = timeout(Duration::from_secs(20), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(second.duration_since(first) >= config.retry_delay_secs);
        vector_lib::event_test_util::contains_name_once("GcpPubsubConnectError").unwrap();
        COMPONENT_TESTS_ERROR.assert(&["error_code", "error_type", "stage"]);
        source.abort();
        server.abort();
    }

    /// Starts the source, waits for `ready`, and checks that it shuts down.
    async fn assert_shuts_down(
        config: PubsubConfig,
        acknowledgements: bool,
        ready: impl Future<Output = ()>,
    ) {
        let component = crate::config::ComponentKey::from("pubsub");
        let (out, _events) = SourceSender::new_test();
        let (mut context, mut shutdown) = SourceContext::new_shutdown(&component, out);
        context.acknowledgements = acknowledgements;
        let source = crate::spawn_in_current_span(config.build(context).await.unwrap());
        timeout(Duration::from_secs(10), ready).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        assert!(shutdown.shutdown_source(&component, deadline).await);
        source.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_stream_shuts_down_with_acknowledgements() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (ready, streaming) = tokio::sync::oneshot::channel();
        crate::spawn_in_current_span(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::handshake(socket).await.unwrap();
            let (request, mut respond) = connection.accept().await.unwrap().unwrap();
            crate::spawn_in_current_span(async move {
                let mut requests = request.into_body();
                requests.data().await.unwrap().unwrap();
                let response = http::Response::builder()
                    .header("content-type", "application/grpc")
                    .body(())
                    .unwrap();
                let mut stream = respond.send_response(response, false).unwrap();
                // An empty `StreamingPullResponse`.
                stream
                    .send_data(Bytes::from_static(&[0; 5]), false)
                    .unwrap();
                // The acknowledgement shows the source is in its receive loop.
                requests.data().await.unwrap().unwrap();
                ready.send(()).unwrap();
                while let Some(Ok(_)) = requests.data().await {}
            });
            while connection.accept().await.is_some() {}
        });

        let ready = async { streaming.await.unwrap() };
        assert_shuts_down(test_config(endpoint), true, ready).await;
    }

    async fn acknowledgement_peer() -> (
        String,
        oneshot::Receiver<Vec<String>>,
        oneshot::Sender<()>,
        JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (observed, acknowledgements) = oneshot::channel();
        let (finish, finish_rx) = oneshot::channel();
        let peer = crate::spawn_in_current_span(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::handshake(socket).await.unwrap();
            let (request, mut respond) = connection.accept().await.unwrap().unwrap();
            crate::spawn_in_current_span(async move {
                let mut requests = request.into_body();
                requests.data().await.unwrap().unwrap();
                let response = http::Response::builder()
                    .header("content-type", "application/grpc")
                    .body(())
                    .unwrap();
                let mut responses = respond.send_response(response, false).unwrap();
                let message = proto::StreamingPullResponse {
                    received_messages: vec![proto::ReceivedMessage {
                        ack_id: "ack-id".into(),
                        message: Some(proto::PubsubMessage {
                            data: b"delivered".to_vec(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
                .encode_to_vec();
                let mut frame = vec![0];
                frame.extend_from_slice(&u32::try_from(message.len()).unwrap().to_be_bytes());
                frame.extend_from_slice(&message);
                responses.send_data(frame.into(), false).unwrap();

                let mut buffer = BytesMut::new();
                let mut ack_ids = Vec::new();
                while let Some(Ok(data)) = requests.data().await {
                    requests
                        .flow_control()
                        .release_capacity(data.len())
                        .unwrap();
                    buffer.extend_from_slice(&data);
                    // HTTP/2 DATA boundaries need not match gRPC message boundaries.
                    while buffer.len() >= 5 {
                        let length = u32::from_be_bytes(buffer[1..5].try_into().unwrap()) as usize;
                        if buffer.len() < 5 + length {
                            break;
                        }
                        let mut frame = buffer.split_to(5 + length);
                        frame.advance(5);
                        let request = proto::StreamingPullRequest::decode(frame).unwrap();
                        ack_ids.extend(request.ack_ids);
                    }
                }
                observed.send(ack_ids).unwrap();
                // Keep the RPC open after the request is half-closed so the test can verify
                // shutdown coordination while the source waits for the server to finish.
                finish_rx.await.unwrap();
                let mut trailers = http::HeaderMap::new();
                trailers.insert("grpc-status", "0".parse().unwrap());
                _ = responses.send_trailers(trailers);
            });
            while connection.accept().await.is_some() {}
        });

        (endpoint, acknowledgements, finish, peer)
    }

    #[rstest::rstest]
    #[case::finalize_before_shutdown(false, false)]
    #[case::finalize_after_shutdown(true, false)]
    #[case::deadline_during_finalization(true, true)]
    #[case::deadline_during_rpc(false, true)]
    #[tokio::test]
    async fn flushes_acknowledgements_on_shutdown(
        #[case] finalize_after_shutdown: bool,
        #[case] force_after_deadline: bool,
    ) {
        let (endpoint, mut acknowledgements, finish, peer) = acknowledgement_peer().await;
        let component = crate::config::ComponentKey::from("pubsub");
        let (out, mut events) = SourceSender::new_test();
        let mut shutdown = SourceShutdownCoordinator::default();
        let (signal, force_shutdown) = shutdown.register_source(&component, false);
        let mut context = SourceContext::new_test(out, None);
        context.key = component.clone();
        context.shutdown = signal;
        context.acknowledgements = true;
        let source =
            crate::spawn_in_current_span(test_config(endpoint).build(context).await.unwrap());
        let mut event = timeout(Duration::from_secs(10), events.next())
            .await
            .unwrap()
            .unwrap();
        let finalize = |event: &mut Event| {
            event
                .metadata_mut()
                .update_status(crate::event::EventStatus::Delivered);
            event.metadata_mut().update_sources();
        };
        if !finalize_after_shutdown {
            finalize(&mut event);
        }

        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(if force_after_deadline { 1 } else { 10 });
        let shutdown_complete = shutdown.shutdown_source(&component, deadline);
        tokio::pin!(shutdown_complete);
        if !finalize_after_shutdown {
            assert_eq!(
                timeout(Duration::from_secs(10), &mut acknowledgements)
                    .await
                    .unwrap()
                    .unwrap(),
                ["ack-id"]
            );
        }

        if force_after_deadline {
            assert!(
                !timeout(Duration::from_secs(10), &mut shutdown_complete)
                    .await
                    .unwrap(),
                "An unfinished source must reach the shutdown deadline"
            );
            timeout(Duration::from_secs(10), force_shutdown)
                .await
                .expect("The shutdown deadline must trigger forced shutdown");
        } else {
            assert!(
                timeout(Duration::from_millis(100), &mut shutdown_complete)
                    .await
                    .is_err(),
                "The coordinator must wait for finalization and RPC completion"
            );
        }

        // Observe the force signal without cancelling the source, then release both stalls
        // so the test can join the source and verify acknowledgement delivery.
        if finalize_after_shutdown {
            finalize(&mut event);
            assert_eq!(
                timeout(Duration::from_secs(10), &mut acknowledgements)
                    .await
                    .unwrap()
                    .unwrap(),
                ["ack-id"]
            );
        }
        finish.send(()).unwrap();
        if !force_after_deadline {
            assert!(shutdown_complete.await);
        }
        timeout(Duration::from_secs(10), source)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        peer.abort();
    }

    #[tokio::test]
    async fn forced_shutdown_cancels_streams_waiting_for_rpc() {
        // The peer never finishes the RPC, so the stream task stays in `finish_stream` until
        // the topology drops the source after the shutdown deadline.
        let (endpoint, acknowledgements, _finish, peer) = acknowledgement_peer().await;
        let component = crate::config::ComponentKey::from("pubsub");
        let (out, mut events) = SourceSender::new_test();
        let mut shutdown = SourceShutdownCoordinator::default();
        let (signal, force_shutdown) = shutdown.register_source(&component, false);
        let mut context = SourceContext::new_test(out, None);
        context.key = component.clone();
        context.shutdown = signal;
        context.acknowledgements = true;
        let source =
            crate::spawn_in_current_span(test_config(endpoint).build(context).await.unwrap());

        let mut event = timeout(Duration::from_secs(10), events.next())
            .await
            .unwrap()
            .unwrap();
        event
            .metadata_mut()
            .update_status(crate::event::EventStatus::Delivered);
        event.metadata_mut().update_sources();
        drop(event);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert!(!shutdown.shutdown_source(&component, deadline).await);
        assert_eq!(
            timeout(Duration::from_secs(10), acknowledgements)
                .await
                .unwrap()
                .unwrap(),
            ["ack-id"]
        );
        timeout(Duration::from_secs(10), force_shutdown)
            .await
            .expect("The shutdown deadline must trigger forced shutdown");

        // Forced shutdown drops the source future, as the topology does.
        source.abort();
        assert!(source.await.unwrap_err().is_cancelled());

        assert!(
            timeout(Duration::from_secs(5), events.next())
                .await
                .expect("Stream tasks must release the output after forced shutdown")
                .is_none()
        );
        peer.abort();
    }

    #[tokio::test]
    async fn connection_setup_and_retry_wait_shut_down() {
        for fail_connection in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("https://{}", listener.local_addr().unwrap());
            let (ready, connected) = tokio::sync::oneshot::channel();
            let peer = crate::spawn_in_current_span(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 4096];
                socket.read_exact(&mut buffer[..1]).await.unwrap();
                if fail_connection {
                    socket.write_all(b"not TLS").await.unwrap();
                    // The client closes this connection before waiting to retry.
                    while matches!(socket.read(&mut buffer).await, Ok(size) if size > 0) {}
                }
                ready.send(()).unwrap();
                if !fail_connection {
                    // Keep the TLS handshake pending until shutdown closes it.
                    while matches!(socket.read(&mut buffer).await, Ok(size) if size > 0) {}
                }
            });
            let ready = async { connected.await.unwrap() };
            assert_shuts_down(test_config(endpoint), false, ready).await;
            peer.await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batches_sent_as_shutdown_starts_do_not_block_it() {
        use prost::Message as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        crate::spawn_in_current_span(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::handshake(socket).await.unwrap();
            let (request, mut respond) = connection.accept().await.unwrap().unwrap();
            crate::spawn_in_current_span(async move {
                let mut requests = request.into_body();
                requests.data().await.unwrap().unwrap();
                let response = http::Response::builder()
                    .header("content-type", "application/grpc")
                    .body(())
                    .unwrap();
                let mut stream = respond.send_response(response, false).unwrap();
                for id in ["a", "b", "c"] {
                    let message = proto::StreamingPullResponse {
                        received_messages: vec![proto::ReceivedMessage {
                            ack_id: id.into(),
                            message: Some(proto::PubsubMessage {
                                data: id.into(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }
                    .encode_to_vec();
                    let mut frame = vec![0];
                    frame.extend_from_slice(&u32::try_from(message.len()).unwrap().to_be_bytes());
                    frame.extend_from_slice(&message);
                    stream.send_data(frame.into(), false).unwrap();
                }
                while let Some(Ok(_)) = requests.data().await {}
            });
            while connection.accept().await.is_some() {}
        });

        let component = crate::config::ComponentKey::from("pubsub");
        // Room for one batch: while the test holds back the output, the source blocks in
        // `send_batch` on the third batch.
        let (out, mut batches) = SourceSender::new_test_sender_with_options(1, None);
        let (mut context, mut shutdown) = SourceContext::new_shutdown(&component, out);
        context.acknowledgements = true;
        let source =
            crate::spawn_in_current_span(test_config(endpoint).build(context).await.unwrap());

        let first = timeout(Duration::from_secs(10), batches.next())
            .await
            .unwrap()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let shutdown_complete = shutdown.shutdown_source(&component, deadline);
        // Release the output only after shutdown starts. The source must finish sending and
        // finalizing the buffered batches before dropping its output and completing shutdown.
        drop(first);
        timeout(Duration::from_secs(20), async {
            while batches.next().await.is_some() {}
        })
        .await
        .unwrap();
        assert!(shutdown_complete.await);
        source.await.unwrap().unwrap();
    }
}

#[cfg(all(test, feature = "gcp-pubsub-integration-tests"))]
mod integration_tests {
    use std::{collections::BTreeMap, sync::LazyLock};

    use base64::prelude::{BASE64_STANDARD, Engine as _};
    use chrono::{DateTime, Utc};
    use futures::{Stream, StreamExt};
    use http::{Method, Request, StatusCode, header::CONTENT_TYPE};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use tokio::{
        task::JoinHandle,
        time::{Duration, Instant, timeout},
    };
    use vrl::{btreemap, event_path};

    use super::*;
    use crate::{
        SourceSender,
        config::{ComponentKey, ProxyConfig},
        event::EventStatus,
        gcp,
        http::HttpClient,
        shutdown,
        test_util::{
            self, components,
            components::{SOURCE_TAGS, assert_source_compliance},
            random_string,
        },
    };

    const PROJECT: &str = "sourceproject";
    static PROJECT_URI: LazyLock<String> =
        LazyLock::new(|| format!("{}/v1/projects/{PROJECT}", *gcp::PUBSUB_ADDRESS));
    // Minimum custom deadline allowed by Pub/Sub.
    const ACK_DEADLINE: Duration = Duration::from_secs(10);
    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    #[rstest::rstest]
    #[tokio::test]
    async fn oneshot(#[values(false, true)] acknowledgements: bool) {
        assert_source_compliance(&SOURCE_TAGS, async move {
            let (tester, mut rx, shutdown) = setup(EventStatus::Delivered, acknowledgements).await;
            let test_data = tester.send_test_events(99, BTreeMap::new()).await;
            receive_events(&mut rx, &test_data).await;
            tester.shutdown(shutdown).await;
        })
        .await;
    }

    #[tokio::test]
    async fn shuts_down_before_data_received() {
        let (tester, mut rx, shutdown) = setup(EventStatus::Delivered, true).await;

        tester.shutdown(shutdown).await;

        assert!(rx.next().await.is_none());
        tester.send_test_events(1, BTreeMap::new()).await;
        assert!(rx.next().await.is_none());
        assert_eq!(tester.pull_count(1).await, 1);
    }

    #[tokio::test]
    async fn shuts_down_after_data_received() {
        assert_source_compliance(&SOURCE_TAGS, async move {
            let (tester, mut rx, shutdown) = setup(EventStatus::Delivered, true).await;

            let test_data = tester.send_test_events(1, BTreeMap::new()).await;
            receive_events(&mut rx, &test_data).await;

            tester.shutdown(shutdown).await;

            assert!(rx.next().await.is_none());
            tester.send_test_events(1, BTreeMap::new()).await;
            assert!(rx.next().await.is_none());
            assert_eq!(tester.pull_count(1).await, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn streams_data() {
        assert_source_compliance(&SOURCE_TAGS, async move {
            let (tester, mut rx, shutdown) = setup(EventStatus::Delivered, true).await;
            for _ in 0..10 {
                let test_data = tester.send_test_events(9, BTreeMap::new()).await;
                receive_events(&mut rx, &test_data).await;
            }
            tester.shutdown(shutdown).await;
        })
        .await;
    }

    #[tokio::test]
    async fn sends_attributes() {
        assert_source_compliance(&SOURCE_TAGS, async move {
            let (tester, mut rx, shutdown) = setup(EventStatus::Delivered, true).await;
            let attributes = btreemap![
                random_string(8) => random_string(88),
                random_string(8) => random_string(88),
                random_string(8) => random_string(88),
            ];
            let test_data = tester.send_test_events(1, attributes).await;
            receive_events(&mut rx, &test_data).await;
            tester.shutdown(shutdown).await;
        })
        .await;
    }

    #[tokio::test]
    async fn acks_received() {
        assert_source_compliance(&SOURCE_TAGS, async move {
            let (tester, mut rx, shutdown) = setup(EventStatus::Delivered, true).await;

            let test_data = tester.send_test_events(1, BTreeMap::new()).await;
            receive_events(&mut rx, &test_data).await;

            tester.shutdown(shutdown).await;

            // Make sure there are no messages left in the queue
            assert_eq!(tester.pull_count(10).await, 0);

            // Wait for the acknowledgement deadline to expire
            tokio::time::sleep(ACK_DEADLINE + Duration::from_secs(2)).await;

            // All messages are still acknowledged
            assert_eq!(tester.pull_count(10).await, 0);
        })
        .await;
    }

    #[rstest::rstest]
    #[case::rejected(EventStatus::Rejected)]
    #[case::errored(EventStatus::Errored)]
    #[tokio::test]
    async fn does_not_ack_unsuccessful_events(#[case] status: EventStatus) {
        assert_source_compliance(&SOURCE_TAGS, async {
            let (tester, mut rx, shutdown) = setup(status, true).await;

            let test_data = tester.send_test_events(1, BTreeMap::new()).await;
            receive_events(&mut rx, &test_data).await;

            tester.shutdown(shutdown).await;

            // Poll with an independent consumer: redelivery is asynchronous, and it must be
            // the original message rather than an unrelated message with the same count.
            let messages = timeout(ACK_DEADLINE + TEST_TIMEOUT, async {
                loop {
                    let messages = tester.pull_messages(1).await;
                    if !messages.is_empty() {
                        break messages;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            })
            .await
            .expect("Unacknowledged message was not redelivered");
            assert_eq!(messages.len(), 1);
            let (id, line) = test_data.messages.first_key_value().unwrap();
            assert_eq!(messages[0]["message"]["messageId"], *id);
            assert_eq!(messages[0]["message"]["data"], BASE64_STANDARD.encode(line));
        })
        .await;
    }

    async fn setup(
        status: EventStatus,
        acknowledgements: bool,
    ) -> (Tester, impl Stream<Item = Event> + Unpin, RunningSource) {
        components::init_test();

        // Compose starts the emulator process without waiting for its listening socket.
        let endpoint: Uri = gcp::PUBSUB_ADDRESS.parse().unwrap();
        let address = endpoint.authority().unwrap().as_str().to_owned();
        test_util::wait_for_duration(
            move || {
                let address = address.clone();
                async move { tokio::net::TcpStream::connect(address).await.is_ok() }
            },
            TEST_TIMEOUT,
        )
        .await;

        let tls_settings = TlsSettings::from_options(None).unwrap();
        let client = HttpClient::new(tls_settings.into(), &ProxyConfig::default()).unwrap();
        let tester = Tester::new(client).await;

        let (rx, shutdown) = tester.spawn_source(status, acknowledgements).await;

        (tester, rx, shutdown)
    }

    fn now_trunc() -> DateTime<Utc> {
        let start = Utc::now().timestamp();
        // Truncate the milliseconds portion, the hard way.
        DateTime::from_timestamp(start, 0).expect("invalid timestamp")
    }

    struct Tester {
        client: HttpClient,
        topic: String,
        subscription: String,
        component: ComponentKey,
    }

    struct TestData {
        messages: BTreeMap<String, String>,
        start: DateTime<Utc>,
        attributes: BTreeMap<String, String>,
    }

    struct RunningSource {
        shutdown: shutdown::SourceShutdownCoordinator,
        task: JoinHandle<()>,
    }

    impl Tester {
        async fn new(client: HttpClient) -> Self {
            let this = Self {
                client,
                topic: format!("topic-{}", random_string(10).to_lowercase()),
                subscription: format!("sub-{}", random_string(10).to_lowercase()),
                component: ComponentKey::from("gcp_pubsub"),
            };

            this.request(Method::PUT, "topics/{topic}", json!({})).await;

            let body = json!({
                "topic": format!("projects/{PROJECT}/topics/{}", this.topic),
                "ackDeadlineSeconds": ACK_DEADLINE.as_secs(),
            });
            this.request(Method::PUT, "subscriptions/{sub}", body).await;

            this
        }

        async fn spawn_source(
            &self,
            status: EventStatus,
            acknowledgements: bool,
        ) -> (impl Stream<Item = Event> + Unpin + use<>, RunningSource) {
            let (tx, rx) = SourceSender::new_test_finalize(status);
            let config = PubsubConfig {
                project: PROJECT.into(),
                subscription: self.subscription.clone(),
                endpoint: gcp::PUBSUB_ADDRESS.clone(),
                auth: GcpAuthConfig {
                    skip_authentication: true,
                    ..Default::default()
                },
                ack_deadline_secs: ACK_DEADLINE,
                ..Default::default()
            };
            let (mut ctx, shutdown) = SourceContext::new_shutdown(&self.component, tx);
            ctx.acknowledgements = acknowledgements;
            let source = config.build(ctx).await.expect("Failed to build source");
            let task =
                crate::spawn_in_current_span(
                    async move { source.await.expect("Failed to run source") },
                );

            (rx, RunningSource { shutdown, task })
        }

        async fn send_test_events(
            &self,
            count: usize,
            attributes: BTreeMap<String, String>,
        ) -> TestData {
            let start = now_trunc();
            let lines: Vec<_> = test_util::random_lines(44).take(count).collect();
            let messages: Vec<_> = lines
                .iter()
                .map(|input| BASE64_STANDARD.encode(input))
                .map(|data| json!({ "data": data, "attributes": attributes.clone() }))
                .collect();
            let body = json!({ "messages": messages });
            let response = self
                .request(Method::POST, "topics/{topic}:publish", body)
                .await;
            let ids = response["messageIds"].as_array().unwrap();
            assert_eq!(ids.len(), lines.len());
            let messages = ids
                .iter()
                .zip(lines)
                .map(|(id, line)| (id.as_str().unwrap().to_owned(), line))
                .collect();

            TestData {
                messages,
                start,
                attributes,
            }
        }

        async fn pull_count(&self, count: usize) -> usize {
            self.pull_messages(count).await.len()
        }

        async fn pull_messages(&self, count: usize) -> Vec<Value> {
            let response = self
                .request(
                    Method::POST,
                    "subscriptions/{sub}:pull",
                    json!({ "maxMessages": count, "returnImmediately": true }),
                )
                .await;
            response
                .get("receivedMessages")
                .map_or_else(Vec::new, |messages| messages.as_array().unwrap().clone())
        }

        async fn request(&self, method: Method, base: &str, body: Value) -> Value {
            let path = base
                .replace("{topic}", &self.topic)
                .replace("{sub}", &self.subscription);
            let uri = [PROJECT_URI.as_str(), &path].join("/");
            let body = crate::serde::json::to_bytes(&body).unwrap().freeze();
            let request = Request::builder()
                .method(method.clone())
                .uri(&uri)
                .header(CONTENT_TYPE, "application/json")
                .body(vector_http::full_body(body))
                .unwrap();
            timeout(TEST_TIMEOUT, async {
                let response = self.client.send(request).await.unwrap();
                let status = response.status();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{method} {uri}: {}",
                    String::from_utf8_lossy(&body)
                );
                serde_json::from_slice(&body).unwrap()
            })
            .await
            .expect("Emulator request timed out")
        }

        async fn shutdown(&self, mut source: RunningSource) {
            let deadline = Instant::now() + TEST_TIMEOUT;
            assert!(
                source
                    .shutdown
                    .shutdown_source(&self.component, deadline)
                    .await
            );
            timeout(TEST_TIMEOUT, source.task).await.unwrap().unwrap();
        }
    }

    async fn receive_events(rx: &mut (impl Stream<Item = Event> + Unpin), test_data: &TestData) {
        let events: Vec<Event> = timeout(
            TEST_TIMEOUT,
            test_util::collect_n_stream(rx, test_data.messages.len()),
        )
        .await
        .unwrap();

        let end = Utc::now();
        let mut messages = test_data.messages.clone();

        assert_eq!(events.len(), messages.len());
        for event in events {
            let log = event.into_log();
            // Pub/Sub does not guarantee delivery order without ordering keys.
            let id = log
                .get(event_path!("message_id"))
                .unwrap()
                .to_string_lossy();
            let message = messages
                .remove(id.as_ref())
                .expect("Unexpected or duplicate message ID");
            assert_eq!(log.get(event_path!("message")), Some(&message.into()));
            assert_eq!(
                log.get(event_path!("source_type")),
                Some(&"gcp_pubsub".into())
            );
            assert!(
                log.get(event_path!("timestamp"))
                    .unwrap()
                    .as_timestamp()
                    .unwrap()
                    >= &test_data.start
            );
            assert!(
                log.get(event_path!("timestamp"))
                    .unwrap()
                    .as_timestamp()
                    .unwrap()
                    <= &end
            );
            let logattr = log
                .get(event_path!("attributes"))
                .expect("missing attributes")
                .as_object()
                .unwrap()
                .clone();
            assert_eq!(logattr.len(), test_data.attributes.len());
            for (a, b) in logattr.into_iter().zip(&test_data.attributes) {
                assert_eq!(&a.0, b.0.as_str());
                assert_eq!(a.1, b.1.clone().into());
            }
        }
        assert!(messages.is_empty(), "Published messages were not received");
    }
}
