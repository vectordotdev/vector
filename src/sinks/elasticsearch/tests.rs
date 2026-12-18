use std::{
    collections::{BTreeMap, BTreeSet},
    convert::TryFrom,
    io,
    iter::zip,
    net::Ipv4Addr,
    time::Duration,
};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use vector_common::sensitive_string::SensitiveString;
use vector_lib::{
    event::{BatchNotifier, BatchStatus, BatchStatusReceiver, Event},
    lookup::PathPrefix,
};
use vrl::event_path;

use crate::{
    codecs::Transformer,
    config::{ProxyConfig, SinkConfig, SinkContext},
    event::{LogEvent, Metric, MetricKind, MetricValue, ObjectMap, Value},
    sinks::{
        elasticsearch::{
            BulkAction, BulkConfig, DataStreamConfig, Distribution, ElasticsearchApiVersion,
            ElasticsearchAuthConfig, ElasticsearchCommon, ElasticsearchConfig, ElasticsearchMode,
            VersionType, sink::process_log,
        },
        util::{HttpEndpoint, auth::Auth, encoding::Encoder},
    },
    template::{ConfinementConfig, Template, UnconfinedTemplate},
};

// helper to unwrap template strings for tests only
fn parse_template(input: &str) -> Template {
    Template::try_from(input).unwrap()
}

// `bulk.action` / `bulk.version` are unconfined templates.
fn parse_unconfined(input: &str) -> UnconfinedTemplate {
    UnconfinedTemplate::try_from(input).unwrap()
}

const ENDPOINT_COUNT: usize = 2;
type RetryReply = oneshot::Sender<Result<Response<Full<Bytes>>, io::Error>>;
type BulkRequest = (usize, Bytes, RetryReply);

fn retry_bulk_message(body: &[u8]) -> String {
    let mut lines = std::str::from_utf8(body).unwrap().lines();
    let _action = lines.next().unwrap();
    let document: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert!(
        lines.next().is_none(),
        "each bulk request must contain one event"
    );
    document["message"].as_str().unwrap().to_owned()
}

// Hold all replies until both endpoints are at capacity. A sink-wide limit
// of just `per_endpoint` would stall here even with two healthy endpoints.
async fn receive_bulk_round(
    requests: &mut mpsc::UnboundedReceiver<BulkRequest>,
    per_endpoint: usize,
) -> BTreeMap<String, (Bytes, RetryReply)> {
    let mut in_flight = [0; ENDPOINT_COUNT];
    let mut round = BTreeMap::new();
    for _ in 0..per_endpoint * ENDPOINT_COUNT {
        let (endpoint, body, reply) = requests.recv().await.unwrap();
        in_flight[endpoint] += 1;
        let message = retry_bulk_message(&body);
        assert!(
            round.insert(message, (body, reply)).is_none(),
            "concurrent duplicate batch"
        );
    }
    assert_eq!(in_flight, [per_endpoint; ENDPOINT_COUNT]);
    round
}

async fn assert_retry_backpressure(
    requests: &mut mpsc::UnboundedReceiver<BulkRequest>,
    per_endpoint: usize,
    expected: &BTreeSet<String>,
    acknowledgements: &mut BTreeMap<String, BatchStatusReceiver>,
) {
    let mut round = receive_bulk_round(requests, per_endpoint).await;
    let original_bodies = round
        .iter()
        .map(|(message, (body, _))| (message.clone(), body.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut stalled = Vec::new();

    for failure in 0..4 {
        for receiver in acknowledgements.values_mut() {
            assert_eq!(
                receiver.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            );
        }
        for (_, reply) in round.into_values() {
            let response = match failure {
                0 => Ok(Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(Full::default())
                    .unwrap()),
                1 => Ok(Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .body(Full::default())
                    .unwrap()),
                2 => Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "synthetic downstream transport failure",
                )),
                _ => {
                    // Keep the response channels open until the client times out.
                    stalled.push(reply);
                    continue;
                }
            };
            reply.send(response).unwrap();
        }

        // Backoff frees endpoint slots, but no new batch may replace an
        // unfinished one, even if its retry goes to a different endpoint.
        round = receive_bulk_round(requests, per_endpoint).await;
        for (message, (body, _)) in &round {
            assert_eq!(
                original_bodies.get(message),
                Some(body),
                "expected only the original batches while retrying"
            );
        }
    }

    // Finish the retries, then fill both healthy endpoints with fresh batches.
    let mut delivered = BTreeSet::new();
    loop {
        for (message, (_, reply)) in round {
            assert_eq!(
                acknowledgements.get_mut(&message).unwrap().try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            );
            assert!(delivered.insert(message), "duplicate event delivery");
            reply
                .send(Ok(Response::new(Full::new(Bytes::from_static(
                    br#"{"errors":false}"#,
                )))))
                .unwrap();
        }
        if delivered.len() == expected.len() {
            break;
        }
        round = receive_bulk_round(requests, per_endpoint).await;
    }
    for reply in stalled {
        // The client may have already discarded the timed-out connection.
        drop(reply.send(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "discarding timed-out synthetic request",
        ))));
    }
    assert_eq!(&delivered, expected);
}

