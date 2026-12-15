use std::{
    num::NonZeroUsize,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::{
    config::{
        self, KubernetesEventsConfig, KubernetesEventsDeduplicationConfig,
        KubernetesEventsIncludeConfig, KubernetesEventsLeaderElectionConfig,
        KubernetesEventsLeaseConfig, KubernetesEventsManagedFields, KubernetesEventsPreviousEvent,
    },
    deduper::{DedupResult, Deduper},
    kube_timestamp,
    leader_election::{
        AcquiredLeadership, CheckpointResume, LeaderElectionSettings, LeadershipEnd,
        LeadershipRenewer, LeaseCoordinator, ResourceVersionCheckpoints,
    },
    source::{
        KubernetesEventsSource, build_log, checkpoint_configuration_hash, checkpoint_stream,
        observed_event_timestamp, send_event,
    },
    test_util::{make_event, query_param},
    watcher::{self as checkpoint_watcher, ApplyKind},
};
use crate::{
    SourceSender,
    config::{SourceConfig, SourceContext},
    event::{Event, LogEvent, Metric},
    shutdown::ShutdownSignal,
};
use bytes::Bytes;
use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use futures::StreamExt;
use http::{Method, Request, Response, StatusCode, header::CONTENT_TYPE};
use http_body_util::{BodyExt as _, Full, StreamBody, combinators::UnsyncBoxBody};
use k8s_openapi::{
    api::{
        core::v1::ObjectReference,
        events::v1::{Event as KubeEvent, EventSeries},
    },
    apimachinery::pkg::apis::meta::v1::{ManagedFieldsEntry, MicroTime, Time},
};
use kube::{Client, Config as ClientConfig};
use tokio::time::Instant;
use tower::service_fn;
use vector_lib::{
    config::{LogNamespace, log_schema},
    event::MetricValue,
    lookup::path,
    metrics::Controller,
};
use vrl::value;

const CHECKPOINTS_ANNOTATION_KEY: &str =
    "kubernetes-events.vector.dev/resource-version-checkpoints";

type MockBody = UnsyncBoxBody<Bytes, std::io::Error>;

fn make_source_with_config(config: &KubernetesEventsConfig) -> KubernetesEventsSource {
    let client_config = ClientConfig::new("http://127.0.0.1:8080".parse().unwrap());
    let client = Client::try_from(client_config).unwrap();
    KubernetesEventsSource::new(client, config).unwrap()
}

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

fn resumed_leadership(rv: &str) -> AcquiredLeadership {
    let mut checkpoints = ResourceVersionCheckpoints::new("config".to_string());
    checkpoints.set(checkpoint_stream(None), rv.to_string());
    AcquiredLeadership {
        checkpoints,
        checkpoint_resume: CheckpointResume::Resumed,
        acquired_at: Instant::now(),
    }
}

fn failing_lease_coordinator(
    retry_period: Duration,
    renew_deadline: Duration,
    lease_duration: Duration,
) -> LeaseCoordinator {
    let service = service_fn(|_request: Request<kube::client::Body>| async move {
        Ok::<_, std::io::Error>(mock_status_response())
    });
    LeaseCoordinator::new(
        Client::new(service, "default"),
        leader_settings(lease_duration, renew_deadline, retry_period),
    )
}

fn mock_json_response(body: impl Into<Vec<u8>>) -> Response<MockBody> {
    let body: MockBody = Full::new(Bytes::from(body.into()))
        .map_err(|never| match never {})
        .boxed_unsync();
    Response::builder()
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap()
}

fn mock_status_response() -> Response<MockBody> {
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
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap()
}

fn mock_stream_response<S>(stream: S) -> Response<MockBody>
where
    S: futures::Stream<Item = Result<http_body::Frame<Bytes>, std::io::Error>> + Send + 'static,
{
    let body: MockBody = StreamBody::new(stream).boxed_unsync();
    Response::builder()
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap()
}

fn mock_watch_line(kind: &str, event: &KubeEvent) -> String {
    format!("{}\n", serde_json::json!({ "type": kind, "object": event }))
}

fn mock_watch_body(
    lines: Vec<(String, Duration)>,
) -> impl futures::Stream<Item = Result<http_body::Frame<Bytes>, std::io::Error>> + Send + 'static {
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

fn mock_lease_checkpoint(body: &[u8], stream: &str) -> Option<String> {
    let lease: serde_json::Value = serde_json::from_slice(body).unwrap();
    let raw = lease["metadata"]["annotations"]
        .get(CHECKPOINTS_ANNOTATION_KEY)
        .and_then(serde_json::Value::as_str)?;
    let checkpoints: ResourceVersionCheckpoints = serde_json::from_str(raw).unwrap();
    checkpoints.get(stream).map(ToString::to_string)
}

fn recorded_lease_checkpoints(puts: &Mutex<Vec<Vec<u8>>>, stream: &str) -> Vec<Option<String>> {
    puts.lock()
        .unwrap()
        .iter()
        .map(|body| mock_lease_checkpoint(body, stream))
        .collect()
}

async fn wait_for_lease_write(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<()>, what: &str) {
    tokio::time::timeout(Duration::from_secs(60), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("mock stopped before {what}"));
}

#[test]
fn build_log_populates_fields_and_metadata_in_legacy_and_vector_namespaces() {
    let ts = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
    let received_at = ts + ChronoDuration::seconds(500);
    let mut event = make_event("uid", "1", ts);
    event.note = None;
    event.reporting_controller = Some("kubelet".to_string());
    event.reason = Some("FailedScheduling".to_string());
    event.type_ = Some("Warning".to_string());

    let make = |ns| {
        build_log(
            &event,
            "ADDED",
            "uid",
            Some("kube-system"),
            ts,
            received_at,
            None,
            ns,
        )
        .unwrap()
    };

    let legacy = make(LogNamespace::Legacy);
    let message_path = log_schema().message_key_target_path().unwrap();
    assert_eq!(legacy.get(message_path), Some(&value!("")));
    assert_eq!(legacy.value().get(path!("timestamp")), Some(&value!(ts)));
    assert_eq!(legacy.value().get(path!("verb")), Some(&value!("ADDED")));
    assert_eq!(legacy.value().get(path!("event_uid")), Some(&value!("uid")));
    assert_eq!(
        legacy.value().get(path!("namespace")),
        Some(&value!("kube-system"))
    );
    assert_eq!(
        legacy.value().get(path!("reason")),
        Some(&value!("FailedScheduling"))
    );
    assert_eq!(legacy.value().get(path!("type")), Some(&value!("Warning")));
    assert_eq!(
        legacy.value().get(path!("reporting_controller")),
        Some(&value!("kubelet"))
    );
    assert_eq!(
        legacy.value().get(path!("source_type")),
        Some(&value!(KubernetesEventsConfig::NAME))
    );
    assert_eq!(
        legacy.value().get(path!("event", "metadata", "uid")),
        Some(&value!("uid"))
    );

    let vector = make(LogNamespace::Vector);
    let meta = vector.metadata().value();
    assert_eq!(
        meta.get(path!(KubernetesEventsConfig::NAME, "message")),
        Some(&value!(""))
    );
    assert_eq!(
        meta.get(path!(KubernetesEventsConfig::NAME, "timestamp")),
        Some(&value!(ts))
    );
    assert_eq!(
        meta.get(path!(KubernetesEventsConfig::NAME, "verb")),
        Some(&value!("ADDED"))
    );
    assert_eq!(
        meta.get(path!(KubernetesEventsConfig::NAME, "event_uid")),
        Some(&value!("uid"))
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
        meta.get(path!(KubernetesEventsConfig::NAME, "reporting_controller")),
        Some(&value!("kubelet"))
    );
    assert_eq!(
        meta.get(path!("vector", "source_type")),
        Some(&value!(KubernetesEventsConfig::NAME))
    );
    assert_eq!(
        meta.get(path!("vector", "ingest_timestamp")),
        Some(&value!(received_at))
    );
    assert_eq!(
        vector.value().get(path!("metadata", "uid")),
        Some(&value!("uid"))
    );
    assert!(vector.value().get(path!("event")).is_none());
    assert!(vector.value().get(path!("verb")).is_none());
    assert!(vector.value().get(path!("event_uid")).is_none());
}

#[test]
fn observed_event_timestamp_precedence() {
    let base = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
    let series_ts = base + ChronoDuration::seconds(40);
    let event_ts = base + ChronoDuration::seconds(30);
    let deprecated_last = base + ChronoDuration::seconds(20);
    let deprecated_first = base + ChronoDuration::seconds(10);
    let creation_ts = base;

    let mut event = make_event("uid", "1", event_ts);
    event.series = Some(EventSeries {
        count: 2,
        last_observed_time: MicroTime(kube_timestamp(series_ts)),
    });
    event.deprecated_last_timestamp = Some(Time(kube_timestamp(deprecated_last)));
    event.deprecated_first_timestamp = Some(Time(kube_timestamp(deprecated_first)));
    event.metadata.creation_timestamp = Some(Time(kube_timestamp(creation_ts)));

    assert_eq!(observed_event_timestamp(&event), Some(series_ts));
    event.series = None;
    assert_eq!(observed_event_timestamp(&event), Some(event_ts));
    event.event_time = None;
    assert_eq!(observed_event_timestamp(&event), Some(deprecated_last));
    event.deprecated_last_timestamp = None;
    assert_eq!(observed_event_timestamp(&event), Some(deprecated_first));
    event.deprecated_first_timestamp = None;
    assert_eq!(observed_event_timestamp(&event), Some(creation_ts));
    event.metadata.creation_timestamp = None;
    assert_eq!(observed_event_timestamp(&event), None);
}

#[tokio::test]
async fn handle_event_filters_age_identity_and_watch_verb() {
    let mut source = make_source_with_config(&KubernetesEventsConfig {
        max_event_age_seconds: 60,
        ..KubernetesEventsConfig::default()
    });
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    // Fresh and timestamp-less InitApply events are emitted; stale ones are dropped.
    let fresh = make_event("uid-fresh", "1", Utc::now() - ChronoDuration::seconds(30));
    assert!(
        source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(fresh),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .is_some()
    );

    let stale = make_event("uid-stale", "2", Utc::now() - ChronoDuration::seconds(120));
    assert!(
        source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(stale),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .is_none()
    );

    let mut no_ts = make_event("uid-no-ts", "3", Utc::now());
    no_ts.event_time = None;
    assert!(
        source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(no_ts),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .is_some()
    );

    // Events missing uid or resourceVersion are dropped.
    let mut missing_uid = make_event("uid", "4", Utc::now());
    missing_uid.metadata.uid = None;
    let mut missing_rv = make_event("uid", "5", Utc::now());
    missing_rv.metadata.resource_version = None;
    for invalid in [missing_uid, missing_rv] {
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(invalid),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none()
        );
    }

    // MODIFIED watch events emit UPDATED even with no prior local dedupe state.
    let modified = source
        .handle_event(
            None,
            checkpoint_watcher::Event::Apply {
                event: make_event("uid-mod", "6", Utc::now()),
                kind: ApplyKind::Modified,
            },
            LogNamespace::Legacy,
            &mut deduper,
        )
        .expect("modified event should be emitted");
    assert_eq!(
        modified.0.as_log().value().get(path!("verb")),
        Some(&value!("UPDATED"))
    );
}

