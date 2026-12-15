//! The watch/processing loop of the `kubernetes_events` source.

use std::{
    collections::{BTreeSet, HashSet},
    num::NonZeroUsize,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::config::{
    self, KubernetesEventsConfig, KubernetesEventsManagedFields, KubernetesEventsPreviousEvent,
};
use super::deduper::{DedupResult, Deduper, PendingDedupeRecord};
use super::kube_timestamp_to_chrono;
use super::leader_election::{
    AcquiredLeadership, LeaderElectionSettings, LeadershipEnd, LeadershipRenewer, LeaseCoordinator,
    ResourceVersionCheckpoints,
};
use super::watcher::{self as checkpoint_watcher, ApplyKind, WatchErrorCode};
use crate::{
    SourceSender,
    config::{DataType, SourceConfig, SourceContext, SourceOutput},
    event::{EstimatedJsonEncodedSizeOf, Event, LogEvent},
    internal_events::{
        KubernetesEventsInvalidEventError, KubernetesEventsLeaderAcquired,
        KubernetesEventsLeaderLost, KubernetesEventsReadError, KubernetesEventsReadErrorCode,
        KubernetesEventsSerializationError, KubernetesEventsTimeoutError,
        KubernetesEventsTimeoutErrorCode, StreamClosedError,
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

pub(super) type WatchItem = (
    String,
    Option<String>,
    Result<checkpoint_watcher::Event, checkpoint_watcher::Error>,
);
pub(super) type WatchStream = Pin<Box<dyn Stream<Item = WatchItem> + Send>>;

#[derive(Serialize)]
struct CheckpointConfiguration<'a> {
    api_resource: &'static str,
    namespaces: BTreeSet<&'a str>,
    field_selector: Option<&'a str>,
    label_selector: Option<&'a str>,
    include_types: BTreeSet<&'a str>,
    include_reasons: BTreeSet<&'a str>,
    include_involved_object_kinds: BTreeSet<&'a str>,
    max_event_age_seconds: u64,
}

pub(super) fn checkpoint_configuration_hash(config: &KubernetesEventsConfig) -> String {
    fn to_set(values: &[String]) -> BTreeSet<&str> {
        values.iter().map(String::as_str).collect()
    }
    let configuration = CheckpointConfiguration {
        api_resource: "events.k8s.io/v1/events",
        namespaces: to_set(&config.namespaces),
        field_selector: config.selectors.field.as_deref(),
        label_selector: config.selectors.label.as_deref(),
        include_types: to_set(&config.include.types),
        include_reasons: to_set(&config.include.reasons),
        include_involved_object_kinds: to_set(&config.include.involved_object_kinds),
        max_event_age_seconds: config.max_event_age_seconds,
    };

    let serialized = serde_json::to_vec(&configuration)
        .expect("checkpoint configuration contains only serializable values");
    format!("{:x}", Sha256::digest(serialized))
}

fn to_filter(values: &[String]) -> Option<HashSet<String>> {
    (!values.is_empty()).then(|| values.iter().cloned().collect())
}

pub(super) fn checkpoint_stream(namespace: Option<&str>) -> String {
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
    pub(super) namespaces: Vec<String>,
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
    pub(super) checkpoint_configuration_hash: String,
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
    pub(super) fn new(client: Client, config: &KubernetesEventsConfig) -> crate::Result<Self> {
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
        let namespaces = config
            .namespaces
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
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
            include_previous_event: config.deduplication.previous_event
                == KubernetesEventsPreviousEvent::Include,
            include_managed_fields: config.managed_fields == KubernetesEventsManagedFields::Include,
            events_received: register(EventsReceived),
            leader_election: LeaderElectionSettings::from_config(&config.leader_election)?,
            checkpoint_configuration_hash,
        })
    }

    pub(super) fn build_streams(
        &self,
        checkpoints: Option<&ResourceVersionCheckpoints>,
    ) -> SelectAll<WatchStream> {
        let targets: Vec<Option<String>> = if self.namespaces.is_empty() {
            vec![None]
        } else {
            self.namespaces.iter().cloned().map(Some).collect()
        };

        targets
            .into_iter()
            .map(|namespace| {
                let api: Api<KubeEvent> = match &namespace {
                    Some(ns) => Api::namespaced(self.client.clone(), ns),
                    None => Api::all(self.client.clone()),
                };
                let stream = checkpoint_stream(namespace.as_deref());
                let initial_rv = checkpoints
                    .and_then(|cp| cp.get(&stream))
                    .map(ToString::to_string);
                Box::pin(
                    checkpoint_watcher::resumable_watcher(
                        api,
                        self.watcher_config.clone(),
                        initial_rv,
                    )
                    .default_backoff()
                    .map(move |event| (stream.clone(), namespace.clone(), event)),
                ) as WatchStream
            })
            .collect()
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

        self.run_epoch(&mut out, &mut shutdown, log_namespace, &mut deduper, None)
            .await
            .map(|_| ())
    }

    pub(super) async fn run_with_leader_election(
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
                checkpoint_status: acquired.checkpoint_resume.into(),
            });

            match self
                .run_epoch(
                    out,
                    shutdown,
                    log_namespace,
                    deduper,
                    Some((&coordinator, acquired)),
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

    pub(super) async fn run_epoch(
        &mut self,
        out: &mut SourceSender,
        shutdown: &mut ShutdownSignal,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
        leadership: Option<(&LeaseCoordinator, AcquiredLeadership)>,
    ) -> Result<LeadershipEnd, ()> {
        let mut active = leadership.map(|(coordinator, acquired)| {
            (
                coordinator,
                LeadershipRenewer::new(coordinator, acquired.acquired_at),
                acquired.checkpoints,
            )
        });
        let mut streams = self.build_streams(active.as_ref().map(|(_, _, cp)| cp));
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
                end = async {
                    let (_, renewer, checkpoints) = active.as_mut().expect("guarded");
                    renewer.step(checkpoints).await
                }, if active.is_some() => {
                    if let Some(end) = end {
                        break end;
                    }
                }
                () = &mut prune_sleep, if prune_deadline.is_some() => deduper.prune(),
                maybe_event = streams.next() => match maybe_event {
                    Some((stream, namespace, Ok(event))) => {
                        let checkpoint = active
                            .is_some()
                            .then(|| event.checkpoint().map(ToString::to_string))
                            .flatten();
                        if let Some((event, dedupe_record)) =
                            self.handle_event(namespace.as_deref(), event, log_namespace, deduper)
                        {
                            if let Some(end) = send_event(
                                out,
                                event,
                                shutdown,
                                active.as_mut().map(|(_, renewer, cp)| (renewer, &*cp)),
                            )
                            .await?
                            {
                                break end;
                            }
                            deduper.commit(dedupe_record);
                        }
                        if let (Some((_, _, checkpoints)), Some(rv)) = (active.as_mut(), checkpoint)
                        {
                            checkpoints.set(stream, rv);
                        }
                    }
                    Some((_, _, Err(error))) => emit_watch_error(error),
                    None => break LeadershipEnd::RestartWatch,
                },
            }
        };

        // Hand the Lease back so another replica can take over without waiting for it to expire.
        // The release writes the checkpoints of the last successfully sent event; nothing is sent
        // after it starts.
        if matches!(end, LeadershipEnd::Shutdown)
            && let Some((coordinator, renewer, checkpoints)) = active
        {
            coordinator
                .release(&checkpoints, renewer.deadline_at())
                .await;
        }

        Ok(end)
    }

    pub(super) fn handle_event(
        &mut self,
        namespace: Option<&str>,
        event: checkpoint_watcher::Event,
        log_namespace: LogNamespace,
        deduper: &mut Deduper,
    ) -> Option<(Event, PendingDedupeRecord)> {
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
    ) -> Option<(Event, PendingDedupeRecord)> {
        // Strip before anything keeps the event, so neither the output, `old_event`, nor the
        // deduplication cache carries the server-side apply bookkeeping.
        if !self.include_managed_fields {
            event.metadata.managed_fields = None;
        }

        let (uid, resource_version) = event_identity(&event)?;

        if !self.event_allowed(&event) {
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
            verb,
            &uid,
            namespace.or(event.metadata.namespace.as_deref()),
            timestamp,
            Utc::now(),
            previous.as_deref(),
            log_namespace,
        )?;

        let byte_size = log.estimated_json_encoded_size_of();
        self.events_received.emit(CountByteSize(1, byte_size));

        Some((
            Event::from(log),
            PendingDedupeRecord {
                uid,
                resource_version,
                event: self.include_previous_event.then(|| Arc::new(event)),
            },
        ))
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

    fn event_allowed(&self, event: &KubeEvent) -> bool {
        let matches = |filter: &Option<HashSet<String>>, value: Option<&str>| {
            filter
                .as_ref()
                .is_none_or(|set| value.is_some_and(|v| set.contains(v)))
        };
        matches(&self.type_filter, event.type_.as_deref())
            && matches(&self.reason_filter, event.reason.as_deref())
            && matches(
                &self.kind_filter,
                event.regarding.as_ref().and_then(|r| r.kind.as_deref()),
            )
    }

    fn is_older_than(&self, timestamp: DateTime<Utc>) -> bool {
        !self.max_event_age.is_zero()
            && Utc::now()
                .signed_duration_since(timestamp)
                .to_std()
                .is_ok_and(|age| age > self.max_event_age)
    }
}

