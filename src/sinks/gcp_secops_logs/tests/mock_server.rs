//! Requests through the built sink against a mock Chronicle API server.

use std::{collections::HashSet, io::Write as _, time::Duration};

use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE, Engine as _};
use chrono::Utc;
use indoc::formatdoc;
use tempfile::NamedTempFile;
use vector_lib::{
    event::{BatchNotifier, BatchStatus, BatchStatusReceiver, Event},
    sink::VectorSink,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use super::{CUSTOMER_ID, gunzip, log_event_at};
use crate::{
    config::{ProxyConfig, SinkConfig, SinkContext, ValidatedSink},
    gcp::GcpAuthenticator,
    http::HttpClient,
    sinks::{
        Healthcheck,
        gcp_secops_logs::{
            config::SecOpsLogsConfig, request_builder::SecOpsLogsRequestBuilder,
            service::RetryFloors,
        },
    },
};

fn instance_path() -> String {
    format!("/v1/projects/p/locations/us/instances/{CUSTOMER_ID}")
}

fn import_path() -> String {
    format!("{}/logTypes/AZURE_AD/logs:import", instance_path())
}

fn config(server: &MockServer, extra_yaml: &str) -> SecOpsLogsConfig {
    serde_yaml::from_str(&formatdoc! {"
        customer_id: {CUSTOMER_ID}
        project_id: p
        location: us
        endpoint: {endpoint}
        log_type: AZURE_AD
        encoding:
          codec: text
        request:
          retry_initial_backoff_secs: 1
          retry_jitter_mode: None
        {extra_yaml}",
        endpoint = server.uri(),
    })
    .unwrap()
}

/// The sink without credentials and with short retry floors.
fn sink(server: &MockServer, extra_yaml: &str) -> VectorSink {
    let config = config(server, extra_yaml);
    let validated = config.validate().unwrap();
    let request_builder =
        SecOpsLogsRequestBuilder::new(&config, validated.instance_url.clone()).unwrap();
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

async fn build(config: &SecOpsLogsConfig) -> (VectorSink, Healthcheck) {
    SinkConfig::build(config, SinkContext::default())
        .await
        .unwrap()
}

fn events(messages: impl IntoIterator<Item = String>) -> (Vec<Event>, BatchStatusReceiver) {
    let (batch, status) = BatchNotifier::new_with_receiver();
    let events = messages
        .into_iter()
        .map(|message| {
            log_event_at(&message, Some(Utc::now()))
                .with_batch_notifier(&batch)
                .into()
        })
        .collect();
    (events, status)
}

async fn send(sink: VectorSink, messages: impl IntoIterator<Item = String>) -> BatchStatus {
    let (events, status) = events(messages);
    sink.run_events(events).await.unwrap();
    status.await
}

fn numbered(count: usize) -> Vec<String> {
    (0..count).map(|i| format!("message-{i}")).collect()
}

async fn mount_import(server: &MockServer, first: u16, then: u16) {
    Mock::given(method("POST"))
        .and(path(import_path()))
        .respond_with(ResponseTemplate::new(first))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(import_path()))
        .respond_with(ResponseTemplate::new(then))
        .mount(server)
        .await;
}

async fn received_bodies(server: &MockServer) -> Vec<Vec<u8>> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|request| request.body)
        .collect()
}