#[tokio::test]
async fn caches_event_payload_only_when_previous_event_is_enabled() {
    for (previous_event, expected_cached) in [
        (KubernetesEventsPreviousEvent::Omit, false),
        (KubernetesEventsPreviousEvent::Include, true),
    ] {
        let mut source = make_source_with_config(&KubernetesEventsConfig {
            deduplication: KubernetesEventsDeduplicationConfig {
                previous_event,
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

        assert_eq!(processed.1.event.is_some(), expected_cached);
        deduper.commit(processed.1);
        assert!(matches!(
            deduper.evaluate("uid", "rv", expected_cached),
            DedupResult::Duplicate
        ));
    }
}

#[tokio::test]
async fn managed_fields_are_removed_unless_enabled() {
    fn with_managed_fields(resource_version: &str) -> KubeEvent {
        let mut event = make_event("uid", resource_version, Utc::now());
        event.metadata.managed_fields = Some(vec![ManagedFieldsEntry {
            manager: Some("kubelet".to_string()),
            operation: Some("Update".to_string()),
            ..Default::default()
        }]);
        event
    }

    for (managed_fields, expected_present) in [
        (KubernetesEventsManagedFields::Omit, false),
        (KubernetesEventsManagedFields::Include, true),
    ] {
        let mut source = make_source_with_config(&KubernetesEventsConfig {
            managed_fields,
            deduplication: KubernetesEventsDeduplicationConfig {
                previous_event: KubernetesEventsPreviousEvent::Include,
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
            .unwrap();
        deduper.commit(first.1);
        let second = source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(with_managed_fields("2")),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .unwrap();

        let log = second.0.as_log().value();
        for field in ["event", "old_event"] {
            assert_eq!(
                log.get(path!(field, "metadata", "managedFields")).is_some(),
                expected_present,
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
            previous_event: KubernetesEventsPreviousEvent::Include,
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
        .unwrap();
    deduper.commit(first.1);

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
            .is_none()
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
        .unwrap();
    assert_eq!(
        latest
            .0
            .as_log()
            .value()
            .get(path!("old_event", "metadata", "resourceVersion")),
        Some(&value!("2")),
    );
}

#[tokio::test]
async fn reason_and_involved_object_kind_filters_are_enforced() {
    let mut source = make_source_with_config(&KubernetesEventsConfig {
        include: KubernetesEventsIncludeConfig {
            reasons: vec!["FailedScheduling".to_string()],
            involved_object_kinds: vec!["Pod".to_string()],
            ..Default::default()
        },
        ..KubernetesEventsConfig::default()
    });
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    let make_filtered = |uid, rv, reason: &str, regarding: Option<ObjectReference>| {
        let mut event = make_event(uid, rv, Utc::now());
        event.reason = Some(reason.to_string());
        event.regarding = regarding;
        event
    };
    let pod_ref = || ObjectReference {
        kind: Some("Pod".to_string()),
        ..Default::default()
    };
    let node_ref = ObjectReference {
        kind: Some("Node".to_string()),
        ..Default::default()
    };

    for rejected in [
        make_filtered("uid-reason", "1", "BackOff", Some(pod_ref())),
        make_filtered("uid-kind", "2", "FailedScheduling", Some(node_ref)),
        make_filtered("uid-no-regarding", "3", "FailedScheduling", None),
        make_filtered(
            "uid-no-kind",
            "4",
            "FailedScheduling",
            Some(ObjectReference::default()),
        ),
    ] {
        assert!(
            source
                .handle_event(
                    None,
                    checkpoint_watcher::Event::InitApply(rejected),
                    LogNamespace::Legacy,
                    &mut deduper,
                )
                .is_none()
        );
    }

    assert!(
        source
            .handle_event(
                None,
                checkpoint_watcher::Event::InitApply(make_filtered(
                    "uid-ok",
                    "5",
                    "FailedScheduling",
                    Some(pod_ref()),
                )),
                LogNamespace::Legacy,
                &mut deduper,
            )
            .is_some()
    );
}

#[test]
fn checkpoint_configuration_hash_is_canonical_and_sensitive_to_changes() {
    let first = KubernetesEventsConfig {
        namespaces: vec!["b".to_string(), "a".to_string()],
        include: KubernetesEventsIncludeConfig {
            types: vec!["Warning".to_string(), "Normal".to_string()],
            ..Default::default()
        },
        ..KubernetesEventsConfig::default()
    };
    let mut second = KubernetesEventsConfig {
        namespaces: vec!["a".to_string(), "b".to_string()],
        include: KubernetesEventsIncludeConfig {
            types: vec!["Normal".to_string(), "Warning".to_string()],
            ..Default::default()
        },
        ..KubernetesEventsConfig::default()
    };

    let first_hash = checkpoint_configuration_hash(&first);
    assert_eq!(first_hash.len(), 64);
    assert_eq!(first_hash, checkpoint_configuration_hash(&second));

    second.selectors.field = Some("regarding.kind=Pod".to_string());
    assert_ne!(first_hash, checkpoint_configuration_hash(&second));
}

#[tokio::test]
async fn source_new_validates_config_and_normalizes_namespaces() {
    let client_config = ClientConfig::new("http://127.0.0.1:8080".parse().unwrap());
    let client = Client::try_from(client_config).unwrap();

    let source = KubernetesEventsSource::new(
        client.clone(),
        &KubernetesEventsConfig {
            namespaces: vec!["b".to_string(), "a".to_string(), "a".to_string()],
            watch_timeout_seconds: config::MAX_WATCH_TIMEOUT_SECS,
            ..KubernetesEventsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(source.namespaces, ["a", "b"]);

    let zero_retention = KubernetesEventsSource::new(
        client.clone(),
        &KubernetesEventsConfig {
            deduplication: KubernetesEventsDeduplicationConfig {
                retention_seconds: 0,
                ..Default::default()
            },
            ..KubernetesEventsConfig::default()
        },
    );
    assert!(matches!(
        zero_retention,
        Err(error) if error.to_string() == "deduplication.retention_seconds must be greater than 0"
    ));

    let expected_timeout_err = format!(
        "watch_timeout_seconds must be between 1 and {}",
        config::MAX_WATCH_TIMEOUT_SECS
    );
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
            Err(error) if error.to_string() == expected_timeout_err
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn send_event_with_leadership_fences_at_and_past_renew_deadline() {
    let coordinator = failing_lease_coordinator(
        Duration::from_secs(4),
        Duration::from_secs(5),
        Duration::from_secs(6),
    );
    let checkpoints = ResourceVersionCheckpoints::new("config".to_string());
    let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

    // Pending send under backpressure is fenced at renew_deadline.
    let (mut out, _rx) = SourceSender::new_test_sender_with_options(1, None);
    out.send_event(Event::from(LogEvent::default()))
        .await
        .unwrap();
    let started_at = Instant::now();
    let mut renewer = LeadershipRenewer::new(&coordinator, started_at);
    let end = send_event(
        &mut out,
        Event::from(LogEvent::default()),
        &mut shutdown,
        Some((&mut renewer, &checkpoints)),
    )
    .await
    .unwrap();
    assert!(matches!(
        end,
        Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
    ));
    assert_eq!(started_at.elapsed(), Duration::from_secs(5));

    // Ready send past renew_deadline refuses to enqueue the event.
    let (mut out, mut rx) = SourceSender::new_test();
    let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());
    tokio::time::advance(Duration::from_secs(6)).await;
    let end = send_event(
        &mut out,
        Event::from(LogEvent::default()),
        &mut shutdown,
        Some((&mut renewer, &checkpoints)),
    )
    .await
    .unwrap();
    assert!(matches!(
        end,
        Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
    ));
    assert!(futures::FutureExt::now_or_never(rx.next()).is_none());
}

#[tokio::test(start_paused = true)]
async fn run_leadership_epoch_fences_watch_at_renew_deadline_before_next_tick() {
    let watch_requests = Arc::new(AtomicUsize::new(0));
    let service = {
        let watch_requests = Arc::clone(&watch_requests);
        service_fn(move |request: Request<kube::client::Body>| {
            let watch_requests = Arc::clone(&watch_requests);
            async move {
                if request.uri().path().contains("/leases/") {
                    return Ok::<_, std::io::Error>(mock_status_response());
                }
                let uri = request.uri().to_string();
                assert!(uri.contains("watch=true") && uri.contains("resourceVersion=40"));
                watch_requests.fetch_add(1, Ordering::SeqCst);
                // Deliver a watch event after renew_deadline (5s) but before the second tick (8s).
                let line = mock_watch_line("MODIFIED", &make_event("uid-late", "41", Utc::now()));
                Ok(mock_stream_response(mock_watch_body(vec![(
                    line,
                    Duration::from_millis(5_500),
                )])))
            }
        })
    };

    let client = Client::new(service, "default");
    let mut source =
        KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default()).unwrap();
    let coordinator = LeaseCoordinator::new(
        client,
        leader_settings(
            Duration::from_secs(6),
            Duration::from_secs(5),
            Duration::from_secs(4),
        ),
    );
    let started_at = Instant::now();
    let acquired = resumed_leadership("40");
    let (mut out, mut rx) = SourceSender::new_test();
    let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    let end = source
        .run_epoch(
            &mut out,
            &mut shutdown,
            LogNamespace::Legacy,
            &mut deduper,
            Some((&coordinator, acquired)),
        )
        .await
        .unwrap();

    assert!(matches!(
        end,
        LeadershipEnd::Lost("renew_deadline_exceeded")
    ));
    assert_eq!(started_at.elapsed(), Duration::from_secs(5));
    assert_eq!(watch_requests.load(Ordering::SeqCst), 1);
    assert!(futures::FutureExt::now_or_never(rx.next()).is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn built_source_counts_events_api_bytes_but_not_lease_bytes() {
    use axum::{body::Body as AxumBody, extract::State, response::Response};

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

    async fn handle(State(api): State<Arc<MockApi>>, request: axum::extract::Request) -> Response {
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
            let body =
                futures::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(line)) })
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
            "apiVersion: v1\nkind: Config\nclusters:\n- name: mock\n  cluster:\n    server: http://{address}\ncontexts:\n- name: mock\n  context:\n    cluster: mock\n    user: mock\ncurrent-context: mock\nusers:\n- name: mock\n  user: {{}}\n"
        ),
    )
    .unwrap();

    let config = KubernetesEventsConfig {
        kube_config_file: Some(kubeconfig),
        leader_election: KubernetesEventsLeaderElectionConfig {
            enabled: true,
            lease: KubernetesEventsLeaseConfig {
                name: Some("events".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            identity: Some("vector-0".to_string()),
            ..Default::default()
        },
        ..KubernetesEventsConfig::default()
    };
    let (tx, mut rx) = SourceSender::new_test();
    let source = tokio::spawn(
        config
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap(),
    );

    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(10), rx.next())
            .await
            .unwrap()
            .unwrap();
    }

    let event_bytes = api.event_bytes.load(Ordering::SeqCst);
    assert!(api.lease_bytes.load(Ordering::SeqCst) > 0);
    assert_eq!(
        counter_sum(controller, "component_received_bytes_total"),
        f64::from(u32::try_from(event_bytes).unwrap()),
    );

    source.abort();
    server.abort();
}

#[tokio::test(start_paused = true)]
async fn run_active_prunes_cached_payloads_while_watch_is_idle_with_bookmarks() {
    let request_count = Arc::new(AtomicUsize::new(0));
    let service = {
        let request_count = Arc::clone(&request_count);
        service_fn(move |_request: Request<kube::client::Body>| {
            let request_number = request_count.fetch_add(1, Ordering::SeqCst);
            let response = if request_number == 0 {
                mock_json_response(
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "10" },
                        "items": [make_event("uid-1", "10", Utc::now())],
                    })
                    .to_string(),
                )
            } else {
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
                mock_stream_response(stream)
            };
            async move { Ok::<_, std::io::Error>(response) }
        })
    };

    let config = KubernetesEventsConfig {
        deduplication: KubernetesEventsDeduplicationConfig {
            retention_seconds: 10,
            previous_event: KubernetesEventsPreviousEvent::Include,
            ..Default::default()
        },
        ..KubernetesEventsConfig::default()
    };
    let mut source = KubernetesEventsSource::new(Client::new(service, "default"), &config).unwrap();
    let mut deduper = Deduper::new(Duration::from_secs(10), NonZeroUsize::MAX);
    let (mut out, mut rx) = SourceSender::new_test();
    let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

    let task = tokio::spawn(async move {
        source
            .run_epoch(
                &mut out,
                &mut shutdown,
                LogNamespace::Legacy,
                &mut deduper,
                None,
            )
            .await
            .unwrap();
        deduper
    });

    assert!(rx.next().await.is_some());
    tokio::time::sleep(Duration::from_secs(15)).await;
    drop(trigger);

    let deduper = task.await.unwrap();
    assert_eq!(deduper.next_expiration(), None);
}

#[tokio::test(start_paused = true)]
async fn slow_renewals_do_not_starve_event_delivery() {
    let service = service_fn(|request: Request<kube::client::Body>| async move {
        if request.uri().path().contains("/leases/") {
            // Each GET/PUT takes 1.5s => 3s renewal (> retry_period=2s).
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            return Ok::<_, std::io::Error>(mock_json_response(mock_lease_body(
                "vector-0", 15, None,
            )));
        }
        let stream = futures::stream::unfold(1u64, |index| async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let line = mock_watch_line(
                "ADDED",
                &make_event(
                    &format!("uid-{index}"),
                    &format!("{}", 40 + index),
                    Utc::now(),
                ),
            );
            Some((
                Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(line))),
                index + 1,
            ))
        });
        Ok(mock_stream_response(stream))
    });

    let client = Client::new(service, "default");
    let mut source =
        KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default()).unwrap();
    let coordinator = LeaseCoordinator::new(
        client,
        leader_settings(
            Duration::from_secs(15),
            Duration::from_secs(10),
            Duration::from_secs(2),
        ),
    );
    let acquired = resumed_leadership("40");
    let (mut out, mut rx) = SourceSender::new_test();
    let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    let epoch = tokio::spawn(async move {
        source
            .run_epoch(
                &mut out,
                &mut shutdown,
                LogNamespace::Legacy,
                &mut deduper,
                Some((&coordinator, acquired)),
            )
            .await
            .unwrap()
    });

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
    vector_lib::metrics::init_test();
    let controller = Controller::get().unwrap();
    controller.reset();

    let (mut out, rx) = SourceSender::new_test();
    drop(rx);
    let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
    assert!(
        send_event(
            &mut out,
            Event::from(LogEvent::default()),
            &mut shutdown,
            None
        )
        .await
        .is_err()
    );
    assert_eq!(
        counter_sum(controller, "component_discarded_events_total"),
        1.0
    );

    controller.reset();
    let coordinator = failing_lease_coordinator(
        Duration::from_secs(4),
        Duration::from_secs(5),
        Duration::from_secs(6),
    );
    let checkpoints = ResourceVersionCheckpoints::new("config".to_string());
    let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());
    assert!(
        send_event(
            &mut out,
            Event::from(LogEvent::default()),
            &mut shutdown,
            Some((&mut renewer, &checkpoints)),
        )
        .await
        .is_err()
    );
    assert_eq!(
        counter_sum(controller, "component_discarded_events_total"),
        1.0
    );
}

