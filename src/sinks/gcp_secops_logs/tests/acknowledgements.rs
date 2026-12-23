//! One input batch split into requests that finish independently.

use std::{collections::BTreeMap, time::Duration};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use indoc::formatdoc;
use tokio::time::timeout;
use vector_lib::{
    event::{BatchNotifier, BatchStatus, BatchStatusReceiver, Event, EventFinalizer},
    sink::VectorSink,
};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate, matchers::method};

use super::{CUSTOMER_ID, log_event_at};
use crate::{
    config::{ProxyConfig, ValidatedSink},
    gcp::GcpAuthenticator,
    http::HttpClient,
    sinks::gcp_secops_logs::{
        config::SecOpsLogsConfig, request_builder::SecOpsLogsRequestBuilder, service::RetryFloors,
    },
};

// Two padded events fit in one request, three do not.
const MAX_REQUEST_BYTES: usize = 3_500;
const B_DELAY: Duration = Duration::from_secs(2);

const A: &[&str] = &["event-1", "event-2"];
const B: &[&str] = &["event-3", "event-4"];

fn sink(server: &MockServer, codec: &str) -> VectorSink {
    sink_with_options(server, codec, "AZURE_AD", "")
}

fn sink_with_log_type(server: &MockServer, codec: &str, log_type: &str) -> VectorSink {
    sink_with_options(server, codec, log_type, "")
}

fn sink_with_options(
    server: &MockServer,
    codec: &str,
    log_type: &str,
    extra_request_yaml: &str,
) -> VectorSink {
    let config: SecOpsLogsConfig = serde_yaml::from_str(&formatdoc! {"
        customer_id: {CUSTOMER_ID}
        project_id: p
        location: us
        endpoint: {endpoint}
        log_type: \"{log_type}\"
        encoding:
          codec: {codec}
        request:
          retry_initial_backoff_secs: 1
          retry_jitter_mode: None
        {extra_request_yaml}",
        endpoint = server.uri(),
    })
    .unwrap();
    let validated = config.validate().unwrap();
    let mut request_builder =
        SecOpsLogsRequestBuilder::new(&config, validated.instance_url.clone()).unwrap();
    request_builder.max_request_bytes = MAX_REQUEST_BYTES;
    let client = HttpClient::new(None.into(), &ProxyConfig::default()).unwrap();
    let short = Duration::from_millis(10);
    let floors = RetryFloors::new(short, short, short);
    config.build_sink(
        &validated,
        request_builder,
        client,
        GcpAuthenticator::None,
        Some(floors),
    )
}

struct Statuses {
    events: Vec<BatchStatusReceiver>,
    shared: BatchStatusReceiver,
}

/// Four events, each with its own notifier and all with one shared notifier.
fn events(host: impl Fn(usize) -> bool) -> (Vec<Event>, Statuses) {
    let (shared, shared_status) = BatchNotifier::new_with_receiver();
    let mut events = Vec::new();
    let mut statuses = Vec::new();
    for i in 1..=4 {
        let (batch, status) = BatchNotifier::new_with_receiver();
        let message = format!("event-{i} {}", "x".repeat(1_000));
        let mut log = log_event_at(&message, Some(chrono::Utc::now())).with_batch_notifier(&batch);
        log.add_finalizer(EventFinalizer::new(shared.clone()));
        if host(i) {
            log.insert(vrl::event_path!("host"), "h");
        }
        events.push(log.into());
        statuses.push(status);
    }
    let statuses = Statuses {
        events: statuses,
        shared: shared_status,
    };
    (events, statuses)
}

/// Matches a request by the event IDs found in its decoded `data` fields.
struct HasEvents(&'static [&'static str]);

impl Match for HasEvents {
    fn matches(&self, request: &Request) -> bool {
        event_ids(&request.body) == self.0
    }
}

fn event_ids(body: &[u8]) -> Vec<String> {
    let body: serde_json::Value = serde_json::from_slice(body).unwrap();
    body["inlineSource"]["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|log| {
            let data = BASE64_STANDARD
                .decode(log["data"].as_str().unwrap())
                .unwrap();
            let data = String::from_utf8(data).unwrap();
            (1..=4)
                .map(|i| format!("event-{i}"))
                .find(|id| data.contains(&format!("{id} ")))
                .unwrap()
        })
        .collect()
}

async fn mount(server: &MockServer, events: &'static [&'static str], status: u16) {
    Mock::given(method("POST"))
        .and(HasEvents(events))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

async fn mount_delayed_unavailable(server: &MockServer, events: &'static [&'static str]) {
    Mock::given(method("POST"))
        .and(HasEvents(events))
        .respond_with(ResponseTemplate::new(503).set_delay(B_DELAY))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(server)
        .await;
}

/// The bodies the server received, grouped by the event IDs they hold.
async fn received(server: &MockServer) -> BTreeMap<Vec<String>, Vec<Vec<u8>>> {
    let mut received: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for request in server.received_requests().await.unwrap() {
        received
            .entry(event_ids(&request.body))
            .or_default()
            .push(request.body);
    }
    received
}

fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(ToString::to_string).collect()
}

fn assert_identical_attempts(bodies: &[Vec<u8>], attempts: usize) {
    assert_eq!(bodies.len(), attempts);
    assert!(bodies.iter().all(|body| body == &bodies[0]));
}

async fn assert_pending_while_b_retries(statuses: &mut Statuses) {
    for status in &mut statuses.events[..2] {
        let status = timeout(B_DELAY / 2, status)
            .await
            .expect("A is delivered first");
        assert_eq!(status, BatchStatus::Delivered);
    }
    for status in &mut statuses.events[2..] {
        assert!(status.try_recv().is_err(), "B is still pending");
    }
    assert!(
        statuses.shared.try_recv().is_err(),
        "the shared batch is still pending"
    );
}

async fn final_statuses(statuses: Statuses) -> (Vec<BatchStatus>, BatchStatus) {
    let mut events = Vec::new();
    for status in statuses.events.into_iter().skip(2) {
        events.push(status.await);
    }
    (events, statuses.shared.await)
}

#[tokio::test]
async fn sibling_retry_does_not_hold_back_or_deliver_early() {
    let server = MockServer::start().await;
    mount(&server, A, 200).await;
    mount_delayed_unavailable(&server, B).await;
    mount(&server, B, 200).await;
    let (events, mut statuses) = events(|_| true);

    let run = tokio::spawn(sink(&server, "text").run_events(events));
    assert_pending_while_b_retries(&mut statuses).await;
    run.await.unwrap().unwrap();

    let (b_statuses, shared) = final_statuses(statuses).await;
    assert_eq!(b_statuses, [BatchStatus::Delivered; 2]);
    assert_eq!(shared, BatchStatus::Delivered);
    let received = received(&server).await;
    assert_eq!(
        received.keys().cloned().collect::<Vec<_>>(),
        [ids(A), ids(B)]
    );
    assert_identical_attempts(&received[&ids(A)], 1);
    assert_identical_attempts(&received[&ids(B)], 2);
}

#[tokio::test]
async fn permanent_sibling_failure_rejects_only_its_events() {
    let server = MockServer::start().await;
    mount(&server, A, 200).await;
    mount_delayed_unavailable(&server, B).await;
    mount(&server, B, 400).await;
    let (events, mut statuses) = events(|_| true);

    let run = tokio::spawn(sink(&server, "text").run_events(events));
    assert_pending_while_b_retries(&mut statuses).await;
    run.await.unwrap().unwrap();

    let (b_statuses, shared) = final_statuses(statuses).await;
    assert_eq!(b_statuses, [BatchStatus::Rejected; 2]);
    assert_eq!(shared, BatchStatus::Rejected);
    let received = received(&server).await;
    assert_identical_attempts(&received[&ids(A)], 1);
    assert_identical_attempts(&received[&ids(B)], 2);
}

#[tokio::test]
async fn transient_sibling_exhaustion_errors_only_its_events() {
    let server = MockServer::start().await;
    mount(&server, A, 200).await;
    mount_delayed_unavailable(&server, B).await;
    mount(&server, B, 503).await;
    let (events, mut statuses) = events(|_| true);

    let run = tokio::spawn(
        sink_with_options(&server, "text", "AZURE_AD", "  retry_attempts: 1\n").run_events(events),
    );
    assert_pending_while_b_retries(&mut statuses).await;
    run.await.unwrap().unwrap();

    let (b_statuses, shared) = final_statuses(statuses).await;
    assert_eq!(b_statuses, [BatchStatus::Errored; 2]);
    assert_eq!(shared, BatchStatus::Errored);
    let received = received(&server).await;
    assert_identical_attempts(&received[&ids(A)], 1);
    assert_identical_attempts(&received[&ids(B)], 2);
}

#[tokio::test]
async fn locally_rejected_event_rejects_only_itself() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    // GELF needs `host`, so event 2 fails to encode.
    let (events, statuses) = events(|i| i != 2);

    sink(&server, "gelf").run_events(events).await.unwrap();

    let mut event_statuses = Vec::new();
    for status in statuses.events {
        event_statuses.push(status.await);
    }
    assert_eq!(
        event_statuses,
        [
            BatchStatus::Delivered,
            BatchStatus::Rejected,
            BatchStatus::Delivered,
            BatchStatus::Delivered
        ]
    );
    assert_eq!(statuses.shared.await, BatchStatus::Rejected);
    let received = received(&server).await;
    assert_eq!(
        received.keys().cloned().collect::<Vec<_>>(),
        [ids(&["event-1", "event-3"]), ids(&["event-4"])]
    );
}

#[tokio::test]
async fn unrenderable_log_type_rejects_the_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let (events, statuses) = events(|_| true);

    sink_with_log_type(&server, "text", "{{ missing }}")
        .run_events(events)
        .await
        .unwrap();

    for status in statuses.events {
        assert_eq!(status.await, BatchStatus::Rejected);
    }
    assert_eq!(statuses.shared.await, BatchStatus::Rejected);
    assert!(server.received_requests().await.unwrap().is_empty());
}