fn decoded_messages(body: &[u8]) -> Vec<String> {
    let body: serde_json::Value = serde_json::from_slice(body).unwrap();
    body["inlineSource"]["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|log| {
            let data = BASE64_STANDARD
                .decode(log["data"].as_str().unwrap())
                .unwrap();
            String::from_utf8(data).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn full_batch_is_delivered_to_the_import_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(import_path()))
        .and(header("content-type", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let (sink, _) = build(&config(&server, "skip_authentication: true\n")).await;

    let status = send(sink, numbered(10)).await;

    assert_eq!(status, BatchStatus::Delivered);
    let bodies = received_bodies(&server).await;
    assert_eq!(decoded_messages(&bodies[0]), numbered(10));
    let body: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
    for log in body["inlineSource"]["logs"].as_array().unwrap() {
        assert!(log["logEntryTime"].is_string() && log["collectionTime"].is_string());
    }
}

fn key_file(server: &MockServer) -> NamedTempFile {
    let base_url = server.uri();
    let private_key = openssl::rsa::Rsa::generate(2048)
        .unwrap()
        .private_key_to_pem()
        .unwrap();
    let creds = serde_json::json!({
        "type": "service_account",
        "project_id": "p",
        "private_key_id": "1",
        "private_key": String::from_utf8(private_key).unwrap(),
        "client_email": "test@test.com",
        "client_id": "1",
        "auth_uri": format!("{base_url}/o/oauth2/auth"),
        "token_uri": format!("{base_url}/token"),
        "auth_provider_x509_cert_url": format!("{base_url}/oauth2/v1/certs"),
        "client_x509_cert_url": "https://example.com"
    });
    let mut file = NamedTempFile::new().unwrap();
    write!(file, "{creds}").unwrap();
    file
}

fn jwt_claims(token_request_body: &[u8]) -> serde_json::Value {
    let assertion = url::form_urlencoded::parse(token_request_body)
        .find(|(name, _)| name == "assertion")
        .unwrap()
        .1;
    let claims = assertion.split('.').nth(1).unwrap();
    serde_json::from_slice(&BASE64_URL_SAFE.decode(claims).unwrap()).unwrap()
}

#[tokio::test]
async fn key_file_token_has_the_cloud_platform_scope() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "test-token",
            "token_type": "Bearer",
            "expires_in": 3600
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(import_path()))
        .and(header("authorization", "Bearer test-token"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let key = key_file(&server);
    let credentials_path = key.path().to_str().unwrap().replace('\\', "/");
    let extra_yaml = format!("credentials_path: \"{credentials_path}\"\n");
    let (sink, _) = build(&config(&server, &extra_yaml)).await;

    assert_eq!(send(sink, numbered(1)).await, BatchStatus::Delivered);

    let requests = server.received_requests().await.unwrap();
    let token_request = requests
        .iter()
        .find(|request| request.url.path() == "/token")
        .unwrap();
    assert_eq!(
        jwt_claims(&token_request.body)["scope"],
        "https://www.googleapis.com/auth/cloud-platform"
    );
}

#[tokio::test]
async fn service_unavailable_is_retried_then_delivered() {
    let server = MockServer::start().await;
    mount_import(&server, 503, 200).await;

    assert_eq!(
        send(sink(&server, ""), numbered(3)).await,
        BatchStatus::Delivered
    );
    assert_eq!(received_bodies(&server).await.len(), 2);
}

#[tokio::test]
async fn too_many_requests_is_retried_then_delivered() {
    let server = MockServer::start().await;
    mount_import(&server, 429, 200).await;

    assert_eq!(
        send(sink(&server, ""), numbered(3)).await,
        BatchStatus::Delivered
    );
    assert_eq!(received_bodies(&server).await.len(), 2);
}

#[tokio::test]
async fn bad_request_is_rejected_without_retry() {
    let server = MockServer::start().await;
    mount_import(&server, 400, 200).await;

    assert_eq!(
        send(sink(&server, ""), numbered(3)).await,
        BatchStatus::Rejected
    );
    assert_eq!(received_bodies(&server).await.len(), 1);
}

#[tokio::test]
async fn retry_exhaustion_on_transient_status_reports_errored() {
    for status in [503, 429] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(import_path()))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;

        let sink = sink(&server, "  retry_attempts: 1\n");
        assert_eq!(
            send(sink, numbered(3)).await,
            BatchStatus::Errored,
            "status {status}"
        );
        assert_eq!(received_bodies(&server).await.len(), 2, "status {status}");
    }
}

#[tokio::test]
async fn retry_exhaustion_on_timeout_reports_errored() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(import_path()))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;

    let sink = sink(&server, "  retry_attempts: 0\n  timeout_secs: 1\n");
    assert_eq!(send(sink, numbered(1)).await, BatchStatus::Errored);
}

#[tokio::test]
async fn batch_over_four_megabytes_is_split() {
    let server = MockServer::start().await;
    mount_import(&server, 200, 200).await;
    // About 3.5 MB in memory, so one batch, but about 4.7 MB once base64-encoded.
    let messages: Vec<String> = (0..35)
        .map(|i| format!("{i:02} {}", "x".repeat(100_000)))
        .collect();

    let sink = sink(&server, "batch:\n  max_bytes: 4000000\n");
    let status = send(sink, messages.clone()).await;

    assert_eq!(status, BatchStatus::Delivered);
    let bodies = received_bodies(&server).await;
    assert!(bodies.len() >= 2, "{} requests", bodies.len());
    let mut seen = HashSet::new();
    for body in &bodies {
        assert!(body.len() <= 4_000_000, "{} bytes", body.len());
        for message in decoded_messages(body) {
            assert!(seen.insert(message), "a message was sent twice");
        }
    }
    assert_eq!(seen, messages.into_iter().collect::<HashSet<_>>());
}