#[tokio::test]
#[serial_test::serial]
async fn excluded_events_do_not_increment_discarded_events_total() {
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

    let mut accepted = make_event("uid-ok", "3", Utc::now());
    accepted.type_ = Some("Warning".to_string());
    let processed = source
        .handle_event(
            None,
            checkpoint_watcher::Event::InitApply(accepted.clone()),
            LogNamespace::Legacy,
            &mut deduper,
        )
        .unwrap();
    deduper.commit(processed.1);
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

type RecordedLeasePuts = Arc<Mutex<Vec<Vec<u8>>>>;

fn recording_lease_and_watch_client(
    watch_lines: Vec<(String, Duration)>,
    expected_rv: Option<&'static str>,
) -> (
    Client,
    RecordedLeasePuts,
    tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    let puts = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let (put_tx, put_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = {
        let puts = Arc::clone(&puts);
        service_fn(move |request: Request<kube::client::Body>| {
            let puts = Arc::clone(&puts);
            let put_tx = put_tx.clone();
            let watch_lines = watch_lines.clone();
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
                if let Some(rv) = expected_rv {
                    let uri = request.uri().to_string();
                    assert_eq!(query_param(&uri, "watch").as_deref(), Some("true"));
                    assert_eq!(query_param(&uri, "resourceVersion").as_deref(), Some(rv));
                }
                Ok(mock_stream_response(mock_watch_body(watch_lines)))
            }
        })
    };
    (Client::new(service, "default"), puts, put_rx)
}

#[tokio::test(start_paused = true)]
async fn epoch_persists_checkpoints_and_evicts_deleted_events_from_deduper() {
    let (client, puts, mut put_rx) = recording_lease_and_watch_client(
        vec![
            (
                mock_watch_line("ADDED", &make_event("uid", "41", Utc::now())),
                Duration::from_millis(500),
            ),
            (
                mock_watch_line("DELETED", &make_event("uid", "42", Utc::now())),
                Duration::from_secs(2),
            ),
            (
                mock_watch_line("ADDED", &make_event("uid", "43", Utc::now())),
                Duration::from_secs(2),
            ),
        ],
        Some("40"),
    );
    let mut source =
        KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default()).unwrap();
    let coordinator = LeaseCoordinator::new(
        client,
        leader_settings(
            Duration::from_secs(20),
            Duration::from_secs(10),
            Duration::from_secs(2),
        ),
    );
    let acquired = resumed_leadership("40");
    let (mut out, mut rx) = SourceSender::new_test();
    let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    let epoch = tokio::spawn(async move {
        source
            .run_epoch(
                &mut out,
                &mut shutdown,
                LogNamespace::Legacy,
                &mut deduper,
                Some((&coordinator, acquired)),
            )
            .await
            .unwrap()
    });

    let added = rx.next().await.unwrap();
    assert_eq!(
        added.as_log().value().get(path!("verb")),
        Some(&value!("ADDED"))
    );
    wait_for_lease_write(&mut put_rx, "first renewal after ADDED").await;
    assert_eq!(
        recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
        [Some("41".to_string())]
    );

    // Delete is not emitted, advances checkpoint to 42, and evicts uid from the deduper.
    wait_for_lease_write(&mut put_rx, "second renewal after DELETED").await;
    assert_eq!(
        recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
        [Some("41".to_string()), Some("42".to_string())]
    );

    let readded = rx.next().await.unwrap();
    assert_eq!(
        readded
            .as_log()
            .value()
            .get(path!("event", "metadata", "resourceVersion")),
        Some(&value!("43"))
    );
    assert_eq!(
        readded.as_log().value().get(path!("verb")),
        Some(&value!("ADDED"))
    );

    wait_for_lease_write(&mut put_rx, "third renewal after re-ADDED").await;
    assert_eq!(
        recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
        [
            Some("41".to_string()),
            Some("42".to_string()),
            Some("43".to_string()),
        ]
    );

    drop(trigger);
    assert!(matches!(epoch.await.unwrap(), LeadershipEnd::Shutdown));
}