#[tokio::test]
async fn fixed_concurrency_bounds_pending_retries_across_endpoints() {
    for concurrency in [1, 2] {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (requests_tx, mut requests) = mpsc::unbounded_channel::<BulkRequest>();
            let mut servers = JoinSet::new();
            let mut endpoints = Vec::new();
            for endpoint in 0..ENDPOINT_COUNT {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
                endpoints.push(format!("http://{}", listener.local_addr().unwrap()));
                let requests_tx = requests_tx.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    let requests_tx = requests_tx.clone();
                    async move {
                        assert_eq!(request.uri().path(), "/_bulk");
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let (reply, response) = oneshot::channel();
                        requests_tx.send((endpoint, body, reply)).unwrap();
                        response.await.unwrap()
                    }
                });
                servers.spawn(async move {
                    let mut connections = JoinSet::new();
                    loop {
                        let (stream, _) = listener.accept().await.unwrap();
                        let service = service.clone();
                        connections.spawn(async move {
                            if let Err(error) = http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .await
                            {
                                debug!(message = "Test Elasticsearch connection closed.", %error);
                            }
                        });
                    }
                });
            }
            drop(requests_tx);

            let config: ElasticsearchConfig = serde_yaml::from_str(&format!(
                r"
                endpoints: {endpoints:?}
                api_version: v8
                compression: none
                acknowledgements:
                  enabled: true
                batch:
                  max_events: 1
                request:
                  concurrency: {concurrency}
                  timeout_secs: 5
                  retry_initial_backoff_secs: 1
                  retry_max_duration_secs: 1
                  retry_jitter_mode: None
                "
            ))
            .unwrap();
            let (sink, _healthcheck) = config.build(SinkContext::default()).await.unwrap();

            let expected = (0..2 * ENDPOINT_COUNT * concurrency)
                .map(|id| format!("retry-backpressure-{id}"))
                .collect::<BTreeSet<_>>();
            let mut acknowledgements = BTreeMap::new();
            let events = expected
                .iter()
                .map(|message| {
                    let (batch, receiver) = BatchNotifier::new_with_receiver();
                    let event =
                        Event::from(LogEvent::from(message.as_str()).with_batch_notifier(&batch));
                    acknowledgements.insert(message.clone(), receiver);
                    event
                })
                .collect::<Vec<_>>();

            let downstream = assert_retry_backpressure(
                &mut requests,
                concurrency,
                &expected,
                &mut acknowledgements,
            );
            let (result, ()) = futures::join!(sink.run_events(events), downstream);
            result.unwrap();
            for receiver in acknowledgements.values_mut() {
                assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
            }
        })
        .await
        .expect("Elasticsearch retry/backpressure test did not complete");
    }
}

