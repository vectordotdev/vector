//! The watch/processing loop of the `kubernetes_events` source.

use std::{
    collections::HashSet,
    num::NonZeroUsize,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::config::{self, KubernetesEventsConfig};
use super::deduper::{DedupResult, Deduper, PendingDedupeRecord};
use super::kube_timestamp_to_chrono;
use super::leader_election::{
    AcquiredLeadership, LeaderElectionSettings, LeadershipEnd, LeadershipRenewer, LeaseCoordinator,
    ResourceVersionCheckpoints,
};
use super::watcher::{self as checkpoint_watcher, ApplyKind};
use crate::{
    SourceSender,
    config::{DataType, SourceConfig, SourceContext, SourceOutput},
    event::{EstimatedJsonEncodedSizeOf, Event, LogEvent},
    internal_events::{
        KubernetesEventsInvalidEventError, KubernetesEventsLeaderAcquired,
        KubernetesEventsLeaderLost, KubernetesEventsSerializationError, KubernetesEventsWatchError,
        KubernetesEventsWatchTimeoutError, StreamClosedError,
    },
    shutdown::ShutdownSignal,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt, stream::SelectAll};
use http::{HeaderName, HeaderValue, Response};
use http_body::Body as HttpBody;
use http_body_util::BodyExt as _;
use k8s_openapi::api::events::v1::Event as KubeEvent;
use kube::{
    Api, Client, Config as ClientConfig,
    client::ClientBuilder,
    config::{KubeConfigOptions, Kubeconfig},
    runtime::{WatchStreamExt, watcher},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::select;
use tokio::time::{Instant, sleep_until};
use tower::util::MapResponseLayer;
use vector_lib::{
    config::{LegacyKey, LogNamespace, log_schema},
    internal_event::{
        ByteSize, BytesReceived, BytesReceivedHandle, ComponentEventsDropped, CountByteSize,
        EventsReceived, EventsReceivedHandle, InternalEventHandle as _, Protocol, UNINTENTIONAL,
        emit, register,
    },
    lookup::{event_path, path},
};

type WatchItem = (
    String,
    Option<String>,
    Result<checkpoint_watcher::Event, checkpoint_watcher::Error>,
);
type WatchStream = Pin<Box<dyn Stream<Item = WatchItem> + Send>>;

struct EventIdentity {
    uid: String,
    resource_version: String,
}

#[derive(Serialize)]
struct CheckpointConfiguration {
    api_resource: &'static str,
    namespaces: Vec<String>,
    field_selector: Option<String>,
    label_selector: Option<String>,
    include_types: Vec<String>,
    include_reasons: Vec<String>,
    include_involved_object_kinds: Vec<String>,
    max_event_age_seconds: u64,
}

fn canonicalize_set(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values.dedup();
    values
}

fn checkpoint_configuration_hash(config: &KubernetesEventsConfig) -> String {
    let configuration = CheckpointConfiguration {
        api_resource: "events.k8s.io/v1/events",
        namespaces: canonicalize_set(config.namespaces.clone()),
        field_selector: config.selectors.field.clone(),
        label_selector: config.selectors.label.clone(),
        include_types: canonicalize_set(config.include.types.clone()),
        include_reasons: canonicalize_set(config.include.reasons.clone()),
        include_involved_object_kinds: canonicalize_set(
            config.include.involved_object_kinds.clone(),
        ),
        max_event_age_seconds: config.max_event_age_seconds,
    };

    let serialized = serde_json::to_vec(&configuration)
        .expect("checkpoint configuration contains only serializable values");
    format!("{:x}", Sha256::digest(serialized))
}

fn to_filter(values: &[String]) -> Option<HashSet<String>> {
    (!values.is_empty()).then(|| values.iter().cloned().collect())
}

fn checkpoint_stream(namespace: Option<&str>) -> String {
    namespace.map_or_else(
        || "all-namespaces".to_string(),
        |namespace| format!("namespace/{namespace}"),
    )
}

fn measure_response_bytes<B>(
    response: Response<B>,
    bytes_received: BytesReceivedHandle,
) -> Response<impl HttpBody<Data = Bytes, Error = B::Error> + Send + 'static>
where
    B: HttpBody<Data = Bytes> + Send + 'static,
{
    response.map(move |body| {
        body.map_frame(move |frame| {
            if let Some(data) = frame.data_ref() {
                bytes_received.emit(ByteSize(data.len()));
            }
            frame
        })
    })
}

pub(super) struct KubernetesEventsSource {
    client: Client,
    lease_client: Option<Client>,
    namespaces: Vec<String>,
    type_filter: Option<HashSet<String>>,
    reason_filter: Option<HashSet<String>>,
    kind_filter: Option<HashSet<String>>,
    max_event_age: Duration,
    dedupe_retention: Duration,
    dedupe_max_entries: NonZeroUsize,
    watcher_config: watcher::Config,
    include_previous_event: bool,
    include_managed_fields: bool,
    events_received: EventsReceivedHandle,
    leader_election: Option<LeaderElectionSettings>,
    checkpoint_configuration_hash: String,
}

#[async_trait::async_trait]
#[typetag::serde(name = "kubernetes_events")]
impl SourceConfig for KubernetesEventsConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<crate::sources::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);

        let mut client_config = match &self.kube_config_file {
            Some(path) => {
                ClientConfig::from_custom_kubeconfig(
                    Kubeconfig::read_from(path)?,
                    &KubeConfigOptions::default(),
                )
                .await?
            }
            None => ClientConfig::infer().await?,
        };

        if let Ok(user_agent) = HeaderValue::from_str(&format!(
            "{}/{}",
            crate::built_info::PKG_NAME,
            crate::built_info::PKG_VERSION
        )) {
            client_config
                .headers
                .push((HeaderName::from_static("user-agent"), user_agent));
        }

        let protocol = match client_config.cluster_url.scheme_str() {
            Some("https") => Protocol::HTTPS,
            _ => Protocol::HTTP,
        };
        let lease_client = self
            .leader_election
            .enabled
            .then(|| Client::try_from(client_config.clone()))
            .transpose()?;
        let bytes_received = register(BytesReceived::from(protocol));
        let client = ClientBuilder::try_from(client_config)?
            .with_layer(&MapResponseLayer::new(move |response| {
                measure_response_bytes(response, bytes_received.clone())
            }))
            .build();

        let mut source = KubernetesEventsSource::new(client, self)?;
        source.lease_client = lease_client;
        Ok(crate::sources::opaque_source(source.run(
            cx.out,
            cx.shutdown,
            log_namespace,
        )))
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        vec![SourceOutput::new_maybe_logs(
            DataType::Log,
            config::schema_definition(log_namespace),
        )]
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

impl KubernetesEventsSource {
    fn new(client: Client, config: &KubernetesEventsConfig) -> crate::Result<Self> {
        if config.deduplication.retention_seconds == 0 {
            return Err("deduplication.retention_seconds must be greater than 0".into());
        }
        if !(1..=config::MAX_WATCH_TIMEOUT_SECS).contains(&config.watch_timeout_seconds) {
            return Err(format!(
                "watch_timeout_seconds must be between 1 and {}",
                config::MAX_WATCH_TIMEOUT_SECS
            )
            .into());
        }

        let checkpoint_configuration_hash = checkpoint_configuration_hash(config);
        let namespaces = canonicalize_set(config.namespaces.clone());
        let type_filter = to_filter(&config.include.types);
        let reason_filter = to_filter(&config.include.reasons);
        let kind_filter = to_filter(&config.include.involved_object_kinds);

        let mut watcher_config = watcher::Config::default().timeout(config.watch_timeout_seconds);
        if let Some(selector) = &config.selectors.field {
            watcher_config = watcher_config.fields(selector);
        }
        if let Some(selector) = &config.selectors.label {
            watcher_config = watcher_config.labels(selector);
        }

        Ok(Self {
            client,
            lease_client: None,
            namespaces,
            type_filter,
            reason_filter,
            kind_filter,
            max_event_age: Duration::from_secs(config.max_event_age_seconds),
            dedupe_retention: Duration::from_secs(config.deduplication.retention_seconds),
            dedupe_max_entries: config.deduplication.max_entries,
            watcher_config,
            include_previous_event: config.deduplication.include_previous_event,
            include_managed_fields: config.include_managed_fields,
            events_received: register(EventsReceived),
            leader_election: LeaderElectionSettings::from_config(&config.leader_election)?,
            checkpoint_configuration_hash,
        })
    }

    fn build_streams(
        &self,
        checkpoints: Option<&ResourceVersionCheckpoints>,
    ) -> SelectAll<WatchStream> {
        let mut streams = SelectAll::new();

        if self.namespaces.is_empty() {
            let api: Api<KubeEvent> = Api::all(self.client.clone());
            streams.push(self.make_stream(api, None, checkpoints));
        } else {
            for namespace in &self.namespaces {
                let api: Api<KubeEvent> = Api::namespaced(self.client.clone(), namespace);
                streams.push(self.make_stream(api, Some(namespace.clone()), checkpoints));
            }
        }

        streams
    }

    fn make_stream(
        &self,
        api: Api<KubeEvent>,
        namespace: Option<String>,
        checkpoints: Option<&ResourceVersionCheckpoints>,
    ) -> WatchStream {
        let cfg = self.watcher_config.clone();
        let stream = checkpoint_stream(namespace.as_deref());
        let initial_resource_version = checkpoints
            .and_then(|checkpoints| checkpoints.get(&stream))
            .map(ToString::to_string);
        Box::pin(
            checkpoint_watcher::resumable_watcher(api, cfg, initial_resource_version)
                .default_backoff()
                .map(move |event| (stream.clone(), namespace.clone(), event)),
        )
    }

    async fn run(
        mut self,
        mut out: SourceSender,
        mut shutdown: ShutdownSignal,
        log_namespace: LogNamespace,
    ) -> Result<(), ()> {
        let mut deduper = Deduper::new(self.dedupe_retention, self.dedupe_max_entries);

        if let Some(settings) = self.leader_election.clone() {
            return self
                .run_with_leader_election(
                    &mut out,
                    &mut shutdown,
                    log_namespace,
                    &mut deduper,
                    settings,
                )
                .await;
        }

        self.run_active(&mut out, &mut shutdown, log_namespace, &mut deduper)
            .await
    }

    async fn run_active(
        &mut self,
        out: &mut SourceSender,
        shutdown: &mut ShutdownSignal,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
    ) -> Result<(), ()> {
        let mut streams = self.build_streams(None);
        let mut prune_deadline = deduper.next_expiration();
        let mut prune_sleep = pin!(sleep_until(prune_deadline.unwrap_or_else(Instant::now)));

        loop {
            let next_prune = deduper.next_expiration();
            if next_prune != prune_deadline {
                prune_deadline = next_prune;
                if let Some(deadline) = prune_deadline {
                    prune_sleep.as_mut().reset(deadline);
                }
            }

            select! {
                _ = &mut *shutdown => break,
                () = &mut prune_sleep, if prune_deadline.is_some() => {
                    deduper.prune();
                }
                maybe_event = streams.next() => {
                    match maybe_event {
                        Some((_, namespace, Ok(event))) => {
                            if let Some(processed) =
                                self.handle_event(
                                    namespace.as_deref(),
                                    event,
                                    log_namespace,
                                    deduper,
                                )
                            {
                                let dedupe_record = processed.dedupe_record;
                                if send_event(out, processed.event).await.is_err() {
                                    return Err(());
                                }
                                deduper.commit(dedupe_record);
                            }
                        }
                        Some((_, _, Err(error))) => {
                            emit_watch_error(error);
                        }
                        None => break,
                    }
                }
            }
        }

        Ok(())
    }

    async fn run_with_leader_election(
        &mut self,
        out: &mut SourceSender,
        shutdown: &mut ShutdownSignal,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
        settings: LeaderElectionSettings,
    ) -> Result<(), ()> {
        let lease_client = self
            .lease_client
            .clone()
            .unwrap_or_else(|| self.client.clone());
        let coordinator = LeaseCoordinator::new(lease_client, settings);

        loop {
            let Some(acquired) = coordinator
                .wait_for_leadership(shutdown, &self.checkpoint_configuration_hash)
                .await
            else {
                break;
            };

            emit(KubernetesEventsLeaderAcquired {
                identity: coordinator.settings.identity.clone(),
                lease_namespace: coordinator.settings.lease_namespace.clone(),
                lease_name: coordinator.settings.lease_name.clone(),
                checkpoint_streams: acquired.checkpoints.len(),
                checkpoint_status: acquired.checkpoint_resume.as_str(),
            });

            match self
                .run_leadership_epoch(
                    out,
                    shutdown,
                    log_namespace,
                    deduper,
                    &coordinator,
                    acquired,
                )
                .await?
            {
                LeadershipEnd::Shutdown => break,
                LeadershipEnd::RestartWatch => {}
                LeadershipEnd::Lost(reason) => {
                    deduper.invalidate_previous_events();
                    emit(KubernetesEventsLeaderLost {
                        identity: coordinator.settings.identity.clone(),
                        reason,
                    });
                }
            }
        }

        Ok(())
    }

    async fn run_leadership_epoch(
        &mut self,
        out: &mut SourceSender,
        shutdown: &mut ShutdownSignal,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
        coordinator: &LeaseCoordinator,
        acquired: AcquiredLeadership,
    ) -> Result<LeadershipEnd, ()> {
        let mut checkpoints = acquired.checkpoints;
        let mut streams = self.build_streams(Some(&checkpoints));
        let mut renewer = LeadershipRenewer::new(coordinator, acquired.acquired_at);
        let mut prune_deadline = deduper.next_expiration();
        let mut prune_sleep = pin!(sleep_until(prune_deadline.unwrap_or_else(Instant::now)));

        let end = loop {
            let next_prune = deduper.next_expiration();
            if next_prune != prune_deadline {
                prune_deadline = next_prune;
                if let Some(deadline) = prune_deadline {
                    prune_sleep.as_mut().reset(deadline);
                }
            }

            select! {
                biased;

                _ = &mut *shutdown => break LeadershipEnd::Shutdown,
                end = renewer.step(&checkpoints) => {
                    if let Some(end) = end {
                        break end;
                    }
                }
                () = &mut prune_sleep, if prune_deadline.is_some() => {
                    deduper.prune();
                }
                maybe_event = streams.next() => {
                    match maybe_event {
                        Some((stream, namespace, Ok(event))) => {
                            let checkpoint = event.checkpoint().map(ToString::to_string);
                            if let Some(processed) =
                                self.handle_event(
                                    namespace.as_deref(),
                                    event,
                                    log_namespace,
                                    deduper,
                                )
                            {
                                let dedupe_record = processed.dedupe_record;
                                if let Some(end) = send_event_with_leadership(
                                    out,
                                    processed.event,
                                    shutdown,
                                    &mut renewer,
                                    &checkpoints,
                                )
                                .await?
                                {
                                    break end;
                                }
                                deduper.commit(dedupe_record);
                            }
                            if let Some(resource_version) = checkpoint {
                                checkpoints.set(stream, resource_version);
                            }
                        }
                        Some((_, _, Err(error))) => {
                            emit_watch_error(error);
                        }
                        None => break LeadershipEnd::RestartWatch,
                    }
                }
            }
        };

        // Hand the Lease back so another replica can take over without waiting for it to expire.
        // The release writes the checkpoints of the last successfully sent event; nothing is sent
        // after it starts.
        if matches!(end, LeadershipEnd::Shutdown) {
            coordinator
                .release(&checkpoints, renewer.deadline_at())
                .await;
        }

        Ok(end)
    }

    fn handle_event(
        &mut self,
        namespace: Option<&str>,
        event: checkpoint_watcher::Event,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
    ) -> Option<ProcessedEvent> {
        match event {
            checkpoint_watcher::Event::Apply { event, kind } => {
                self.process_apply_event(namespace, event, log_namespace, deduper, Some(kind))
            }
            checkpoint_watcher::Event::InitApply(event) => {
                self.process_apply_event(namespace, event, log_namespace, deduper, None)
            }
            checkpoint_watcher::Event::Delete(event) => {
                if let Some(uid) = event.metadata.uid.as_deref() {
                    deduper.remove(uid);
                }
                None
            }
            checkpoint_watcher::Event::InitDone { .. } => {
                deduper.prune();
                None
            }
            checkpoint_watcher::Event::Init | checkpoint_watcher::Event::Bookmark { .. } => None,
        }
    }

    fn process_apply_event(
        &self,
        namespace: Option<&str>,
        mut event: KubeEvent,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
        apply_kind: Option<ApplyKind>,
    ) -> Option<ProcessedEvent> {
        // Strip before anything keeps the event, so neither the output, `old_event`, nor the
        // deduplication cache carries the server-side apply bookkeeping.
        if !self.include_managed_fields {
            event.metadata.managed_fields = None;
        }

        let EventIdentity {
            uid,
            resource_version,
        } = event_identity(&event)?;

        if !self.type_allowed(&event) || !self.reason_allowed(&event) || !self.kind_allowed(&event)
        {
            self.skip_event(deduper, uid, resource_version, event, "filtered");
            return None;
        }

        let timestamp = observed_event_timestamp(&event).unwrap_or_else(Utc::now);
        if self.is_older_than(timestamp) {
            self.skip_event(deduper, uid, resource_version, event, "expired");
            return None;
        }

        let (verb, previous) =
            match deduper.evaluate(&uid, &resource_version, self.include_previous_event) {
                DedupResult::Duplicate => {
                    debug!(message = "Skipping Kubernetes event.", reason = "duplicate");
                    return None;
                }
                DedupResult::Added if apply_kind == Some(ApplyKind::Modified) => ("UPDATED", None),
                DedupResult::Added => ("ADDED", None),
                DedupResult::Updated { previous } => ("UPDATED", previous),
            };

        let log = build_log(
            &event,
            &KubernetesEventMetadata {
                verb,
                uid: &uid,
                namespace: namespace.or(event.metadata.namespace.as_deref()),
                reason: event.reason.as_deref(),
                type_: event.type_.as_deref(),
                received_at: Utc::now(),
            },
            timestamp,
            previous.as_deref(),
            log_namespace,
        )?;

        let byte_size = log.estimated_json_encoded_size_of();
        self.events_received.emit(CountByteSize(1, byte_size));

        Some(ProcessedEvent {
            event: Event::from(log),
            dedupe_record: PendingDedupeRecord {
                uid,
                resource_version,
                event: self.include_previous_event.then(|| Arc::new(event)),
            },
        })
    }

    /// Skips a Kubernetes event before constructing a Vector log. When previous-event output is
    /// enabled, the version is still cached so that a later update reports the most recently
    /// observed version.
    fn skip_event(
        &self,
        deduper: &mut Deduper,
        uid: String,
        resource_version: String,
        event: KubeEvent,
        reason: &'static str,
    ) {
        if self.include_previous_event {
            deduper.commit(PendingDedupeRecord {
                uid,
                resource_version,
                event: Some(Arc::new(event)),
            });
        }
        debug!(message = "Skipping Kubernetes event.", reason);
    }

    fn type_allowed(&self, event: &KubeEvent) -> bool {
        match (&self.type_filter, &event.type_) {
            (None, _) => true,
            (Some(filter), Some(value)) => filter.contains(value),
            (Some(_), None) => false,
        }
    }

    fn reason_allowed(&self, event: &KubeEvent) -> bool {
        match (&self.reason_filter, &event.reason) {
            (None, _) => true,
            (Some(filter), Some(value)) => filter.contains(value),
            (Some(_), None) => false,
        }
    }

    fn kind_allowed(&self, event: &KubeEvent) -> bool {
        match (&self.kind_filter, &event.regarding) {
            (None, _) => true,
            (Some(filter), Some(reference)) => {
                reference.kind.as_ref().is_some_and(|k| filter.contains(k))
            }
            (Some(_), None) => false,
        }
    }

    fn is_older_than(&self, timestamp: DateTime<Utc>) -> bool {
        if self.max_event_age.is_zero() {
            return false;
        }
        match Utc::now().signed_duration_since(timestamp).to_std() {
            Ok(age) => age > self.max_event_age,
            Err(_) => false,
        }
    }
}

struct KubernetesEventMetadata<'a> {
    verb: &'a str,
    uid: &'a str,
    namespace: Option<&'a str>,
    reason: Option<&'a str>,
    type_: Option<&'a str>,
    received_at: DateTime<Utc>,
}