#[tokio::test(start_paused = true)]
async fn shutdown_releases_the_lease_with_the_latest_checkpoint() {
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
        KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default()).unwrap();
    let coordinator = LeaseCoordinator::new(
        client,
        leader_settings(
            Duration::from_secs(20),
            Duration::from_secs(10),
            Duration::from_secs(2),
        ),
    );
    let acquired = resumed_leadership("40");
    let (mut out, mut rx) = SourceSender::new_test();
    let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    let epoch = tokio::spawn(async move {
        source
            .run_epoch(
                &mut out,
                &mut shutdown,
                LogNamespace::Legacy,
                &mut deduper,
                Some((&coordinator, acquired)),
            )
            .await
            .unwrap()
    });

    rx.next().await.unwrap();
    drop(trigger);
    wait_for_lease_write(&mut put_rx, "the shutdown release").await;
    assert!(matches!(epoch.await.unwrap(), LeadershipEnd::Shutdown));

    let puts = puts.lock().unwrap();
    assert_eq!(puts.len(), 1);
    let lease: serde_json::Value = serde_json::from_slice(&puts[0]).unwrap();
    assert_eq!(lease["spec"]["holderIdentity"], "");
    assert_eq!(
        mock_lease_checkpoint(&puts[0], &checkpoint_stream(None)).as_deref(),
        Some("41")
    );
}