/// Builds the Vector log for a Kubernetes event. Returns `None` if the event cannot be
/// serialized.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_log(
    event: &KubeEvent,
    verb: &str,
    uid: &str,
    namespace: Option<&str>,
    timestamp: DateTime<Utc>,
    received_at: DateTime<Utc>,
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
    for (key, value) in [
        (path!("verb"), Some(verb)),
        (path!("event_uid"), Some(uid)),
        (path!("namespace"), namespace),
        (path!("reason"), event.reason.as_deref()),
        (path!("type"), event.type_.as_deref()),
    ] {
        if let Some(value) = value {
            log_namespace.insert_source_metadata(
                KubernetesEventsConfig::NAME,
                &mut log,
                Some(LegacyKey::InsertIfEmpty(key)),
                key,
                value,
            );
        }
    }
    log_namespace.insert_standard_vector_source_metadata(
        &mut log,
        KubernetesEventsConfig::NAME,
        received_at,
    );
    for (key, value) in [
        (
            path!("reporting_controller"),
            event.reporting_controller.as_deref(),
        ),
        (
            path!("reporting_instance"),
            event.reporting_instance.as_deref(),
        ),
    ] {
        if let Some(value) = value {
            log_namespace.insert_source_metadata(
                KubernetesEventsConfig::NAME,
                &mut log,
                Some(LegacyKey::Overwrite(key)),
                key,
                value,
            );
        }
    }
    if let Some(previous) = previous {
        match serde_json::to_value(previous) {
            Ok(value) => log_namespace.insert_source_metadata(
                KubernetesEventsConfig::NAME,
                &mut log,
                Some(LegacyKey::Overwrite(path!("old_event"))),
                path!("old_event"),
                value,
            ),
            Err(error) => emit(KubernetesEventsSerializationError { error }),
        }
    }

    Some(log)
}