#[tokio::test]
async fn gzip_body_decompresses_to_the_json_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(import_path()))
        .and(header("content-encoding", "gzip"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let status = send(sink(&server, "compression: gzip\n"), numbered(3)).await;

    assert_eq!(status, BatchStatus::Delivered);
    let bodies = received_bodies(&server).await;
    assert_eq!(decoded_messages(&gunzip(&bodies[0])), numbered(3));
}

async fn healthcheck_with_status(status: u16) -> crate::Result<()> {
    healthcheck_with_response(ResponseTemplate::new(status)).await
}

/// Runs the built healthcheck against a mock that answers `instances.get` with `response`.
async fn healthcheck_with_response(response: ResponseTemplate) -> crate::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(instance_path()))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;
    let (_, healthcheck) = build(&config(&server, "skip_authentication: true\n")).await;
    healthcheck.await
}

/// A Google error body with the shape the live API returns.
fn google_error(
    status: u16,
    message: &str,
    reason: &str,
    permission: Option<&str>,
) -> ResponseTemplate {
    let mut metadata = serde_json::Map::new();
    if let Some(permission) = permission {
        metadata.insert("permission".to_string(), permission.into());
    }
    ResponseTemplate::new(status).set_body_json(serde_json::json!({
        "error": {
            "code": status,
            "message": message,
            "status": "PERMISSION_DENIED",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": reason,
                "domain": "chronicle.googleapis.com",
                "metadata": metadata
            }]
        }
    }))
}

#[tokio::test]
async fn healthcheck_reads_the_instance() {
    healthcheck_with_status(200).await.unwrap();
}

#[tokio::test]
async fn healthcheck_explains_errors() {
    for (status, expected) in [
        (
            400,
            "Invalid request (400); check project_id, location and customer_id",
        ),
        (401, "Credentials rejected (401)"),
        (403, "`healthcheck.enabled = false`"),
        (404, "check project_id, location, customer_id and endpoint"),
        (500, "Unexpected status: 500"),
    ] {
        let error = healthcheck_with_status(status)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{status}: {error}");
    }
}

// The texts are what the live API returned for these mistakes on 2026-11-24.
#[tokio::test]
async fn healthcheck_shows_google_message_for_a_wrong_instance() {
    let response = ResponseTemplate::new(400).set_body_json(serde_json::json!({
        "error": {
            "code": 400,
            "message": "instance/00000000-0000-4000-8000-000000000000 is invalid",
            "status": "INVALID_ARGUMENT"
        }
    }));
    let error = healthcheck_with_response(response)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with(
            "Invalid request (400): instance/00000000-0000-4000-8000-000000000000 is invalid;"
        ),
        "{error}"
    );
}

#[tokio::test]
async fn healthcheck_fails_on_any_403() {
    for response in [
        google_error(
            403,
            "Permission 'chronicle.instances.get' denied on resource (or it may not exist).",
            "IAM_PERMISSION_DENIED",
            Some("chronicle.instances.get"),
        ),
        google_error(
            403,
            "Permission 'chronicle.logTypes.list' denied on resource (or it may not exist).",
            "IAM_PERMISSION_DENIED",
            Some("chronicle.logTypes.list"),
        ),
        google_error(
            403,
            "Permission denied on resource project wrong-project.",
            "CONSUMER_INVALID",
            None,
        ),
        ResponseTemplate::new(403).set_body_string("Forbidden"),
    ] {
        let error = healthcheck_with_response(response)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("Permission denied (403)"), "{error}");
    }
}

#[tokio::test]
async fn loopback_http_requests_bypass_the_proxy() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(instance_path()))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    mount_import(&server, 200, 200).await;
    // Nothing listens here, so a request through the proxy fails.
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let proxy_url = format!("http://127.0.0.1:{closed_port}");
    let cx = SinkContext {
        proxy: ProxyConfig {
            http: Some(proxy_url.clone()),
            https: Some(proxy_url),
            ..ProxyConfig::default()
        },
        ..SinkContext::default()
    };
    let (sink, healthcheck) =
        SinkConfig::build(&config(&server, "skip_authentication: true\n"), cx)
            .await
            .unwrap();

    healthcheck.await.unwrap();
    assert_eq!(send(sink, numbered(2)).await, BatchStatus::Delivered);
}