#[tokio::test(start_paused = true)]
async fn blocked_event_is_never_advertised_as_a_checkpoint() {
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
        KubernetesEventsSource::new(client.clone(), &KubernetesEventsConfig::default()).unwrap();
    let coordinator = LeaseCoordinator::new(
        client,
        leader_settings(
            Duration::from_secs(20),
            Duration::from_secs(10),
            Duration::from_secs(3),
        ),
    );
    let acquired = resumed_leadership("40");
    let (mut out, _rx) = SourceSender::new_test_sender_with_options(1, None);
    out.send_event(Event::from(LogEvent::default()))
        .await
        .unwrap();
    let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
    let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

    let end = source
        .run_epoch(
            &mut out,
            &mut shutdown,
            LogNamespace::Legacy,
            &mut deduper,
            Some((&coordinator, acquired)),
        )
        .await
        .unwrap();
    assert!(matches!(
        end,
        LeadershipEnd::Lost("renew_deadline_exceeded")
    ));
    assert_eq!(
        recorded_lease_checkpoints(&puts, &checkpoint_stream(None)),
        [Some("40".to_string())]
    );
}

#[tokio::test(start_paused = true)]
async fn each_namespace_stream_resumes_from_its_own_checkpoint() {
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let service = {
        let requests = Arc::clone(&requests);
        service_fn(move |request: Request<kube::client::Body>| {
            let requests = Arc::clone(&requests);
            async move {
                let uri = request.uri().to_string();
                requests.lock().unwrap().push(uri.clone());
                let rv = query_param(&uri, "resourceVersion").unwrap_or_default();
                Ok::<_, std::io::Error>(mock_stream_response(mock_watch_body(vec![(
                    mock_watch_line("MODIFIED", &make_event("uid", &rv, Utc::now())),
                    Duration::ZERO,
                )])))
            }
        })
    };

    let source = KubernetesEventsSource::new(
        Client::new(service, "default"),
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
        assert!(streams.next().await.is_some());
    }

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for (namespace, resource_version) in [("a", "40"), ("b", "70")] {
        let uri = requests
            .iter()
            .find(|uri| uri.contains(&format!("/namespaces/{namespace}/events")))
            .unwrap();
        assert_eq!(query_param(uri, "watch").as_deref(), Some("true"));
        assert_eq!(
            query_param(uri, "resourceVersion").as_deref(),
            Some(resource_version)
        );
    }
}