fn insert_kubernetes_events_metadata(
    log_namespace: LogNamespace,
    log: &mut LogEvent,
    metadata: &KubernetesEventMetadata<'_>,
) {
    log_namespace.insert_source_metadata(
        KubernetesEventsConfig::NAME,
        log,
        Some(LegacyKey::InsertIfEmpty(path!("verb"))),
        path!("verb"),
        metadata.verb,
    );
    log_namespace.insert_source_metadata(
        KubernetesEventsConfig::NAME,
        log,
        Some(LegacyKey::InsertIfEmpty(path!("event_uid"))),
        path!("event_uid"),
        metadata.uid,
    );
    if let Some(namespace) = metadata.namespace {
        log_namespace.insert_source_metadata(
            KubernetesEventsConfig::NAME,
            log,
            Some(LegacyKey::InsertIfEmpty(path!("namespace"))),
            path!("namespace"),
            namespace,
        );
    }
    if let Some(reason) = metadata.reason {
        log_namespace.insert_source_metadata(
            KubernetesEventsConfig::NAME,
            log,
            Some(LegacyKey::InsertIfEmpty(path!("reason"))),
            path!("reason"),
            reason,
        );
    }
    if let Some(type_) = metadata.type_ {
        log_namespace.insert_source_metadata(
            KubernetesEventsConfig::NAME,
            log,
            Some(LegacyKey::InsertIfEmpty(path!("type"))),
            path!("type"),
            type_,
        );
    }
    log_namespace.insert_standard_vector_source_metadata(
        log,
        KubernetesEventsConfig::NAME,
        metadata.received_at,
    );
}

/// Builds the Vector log for a Kubernetes event. Returns `None` if the event cannot be
/// serialized.
fn build_log(
    event: &KubeEvent,
    metadata: &KubernetesEventMetadata<'_>,
    timestamp: DateTime<Utc>,
    previous: Option<&KubeEvent>,
    log_namespace: LogNamespace,
) -> Option<LogEvent> {
    let event_value = match serde_json::to_value(event) {
        Ok(value) => value,
        Err(error) => {
            emit(KubernetesEventsSerializationError { error });
            return None;
        }
    };

    let mut log = match log_namespace {
        LogNamespace::Vector => LogEvent::from(vrl::value::Value::from(event_value)),
        LogNamespace::Legacy => {
            let mut log = LogEvent::default();
            log.insert(event_path!("event"), event_value);
            log
        }
    };

    log_namespace.insert_source_metadata(
        KubernetesEventsConfig::NAME,
        &mut log,
        log_schema().message_key().map(LegacyKey::Overwrite),
        path!("message"),
        event.note.as_deref().unwrap_or_default(),
    );
    log_namespace.insert_source_metadata(
        KubernetesEventsConfig::NAME,
        &mut log,
        log_schema().timestamp_key().map(LegacyKey::Overwrite),
        path!("timestamp"),
        timestamp,
    );

    insert_kubernetes_events_metadata(log_namespace, &mut log, metadata);

    if let Some(controller) = &event.reporting_controller {
        log_namespace.insert_source_metadata(
            KubernetesEventsConfig::NAME,
            &mut log,
            Some(LegacyKey::Overwrite(path!("reporting_controller"))),
            path!("reporting_controller"),
            controller.clone(),
        );
    }
    if let Some(instance) = &event.reporting_instance {
        log_namespace.insert_source_metadata(
            KubernetesEventsConfig::NAME,
            &mut log,
            Some(LegacyKey::Overwrite(path!("reporting_instance"))),
            path!("reporting_instance"),
            instance.clone(),
        );
    }

    if let Some(previous) = previous {
        match serde_json::to_value(previous) {
            Ok(value) => {
                log_namespace.insert_source_metadata(
                    KubernetesEventsConfig::NAME,
                    &mut log,
                    Some(LegacyKey::Overwrite(path!("old_event"))),
                    path!("old_event"),
                    value,
                );
            }
            Err(error) => emit(KubernetesEventsSerializationError { error }),
        }
    }

    Some(log)
}