fn emit_watch_error(error: checkpoint_watcher::Error) {
    if matches!(error, checkpoint_watcher::Error::TimedOut { .. }) {
        emit(KubernetesEventsTimeoutError {
            message: "Kubernetes events watcher request timed out.",
            error: Some(error.to_string()),
            error_code: KubernetesEventsTimeoutErrorCode::Watch,
        });
    } else {
        emit(KubernetesEventsReadError {
            message: "Kubernetes events watcher error.",
            error_code: KubernetesEventsReadErrorCode::Watch(WatchErrorCode::from(&error)),
            error,
        });
    }
}

const CANCELLED_SEND_REASON: &str =
    "Leadership ended before the event was sent; the next leader replays it.";

/// Counts an event whose send was cancelled before the send future ever started.
///
/// Once the send future is polled, `SourceSender` emits `ComponentEventsDropped` itself for the
/// events still buffered inside it. Emitting here as well would count the same event twice.
fn count_cancelled_event_before_send(send_started: &AtomicBool) {
    if !send_started.load(Ordering::Relaxed) {
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count: 1,
            reason: CANCELLED_SEND_REASON,
        });
    }
}

pub(super) async fn send_event(
    out: &mut SourceSender,
    event: Event,
    shutdown: &mut ShutdownSignal,
    leadership: Option<(&mut LeadershipRenewer<'_>, &ResourceVersionCheckpoints)>,
) -> Result<Option<LeadershipEnd>, ()> {
    let Some((renewer, checkpoints)) = leadership else {
        if out.send_batch([event]).await.is_err() {
            emit(StreamClosedError { count: 1 });
            return Err(());
        }
        return Ok(None);
    };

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

pub(super) fn observed_event_timestamp(event: &KubeEvent) -> Option<DateTime<Utc>> {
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

fn event_identity(event: &KubeEvent) -> Option<(String, String)> {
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
    Some((uid, resource_version))
}

/// Bounded `error_code` tags for events rejected by [`event_identity`].
#[derive(Clone, Copy, Debug, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum InvalidEventErrorCode {
    MissingUid,
    MissingResourceVersion,
}
