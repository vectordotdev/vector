use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::stream;
use prost::Message as _;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::{sleep, timeout},
};
use vector_lib::{
    codecs::decoding::format::{Deserializer as _, OtlpDeserializer},
    config::LogNamespace,
    event::{Event, Metric, MetricKind, MetricValue},
    opentelemetry::proto::{
        collector::logs::v1::ExportLogsServiceRequest,
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
        resource::v1::Resource,
    },
};

use super::OpenTelemetryConfig;
use crate::{
    config::{SinkConfig as _, SinkContext},
    sinks::{Healthcheck, VectorSink},
    test_util::{
        components::{HTTP_SINK_TAGS, run_and_assert_sink_compliance},
        wait_for_tcp,
    },
};

/// Root CA that anchors the Collector's `localhost` certificate chain. The runner mounts
/// the repository at its working directory.
const TEST_CA_FILE: &str = "tests/data/ca/certs/ca.cert.pem";
const UNTRUSTED_CA_FILE: &str = "tests/integration/http-client/data/certs/invalid-ca-cert.pem";

/// Capture volume the Collector writes what it decoded into. `prepare-output` clears it
/// when the environment starts. The runner mounts the same volume at `/capture`, so this
/// path must match the `file` exporter paths in `tests/integration/opentelemetry/data/config.yaml`.
const COLLECTOR_OUTPUT_DIR: &str = "/capture/opentelemetry-sink";

/// How long the proxy refuses connections, standing in for a Collector restart.
const OUTAGE: Duration = Duration::from_secs(25);

fn sink_grpc_address() -> String {
    std::env::var("OTEL_GRPC_SINK_ADDRESS")
        .unwrap_or_else(|_| "opentelemetry-collector:4317".to_owned())
}

fn sink_grpc_tls_address() -> String {
    std::env::var("OTEL_GRPC_SINK_TLS_ADDRESS")
        .unwrap_or_else(|_| "opentelemetry-collector:4319".to_owned())
}

/// Reads what the Collector decoded. A missing file only means that nothing arrived yet.
fn collector_output(signal: &str) -> String {
    let path = format!("{COLLECTOR_OUTPUT_DIR}/collector-{signal}.log");
    match fs::read_to_string(&path) {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => panic!("failed to read {path}: {error}"),
    }
}