fn emit_watch_error(error: checkpoint_watcher::Error) {
    if matches!(error, checkpoint_watcher::Error::TimedOut { .. }) {
        emit(KubernetesEventsWatchTimeoutError { error });
    } else {
        emit(KubernetesEventsWatchError {
            error_code: (&error).into(),
            error,
        });
    }
}

struct ProcessedEvent {
    event: Event,
    dedupe_record: PendingDedupeRecord,
}

async fn send_event(out: &mut SourceSender, event: Event) -> Result<(), ()> {
    if out.send_batch([event]).await.is_err() {
        emit(StreamClosedError { count: 1 });
        return Err(());
    }

    Ok(())
}

const CANCELLED_SEND_REASON: &str =
    "Leadership ended before the event was sent; the next leader replays it.";

/// Counts an event whose send was cancelled before the send future ever started.
///
/// Once the send future is polled, `SourceSender` emits `ComponentEventsDropped` itself for the
/// events still buffered inside it. Emitting here as well would count the same event twice, so the
/// caller only uses this while the send has not started.
fn count_cancelled_event_before_send(send_started: &AtomicBool) {
    if !send_started.load(Ordering::Relaxed) {
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count: 1,
            reason: CANCELLED_SEND_REASON,
        });
    }
}

async fn send_event_with_leadership(
    out: &mut SourceSender,
    event: Event,
    shutdown: &mut ShutdownSignal,
    renewer: &mut LeadershipRenewer<'_>,
    checkpoints: &ResourceVersionCheckpoints,
) -> Result<Option<LeadershipEnd>, ()> {
    let mut send = pin!(out.send_batch([event]));
    let send_started = AtomicBool::new(false);
    loop {
        select! {
            biased;

            _ = &mut *shutdown => {
                count_cancelled_event_before_send(&send_started);
                return Ok(Some(LeadershipEnd::Shutdown));
            }
            end = renewer.step(checkpoints) => {
                if let Some(end) = end {
                    count_cancelled_event_before_send(&send_started);
                    return Ok(Some(end));
                }
            }
            result = async {
                send_started.store(true, Ordering::Relaxed);
                send.as_mut().await
            } => {
                if result.is_err() {
                    emit(StreamClosedError { count: 1 });
                    return Err(());
                }
                return Ok(None);
            }
        }
    }
}

fn observed_event_timestamp(event: &KubeEvent) -> Option<DateTime<Utc>> {
    event
        .series
        .as_ref()
        .map(|series| series.last_observed_time.0)
        .or_else(|| event.event_time.as_ref().map(|t| t.0))
        .or_else(|| event.deprecated_last_timestamp.as_ref().map(|t| t.0))
        .or_else(|| event.deprecated_first_timestamp.as_ref().map(|t| t.0))
        .or_else(|| event.metadata.creation_timestamp.as_ref().map(|t| t.0))
        .and_then(kube_timestamp_to_chrono)
}

#[cfg(test)]
fn event_timestamp(event: &KubeEvent) -> DateTime<Utc> {
    observed_event_timestamp(event).unwrap_or_else(Utc::now)
}

fn event_identity(event: &KubeEvent) -> Option<EventIdentity> {
    let Some(uid) = event.metadata.uid.clone() else {
        emit(KubernetesEventsInvalidEventError {
            error_code: InvalidEventErrorCode::MissingUid,
        });
        return None;
    };

    let Some(resource_version) = event.metadata.resource_version.clone() else {
        emit(KubernetesEventsInvalidEventError {
            error_code: InvalidEventErrorCode::MissingResourceVersion,
        });
        return None;
    };

    Some(EventIdentity {
        uid,
        resource_version,
    })
}

/// Bounded `error_code` tags for events rejected by [`event_identity`].
#[derive(Clone, Copy, Debug, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum InvalidEventErrorCode {
    MissingUid,
    MissingResourceVersion,
}