#[tokio::test]
async fn sets_create_action_when_configured() {
    use chrono::{TimeZone, Utc};

    use crate::config::log_schema;

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("{{ action }}te"),
            index: parse_template("vector"),
            template_fallback_index: None,
            version: None,
            version_type: VersionType::Internal,
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello there");
    log.insert(
        (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
        Utc.with_ymd_and_hms(2020, 12, 1, 1, 2, 3)
            .single()
            .expect("invalid timestamp"),
    );
    log.insert(event_path!("action"), "crea");

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"create":{"_index":"vector","_type":"_doc"}}
{"action":"crea","message":"hello there","timestamp":"2020-12-01T01:02:03Z"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
async fn encoding_with_external_versioning_without_version_set_does_not_include_version() {
    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("create"),
            template_fallback_index: None,
            index: parse_template("vector"),
            version: None,
            version_type: VersionType::External,
        },
        id_key: Some("my_id".into()),
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await;
    assert!(es.is_err());
}

#[tokio::test]
async fn encoding_with_external_versioning_with_version_set_includes_version() {
    use chrono::{TimeZone, Utc};

    use crate::config::log_schema;

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("create"),
            index: parse_template("vector"),
            template_fallback_index: None,
            version: Some(parse_unconfined("{{ my_field }}")),
            version_type: VersionType::External,
        },
        id_key: Some("my_id".into()),
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config)
        .await
        .expect("config creation failed");

    let mut log = LogEvent::from("hello there");
    log.insert(
        (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
        Utc.with_ymd_and_hms(2020, 12, 1, 1, 2, 3)
            .single()
            .expect("invalid timestamp"),
    );
    log.insert(event_path!("my_field"), "1337");
    log.insert(event_path!("my_id"), "42");

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, config.id_key.as_ref(), &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"create":{"_id":"42","_index":"vector","_type":"_doc","version":1337,"version_type":"external"}}
{"message":"hello there","my_field":"1337","timestamp":"2020-12-01T01:02:03Z"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
async fn encoding_with_external_gte_versioning_with_version_set_includes_version() {
    use chrono::{TimeZone, Utc};

    use crate::config::log_schema;

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("create"),
            index: parse_template("vector"),
            template_fallback_index: None,
            version: Some(parse_unconfined("{{ my_field }}")),
            version_type: VersionType::ExternalGte,
        },
        id_key: Some("my_id".into()),
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config)
        .await
        .expect("config creation failed");

    let mut log = LogEvent::from("hello there");
    log.insert(
        (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
        Utc.with_ymd_and_hms(2020, 12, 1, 1, 2, 3)
            .single()
            .expect("invalid timestamp"),
    );
    log.insert(event_path!("my_field"), "1337");
    log.insert(event_path!("my_id"), "42");

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, config.id_key.as_ref(), &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"create":{"_id":"42","_index":"vector","_type":"_doc","version":1337,"version_type":"external_gte"}}
{"message":"hello there","my_field":"1337","timestamp":"2020-12-01T01:02:03Z"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

fn data_stream_body(
    dtype: Option<String>,
    dataset: Option<String>,
    namespace: Option<String>,
) -> ObjectMap {
    let mut ds = ObjectMap::new();

    if let Some(dtype) = dtype {
        ds.insert("type".into(), Value::from(dtype));
    }

    if let Some(dataset) = dataset {
        ds.insert("dataset".into(), Value::from(dataset));
    }

    if let Some(namespace) = namespace {
        ds.insert("namespace".into(), Value::from(namespace));
    }

    ds
}

fn assert_expected_is_encoded(expected: &str, encoded: &[u8]) {
    let encoded = std::str::from_utf8(encoded).unwrap();

    let expected_lines: Vec<&str> = expected.lines().collect();
    let encoded_lines: Vec<&str> = encoded.lines().collect();

    assert_eq!(expected_lines.len(), encoded_lines.len());

    let to_value = |s: &str| -> serde_json::Value { serde_json::from_str(s).unwrap() };

    zip(expected_lines, encoded_lines).for_each(|(expected, encoded)| {
        assert_eq!(to_value(expected), to_value(encoded));
    });
}

#[tokio::test]
async fn encode_datastream_mode() {
    use chrono::{TimeZone, Utc};

    use crate::config::log_schema;

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        mode: ElasticsearchMode::DataStream,
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello there");
    log.insert(
        (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
        Utc.with_ymd_and_hms(2020, 12, 1, 1, 2, 3)
            .single()
            .expect("invalid timestamp"),
    );
    log.insert(
        event_path!("data_stream"),
        data_stream_body(
            Some("synthetics".to_string()),
            Some("testing".to_string()),
            None,
        ),
    );

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"create":{"_index":"synthetics-testing-default","_type":"_doc"}}
{"@timestamp":"2020-12-01T01:02:03Z","data_stream":{"dataset":"testing","namespace":"default","type":"synthetics"},"message":"hello there"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
async fn encode_datastream_dynamic_namespace() {
    for auto_routing in [false, true] {
        for sync_fields in [false, true] {
            let config = serde_yaml::from_str::<ElasticsearchConfig>(&format!(
                r#"
                endpoints: ["https://example.com"]
                api_version: v8
                mode: data_stream
                data_stream:
                  type: logs
                  dataset: system
                  namespace: "{{{{ service }}}}"
                  auto_routing: {auto_routing}
                  sync_fields: {sync_fields}
                "#
            ))
            .unwrap();
            let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

            for override_namespace in [false, true] {
                let mut log = LogEvent::from("hello there");
                log.insert(event_path!("service"), "checkout");
                if override_namespace {
                    log.insert(event_path!("data_stream", "namespace"), "production");
                }
                let namespace = if auto_routing && override_namespace {
                    "production"
                } else {
                    "checkout"
                };
                let processed = process_log(log, &es.mode, None, &config.encoding).unwrap();
                assert_eq!(processed.index, format!("logs-system-{namespace}"));
                if sync_fields {
                    assert_eq!(
                        processed.log.get(event_path!("data_stream", "type")),
                        Some(&Value::from("logs"))
                    );
                    assert_eq!(
                        processed.log.get(event_path!("data_stream", "dataset")),
                        Some(&Value::from("system"))
                    );
                }

                let mut encoded = Vec::new();
                es.request_builder
                    .encoder
                    .encode_input(vec![processed], &mut encoded)
                    .unwrap();
                let metadata = encoded.split(|&byte| byte == b'\n').next().unwrap();
                let metadata: serde_json::Value = serde_json::from_slice(metadata).unwrap();
                assert_eq!(
                    metadata["create"]["_index"],
                    format!("logs-system-{namespace}")
                );
            }
        }
    }
}

#[tokio::test]
async fn encode_datastream_preserves_namespace_confinement() {
    for (dataset, rendered_dataset) in [
        ("svc_{{ service }}", "svc_checkout"),
        ("{{ service }}", "checkout"),
    ] {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(&format!(
            r#"
            endpoints: ["https://example.com"]
            api_version: v8
            mode: data_stream
            data_stream:
              type: logs
              dataset: "{dataset}"
              namespace: "tenanta_{{{{ environment }}}}"
            "#
        ))
        .unwrap();
        let es = ElasticsearchCommon::parse_single(&config).await.unwrap();
        let mut log = LogEvent::from("hello there");
        log.insert(event_path!("service"), "checkout");
        log.insert(event_path!("environment"), "prod");
        log.insert(event_path!("data_stream", "namespace"), "tenantb_prod");
        assert!(process_log(log.clone(), &es.mode, None, &config.encoding).is_none());

        log.insert(event_path!("data_stream", "namespace"), "tenanta_other");
        let processed = process_log(log, &es.mode, None, &config.encoding).unwrap();
        let mut encoded = Vec::new();
        es.request_builder
            .encoder
            .encode_input(vec![processed], &mut encoded)
            .unwrap();
        let metadata = encoded.split(|&byte| byte == b'\n').next().unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(metadata).unwrap();
        assert_eq!(
            metadata["create"]["_index"],
            format!("logs-{rendered_dataset}-tenanta_other")
        );
    }
}

#[tokio::test]
async fn encode_datastream_mode_no_routing() {
    use chrono::{TimeZone, Utc};

    use crate::config::log_schema;

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        mode: ElasticsearchMode::DataStream,
        data_stream: Some(DataStreamConfig {
            auto_routing: false,
            namespace: Template::try_from("something").unwrap(),
            ..Default::default()
        }),
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello there");
    log.insert(
        event_path!("data_stream"),
        data_stream_body(
            Some("synthetics".to_string()),
            Some("testing".to_string()),
            None,
        ),
    );
    log.insert(
        (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
        Utc.with_ymd_and_hms(2020, 12, 1, 1, 2, 3)
            .single()
            .expect("invalid timestamp"),
    );
    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"create":{"_index":"logs-generic-something","_type":"_doc"}}
{"@timestamp":"2020-12-01T01:02:03Z","data_stream":{"dataset":"testing","namespace":"something","type":"synthetics"},"message":"hello there"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
async fn handle_metrics() {
    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("create"),
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let metric = Metric::new(
        "cpu",
        MetricKind::Absolute,
        MetricValue::Gauge { value: 42.0 },
    );
    let log = es.metric_to_log.transform_one(metric).unwrap();

    let mut encoded = vec![];
    es.request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let encoded = std::str::from_utf8(&encoded).unwrap();
    let encoded_lines = encoded.split('\n').map(String::from).collect::<Vec<_>>();
    assert_eq!(encoded_lines.len(), 3); // there's an empty line at the end
    assert_eq!(
        encoded_lines.first().unwrap(),
        r#"{"create":{"_type":"_doc","_index":"vector"}}"#
    );
    assert!(
        encoded_lines
            .get(1)
            .unwrap()
            .starts_with(r#"{"gauge":{"value":42.0},"kind":"absolute","name":"cpu","timestamp""#)
    );
}

#[tokio::test]
async fn decode_bulk_action_error() {
    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("{{ action }}"),
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V7,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello world");
    log.insert(event_path!("foo"), "bar");
    log.insert(event_path!("idx"), "purple");
    let action = es.mode.bulk_action(&log);
    assert!(action.is_none());
}

/// validates that the configuration parsing for `ElasticsearchCommon` succeeds when `BulkConfig` is
/// not explicitly set in the configuration (using defaults).
#[tokio::test]
async fn default_bulk_settings() {
    let config = ElasticsearchConfig {
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V7,
        ..Default::default()
    };
    assert!(ElasticsearchCommon::parse_single(&config).await.is_ok());
}

#[tokio::test]
async fn decode_bulk_action() {
    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            action: parse_unconfined("create"),
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V7,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let log = LogEvent::from("hello there");
    let action = es.mode.bulk_action(&log).unwrap();
    assert!(matches!(action, BulkAction::Create));
}

#[tokio::test]
async fn encode_datastream_mode_no_sync() {
    use chrono::{TimeZone, Utc};

    use crate::config::log_schema;

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        mode: ElasticsearchMode::DataStream,
        data_stream: Some(DataStreamConfig {
            namespace: Template::try_from("something").unwrap(),
            sync_fields: false,
            ..Default::default()
        }),
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };

    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello there");
    log.insert(
        event_path!("data_stream"),
        data_stream_body(
            Some("synthetics".to_string()),
            Some("testing".to_string()),
            None,
        ),
    );
    log.insert(
        (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
        Utc.with_ymd_and_hms(2020, 12, 1, 1, 2, 3)
            .single()
            .expect("invalid timestamp"),
    );

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"create":{"_index":"synthetics-testing-something","_type":"_doc"}}
{"@timestamp":"2020-12-01T01:02:03Z","data_stream":{"dataset":"testing","type":"synthetics"},"message":"hello there"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
async fn allows_using_except_fields() {
    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            index: parse_template("{{ idx }}"),
            ..Default::default()
        },
        encoding: Transformer::new(None, Some(vec!["idx".into(), "timestamp".into()]), None)
            .unwrap(),
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        // The `{{ idx }}` index has no literal prefix to confine to; opt out so the test can
        // exercise field encoding rather than confinement.
        confinement: ConfinementConfig::unconfined(),
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello there");
    log.insert(event_path!("foo"), "bar");
    log.insert(event_path!("idx"), "purple");

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"index":{"_index":"purple","_type":"_doc"}}
{"foo":"bar","message":"hello there"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
async fn allows_using_only_fields() {
    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            index: parse_template("{{ idx }}"),
            ..Default::default()
        },
        encoding: Transformer::new(Some(vec!["foo".into()]), None, None).unwrap(),
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        api_version: ElasticsearchApiVersion::V6,
        // The `{{ idx }}` index has no literal prefix to confine to; opt out so the test can
        // exercise field encoding rather than confinement.
        confinement: ConfinementConfig::unconfined(),
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let mut log = LogEvent::from("hello there");
    log.insert(event_path!("foo"), "bar");
    log.insert(event_path!("idx"), "purple");

    let mut encoded = vec![];
    let (encoded_size, _json_size) = es
        .request_builder
        .encoder
        .encode_input(
            vec![process_log(log, &es.mode, None, &config.encoding).unwrap()],
            &mut encoded,
        )
        .unwrap();

    let expected = r#"{"index":{"_index":"purple","_type":"_doc"}}
{"foo":"bar"}
"#;
    assert_expected_is_encoded(expected, &encoded);
    assert_eq!(encoded.len(), encoded_size);
}

#[tokio::test]
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::too_many_lines,
    reason = "Keep the routing test cases together."
)]
async fn datastream_index_name() {
    #[derive(Clone, Debug)]
    struct TestCase {
        dtype: Option<String>,
        namespace: Option<String>,
        dataset: Option<String>,
        want: String,
    }

    let config = ElasticsearchConfig {
        bulk: BulkConfig {
            index: parse_template("vector"),
            ..Default::default()
        },
        endpoints: vec![HttpEndpoint::parse("https://example.com").unwrap()],
        mode: ElasticsearchMode::DataStream,
        api_version: ElasticsearchApiVersion::V6,
        ..Default::default()
    };
    let es = ElasticsearchCommon::parse_single(&config).await.unwrap();

    let test_cases = [
        TestCase {
            dtype: Some("type".to_string()),
            dataset: Some("dataset".to_string()),
            namespace: Some("namespace".to_string()),
            want: "type-dataset-namespace".to_string(),
        },
        TestCase {
            dtype: Some("type".to_string()),
            dataset: Some(String::new()),
            namespace: Some("namespace".to_string()),
            want: "type-namespace".to_string(),
        },
        TestCase {
            dtype: Some("type".to_string()),
            dataset: None,
            namespace: Some("namespace".to_string()),
            want: "type-generic-namespace".to_string(),
        },
        TestCase {
            dtype: Some("type".to_string()),
            dataset: Some(String::new()),
            namespace: Some(String::new()),
            want: "type".to_string(),
        },
        TestCase {
            dtype: Some("type".to_string()),
            dataset: None,
            namespace: None,
            want: "type-generic-default".to_string(),
        },
        TestCase {
            dtype: Some(String::new()),
            dataset: Some(String::new()),
            namespace: Some(String::new()),
            want: String::new(),
        },
        TestCase {
            dtype: None,
            dataset: None,
            namespace: None,
            want: "logs-generic-default".to_string(),
        },
        TestCase {
            dtype: Some(String::new()),
            dataset: Some("dataset".to_string()),
            namespace: Some("namespace".to_string()),
            want: "dataset-namespace".to_string(),
        },
        TestCase {
            dtype: None,
            dataset: Some("dataset".to_string()),
            namespace: Some("namespace".to_string()),
            want: "logs-dataset-namespace".to_string(),
        },
        TestCase {
            dtype: Some(String::new()),
            dataset: Some(String::new()),
            namespace: Some("namespace".to_string()),
            want: "namespace".to_string(),
        },
        TestCase {
            dtype: None,
            dataset: None,
            namespace: Some("namespace".to_string()),
            want: "logs-generic-namespace".to_string(),
        },
        TestCase {
            dtype: Some(String::new()),
            dataset: Some("dataset".to_string()),
            namespace: Some(String::new()),
            want: "dataset".to_string(),
        },
        TestCase {
            dtype: None,
            dataset: Some("dataset".to_string()),
            namespace: None,
            want: "logs-dataset-default".to_string(),
        },
    ];

    for test_case in test_cases {
        let mut log = LogEvent::from("hello there");
        log.insert(
            event_path!("data_stream"),
            data_stream_body(
                test_case.dtype.clone(),
                test_case.dataset.clone(),
                test_case.namespace.clone(),
            ),
        );

        let processed_event = process_log(log, &es.mode, None, &config.encoding).unwrap();
        assert_eq!(processed_event.index, test_case.want, "{test_case:?}");
    }
}

#[tokio::test]
async fn test_parse_config_with_uri_auth() {
    let config = ElasticsearchConfig {
        endpoints: vec![HttpEndpoint::parse("http://user:pass@localhost:9200").unwrap()],
        ..Default::default()
    };
    let proxy = ProxyConfig::default();
    let mut version = None;
    let endpoint = HttpEndpoint::parse("http://user:pass@localhost:9200").unwrap();

    let result = ElasticsearchCommon::parse_config(
        &config,
        Distribution::Elasticsearch,
        &endpoint,
        &proxy,
        &ElasticsearchCommon::build_client(&config, &proxy).unwrap(),
        &mut version,
    )
    .await;
    assert!(result.is_ok());
    let common = result.unwrap();

    assert!(
        common.auth.is_some(),
        "Expected auth to be the one provided in the uri, got None"
    );

    let expected_auth = crate::http::Auth::Basic {
        user: "user".to_string(),
        password: SensitiveString::from("pass".to_string()),
    };

    let Some(Auth::Basic(got_auth_inner)) = &common.auth else {
        panic!("Expected auth to be Basic");
    };

    assert_eq!(
        *got_auth_inner, expected_auth,
        "Expected auth to be Basic with user 'user' and password 'pass'"
    );
}

#[tokio::test]
async fn test_parse_config_with_config_auth() {
    let config = ElasticsearchConfig {
        auth: Some(ElasticsearchAuthConfig::Basic {
            user: "config_user".to_string(),
            password: SensitiveString::from("config_pass".to_string()),
        }),
        endpoints: vec![HttpEndpoint::parse("http://localhost:9200").unwrap()],
        ..Default::default()
    };
    let proxy = ProxyConfig::default();
    let mut version = None;
    let endpoint = HttpEndpoint::parse("http://localhost:9200").unwrap();

    let result = ElasticsearchCommon::parse_config(
        &config,
        Distribution::Elasticsearch,
        &endpoint,
        &proxy,
        &ElasticsearchCommon::build_client(&config, &proxy).unwrap(),
        &mut version,
    )
    .await;
    assert!(result.is_ok());
    let common = result.unwrap();

    let expected_auth = crate::http::Auth::Basic {
        user: "config_user".to_string(),
        password: SensitiveString::from("config_pass".to_string()),
    };

    let Some(Auth::Basic(got_auth_inner)) = &common.auth else {
        panic!("Expected auth to be Basic");
    };

    assert_eq!(
        *got_auth_inner, expected_auth,
        "Expected auth to be Basic with user 'user' and password 'pass'"
    );
}

#[tokio::test]
async fn test_parse_config_with_conflicting_auth() {
    let config = ElasticsearchConfig {
        auth: Some(ElasticsearchAuthConfig::Basic {
            user: "config_user".to_string(),
            password: SensitiveString::from("config_pass".to_string()),
        }),
        endpoints: vec![HttpEndpoint::parse("http://uri_user:uri_pass@localhost:9200").unwrap()],
        ..Default::default()
    };
    let proxy = ProxyConfig::default();
    let mut version = None;
    let endpoint = HttpEndpoint::parse("http://uri_user:uri_pass@localhost:9200").unwrap();

    let result = ElasticsearchCommon::parse_config(
        &config,
        Distribution::Elasticsearch,
        &endpoint,
        &proxy,
        &ElasticsearchCommon::build_client(&config, &proxy).unwrap(),
        &mut version,
    )
    .await;

    // Should fail due to auth being specified in both places
    assert!(result.is_err());
}

#[tokio::test]
async fn api_version_uses_selected_distribution() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use http_body_util::Full;

    use crate::{sinks::util::test::build_test_server_generic, test_util::addr::next_addr};

    for (distribution, api_version, server_version, expected_version) in [
        (
            Distribution::Elasticsearch,
            ElasticsearchApiVersion::Auto,
            "6.8.23",
            6,
        ),
        (
            Distribution::Elasticsearch,
            ElasticsearchApiVersion::Auto,
            "7.17.0",
            7,
        ),
        (
            Distribution::Elasticsearch,
            ElasticsearchApiVersion::Auto,
            "8.0.0",
            8,
        ),
        (
            Distribution::OpenSearch,
            ElasticsearchApiVersion::Auto,
            "1.3.0",
            7,
        ),
        (
            Distribution::OpenSearch,
            ElasticsearchApiVersion::Auto,
            "2.19.0",
            7,
        ),
        (
            Distribution::OpenSearch,
            ElasticsearchApiVersion::Auto,
            "3.6.0",
            7,
        ),
        (
            Distribution::Elasticsearch,
            ElasticsearchApiVersion::V7,
            "3.6.0",
            7,
        ),
        (
            Distribution::OpenSearch,
            ElasticsearchApiVersion::V8,
            "3.6.0",
            8,
        ),
    ] {
        let (_guard, addr) = next_addr();
        let body = serde_json::json!({"version": {"number": server_version}}).to_string();
        let probes = Arc::new(AtomicUsize::new(0));
        let server_probes = Arc::clone(&probes);
        let (_rx, _trigger, server) = build_test_server_generic(addr, move || {
            server_probes.fetch_add(1, Ordering::Relaxed);
            http::Response::new(Full::new(bytes::Bytes::from(body.clone())))
        });
        let server = tokio::spawn(server);
        let endpoint = HttpEndpoint::parse(&format!("http://{addr}")).unwrap();
        let config = ElasticsearchConfig {
            endpoints: vec![endpoint.clone()],
            api_version,
            ..Default::default()
        };
        let mut version = None;
        let common = ElasticsearchCommon::parse_config(
            &config,
            distribution,
            &endpoint,
            &ProxyConfig::default(),
            &ElasticsearchCommon::build_client(&config, &ProxyConfig::default()).unwrap(),
            &mut version,
        )
        .await
        .unwrap();
        assert_eq!(
            version,
            Some(expected_version),
            "{distribution:?} with {:?} and server {server_version}",
            config.api_version
        );
        let should_probe = distribution == Distribution::Elasticsearch
            && config.api_version == ElasticsearchApiVersion::Auto;
        assert_eq!(probes.load(Ordering::Relaxed), usize::from(should_probe));
        assert_eq!(
            common.request_builder.encoder.suppress_type_name,
            expected_version >= 7
        );
        server.abort();
    }
}

#[tokio::test]
async fn bulk_request_shape_and_compressed_error_response() {
    use std::io::{Read, Write};

    use flate2::write::GzEncoder;
    use futures::StreamExt;
    use http_body_util::Full;
    use vector_lib::event::{BatchNotifier, BatchStatus, Event};

    use crate::{
        config::{SinkConfig, SinkContext},
        sinks::util::{Compression, test::build_test_server_generic},
        test_util::addr::next_addr,
    };

    // Partial bulk failures are only visible in the decoded response body.
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(br#"{"took":1,"errors":true,"items":[{"index":{"_index":"vector","status":400,"error":{"type":"mapper_parsing_exception","reason":"bad"}}}]}"#)
        .unwrap();
    let response_body = bytes::Bytes::from(encoder.finish().unwrap());

    let (_guard, addr) = next_addr();
    let (mut rx, _trigger, server) = build_test_server_generic(addr, move || {
        http::Response::builder()
            .header("Content-Encoding", "gzip")
            .body(Full::new(response_body.clone()))
            .unwrap()
    });
    tokio::spawn(server);

    let config = ElasticsearchConfig {
        auth: Some(ElasticsearchAuthConfig::Basic {
            user: "user".to_string(),
            password: SensitiveString::from("pass".to_string()),
        }),
        endpoints: vec![HttpEndpoint::parse(&format!("http://{addr}")).unwrap()],
        bulk: BulkConfig {
            index: parse_template("vector"),
            ..Default::default()
        },
        compression: Compression::gzip_default(),
        api_version: ElasticsearchApiVersion::V8,
        ..Default::default()
    };
    let (sink, _healthcheck) = SinkConfig::build(&config, SinkContext::default())
        .await
        .unwrap();

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();
    let event = LogEvent::from("hello there").with_batch_notifier(&batch);
    drop(batch);
    sink.run_events(vec![Event::from(event)]).await.unwrap();
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

    let (parts, body) = rx.next().await.unwrap();
    assert_eq!(parts.method, http::Method::POST);
    assert_eq!(parts.uri.path(), "/_bulk");
    assert_eq!(
        parts.uri.query(),
        Some(format!("timeout={}s", config.request.tower.timeout_secs).as_str())
    );
    let header = |name: &str| parts.headers.get(name).map(|value| value.to_str().unwrap());
    assert_eq!(header("content-type"), Some("application/x-ndjson"));
    assert_eq!(header("content-encoding"), Some("gzip"));
    assert_eq!(header("accept-encoding"), Some("gzip"));
    assert_eq!(header("authorization"), Some("Basic dXNlcjpwYXNz"));
    assert_eq!(
        header("content-length"),
        Some(body.len().to_string().as_str())
    );

    let mut payload = String::new();
    vector_common::decompression::CappedDecoder::gzip(&body[..])
        .into_reader()
        .read_to_string(&mut payload)
        .unwrap();
    let mut lines = payload.lines();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(lines.next().unwrap()).unwrap(),
        serde_json::json!({"index": {"_index": "vector"}})
    );
    let document = serde_json::from_str::<serde_json::Value>(lines.next().unwrap()).unwrap();
    assert_eq!(document["message"], "hello there");
    assert_eq!(lines.next(), None);
}