struct MockTakeoverApi {
    last_lease: Arc<Mutex<Option<Vec<u8>>>>,
    takeover: Arc<AtomicBool>,
    watched: Arc<Mutex<Vec<String>>>,
    put_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
}

fn mock_takeover_client() -> (Client, MockTakeoverApi) {
    let last_lease = Arc::new(Mutex::new(None::<Vec<u8>>));
    let takeover = Arc::new(AtomicBool::new(false));
    let watch_requests = Arc::new(AtomicUsize::new(0));
    let watched = Arc::new(Mutex::new(Vec::<String>::new()));
    let (put_tx, put_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = {
        let last_lease = Arc::clone(&last_lease);
        let takeover = Arc::clone(&takeover);
        let watched = Arc::clone(&watched);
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
                            .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
                            .and_then(|l| l["metadata"].get("annotations").cloned());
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
                    let lines = if watch_requests.fetch_add(1, Ordering::SeqCst) == 0 {
                        Vec::new()
                    } else {
                        vec![
                            (
                                mock_watch_line("MODIFIED", &make_event("uid", "41", Utc::now())),
                                Duration::ZERO,
                            ),
                            (
                                mock_watch_line("MODIFIED", &make_event("uid", "42", Utc::now())),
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
    (
        Client::new(service, "default"),
        MockTakeoverApi {
            last_lease,
            takeover,
            watched,
            put_rx,
        },
    )
}

#[tokio::test(start_paused = true)]
async fn lost_leadership_invalidates_previous_payloads_without_replaying() {
    let (client, mut api) = mock_takeover_client();
    let mut source = KubernetesEventsSource::new(
        client,
        &KubernetesEventsConfig {
            deduplication: KubernetesEventsDeduplicationConfig {
                previous_event: KubernetesEventsPreviousEvent::Include,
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
        .unwrap()
        .unwrap();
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

    let checkpoint = loop {
        wait_for_lease_write(&mut api.put_rx, "a lease write").await;
        let lease = api.last_lease.lock().unwrap().clone().unwrap();
        if let Some(checkpoint) = mock_lease_checkpoint(&lease, &checkpoint_stream(None)) {
            break checkpoint;
        }
    };
    assert_eq!(checkpoint, "41");
    api.takeover.store(true, Ordering::SeqCst);

    let second = tokio::time::timeout(Duration::from_secs(120), rx.next())
        .await
        .unwrap()
        .unwrap();
    let second_log = second.as_log();
    assert_eq!(
        second_log
            .value()
            .get(path!("event", "metadata", "resourceVersion")),
        Some(&value!("42")),
    );
    assert_eq!(
        second_log.value().get(path!("verb")),
        Some(&value!("UPDATED"))
    );
    assert!(second_log.value().get(path!("old_event")).is_none());

    drop(trigger);
    assert!(runner.await.unwrap().is_ok());

    let watched = api.watched.lock().unwrap();
    let lists = watched
        .iter()
        .filter(|uri| !uri.contains("watch=true"))
        .count();
    assert_eq!(lists, 1);
}