#[cfg(test)]
mod tests {
    use super::super::test_util::{kube_timestamp, make_event, query_param};
    use super::*;
    use crate::sources::kubernetes_events::config::{
        KubernetesEventsDeduplicationConfig, KubernetesEventsIncludeConfig,
    };
    use chrono::{Duration as ChronoDuration, TimeZone};
    use k8s_openapi::api::events::v1::EventSeries;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, Time};
    use vrl::value;

    fn make_source() -> KubernetesEventsSource {
        make_source_with_config(&KubernetesEventsConfig::default())
    }

    fn make_source_with_config(config: &KubernetesEventsConfig) -> KubernetesEventsSource {
        let client_config = ClientConfig::new("http://127.0.0.1:8080".parse().unwrap());
        let client = Client::try_from(client_config).unwrap();
        KubernetesEventsSource::new(client, config).unwrap()
    }

    #[test]
    fn inserts_kubernetes_event_metadata_in_vector_namespace() {
        let mut log = LogEvent::default();
        let received_at = Utc.timestamp_opt(1_700_000_500, 0).unwrap();

        insert_kubernetes_events_metadata(
            LogNamespace::Vector,
            &mut log,
            &KubernetesEventMetadata {
                verb: "ADDED",
                uid: "event-uid",
                namespace: Some("kube-system"),
                reason: Some("FailedScheduling"),
                type_: Some("Warning"),
                received_at,
            },
        );

        let meta = log.metadata().value();
        assert_eq!(
            meta.get(path!(KubernetesEventsConfig::NAME, "verb")),
            Some(&value!("ADDED"))
        );
        assert_eq!(
            meta.get(path!(KubernetesEventsConfig::NAME, "event_uid")),
            Some(&value!("event-uid"))
        );
        assert_eq!(
            meta.get(path!(KubernetesEventsConfig::NAME, "namespace")),
            Some(&value!("kube-system"))
        );
        assert_eq!(
            meta.get(path!(KubernetesEventsConfig::NAME, "reason")),
            Some(&value!("FailedScheduling"))
        );
        assert_eq!(
            meta.get(path!(KubernetesEventsConfig::NAME, "type")),
            Some(&value!("Warning"))
        );
        assert_eq!(
            meta.get(path!("vector", "source_type")),
            Some(&value!(KubernetesEventsConfig::NAME))
        );
        assert_eq!(
            meta.get(path!("vector", "ingest_timestamp")),
            Some(&value!(received_at))
        );

        assert!(log.value().get(path!("verb")).is_none());
        assert!(log.value().get(path!("event_uid")).is_none());
        assert!(log.value().get(path!("namespace")).is_none());
        assert!(log.value().get(path!("reason")).is_none());
        assert!(log.value().get(path!("type")).is_none());
    }

    #[test]
    fn inserts_kubernetes_event_metadata_in_legacy_namespace() {
        let mut log = LogEvent::default();
        let event_timestamp = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let received_at = event_timestamp + ChronoDuration::seconds(500);

        log.insert(event_path!("timestamp"), event_timestamp);
        insert_kubernetes_events_metadata(
            LogNamespace::Legacy,
            &mut log,
            &KubernetesEventMetadata {
                verb: "UPDATED",
                uid: "event-uid",
                namespace: Some("default"),
                reason: Some("BackOff"),
                type_: Some("Normal"),
                received_at,
            },
        );

        assert_eq!(log.value().get(path!("verb")), Some(&value!("UPDATED")));
        assert_eq!(
            log.value().get(path!("event_uid")),
            Some(&value!("event-uid"))
        );
        assert_eq!(
            log.value().get(path!("namespace")),
            Some(&value!("default"))
        );
        assert_eq!(log.value().get(path!("reason")), Some(&value!("BackOff")));
        assert_eq!(log.value().get(path!("type")), Some(&value!("Normal")));
        assert_eq!(
            log.value().get(path!("source_type")),
            Some(&value!(KubernetesEventsConfig::NAME))
        );
        assert_eq!(
            log.value().get(path!("timestamp")),
            Some(&value!(event_timestamp))
        );
    }

    #[tokio::test]
    async fn leader_bootstrap_init_apply_uses_normal_dedupe() {
        let mut source = make_source();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);
        let event = make_event("uid", "rv", Utc::now() - ChronoDuration::seconds(10));

        let processed = source.handle_event(
            None,
            checkpoint_watcher::Event::InitApply(event),
            LogNamespace::Legacy,
            &mut deduper,
        );

        assert!(
            processed.is_some(),
            "bootstrap events should be emitted through the normal event pipeline"
        );
        let dedupe_record = processed.unwrap().dedupe_record;
        deduper.commit(dedupe_record);

        let replayed_event = make_event("uid", "rv", Utc::now() - ChronoDuration::seconds(10));
        let processed = source.handle_event(
            None,
            checkpoint_watcher::Event::InitApply(replayed_event),
            LogNamespace::Legacy,
            &mut deduper,
        );

        assert!(
            processed.is_none(),
            "already delivered bootstrap events should still be suppressed by dedupe"
        );
    }

    #[test]
    fn event_timestamp_prefers_series_last_observed_time() {
        let ts = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let last_observed_ts = ts + ChronoDuration::seconds(10);
        let mut event = make_event("uid", "1", ts);
        event.series = Some(EventSeries {
            count: 2,
            last_observed_time: MicroTime(kube_timestamp(last_observed_ts)),
        });

        assert_eq!(event_timestamp(&event), last_observed_ts);
    }

    #[test]
    fn event_timestamp_falls_back_to_creation() {
        let creation_ts = Utc.timestamp_opt(1_700_000_100, 0).unwrap();
        let mut event = make_event("uid", "1", Utc::now());
        event.event_time = None;
        event.deprecated_last_timestamp = None;
        event.metadata.creation_timestamp = Some(Time(kube_timestamp(creation_ts)));

        assert_eq!(event_timestamp(&event), creation_ts);
    }

    #[test]
    fn event_timestamp_uses_deprecated_fields_when_present() {
        let deprecated_ts = Utc.timestamp_opt(1_700_000_200, 0).unwrap();
        let mut event = make_event("uid", "1", Utc::now());
        event.event_time = None;
        event.deprecated_last_timestamp = Some(Time(kube_timestamp(deprecated_ts)));

        assert_eq!(event_timestamp(&event), deprecated_ts);
    }

    #[test]
    fn event_timestamp_prefers_event_time_over_deprecated_last_timestamp() {
        let event_ts = Utc.timestamp_opt(1_700_000_300, 0).unwrap();
        let deprecated_ts = event_ts - ChronoDuration::seconds(30);
        let mut event = make_event("uid", "1", event_ts);
        event.deprecated_last_timestamp = Some(Time(kube_timestamp(deprecated_ts)));

        assert_eq!(event_timestamp(&event), event_ts);
    }

    #[tokio::test]
    async fn init_apply_events_respect_max_event_age_boundary() {
        let mut source = make_source_with_config(&KubernetesEventsConfig {
            max_event_age_seconds: 60,
            ..KubernetesEventsConfig::default()
        });
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let fresh = make_event("uid-fresh", "rv1", Utc::now() - ChronoDuration::seconds(30));
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(fresh),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_some(),
            "initial-list events younger than max_event_age_seconds should be emitted"
        );

        let stale = make_event(
            "uid-stale",
            "rv2",
            Utc::now() - ChronoDuration::seconds(120),
        );
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(stale),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none(),
            "initial-list events older than max_event_age_seconds should be dropped"
        );
    }

    #[tokio::test]
    async fn modified_watch_event_is_updated_without_local_dedupe_state() {
        let mut source = make_source();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);
        let event = make_event("uid", "rv", Utc::now());
        let processed = source
            .handle_event(
                None,
                checkpoint_watcher::Event::Apply {
                    event,
                    kind: ApplyKind::Modified,
                },
                LogNamespace::Legacy,
                &mut deduper,
            )
            .expect("modified event should be emitted");

        assert_eq!(
            processed.event.as_log().value().get(path!("verb")),
            Some(&value!("UPDATED"))
        );
    }

    #[tokio::test]
    async fn caches_event_payload_only_when_previous_event_is_enabled() {
        for include_previous_event in [false, true] {
            let mut source = make_source_with_config(&KubernetesEventsConfig {
                deduplication: KubernetesEventsDeduplicationConfig {
                    include_previous_event,
                    ..Default::default()
                },
                ..KubernetesEventsConfig::default()
            });
            let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);
            let processed = source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(make_event("uid", "rv", Utc::now())),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .expect("event should be emitted");

            assert_eq!(
                processed.dedupe_record.event.is_some(),
                include_previous_event
            );
            deduper.commit(processed.dedupe_record);
            assert!(matches!(
                deduper.evaluate("uid", "rv", include_previous_event),
                DedupResult::Duplicate
            ));
        }
    }

    #[tokio::test]
    async fn managed_fields_are_removed_unless_enabled() {
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry;

        fn with_managed_fields(resource_version: &str) -> KubeEvent {
            let mut event = make_event("uid", resource_version, Utc::now());
            event.metadata.managed_fields = Some(vec![ManagedFieldsEntry {
                manager: Some("kubelet".to_string()),
                operation: Some("Update".to_string()),
                ..Default::default()
            }]);
            event
        }

        for include_managed_fields in [false, true] {
            let mut source = make_source_with_config(&KubernetesEventsConfig {
                include_managed_fields,
                deduplication: KubernetesEventsDeduplicationConfig {
                    include_previous_event: true,
                    ..Default::default()
                },
                ..KubernetesEventsConfig::default()
            });
            let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);
            let first = source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(with_managed_fields("1")),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .expect("first version should be emitted");
            deduper.commit(first.dedupe_record);
            let second = source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(with_managed_fields("2")),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .expect("second version should be emitted");

            let log = second.event.as_log().value();
            for field in ["event", "old_event"] {
                assert_eq!(
                    log.get(path!(field, "metadata", "managedFields")).is_some(),
                    include_managed_fields,
                    "{field}.metadata.managedFields with include_managed_fields={include_managed_fields}"
                );
            }
        }
    }

    #[tokio::test]
    async fn filtered_versions_are_retained_for_previous_event_output() {
        let mut source = make_source_with_config(&KubernetesEventsConfig {
            include: KubernetesEventsIncludeConfig {
                types: vec!["Normal".to_string()],
                ..Default::default()
            },
            deduplication: KubernetesEventsDeduplicationConfig {
                include_previous_event: true,
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        });
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);
        let mut first = make_event("uid", "1", Utc::now());
        first.type_ = Some("Normal".to_string());
        let first = source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(first),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .expect("matching event should be emitted");
        deduper.commit(first.dedupe_record);

        let mut filtered = make_event("uid", "2", Utc::now());
        filtered.type_ = Some("Warning".to_string());
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(filtered),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none(),
            "filtered event should not be emitted"
        );

        let mut latest = make_event("uid", "3", Utc::now());
        latest.type_ = Some("Normal".to_string());
        let latest = source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(latest),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .expect("event matching the filter again should be emitted");

        assert_eq!(
            latest
                .event
                .as_log()
                .value()
                .get(path!("old_event", "metadata", "resourceVersion")),
            Some(&value!("2")),
            "old_event should contain the most recently observed version"
        );
    }

    #[tokio::test]
    async fn bootstrap_event_without_timestamp_is_emitted() {
        let mut source = make_source();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let mut event = make_event("uid", "rv", Utc::now());
        event.event_time = None;
        assert!(observed_event_timestamp(&event).is_none());

        let processed = source.handle_event(
            None,
            checkpoint_watcher::Event::InitApply(event),
            LogNamespace::Legacy,
            &mut deduper,
        );

        assert!(
            processed.is_some(),
            "events without an observable timestamp should still be handled"
        );
    }

    #[tokio::test]
    async fn events_without_identity_are_dropped() {
        let mut source = make_source();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let mut missing_uid = make_event("uid", "rv", Utc::now());
        missing_uid.metadata.uid = None;
        let mut missing_resource_version = make_event("uid", "rv", Utc::now());
        missing_resource_version.metadata.resource_version = None;

        for event in [missing_uid, missing_resource_version] {
            assert!(
                source
                    .handle_event(
                        None,
                        checkpoint_watcher::Event::InitApply(event),
                        LogNamespace::Legacy,
                        &mut deduper,
                    )
                    .is_none()
            );
        }
    }

    #[test]
    fn checkpoint_configuration_hash_is_canonical_for_set_like_fields() {
        let first = KubernetesEventsConfig {
            namespaces: vec!["b".to_string(), "a".to_string()],
            include: KubernetesEventsIncludeConfig {
                types: vec!["Warning".to_string(), "Normal".to_string()],
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        };

        let second = KubernetesEventsConfig {
            namespaces: vec!["a".to_string(), "b".to_string()],
            include: KubernetesEventsIncludeConfig {
                types: vec!["Normal".to_string(), "Warning".to_string()],
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        };

        assert_eq!(
            checkpoint_configuration_hash(&first),
            checkpoint_configuration_hash(&second)
        );
    }

    #[test]
    fn checkpoint_configuration_hash_is_compact_and_configuration_specific() {
        let mut config = KubernetesEventsConfig {
            namespaces: (0..5_000)
                .map(|index| format!("namespace-{index}"))
                .collect(),
            ..KubernetesEventsConfig::default()
        };

        let original = checkpoint_configuration_hash(&config);
        config.selectors.field = Some("regarding.kind=Pod".to_string());
        let changed = checkpoint_configuration_hash(&config);

        assert_eq!(original.len(), 64);
        assert_ne!(original, changed);
    }

    #[tokio::test]
    async fn runtime_namespaces_are_sorted_and_deduplicated() {
        let source = make_source_with_config(&KubernetesEventsConfig {
            namespaces: vec!["b".to_string(), "a".to_string(), "a".to_string()],
            ..KubernetesEventsConfig::default()
        });

        assert_eq!(source.namespaces, ["a", "b"]);
    }

    #[tokio::test]
    async fn zero_dedupe_retention_is_rejected() {
        let client_config = ClientConfig::new("http://127.0.0.1:8080".parse().unwrap());
        let client = Client::try_from(client_config).unwrap();
        let result = KubernetesEventsSource::new(
            client,
            &KubernetesEventsConfig {
                deduplication: KubernetesEventsDeduplicationConfig {
                    retention_seconds: 0,
                    ..Default::default()
                },
                ..KubernetesEventsConfig::default()
            },
        );

        assert!(matches!(
            result,
            Err(error) if error.to_string() == "deduplication.retention_seconds must be greater than 0"
        ));
    }

    #[tokio::test]
    async fn invalid_watch_timeouts_are_rejected() {
        let client_config = ClientConfig::new("http://127.0.0.1:8080".parse().unwrap());
        let client = Client::try_from(client_config).unwrap();

        for watch_timeout_seconds in [0, config::MAX_WATCH_TIMEOUT_SECS + 1] {
            let result = KubernetesEventsSource::new(
                client.clone(),
                &KubernetesEventsConfig {
                    watch_timeout_seconds,
                    ..KubernetesEventsConfig::default()
                },
            );

            assert!(matches!(
                result,
                Err(error) if error.to_string()
                    == format!(
                        "watch_timeout_seconds must be between 1 and {}",
                        config::MAX_WATCH_TIMEOUT_SECS
                    )
            ));
        }

        assert!(
            KubernetesEventsSource::new(
                client,
                &KubernetesEventsConfig {
                    watch_timeout_seconds: config::MAX_WATCH_TIMEOUT_SECS,
                    ..KubernetesEventsConfig::default()
                },
            )
            .is_ok()
        );
    }

    #[test]
    fn build_log_sets_empty_message_when_note_is_absent() {
        let ts = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let mut event = make_event("uid", "1", ts);
        event.note = None;
        event.reporting_controller = Some("kubelet".to_string());
        let metadata = KubernetesEventMetadata {
            verb: "ADDED",
            uid: "uid",
            namespace: Some("default"),
            reason: Some("Started"),
            type_: Some("Normal"),
            received_at: ts,
        };

        let legacy = build_log(&event, &metadata, ts, None, LogNamespace::Legacy)
            .expect("event should serialize");
        let message_path = log_schema()
            .message_key_target_path()
            .expect("default log schema has message key");
        assert_eq!(legacy.get(message_path), Some(&value!("")));
        assert_eq!(
            legacy.value().get(path!("event", "metadata", "uid")),
            Some(&value!("uid"))
        );
        assert_eq!(
            legacy.value().get(path!("reporting_controller")),
            Some(&value!("kubelet"))
        );

        let vector = build_log(&event, &metadata, ts, None, LogNamespace::Vector)
            .expect("event should serialize");
        assert_eq!(
            vector
                .metadata()
                .value()
                .get(path!(KubernetesEventsConfig::NAME, "message")),
            Some(&value!(""))
        );
        assert_eq!(
            vector
                .metadata()
                .value()
                .get(path!(KubernetesEventsConfig::NAME, "timestamp")),
            Some(&value!(ts))
        );
        assert_eq!(
            vector
                .metadata()
                .value()
                .get(path!(KubernetesEventsConfig::NAME, "reporting_controller")),
            Some(&value!("kubelet"))
        );
        assert_eq!(
            vector.value().get(path!("metadata", "uid")),
            Some(&value!("uid"))
        );
        assert!(vector.value().get(path!("event")).is_none());
    }

    fn failing_lease_coordinator(
        retry_period: Duration,
        renew_deadline: Duration,
        lease_duration: Duration,
    ) -> LeaseCoordinator {
        use http::{Request, Response, StatusCode, header::CONTENT_TYPE};
        use kube::client::Body;
        use tower::service_fn;

        let service = service_fn(|_request: Request<Body>| async move {
            Ok::<_, std::io::Error>(
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "apiVersion": "v1",
                            "kind": "Status",
                            "status": "Failure",
                            "message": "apiserver unavailable",
                            "reason": "InternalError",
                            "code": 500,
                        })
                        .to_string()
                        .into_bytes(),
                    ))
                    .unwrap(),
            )
        });
        let settings = LeaderElectionSettings {
            lease_name: "events".to_string(),
            lease_namespace: "default".to_string(),
            identity: "vector-0".to_string(),
            lease_duration,
            renew_deadline,
            retry_period,
        };
        LeaseCoordinator::new(Client::new(service, "default"), settings)
    }

    #[tokio::test(start_paused = true)]
    async fn send_event_with_leadership_fences_pending_send_at_renew_deadline() {
        let coordinator = failing_lease_coordinator(
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(6),
        );
        let checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        let (mut out, _rx) = SourceSender::new_test_sender_with_options(1, None);
        // Fill the single buffer slot so the next send pends under backpressure.
        out.send_event(Event::from(LogEvent::default()))
            .await
            .unwrap();

        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let started_at = Instant::now();
        let mut renewer = LeadershipRenewer::new(&coordinator, started_at);

        let end = send_event_with_leadership(
            &mut out,
            Event::from(LogEvent::default()),
            &mut shutdown,
            &mut renewer,
            &checkpoints,
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
        ));
        assert_eq!(started_at.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn send_event_with_leadership_fences_ready_send_past_renew_deadline() {
        let coordinator = failing_lease_coordinator(
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(6),
        );
        let checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        let (mut out, mut rx) = SourceSender::new_test();
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());

        // Simulate a stalled task resuming after the renew deadline has already passed.
        tokio::time::advance(Duration::from_secs(6)).await;

        let end = send_event_with_leadership(
            &mut out,
            Event::from(LogEvent::default()),
            &mut shutdown,
            &mut renewer,
            &checkpoints,
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
        ));
        assert!(
            futures::FutureExt::now_or_never(rx.next()).is_none(),
            "ready send must not enqueue an event once the renew deadline has elapsed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_leadership_epoch_fences_watch_at_renew_deadline_before_next_tick() {
        use bytes::Bytes;
        use http::{Request, Response, StatusCode, header::CONTENT_TYPE};
        use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
        use kube::client::Body;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tower::service_fn;

        let watch_requests = Arc::new(AtomicUsize::new(0));
        let service = {
            let watch_requests = Arc::clone(&watch_requests);
            service_fn(move |request: Request<Body>| {
                let watch_requests = Arc::clone(&watch_requests);
                async move {
                    if request.uri().path().contains("/leases/") {
                        let body: BoxBody<Bytes, std::io::Error> = Full::new(Bytes::from_static(
                            br#"{"apiVersion":"v1","kind":"Status","status":"Failure","message":"apiserver unavailable","reason":"InternalError","code":500}"#,
                        ))
                        .map_err(|never| match never {})
                        .boxed();
                        return Ok::<_, std::io::Error>(
                            Response::builder()
                                .status(StatusCode::INTERNAL_SERVER_ERROR)
                                .header(CONTENT_TYPE, "application/json")
                                .body(body)
                                .unwrap(),
                        );
                    }

                    let uri = request.uri().to_string();
                    assert!(
                        uri.contains("watch=true") && uri.contains("resourceVersion=40"),
                        "expected resumed watch request from resourceVersion 40, got {uri}"
                    );
                    watch_requests.fetch_add(1, Ordering::SeqCst);

                    // Deliver a watch event after renew_deadline (5s) but before the second retry tick (8s).
                    let event = make_event("uid-late", "41", Utc::now());
                    let line = format!(
                        "{}\n",
                        serde_json::json!({ "type": "MODIFIED", "object": event })
                    );
                    let stream = futures::stream::once(async move {
                        tokio::time::sleep(Duration::from_millis(5_500)).await;
                        Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(line)))
                    });
                    let body = BodyExt::boxed(StreamBody::new(stream));
                    Ok::<_, std::io::Error>(
                        Response::builder()
                            .header(CONTENT_TYPE, "application/json")
                            .body(body)
                            .unwrap(),
                    )
                }
            })
        };

        let client = Client::new(service, "default");
        let mut source =
            KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default())
                .unwrap();
        let settings = LeaderElectionSettings {
            lease_name: "events".to_string(),
            lease_namespace: "default".to_string(),
            identity: "vector-0".to_string(),
            lease_duration: Duration::from_secs(6),
            renew_deadline: Duration::from_secs(5),
            retry_period: Duration::from_secs(4),
        };
        let coordinator = LeaseCoordinator::new(client, settings);

        let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        checkpoints.set(checkpoint_stream(None), "40".to_string());
        let started_at = Instant::now();
        let acquired = AcquiredLeadership {
            checkpoints,
            checkpoint_resume: super::super::leader_election::CheckpointResume::Resumed,
            acquired_at: started_at,
        };

        let (mut out, mut rx) = SourceSender::new_test();
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let end = source
            .run_leadership_epoch(
                &mut out,
                &mut shutdown,
                LogNamespace::Legacy,
                &mut deduper,
                &coordinator,
                acquired,
            )
            .await
            .unwrap();

        assert!(matches!(
            end,
            LeadershipEnd::Lost("renew_deadline_exceeded")
        ));
        assert_eq!(started_at.elapsed(), Duration::from_secs(5));
        assert_eq!(watch_requests.load(Ordering::SeqCst), 1);
        assert!(
            futures::FutureExt::now_or_never(rx.next()).is_none(),
            "watch loop must not emit events past the renew deadline"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn events_client_counts_list_and_watch_response_bytes() {
        use crate::event::Metric;
        use http::{Request, header::CONTENT_TYPE};
        use kube::client::Body;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use tower::service_fn;
        use vector_lib::{event::MetricValue, metrics::Controller};

        fn counter_value(controller: &Controller, name: &str) -> Option<f64> {
            controller
                .capture_metrics()
                .into_iter()
                .find(|metric: &Metric| metric.name() == name)
                .and_then(|metric| match metric.value() {
                    MetricValue::Counter { value } => Some(*value),
                    _ => None,
                })
        }

        vector_lib::metrics::init_test();
        let controller = Controller::get().unwrap();
        controller.reset();

        let request_count = Arc::new(AtomicUsize::new(0));
        let served_bytes = Arc::new(Mutex::new(0usize));
        let service = {
            let request_count = Arc::clone(&request_count);
            let served_bytes = Arc::clone(&served_bytes);
            service_fn(move |_request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let body = if request_number == 0 {
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "50" },
                        "items": [make_event("listed", "45", Utc::now())],
                    })
                    .to_string()
                    .into_bytes()
                } else {
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "ADDED",
                            "object": make_event("watched", "51", Utc::now()),
                        })
                    )
                    .into_bytes()
                };
                *served_bytes.lock().unwrap() += body.len();
                async move {
                    Ok::<_, std::io::Error>(
                        Response::builder()
                            .header(CONTENT_TYPE, "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                }
            })
        };

        let bytes_received = register(BytesReceived::from(Protocol::HTTP));
        let client = ClientBuilder::new(service, "default")
            .with_layer(&MapResponseLayer::new(move |response| {
                measure_response_bytes(response, bytes_received.clone())
            }))
            .build();
        let api: Api<KubeEvent> = Api::all(client);
        let mut events = Box::pin(checkpoint_watcher::resumable_watcher(
            api,
            watcher::Config::default(),
            None,
        ));

        loop {
            if matches!(
                events.next().await.unwrap().unwrap(),
                checkpoint_watcher::Event::Apply {
                    kind: ApplyKind::Added,
                    ..
                }
            ) {
                break;
            }
        }

        let expected = f64::from(
            u32::try_from(*served_bytes.lock().unwrap()).expect("test payload fits in u32"),
        );
        assert!(expected > 0.0);
        assert_eq!(
            counter_value(controller, "component_received_bytes_total"),
            Some(expected)
        );
        assert_eq!(
            counter_value(controller, "component_received_event_bytes_total"),
            None
        );
    }

    /// Catches `build` wiring the byte-counting layer onto the wrong client: events list and watch
    /// responses must be counted in `component_received_bytes_total`, Lease traffic must not.
    #[tokio::test]
    #[serial_test::serial]
    async fn built_source_counts_events_api_bytes_but_not_lease_bytes() {
        use crate::{
            config::{SourceConfig, SourceContext},
            event::Metric,
            sources::kubernetes_events::config::KubernetesEventsLeaderElectionConfig,
        };
        use axum::{body::Body as AxumBody, extract::State, http::Method, response::Response};
        use std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use vector_lib::{event::MetricValue, metrics::Controller};

        struct MockApi {
            lease: Mutex<String>,
            event_bytes: AtomicUsize,
            lease_bytes: AtomicUsize,
        }

        fn json(body: impl Into<AxumBody>) -> Response {
            Response::builder()
                .header("content-type", "application/json")
                .body(body.into())
                .unwrap()
        }

        async fn handle(
            State(api): State<Arc<MockApi>>,
            request: axum::extract::Request,
        ) -> Response {
            let uri = request.uri().to_string();
            if request.uri().path().contains("/leases") {
                let method = request.method().clone();
                let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let mut lease = api.lease.lock().unwrap();
                if method == Method::PUT {
                    *lease = String::from_utf8(body.to_vec()).unwrap();
                }
                api.lease_bytes.fetch_add(lease.len(), Ordering::SeqCst);
                return json(lease.clone());
            }

            if query_param(&uri, "watch").is_some() {
                let line = mock_watch_line("ADDED", &make_event("watched", "51", Utc::now()));
                api.event_bytes.fetch_add(line.len(), Ordering::SeqCst);
                // Keep the watch open so the source does not reconnect during the test.
                let body =
                    futures::stream::once(
                        async move { Ok::<_, std::io::Error>(Bytes::from(line)) },
                    )
                    .chain(futures::stream::pending());
                return json(AxumBody::from_stream(body));
            }

            let list = serde_json::json!({
                "apiVersion": "events.k8s.io/v1",
                "kind": "EventList",
                "metadata": { "resourceVersion": "50" },
                "items": [make_event("listed", "45", Utc::now())],
            })
            .to_string();
            api.event_bytes.fetch_add(list.len(), Ordering::SeqCst);
            json(list)
        }

        vector_lib::metrics::init_test();
        let controller = Controller::get().unwrap();
        controller.reset();

        let api = Arc::new(MockApi {
            // An unheld Lease, so the source takes it on the first attempt.
            lease: Mutex::new(mock_lease_body("", 3, None)),
            event_bytes: AtomicUsize::new(0),
            lease_bytes: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&api));
        let server = tokio::spawn(async move { axum::serve(listener, router).await });

        let kubeconfig = crate::test_util::temp_file();
        std::fs::write(
            &kubeconfig,
            format!(
                "apiVersion: v1
kind: Config
clusters:
- name: mock
  cluster:
    server: http://{address}
contexts:
- name: mock
  context:
    cluster: mock
    user: mock
current-context: mock
users:
- name: mock
  user: {{}}
"
            ),
        )
        .unwrap();

        let config = KubernetesEventsConfig {
            kube_config_file: Some(kubeconfig),
            leader_election: KubernetesEventsLeaderElectionConfig {
                enabled: true,
                lease_name: Some("events".to_string()),
                lease_namespace: Some("default".to_string()),
                identity: "vector-0".to_string(),
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        };
        let (tx, mut rx) = SourceSender::new_test();
        let source = config
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        let source = tokio::spawn(source);

        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(10), rx.next())
                .await
                .expect("the listed and the watched event should be emitted")
                .expect("the source output should stay open");
        }

        let received_bytes: f64 = controller
            .capture_metrics()
            .into_iter()
            .filter(|metric: &Metric| metric.name() == "component_received_bytes_total")
            .filter_map(|metric| match metric.value() {
                MetricValue::Counter { value } => Some(*value),
                _ => None,
            })
            .sum();
        let event_bytes = api.event_bytes.load(Ordering::SeqCst);
        assert!(
            api.lease_bytes.load(Ordering::SeqCst) > 0,
            "leadership must have been acquired through the mock Lease"
        );
        assert_eq!(
            received_bytes,
            f64::from(u32::try_from(event_bytes).unwrap()),
            "only events API response bytes may be counted"
        );

        source.abort();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn run_active_prunes_cached_payloads_while_watch_is_idle_with_bookmarks() {
        use http::{Request, header::CONTENT_TYPE};
        use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
        use kube::client::Body;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tower::service_fn;

        let request_count = Arc::new(AtomicUsize::new(0));
        let service = {
            let request_count = Arc::clone(&request_count);
            service_fn(move |_request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let body: BoxBody<Bytes, std::io::Error> = if request_number == 0 {
                    let list = serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "10" },
                        "items": [make_event("uid-1", "10", Utc::now())],
                    })
                    .to_string();
                    Full::new(Bytes::from(list))
                        .map_err(|never| match never {})
                        .boxed()
                } else {
                    // Keep the watch open delivering only bookmarks past the retention window.
                    let stream = futures::stream::unfold(11u64, |rv| async move {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let line = format!(
                            "{}\n",
                            serde_json::json!({
                                "type": "BOOKMARK",
                                "object": {
                                    "apiVersion": "events.k8s.io/v1",
                                    "kind": "Event",
                                    "metadata": { "resourceVersion": rv.to_string() },
                                },
                            })
                        );
                        Some((
                            Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(line))),
                            rv + 1,
                        ))
                    });
                    BodyExt::boxed(StreamBody::new(stream))
                };
                async move {
                    Ok::<_, std::io::Error>(
                        Response::builder()
                            .header(CONTENT_TYPE, "application/json")
                            .body(body)
                            .unwrap(),
                    )
                }
            })
        };

        let client = Client::new(service, "default");
        let config = KubernetesEventsConfig {
            deduplication: KubernetesEventsDeduplicationConfig {
                retention_seconds: 10,
                include_previous_event: true,
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        };
        let mut source = KubernetesEventsSource::new(client, &config).unwrap();
        let mut deduper = Deduper::new(Duration::from_secs(10), NonZeroUsize::MAX);
        let (mut out, mut rx) = SourceSender::new_test();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

        let task = tokio::spawn(async move {
            source
                .run_active(&mut out, &mut shutdown, LogNamespace::Legacy, &mut deduper)
                .await
                .unwrap();
            deduper
        });

        // Wait for the initial listed event to be emitted and committed to the deduper.
        assert!(rx.next().await.is_some());
        // Advance past the 10s retention window while only bookmarks arrive on the watch.
        tokio::time::sleep(Duration::from_secs(15)).await;
        drop(trigger);

        let deduper = task.await.unwrap();
        assert_eq!(
            deduper.next_expiration(),
            None,
            "cached event payload should be pruned after retention_seconds even when only bookmarks arrive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_renewals_do_not_starve_event_delivery() {
        use http::{Method, Request, header::CONTENT_TYPE};
        use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
        use kube::client::Body;
        use tower::service_fn;

        let service = service_fn(|request: Request<Body>| async move {
            let body: BoxBody<Bytes, std::io::Error> = if request.uri().path().contains("/leases/")
            {
                // Each Lease GET/PUT takes 1.5s => 3s renewal (> retry_period=2s).
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                let rv = if request.method() == Method::GET {
                    "1"
                } else {
                    "2"
                };
                let lease = format!(
                    r#"{{"apiVersion":"coordination.k8s.io/v1","kind":"Lease","metadata":{{"name":"events","namespace":"default","resourceVersion":"{rv}"}},"spec":{{"holderIdentity":"vector-0","leaseDurationSeconds":15}}}}"#
                );
                Full::new(Bytes::from(lease))
                    .map_err(|never| match never {})
                    .boxed()
            } else {
                let stream = futures::stream::unfold(1u64, |index| async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let event = make_event(
                        &format!("uid-{index}"),
                        &format!("{}", 40 + index),
                        Utc::now(),
                    );
                    let line = format!(
                        "{}\n",
                        serde_json::json!({ "type": "ADDED", "object": event })
                    );
                    Some((
                        Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(line))),
                        index + 1,
                    ))
                });
                BodyExt::boxed(StreamBody::new(stream))
            };
            Ok::<_, std::io::Error>(
                Response::builder()
                    .header(CONTENT_TYPE, "application/json")
                    .body(body)
                    .unwrap(),
            )
        });

        let client = Client::new(service, "default");
        let mut source =
            KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default())
                .unwrap();
        let coordinator = LeaseCoordinator::new(
            client,
            LeaderElectionSettings {
                lease_name: "events".to_string(),
                lease_namespace: "default".to_string(),
                identity: "vector-0".to_string(),
                lease_duration: Duration::from_secs(15),
                renew_deadline: Duration::from_secs(10),
                retry_period: Duration::from_secs(2),
            },
        );
        let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        checkpoints.set(checkpoint_stream(None), "40".to_string());
        let acquired = AcquiredLeadership {
            checkpoints,
            checkpoint_resume: super::super::leader_election::CheckpointResume::Resumed,
            acquired_at: Instant::now(),
        };
        let (mut out, mut rx) = SourceSender::new_test();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let epoch = tokio::spawn(async move {
            source
                .run_leadership_epoch(
                    &mut out,
                    &mut shutdown,
                    LogNamespace::Legacy,
                    &mut deduper,
                    &coordinator,
                    acquired,
                )
                .await
                .unwrap()
        });

        // Renewals settle at ~5s, 10s, and 15s while the renew deadline is 10s, so delivering
        // events for 15s requires every completed renewal to push the fence forward; a renewer
        // that kept the original deadline would lose leadership at 10s and end this stream.
        for _ in 0..15 {
            assert!(
                tokio::time::timeout(Duration::from_secs(3), rx.next())
                    .await
                    .expect("slow renewal must not starve event delivery")
                    .is_some()
            );
        }
        drop(trigger);
        assert!(matches!(epoch.await.unwrap(), LeadershipEnd::Shutdown));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn closed_channel_counts_discarded_event_once() {
        use crate::event::Metric;
        use vector_lib::{event::MetricValue, metrics::Controller};

        fn discarded_count(controller: &Controller) -> f64 {
            controller
                .capture_metrics()
                .into_iter()
                .filter(|metric: &Metric| metric.name() == "component_discarded_events_total")
                .filter_map(|metric| match metric.value() {
                    MetricValue::Counter { value } => Some(*value),
                    _ => None,
                })
                .sum()
        }

        vector_lib::metrics::init_test();
        let controller = Controller::get().unwrap();
        controller.reset();

        let (mut out, rx) = SourceSender::new_test();
        drop(rx);
        assert!(
            send_event(&mut out, Event::from(LogEvent::default()))
                .await
                .is_err()
        );
        assert_eq!(discarded_count(controller), 1.0);

        controller.reset();
        let coordinator = failing_lease_coordinator(
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(6),
        );
        let checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());
        assert!(
            send_event_with_leadership(
                &mut out,
                Event::from(LogEvent::default()),
                &mut shutdown,
                &mut renewer,
                &checkpoints,
            )
            .await
            .is_err()
        );
        assert_eq!(discarded_count(controller), 1.0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn excluded_events_do_not_increment_discarded_events_total() {
        use crate::event::Metric;
        use vector_lib::{event::MetricValue, metrics::Controller};

        fn counter_sum(controller: &Controller, name: &str) -> f64 {
            controller
                .capture_metrics()
                .into_iter()
                .filter(|metric: &Metric| metric.name() == name)
                .filter_map(|metric| match metric.value() {
                    MetricValue::Counter { value } => Some(*value),
                    _ => None,
                })
                .sum()
        }

        vector_lib::metrics::init_test();
        let controller = Controller::get().unwrap();
        controller.reset();

        let mut source = make_source_with_config(&KubernetesEventsConfig {
            include: KubernetesEventsIncludeConfig {
                types: vec!["Warning".to_string()],
                ..Default::default()
            },
            max_event_age_seconds: 60,
            ..KubernetesEventsConfig::default()
        });
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        // Filtered out by type.
        let mut filtered = make_event("uid-filtered", "1", Utc::now());
        filtered.type_ = Some("Normal".to_string());
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(filtered),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none()
        );

        // Expired by max_event_age_seconds.
        let mut expired = make_event(
            "uid-expired",
            "2",
            Utc::now() - ChronoDuration::seconds(120),
        );
        expired.type_ = Some("Warning".to_string());
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(expired),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none()
        );

        assert_eq!(
            counter_sum(controller, "component_received_events_total"),
            0.0
        );
        assert_eq!(
            counter_sum(controller, "component_discarded_events_total"),
            0.0
        );

        // Accepted once, then replayed as duplicate.
        let mut accepted = make_event("uid-ok", "3", Utc::now());
        accepted.type_ = Some("Warning".to_string());
        let processed = source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(accepted.clone()),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .expect("matching event should be emitted");
        deduper.commit(processed.dedupe_record);
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(accepted),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none()
        );

        assert_eq!(
            counter_sum(controller, "component_received_events_total"),
            1.0
        );
        assert_eq!(
            counter_sum(controller, "component_discarded_events_total"),
            0.0
        );
    }

    const CHECKPOINTS_ANNOTATION_KEY: &str =
        "kubernetes-events.vector.dev/resource-version-checkpoints";

    type MockBody = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;

    fn leader_settings(
        lease_duration: Duration,
        renew_deadline: Duration,
        retry_period: Duration,
    ) -> LeaderElectionSettings {
        LeaderElectionSettings {
            lease_name: "events".to_string(),
            lease_namespace: "default".to_string(),
            identity: "vector-0".to_string(),
            lease_duration,
            renew_deadline,
            retry_period,
        }
    }

    fn mock_json_response(body: impl Into<Vec<u8>>) -> Response<MockBody> {
        use http_body_util::{BodyExt as _, Full};

        let body: MockBody = Full::new(Bytes::from(body.into()))
            .map_err(|never| match never {})
            .boxed_unsync();
        Response::builder()
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(body)
            .expect("mock response should build")
    }

    fn mock_status_response() -> Response<MockBody> {
        use http_body_util::{BodyExt as _, Full};

        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Status",
            "status": "Failure",
            "message": "apiserver unavailable",
            "reason": "InternalError",
            "code": 500,
        })
        .to_string();
        let body: MockBody = Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed_unsync();
        Response::builder()
            .status(http::StatusCode::INTERNAL_SERVER_ERROR)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(body)
            .expect("mock response should build")
    }

    fn mock_stream_response<S>(stream: S) -> Response<MockBody>
    where
        S: futures::Stream<Item = Result<http_body::Frame<Bytes>, std::io::Error>> + Send + 'static,
    {
        use http_body_util::{BodyExt as _, StreamBody};

        let body: MockBody = StreamBody::new(stream).boxed_unsync();
        Response::builder()
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(body)
            .expect("mock response should build")
    }

    fn mock_watch_line(kind: &str, event: &KubeEvent) -> String {
        format!("{}\n", serde_json::json!({ "type": kind, "object": event }))
    }

    /// A watch body that yields `lines` after their delays and then never closes, so the watcher
    /// does not reconnect with a fresh request during a test.
    fn mock_watch_body(
        lines: Vec<(String, Duration)>,
    ) -> impl futures::Stream<Item = Result<http_body::Frame<Bytes>, std::io::Error>> + Send + 'static
    {
        futures::stream::unfold((lines, 0usize), |(lines, index)| async move {
            let (line, delay) = lines
                .get(index)
                .map(|(line, delay)| (line.clone(), *delay))?;
            tokio::time::sleep(delay).await;
            Some((
                Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(line))),
                (lines, index + 1),
            ))
        })
        .chain(futures::stream::pending())
    }

    fn mock_lease_body(
        holder_identity: &str,
        lease_duration_seconds: u32,
        annotations: Option<serde_json::Value>,
    ) -> String {
        let mut lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": {
                "name": "events",
                "namespace": "default",
                "resourceVersion": "1",
            },
            "spec": {
                "holderIdentity": holder_identity,
                "leaseDurationSeconds": lease_duration_seconds,
            },
        });
        if let Some(annotations) = annotations {
            lease["metadata"]["annotations"] = annotations;
        }
        lease.to_string()
    }

    /// Decodes the resource version a Lease PUT body advertises for `stream`.
    fn mock_lease_checkpoint(body: &[u8], stream: &str) -> Option<String> {
        let lease: serde_json::Value =
            serde_json::from_slice(body).expect("lease body should be JSON");
        let raw = lease["metadata"]["annotations"]
            .get(CHECKPOINTS_ANNOTATION_KEY)
            .and_then(serde_json::Value::as_str)?;
        let checkpoints: ResourceVersionCheckpoints =
            serde_json::from_str(raw).expect("checkpoint annotation should be valid JSON");
        checkpoints.get(stream).map(ToString::to_string)
    }

    fn recorded_lease_checkpoints(
        puts: &std::sync::Mutex<Vec<Vec<u8>>>,
        stream: &str,
    ) -> Vec<Option<String>> {
        puts.lock()
            .unwrap()
            .iter()
            .map(|body| mock_lease_checkpoint(body, stream))
            .collect()
    }

    async fn wait_for_lease_write(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
        what: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(60), receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .unwrap_or_else(|| panic!("mock stopped before {what}"));
    }

    /// Catches checkpoints that never leave the in-memory map: the renewal PUT after each watch
    /// event must advertise the advanced resource version, not the resume checkpoint.
    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn epoch_persists_checkpoint_advancement_on_lease_renewal() {
        use http::Request;
        use std::sync::Mutex;
        use tower::service_fn;

        let puts = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let (put_tx, mut put_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = {
            let puts = Arc::clone(&puts);
            let put_tx = put_tx.clone();
            service_fn(move |request: Request<kube::client::Body>| {
                let puts = Arc::clone(&puts);
                let put_tx = put_tx.clone();
                async move {
                    if request.uri().path().contains("/leases/") {
                        let body = request
                            .into_body()
                            .collect_bytes()
                            .await
                            .map_err(std::io::Error::other)?;
                        if !body.is_empty() {
                            puts.lock().unwrap().push(body.to_vec());
                            put_tx.send(()).unwrap_or_default();
                        }
                        return Ok::<_, std::io::Error>(mock_json_response(mock_lease_body(
                            "vector-0", 20, None,
                        )));
                    }

                    let uri = request.uri().to_string();
                    assert!(
                        query_param(&uri, "watch").as_deref() == Some("true")
                            && query_param(&uri, "resourceVersion").as_deref() == Some("40"),
                        "expected a watch resumed from resourceVersion 40, got {uri}"
                    );
                    Ok(mock_stream_response(mock_watch_body(vec![
                        (
                            mock_watch_line("MODIFIED", &make_event("uid", "41", Utc::now())),
                            Duration::from_millis(500),
                        ),
                        (
                            mock_watch_line("MODIFIED", &make_event("uid", "42", Utc::now())),
                            Duration::from_secs(2),
                        ),
                    ])))
                }
            })
        };

        let client = Client::new(service, "default");
        let mut source =
            KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default())
                .unwrap();
        let coordinator = LeaseCoordinator::new(
            client,
            leader_settings(
                Duration::from_secs(20),
                Duration::from_secs(10),
                Duration::from_secs(2),
            ),
        );
        let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        checkpoints.set(checkpoint_stream(None), "40".to_string());
        let acquired = AcquiredLeadership {
            checkpoints,
            checkpoint_resume: super::super::leader_election::CheckpointResume::Resumed,
            acquired_at: Instant::now(),
        };
        let (mut out, mut rx) = SourceSender::new_test();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let epoch = tokio::spawn(async move {
            source
                .run_leadership_epoch(
                    &mut out,
                    &mut shutdown,
                    LogNamespace::Legacy,
                    &mut deduper,
                    &coordinator,
                    acquired,
                )
                .await
                .unwrap()
        });

        wait_for_lease_write(&mut put_rx, "the first renewal").await;
        assert_eq!(
            recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
            [Some("41".to_string())],
            "the renewal after the first watch event must advertise its resource version"
        );
        wait_for_lease_write(&mut put_rx, "the second renewal").await;
        assert_eq!(
            recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
            [Some("41".to_string()), Some("42".to_string())],
            "a later renewal must advertise the advanced checkpoint"
        );

        for expected in ["41", "42"] {
            let event = rx
                .next()
                .await
                .expect("both watch events should be delivered");
            assert_eq!(
                event
                    .as_log()
                    .value()
                    .get(path!("event", "metadata", "resourceVersion")),
                Some(&value!(expected)),
                "the watch events should reach the source output in order"
            );
        }

        drop(trigger);
        assert!(matches!(epoch.await.unwrap(), LeadershipEnd::Shutdown));
    }

    /// Catches a graceful shutdown that drops leadership without handing the Lease back: the
    /// epoch must release it with the checkpoint of the last delivered event, even when no
    /// renewal has written that checkpoint yet.
    #[tokio::test(start_paused = true)]
    async fn shutdown_releases_the_lease_with_the_latest_checkpoint() {
        use http::Request;
        use std::sync::Mutex;
        use tower::service_fn;

        let puts = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let (put_tx, mut put_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = {
            let puts = Arc::clone(&puts);
            service_fn(move |request: Request<kube::client::Body>| {
                let puts = Arc::clone(&puts);
                let put_tx = put_tx.clone();
                async move {
                    if request.uri().path().contains("/leases/") {
                        let body = request
                            .into_body()
                            .collect_bytes()
                            .await
                            .map_err(std::io::Error::other)?;
                        if !body.is_empty() {
                            puts.lock().unwrap().push(body.to_vec());
                            put_tx.send(()).unwrap_or_default();
                        }
                        return Ok::<_, std::io::Error>(mock_json_response(mock_lease_body(
                            "vector-0", 20, None,
                        )));
                    }

                    Ok(mock_stream_response(mock_watch_body(vec![(
                        mock_watch_line("MODIFIED", &make_event("uid", "41", Utc::now())),
                        Duration::from_millis(500),
                    )])))
                }
            })
        };

        let client = Client::new(service, "default");
        let mut source =
            KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default())
                .unwrap();
        // The first renewal is due at 2s, well after the shutdown below.
        let coordinator = LeaseCoordinator::new(
            client,
            leader_settings(
                Duration::from_secs(20),
                Duration::from_secs(10),
                Duration::from_secs(2),
            ),
        );
        let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        checkpoints.set(checkpoint_stream(None), "40".to_string());
        let acquired = AcquiredLeadership {
            checkpoints,
            checkpoint_resume: super::super::leader_election::CheckpointResume::Resumed,
            acquired_at: Instant::now(),
        };
        let (mut out, mut rx) = SourceSender::new_test();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let epoch = tokio::spawn(async move {
            source
                .run_leadership_epoch(
                    &mut out,
                    &mut shutdown,
                    LogNamespace::Legacy,
                    &mut deduper,
                    &coordinator,
                    acquired,
                )
                .await
                .unwrap()
        });

        rx.next()
            .await
            .expect("the watch event should be delivered");
        drop(trigger);
        wait_for_lease_write(&mut put_rx, "the shutdown release").await;
        assert!(matches!(epoch.await.unwrap(), LeadershipEnd::Shutdown));

        let puts = puts.lock().unwrap();
        assert_eq!(
            puts.len(),
            1,
            "shutdown should write the Lease exactly once"
        );
        let lease: serde_json::Value = serde_json::from_slice(&puts[0]).unwrap();
        assert_eq!(
            lease["spec"]["holderIdentity"], "",
            "the release must clear the holder so another replica can take over at once"
        );
        assert_eq!(
            mock_lease_checkpoint(&puts[0], &checkpoint_stream(None)).as_deref(),
            Some("41"),
            "the release must carry the checkpoint of the last delivered event"
        );
    }

    /// Catches checkpoints advanced before the event is actually delivered: an event stuck behind
    /// a full output channel must never appear on the Lease.
    #[tokio::test(start_paused = true)]
    async fn blocked_event_is_never_advertised_as_a_checkpoint() {
        use http::Request;
        use std::sync::{Mutex, atomic::AtomicUsize};
        use tower::service_fn;

        let puts = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let lease_requests = Arc::new(AtomicUsize::new(0));
        let service = {
            let puts = Arc::clone(&puts);
            let lease_requests = Arc::clone(&lease_requests);
            service_fn(move |request: Request<kube::client::Body>| {
                let puts = Arc::clone(&puts);
                let lease_requests = Arc::clone(&lease_requests);
                async move {
                    if request.uri().path().contains("/leases/") {
                        let body = request
                            .into_body()
                            .collect_bytes()
                            .await
                            .map_err(std::io::Error::other)?;
                        // The first GET/PUT pair succeeds; every later renewal fails.
                        if lease_requests.fetch_add(1, Ordering::SeqCst) < 2 {
                            if !body.is_empty() {
                                puts.lock().unwrap().push(body.to_vec());
                            }
                            return Ok::<_, std::io::Error>(mock_json_response(mock_lease_body(
                                "vector-0", 20, None,
                            )));
                        }
                        return Ok(mock_status_response());
                    }

                    let uri = request.uri().to_string();
                    assert!(
                        query_param(&uri, "watch").as_deref() == Some("true")
                            && query_param(&uri, "resourceVersion").as_deref() == Some("40"),
                        "expected a watch resumed from resourceVersion 40, got {uri}"
                    );
                    Ok(mock_stream_response(mock_watch_body(vec![
                        (
                            mock_watch_line("MODIFIED", &make_event("uid", "41", Utc::now())),
                            Duration::from_millis(500),
                        ),
                        (
                            mock_watch_line("MODIFIED", &make_event("uid", "42", Utc::now())),
                            Duration::from_secs(1),
                        ),
                    ])))
                }
            })
        };

        let client = Client::new(service, "default");
        let mut source =
            KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default())
                .unwrap();
        let coordinator = LeaseCoordinator::new(
            client,
            leader_settings(
                Duration::from_secs(20),
                Duration::from_secs(10),
                Duration::from_secs(3),
            ),
        );
        let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        checkpoints.set(checkpoint_stream(None), "40".to_string());
        let acquired = AcquiredLeadership {
            checkpoints,
            checkpoint_resume: super::super::leader_election::CheckpointResume::Resumed,
            acquired_at: Instant::now(),
        };
        // Fill the single buffer slot so delivering the first watch event blocks.
        let (mut out, _rx) = SourceSender::new_test_sender_with_options(1, None);
        out.send_event(Event::from(LogEvent::default()))
            .await
            .expect("seeding the output channel should succeed");
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let epoch = tokio::spawn(async move {
            source
                .run_leadership_epoch(
                    &mut out,
                    &mut shutdown,
                    LogNamespace::Legacy,
                    &mut deduper,
                    &coordinator,
                    acquired,
                )
                .await
                .unwrap()
        });

        assert!(
            matches!(
                epoch.await.unwrap(),
                LeadershipEnd::Lost("renew_deadline_exceeded")
            ),
            "renewals that stop succeeding must end the epoch at the renew deadline"
        );
        assert_eq!(
            recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
            [Some("40".to_string())],
            "an event blocked behind a full output channel must not be checkpointed"
        );
    }

    /// Catches a watch stream that always resumes from the single-cluster checkpoint instead of
    /// the checkpoint of its own namespace.
    #[tokio::test(start_paused = true)]
    async fn each_namespace_stream_resumes_from_its_own_checkpoint() {
        use http::Request;
        use std::sync::Mutex;
        use tower::service_fn;

        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<kube::client::Body>| {
                let requests = Arc::clone(&requests);
                async move {
                    let uri = request.uri().to_string();
                    requests.lock().unwrap().push(uri.clone());
                    let resource_version = query_param(&uri, "resourceVersion").unwrap_or_default();
                    Ok::<_, std::io::Error>(mock_stream_response(mock_watch_body(vec![(
                        mock_watch_line(
                            "MODIFIED",
                            &make_event("uid", &resource_version, Utc::now()),
                        ),
                        Duration::ZERO,
                    )])))
                }
            })
        };

        let client = Client::new(service, "default");
        let source = KubernetesEventsSource::new(
            client,
            &KubernetesEventsConfig {
                namespaces: vec!["b".to_string(), "a".to_string()],
                ..KubernetesEventsConfig::default()
            },
        )
        .unwrap();
        let mut checkpoints =
            ResourceVersionCheckpoints::new(source.checkpoint_configuration_hash.clone());
        checkpoints.set(checkpoint_stream(Some("a")), "40".to_string());
        checkpoints.set(checkpoint_stream(Some("b")), "70".to_string());
        let mut streams = source.build_streams(Some(&checkpoints));

        for _ in 0..2 {
            assert!(
                streams.next().await.is_some(),
                "each namespace stream should yield a watch event"
            );
        }

        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "each namespace should issue one resumed watch and no list: {requests:?}"
        );
        for (namespace, resource_version) in [("a", "40"), ("b", "70")] {
            let uri = requests
                .iter()
                .find(|uri| uri.contains(&format!("/namespaces/{namespace}/events")))
                .unwrap_or_else(|| {
                    panic!("missing watch request for namespace {namespace}: {requests:?}")
                });
            assert_eq!(
                query_param(uri, "watch").as_deref(),
                Some("true"),
                "namespace {namespace} should resume with a watch: {uri}"
            );
            assert_eq!(
                query_param(uri, "resourceVersion").as_deref(),
                Some(resource_version),
                "namespace {namespace} should resume from its own checkpoint: {uri}"
            );
        }
    }

    /// Catches a deleted event that stays in the deduplication cache, which would turn the next
    /// ADDED for the same UID into an UPDATED, and a delete that does not advance the checkpoint.
    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn deleted_events_leave_the_deduper_and_advance_the_checkpoint() {
        use http::Request;
        use std::sync::Mutex;
        use tower::service_fn;

        let puts = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let (put_tx, mut put_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = {
            let puts = Arc::clone(&puts);
            let put_tx = put_tx.clone();
            service_fn(move |request: Request<kube::client::Body>| {
                let puts = Arc::clone(&puts);
                let put_tx = put_tx.clone();
                async move {
                    if request.uri().path().contains("/leases/") {
                        let body = request
                            .into_body()
                            .collect_bytes()
                            .await
                            .map_err(std::io::Error::other)?;
                        if !body.is_empty() {
                            puts.lock().unwrap().push(body.to_vec());
                            put_tx.send(()).unwrap_or_default();
                        }
                        return Ok::<_, std::io::Error>(mock_json_response(mock_lease_body(
                            "vector-0", 20, None,
                        )));
                    }

                    let uri = request.uri().to_string();
                    assert!(
                        query_param(&uri, "watch").as_deref() == Some("true")
                            && query_param(&uri, "resourceVersion").as_deref() == Some("40"),
                        "expected a watch resumed from resourceVersion 40, got {uri}"
                    );
                    Ok(mock_stream_response(mock_watch_body(vec![
                        (
                            mock_watch_line("ADDED", &make_event("uid", "41", Utc::now())),
                            Duration::from_millis(500),
                        ),
                        (
                            mock_watch_line("DELETED", &make_event("uid", "42", Utc::now())),
                            Duration::from_millis(500),
                        ),
                        (
                            mock_watch_line("ADDED", &make_event("uid", "43", Utc::now())),
                            Duration::from_secs(1),
                        ),
                    ])))
                }
            })
        };

        let client = Client::new(service, "default");
        let mut source =
            KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default())
                .unwrap();
        let coordinator = LeaseCoordinator::new(
            client,
            leader_settings(
                Duration::from_secs(20),
                Duration::from_secs(10),
                Duration::from_secs(2),
            ),
        );
        let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
        checkpoints.set(checkpoint_stream(None), "40".to_string());
        let acquired = AcquiredLeadership {
            checkpoints,
            checkpoint_resume: super::super::leader_election::CheckpointResume::Resumed,
            acquired_at: Instant::now(),
        };
        let (mut out, mut rx) = SourceSender::new_test();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let epoch = tokio::spawn(async move {
            source
                .run_leadership_epoch(
                    &mut out,
                    &mut shutdown,
                    LogNamespace::Legacy,
                    &mut deduper,
                    &coordinator,
                    acquired,
                )
                .await
                .unwrap()
        });

        let added = rx
            .next()
            .await
            .expect("the ADDED event should be delivered");
        assert_eq!(
            added.as_log().value().get(path!("verb")),
            Some(&value!("ADDED"))
        );

        // The delete is handled before the first renewal, so the Lease must advertise it.
        wait_for_lease_write(&mut put_rx, "the first renewal").await;
        assert_eq!(
            recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
            [Some("42".to_string())],
            "a delete must advance the persisted resource version"
        );

        let readded = rx
            .next()
            .await
            .expect("the re-added event should be delivered");
        assert_eq!(
            readded
                .as_log()
                .value()
                .get(path!("event", "metadata", "resourceVersion")),
            Some(&value!("43")),
            "the delete itself must not be emitted"
        );
        assert_eq!(
            readded.as_log().value().get(path!("verb")),
            Some(&value!("ADDED")),
            "an event re-added after its delete is not an update of the cached event"
        );

        wait_for_lease_write(&mut put_rx, "the second renewal").await;
        assert_eq!(
            recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
            [Some("42".to_string()), Some("43".to_string())],
            "the re-added event must also advance the checkpoint"
        );

        drop(trigger);
        assert!(matches!(epoch.await.unwrap(), LeadershipEnd::Shutdown));
    }

    #[tokio::test]
    async fn reason_and_involved_object_kind_filters_are_enforced() {
        use k8s_openapi::api::core::v1::ObjectReference;

        let mut source = make_source_with_config(&KubernetesEventsConfig {
            include: KubernetesEventsIncludeConfig {
                reasons: vec!["FailedScheduling".to_string()],
                involved_object_kinds: vec!["Pod".to_string()],
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        });
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        let mut wrong_reason = make_event("uid-reason", "1", Utc::now());
        wrong_reason.reason = Some("BackOff".to_string());
        wrong_reason.regarding = Some(ObjectReference {
            kind: Some("Pod".to_string()),
            ..Default::default()
        });

        let mut wrong_kind = make_event("uid-kind", "2", Utc::now());
        wrong_kind.reason = Some("FailedScheduling".to_string());
        wrong_kind.regarding = Some(ObjectReference {
            kind: Some("Node".to_string()),
            ..Default::default()
        });

        let mut missing_regarding = make_event("uid-no-regarding", "3", Utc::now());
        missing_regarding.reason = Some("FailedScheduling".to_string());

        let mut missing_kind = make_event("uid-no-kind", "4", Utc::now());
        missing_kind.reason = Some("FailedScheduling".to_string());
        missing_kind.regarding = Some(ObjectReference::default());

        for (uid, event) in [
            ("uid-reason", wrong_reason),
            ("uid-kind", wrong_kind),
            ("uid-no-regarding", missing_regarding),
            ("uid-no-kind", missing_kind),
        ] {
            assert!(
                source
                    .handle_event(
                        None,
                        checkpoint_watcher::Event::InitApply(event),
                        LogNamespace::Legacy,
                        &mut deduper,
                    )
                    .is_none(),
                "{uid} does not match every non-empty filter and must be dropped"
            );
        }

        let mut accepted = make_event("uid-accepted", "5", Utc::now());
        accepted.reason = Some("FailedScheduling".to_string());
        accepted.regarding = Some(ObjectReference {
            kind: Some("Pod".to_string()),
            ..Default::default()
        });
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(accepted),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_some(),
            "an event matching every filter should be emitted"
        );
    }

    /// Catches cached payloads that survive a leadership change (`old_event` leaking from the
    /// previous leader) and a deduplication cache that is cleared on loss (a replayed
    /// resource version being emitted again).
    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn lost_leadership_invalidates_previous_payloads_without_replaying() {
        use http::{Method, Request};
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize},
        };
        use tower::service_fn;

        let last_lease = Arc::new(Mutex::new(None::<Vec<u8>>));
        let takeover = Arc::new(AtomicBool::new(false));
        let watch_requests = Arc::new(AtomicUsize::new(0));
        let watched = Arc::new(Mutex::new(Vec::<String>::new()));
        let (put_tx, mut put_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = {
            let last_lease = Arc::clone(&last_lease);
            let takeover = Arc::clone(&takeover);
            let watch_requests = Arc::clone(&watch_requests);
            let watched = Arc::clone(&watched);
            let put_tx = put_tx.clone();
            service_fn(move |request: Request<kube::client::Body>| {
                let last_lease = Arc::clone(&last_lease);
                let takeover = Arc::clone(&takeover);
                let watch_requests = Arc::clone(&watch_requests);
                let watched = Arc::clone(&watched);
                let put_tx = put_tx.clone();
                async move {
                    let uri = request.uri().to_string();
                    let method = request.method().clone();
                    let body = request
                        .into_body()
                        .collect_bytes()
                        .await
                        .map_err(std::io::Error::other)?;

                    if uri.contains("/leases/") {
                        if method == Method::GET {
                            let annotations = last_lease
                                .lock()
                                .unwrap()
                                .as_deref()
                                .and_then(|body| {
                                    serde_json::from_slice::<serde_json::Value>(body).ok()
                                })
                                .and_then(|lease| lease["metadata"].get("annotations").cloned());
                            let holder = if takeover.load(Ordering::SeqCst) {
                                "vector-1"
                            } else {
                                ""
                            };
                            return Ok::<_, std::io::Error>(mock_json_response(mock_lease_body(
                                holder,
                                15,
                                annotations,
                            )));
                        }
                        last_lease.lock().unwrap().replace(body.to_vec());
                        put_tx.send(()).unwrap_or_default();
                        return Ok(mock_json_response(body.to_vec()));
                    }

                    watched.lock().unwrap().push(uri.clone());
                    if query_param(&uri, "watch").is_some() {
                        let index = watch_requests.fetch_add(1, Ordering::SeqCst);
                        let lines = if index == 0 {
                            Vec::new()
                        } else {
                            vec![
                                (
                                    mock_watch_line(
                                        "MODIFIED",
                                        &make_event("uid", "41", Utc::now()),
                                    ),
                                    Duration::ZERO,
                                ),
                                (
                                    mock_watch_line(
                                        "MODIFIED",
                                        &make_event("uid", "42", Utc::now()),
                                    ),
                                    Duration::ZERO,
                                ),
                            ]
                        };
                        return Ok(mock_stream_response(mock_watch_body(lines)));
                    }

                    Ok(mock_json_response(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "41" },
                            "items": [make_event("uid", "41", Utc::now())],
                        })
                        .to_string(),
                    ))
                }
            })
        };

        let client = Client::new(service, "default");
        let mut source = KubernetesEventsSource::new(
            client,
            &KubernetesEventsConfig {
                deduplication: KubernetesEventsDeduplicationConfig {
                    include_previous_event: true,
                    ..Default::default()
                },
                ..KubernetesEventsConfig::default()
            },
        )
        .unwrap();
        let settings = leader_settings(
            Duration::from_secs(15),
            Duration::from_secs(10),
            Duration::from_secs(5),
        );
        let (mut out, mut rx) = SourceSender::new_test();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        let mut deduper = Deduper::new(Duration::from_secs(120), NonZeroUsize::MAX);

        let runner = tokio::spawn(async move {
            source
                .run_with_leader_election(
                    &mut out,
                    &mut shutdown,
                    LogNamespace::Legacy,
                    &mut deduper,
                    settings,
                )
                .await
        });

        let first = tokio::time::timeout(Duration::from_secs(30), rx.next())
            .await
            .expect("the first epoch should deliver the listed event")
            .expect("the source should keep its output open");
        assert_eq!(
            first
                .as_log()
                .value()
                .get(path!("event", "metadata", "resourceVersion")),
            Some(&value!("41"))
        );
        assert_eq!(
            first.as_log().value().get(path!("verb")),
            Some(&value!("ADDED"))
        );

        // Wait until a renewal carries the checkpoint so the takeover lease resumes from it.
        let checkpoint = loop {
            wait_for_lease_write(&mut put_rx, "a lease write").await;
            let lease = last_lease
                .lock()
                .unwrap()
                .clone()
                .expect("the lease write should be recorded");
            if let Some(checkpoint) = mock_lease_checkpoint(&lease, &checkpoint_stream(None)) {
                break checkpoint;
            }
        };
        assert_eq!(checkpoint, "41");
        takeover.store(true, Ordering::SeqCst);

        let second = tokio::time::timeout(Duration::from_secs(120), rx.next())
            .await
            .expect("the reacquired epoch should deliver the updated event")
            .expect("the source should keep its output open");
        let second_log = second.as_log();
        assert_eq!(
            second_log
                .value()
                .get(path!("event", "metadata", "resourceVersion")),
            Some(&value!("42")),
            "a replayed resource version must stay suppressed across a leadership change"
        );
        assert_eq!(
            second_log.value().get(path!("verb")),
            Some(&value!("UPDATED"))
        );
        assert!(
            second_log.value().get(path!("old_event")).is_none(),
            "payloads cached before leadership was lost must not be reported as previous events"
        );

        drop(trigger);
        assert!(runner.await.unwrap().is_ok());

        let watched = watched.lock().unwrap();
        let lists = watched
            .iter()
            .filter(|uri| !uri.contains("watch=true"))
            .count();
        assert_eq!(
            lists, 1,
            "the reacquired epoch must resume from the lease checkpoint instead of listing again: {watched:?}"
        );
    }
}