/// Waits for the Collector to decode records that satisfy `received`.
async fn wait_for_output(signal: &str, received: impl Fn(&str) -> bool) -> String {
    timeout(Duration::from_secs(30), async {
        loop {
            let output = collector_output(signal);
            if received(&output) {
                return output;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the Collector did not decode the expected records in time")
}

/// Unique value that only this test run sends, so parallel tests can share the Collector.
fn unique_marker() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the system clock is before the Unix epoch")
        .subsec_nanos();
    format!("otlp-grpc-{}-{sequence}-{nanos}", std::process::id())
}

async fn build_sink(config: &str) -> (VectorSink, Healthcheck) {
    let config: OpenTelemetryConfig =
        toml::from_str(config).expect("failed to parse the sink config");
    config
        .build(SinkContext::default())
        .await
        .expect("failed to build the sink")
}

fn otlp_log_event_with_collector(address: &str) -> Event {
    let mut event = otlp_log_event();
    if let Event::Log(ref mut log) = event {
        log.insert(vrl::event_path!("collector"), address.to_owned());
    }
    event
}

fn otlp_log_event() -> Event {
    otlp_log_event_with_body("integration test log message")
}

fn otlp_log_event_with_body(body: &str) -> Event {
    let req = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![],
                dropped_attributes_count: 0,
            }),
            scope_logs: vec![ScopeLogs {
                scope: None,
                log_records: vec![LogRecord {
                    severity_text: "INFO".to_string(),
                    body: Some(vector_lib::opentelemetry::proto::common::v1::AnyValue {
                        value: Some(
                            vector_lib::opentelemetry::proto::common::v1::any_value::Value::StringValue(
                                body.to_string(),
                            ),
                        ),
                    }),
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };

    let bytes = bytes::Bytes::from(req.encode_to_vec());
    let mut events = OtlpDeserializer::default()
        .parse(bytes, LogNamespace::Legacy)
        .expect("failed to deserialize OTLP log event");
    events.remove(0)
}

/// A TCP proxy in front of the Collector.
///
/// The test runner image has no Docker CLI, so the test cannot stop the Collector container.
/// Dropping the listener instead makes the sink see connection refused, which is the same
/// failure mode as a stopped Collector. The proxy also counts the bytes the sink puts on the
/// wire.
struct CollectorProxy {
    port: u16,
    commands: mpsc::UnboundedSender<bool>,
    client_bytes: Arc<AtomicU64>,
}

impl CollectorProxy {
    async fn start(target: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind the proxy listener");
        let port = listener
            .local_addr()
            .expect("the proxy listener has no local address")
            .port();
        let client_bytes = Arc::new(AtomicU64::new(0));
        let (commands, mut command_stream) = mpsc::unbounded_channel();
        let counter = Arc::clone(&client_bytes);

        tokio::spawn(async move {
            let mut listener = Some(listener);
            let mut forwards: Vec<tokio::task::JoinHandle<()>> = Vec::new();
            loop {
                let Some(active) = listener.as_ref() else {
                    match command_stream.recv().await {
                        Some(true) => {
                            listener = Some(
                                TcpListener::bind(("127.0.0.1", port))
                                    .await
                                    .expect("failed to rebind the proxy listener"),
                            );
                        }
                        Some(false) => {}
                        None => return,
                    }
                    continue;
                };

                tokio::select! {
                    accepted = active.accept() => {
                        if let Ok((inbound, _)) = accepted {
                            forwards.retain(|forward| !forward.is_finished());
                            let target = target.clone();
                            let counter = Arc::clone(&counter);
                            forwards.push(tokio::spawn(forward(inbound, target, counter)));
                        }
                    }
                    command = command_stream.recv() => {
                        match command {
                            Some(true) => {}
                            Some(false) => {
                                listener = None;
                                // Dropping the listener only refuses new connections. Close the
                                // established ones too, so the sink sees a stopped Collector
                                // instead of reusing a live connection through the outage.
                                for forward in forwards.drain(..) {
                                    forward.abort();
                                }
                            }
                            None => return,
                        }
                    }
                }
            }
        });

        Self {
            port,
            commands,
            client_bytes,
        }
    }

    fn set_up(&self, up: bool) {
        self.commands.send(up).ok();
    }

    fn client_bytes(&self) -> u64 {
        self.client_bytes.load(Ordering::Relaxed)
    }

    async fn wait_until_down(&self) {
        timeout(Duration::from_secs(5), async {
            while TcpStream::connect(("127.0.0.1", self.port)).await.is_ok() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the proxy did not stop accepting connections");
    }

    async fn wait_until_up(&self) {
        timeout(Duration::from_secs(5), async {
            while TcpStream::connect(("127.0.0.1", self.port)).await.is_err() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the proxy did not start accepting connections");
    }
}

async fn forward(inbound: TcpStream, target: String, client_bytes: Arc<AtomicU64>) {
    let Ok(outbound) = TcpStream::connect(&target).await else {
        return;
    };
    let (mut client_read, mut client_write) = inbound.into_split();
    let (mut target_read, mut target_write) = outbound.into_split();

    let to_target = async move {
        let mut buffer = vec![0; 16 * 1024];
        loop {
            match client_read.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    client_bytes.fetch_add(read as u64, Ordering::Relaxed);
                    if target_write.write_all(&buffer[..read]).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(target_write.shutdown().await);
    };

    let to_client = async move {
        let mut buffer = vec![0; 16 * 1024];
        loop {
            match target_read.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if client_write.write_all(&buffer[..read]).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(client_write.shutdown().await);
    };

    tokio::join!(to_target, to_client);
}

/// Delivers one log of `body` through the proxy and returns the bytes the sink sent.
async fn deliver_log_through_proxy(
    target: &str,
    compression: &str,
    body: &str,
    marker: &str,
) -> u64 {
    let proxy = CollectorProxy::start(target.to_owned()).await;
    let config = format!(
        r#"
            protocol = "grpc"
            uri = "http://127.0.0.1:{}"
            compression = "{compression}"
        "#,
        proxy.port
    );
    let (sink, healthcheck) = build_sink(&config).await;
    healthcheck.await.expect("gRPC healthcheck failed");

    let events = vec![otlp_log_event_with_body(body)];
    run_and_assert_sink_compliance(sink, stream::iter(events), &HTTP_SINK_TAGS).await;
    wait_for_output("logs", |output| output.contains(marker)).await;

    proxy.client_bytes()
}

/// Asserts that `compression` shrinks the request on the wire and that the Collector still
/// decodes the payload.
async fn assert_compressed_delivery(compression: &str) {
    let address = sink_grpc_address();
    wait_for_tcp(address.clone()).await;

    // A body that compresses well, so the byte counts separate clearly.
    let payload = "a".repeat(16 * 1024);

    let plain_marker = unique_marker();
    let plain_bytes = deliver_log_through_proxy(
        &address,
        "none",
        &format!("{plain_marker}{payload}"),
        &plain_marker,
    )
    .await;

    let compressed_marker = unique_marker();
    let compressed_body = format!("{compressed_marker}{payload}");
    let compressed_bytes =
        deliver_log_through_proxy(&address, compression, &compressed_body, &compressed_marker)
            .await;

    assert!(
        compressed_bytes * 4 < plain_bytes,
        "{compression} sent {compressed_bytes} bytes, uncompressed sent {plain_bytes}"
    );
}

async fn assert_tls_delivery(uri: &str) {
    let marker = unique_marker();
    let config = format!(
        r#"
            protocol = "grpc"
            uri = "{uri}"

            [tls]
            ca_file = "{TEST_CA_FILE}"
            server_name = "localhost"
        "#
    );
    let (sink, healthcheck) = build_sink(&config).await;
    healthcheck.await.expect("gRPC healthcheck over TLS failed");

    let events = vec![otlp_log_event_with_body(&marker)];
    run_and_assert_sink_compliance(sink, stream::iter(events), &HTTP_SINK_TAGS).await;
    wait_for_output("logs", |output| output.contains(&marker)).await;
}

#[tokio::test]
async fn delivers_logs_via_grpc() {
    let address = sink_grpc_address();
    wait_for_tcp(address.clone()).await;

    let config = format!(
        r#"
            protocol = "grpc"
            uri = "http://{address}"
        "#
    );

    let (sink, healthcheck) = build_sink(&config).await;
    healthcheck.await.expect("gRPC healthcheck failed");

    let events = vec![otlp_log_event()];
    // The gRPC sink emits EndpointBytesSent with the same "endpoint" and "protocol" tags as
    // HTTP sinks, so HTTP_SINK_TAGS is the correct compliance set here.
    run_and_assert_sink_compliance(sink, stream::iter(events), &HTTP_SINK_TAGS).await;
}

#[tokio::test]
async fn delivers_logs_via_grpc_template_uri() {
    let address = sink_grpc_address();
    wait_for_tcp(address.clone()).await;

    let config = r#"
        protocol = "grpc"
        uri = "http://{{ collector }}"
        dangerously_allow_unconfined_template_resolution = true
    "#;

    let (sink, healthcheck) = build_sink(config).await;
    // The URI is a dynamic template so there is no static healthcheck URI; the healthcheck
    // skips gracefully and returns Ok(()) rather than failing.
    healthcheck
        .await
        .expect("gRPC healthcheck failed unexpectedly for dynamic URI");

    let events = vec![otlp_log_event_with_collector(&address)];
    run_and_assert_sink_compliance(sink, stream::iter(events), &HTTP_SINK_TAGS).await;
}

#[tokio::test]
async fn delivers_logs_over_tls_with_explicit_https() {
    let address = sink_grpc_tls_address();
    wait_for_tcp(address.clone()).await;

    assert_tls_delivery(&format!("https://{address}")).await;
}

#[tokio::test]
async fn delivers_logs_over_tls_with_schemeless_uri() {
    let address = sink_grpc_tls_address();
    wait_for_tcp(address.clone()).await;

    // A missing scheme defaults to HTTPS when TLS is configured.
    assert_tls_delivery(&address).await;
}

#[tokio::test]
async fn rejects_an_untrusted_ca() {
    let address = sink_grpc_tls_address();
    wait_for_tcp(address.clone()).await;

    let config = format!(
        r#"
            protocol = "grpc"
            uri = "https://{address}"

            [tls]
            ca_file = "{UNTRUSTED_CA_FILE}"
            server_name = "localhost"
        "#
    );
    let (_, healthcheck) = build_sink(&config).await;
    let error = healthcheck
        .await
        .expect_err("the healthcheck must reject the untrusted CA");
    let message = error.to_string();
    assert!(
        message.contains("certificate"),
        "unexpected healthcheck error: {message}"
    );
}

#[tokio::test]
async fn delivers_gzip_logs() {
    assert_compressed_delivery("gzip").await;
}

#[tokio::test]
async fn delivers_zstd_logs() {
    assert_compressed_delivery("zstd").await;
}

#[tokio::test]
async fn delivers_100_metric_data_points() {
    let address = sink_grpc_address();
    wait_for_tcp(address.clone()).await;

    let marker = unique_marker();
    let events: Vec<Event> = (0..100)
        .map(|index| {
            Metric::new(
                format!("{marker}_{index}"),
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            )
            .into()
        })
        .collect();

    let config = format!(
        r#"
            protocol = "grpc"
            uri = "http://{address}"
        "#
    );
    let (sink, healthcheck) = build_sink(&config).await;
    healthcheck.await.expect("gRPC healthcheck failed");
    run_and_assert_sink_compliance(sink, stream::iter(events), &HTTP_SINK_TAGS).await;

    let expected: Vec<String> = (0..100)
        .map(|index| format!("\"name\":\"{marker}_{index}\""))
        .collect();
    let output = wait_for_output("metrics", |output| {
        expected.iter().all(|name| output.contains(name))
    })
    .await;
    for name in &expected {
        assert_eq!(
            output.matches(name.as_str()).count(),
            1,
            "{name} must arrive exactly once"
        );
    }
}

#[tokio::test]
async fn delivers_each_log_once_across_a_collector_outage() {
    let address = sink_grpc_address();
    wait_for_tcp(address.clone()).await;

    let proxy = CollectorProxy::start(address).await;
    let config = format!(
        r#"
            protocol = "grpc"
            uri = "http://127.0.0.1:{}"

            [batch]
            timeout_secs = 1

            [request]
            retry_attempts = 100
            retry_initial_backoff_secs = 1
            retry_max_duration_secs = 2
        "#,
        proxy.port
    );
    let (sink, healthcheck) = build_sink(&config).await;
    healthcheck.await.expect("gRPC healthcheck failed");

    proxy.set_up(false);
    proxy.wait_until_down().await;

    let ids: Vec<String> = (0..5).map(|_| unique_marker()).collect();
    let events: Vec<Event> = ids.iter().map(|id| otlp_log_event_with_body(id)).collect();
    let delivery = tokio::spawn(async move { sink.run_events(events).await });

    sleep(OUTAGE).await;

    proxy.set_up(true);
    proxy.wait_until_up().await;
    delivery
        .await
        .expect("the sink task panicked")
        .expect("the sink run failed");

    let output = wait_for_output("logs", |output| ids.iter().all(|id| output.contains(id))).await;
    for id in &ids {
        assert_eq!(
            output.matches(id.as_str()).count(),
            1,
            "{id} must arrive exactly once"
        );
    }
}
