use std::{num::NonZeroU32, time::Duration};

use bytes::Bytes;
use chrono::{SubsecRound, Utc};
use datadog_proto::agentpayload as ddmetric_proto;
use futures::{StreamExt, channel::mpsc::Receiver, stream};
use http::{StatusCode, request::Parts};
use indoc::indoc;
use prost::Message;
use rand::{RngExt, rng};
use vector_common::decompression::CappedDecoder;
use vector_lib::{
    config::{Tags, Telemetry, init_telemetry},
    event::{BatchNotifier, BatchStatus, Event, Metric, MetricKind, MetricValue},
    metric_tags,
};

use super::{
    DatadogMetricsConfig,
    config::{SERIES_V2_PATH, SERIES_V3_PATH},
    encoder::{ORIGIN_CATEGORY_VALUE, ORIGIN_PRODUCT_VALUE},
};
use crate::{
    config::SinkConfig,
    sinks::util::test::{build_test_server_status, load_sink},
    test_util::{
        addr::next_addr,
        components::{
            DATA_VOLUME_SINK_TAGS, SINK_TAGS, assert_data_volume_sink_compliance,
            assert_sink_compliance,
        },
        compression::is_zstd,
        map_event_batch_stream,
    },
};

fn generate_counters() -> Vec<Event> {
    let timestamp = Utc::now().trunc_subsecs(3);
    let events: Vec<_> = (0..10)
        .map(|index| {
            let ts = timestamp + (std::time::Duration::from_secs(2) * index);
            Event::Metric(
                Metric::new(
                    format!("counter_{}", rng().random::<u32>()),
                    MetricKind::Incremental,
                    MetricValue::Counter {
                        value: f64::from(index),
                    },
                )
                .with_timestamp(Some(ts))
                .with_tags(Some(metric_tags!(
                    "resource.device" => "a_device",
                    "host" => "a_host",
                    "source_type_name" => "a_name",
                    "cool_tag_name" => "i_know_right",
                ))),
            )
            // this ensures we get Origin Metadata, with an undefined service but that's ok.
            .with_source_type("a_source_like_none_other")
        })
        .collect();

    events
}

fn generate_counter_gauge_set() -> Vec<Event> {
    let ts = Utc::now().trunc_subsecs(3);
    let events = vec![
        // gauge
        Event::Metric(
            Metric::new(
                "gauge",
                MetricKind::Incremental,
                MetricValue::Gauge { value: 5678.0 },
            )
            // Dogstatsd outputs gauges with an interval
            .with_interval_ms(NonZeroU32::new(10000)),
        ),
        // counter with interval
        Event::Metric(
            Metric::new(
                "counter_with_interval",
                MetricKind::Incremental,
                MetricValue::Counter { value: 1234.0 },
            )
            .with_interval_ms(NonZeroU32::new(2000))
            .with_timestamp(Some(ts)),
        ),
        // set
        Event::Metric(Metric::new(
            "set",
            MetricKind::Incremental,
            MetricValue::Set {
                values: vec!["zorp".into(), "zork".into()].into_iter().collect(),
            },
        )),
    ];

    events
}

/// Starts a test sink with random metrics running into it
///
/// This function starts a Datadog Metrics sink with a simplistic configuration and
/// runs random lines through it, returning a vector of the random lines and a
/// Receiver populated with the result of the sink's operation.
///
/// Testers may set `http_status` and `batch_status`. The first controls what
/// status code faked HTTP responses will have, the second acts as a check on
/// the `Receiver`'s status before being returned to the caller.
async fn start_test(events: Vec<Event>) -> (Vec<Event>, Receiver<(http::request::Parts, Bytes)>) {
    // Pinned to v2: the tests built on this helper decode `MetricPayload`, which is the v2
    // wire shape. The default (v3) is a different, columnar format and is covered separately by
    // `default_series_version_uses_the_v3_intake` below.
    start_test_with_series_version(events, Some("v2")).await
}

/// Same as [`start_test`], but selects the series API version explicitly. Passing `None` omits
/// the option entirely so the sink's default applies.
// https://github.com/vectordotdev/vector/issues/23659
async fn start_test_with_series_version(
    events: Vec<Event>,
    series_api_version: Option<&str>,
) -> (Vec<Event>, Receiver<(http::request::Parts, Bytes)>) {
    let mut config = indoc! {r#"
        default_api_key = "atoken"
        default_namespace = "foo"
    "#}
    .to_string();

    if let Some(series_api_version) = series_api_version {
        config.push_str("series_api_version = \"");
        config.push_str(series_api_version);
        config.push_str("\"\n");
    }

    let (mut config, cx) = load_sink::<DatadogMetricsConfig>(config.as_str()).unwrap();

    let (_guard, addr) = next_addr();
    // Swap out the endpoint so we can force send it
    // to our local server
    let endpoint = format!("http://{addr}");
    config.local_dd_common.endpoint = Some(endpoint.clone());

    let (sink, _) = config.build(cx).await.unwrap();

    let (rx, _trigger, server) = build_test_server_status(addr, StatusCode::OK);
    tokio::spawn(server);

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();

    let stream = map_event_batch_stream(stream::iter(events.clone()), Some(batch));

    sink.run(stream).await.unwrap();

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    (events, rx)
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::needless_pass_by_value,
    reason = "Keep ownership and drop timing unchanged during the lint rollout."
)]
fn decompress_payload(payload: Vec<u8>) -> std::io::Result<Vec<u8>> {
    CappedDecoder::zstd(&payload[..])?.decompress()
}

#[tokio::test]
/// Assert proper handling of different metric types
async fn all_series_metric_types() {
    let metrics = generate_counter_gauge_set();
    let (expected, rx) = start_test(metrics).await;

    let output = rx.take(expected.len()).collect::<Vec<_>>().await;

    assert!(output.len() == 1, "Should have received a response");

    let request = output.first().unwrap();

    assert_eq!(request.0.uri.path(), SERIES_V2_PATH);
    validate_protobuf_set_gauge_rate(request);
}

#[tokio::test]
/// Assert the basic functionality of the sink in good conditions with
/// a small batch of counters.
///
/// This test rigs the sink to return OK to responses, checks that all batches
/// were delivered and then asserts that every message is able to be
/// deserialized.
///
/// In addition to validating the counter values, we also validate the various
/// fields such as the Resources, handling of tags, and the Metadata.
async fn smoke() {
    let counters = generate_counters();
    let (expected, rx) = start_test(counters).await;

    let output = rx.take(expected.len()).collect::<Vec<_>>().await;

    assert!(output.len() == 1, "Should have received a response");

    let request = output.first().unwrap();

    assert_eq!(request.0.uri.path(), SERIES_V2_PATH);
    validate_protobuf_counters(request);
}

#[tokio::test]
/// The sink defaults to the v3 series protocol, so a config that doesn't set
/// `series_api_version` must submit to the v3 intake route.
///
/// V3's columnar payload has no decoder in this crate — the e2e suite validates its contents by
/// having fakeintake decode it — so this asserts the parts that are checkable here: the route,
/// the framing, and that the body is a non-empty zstd stream.
async fn default_series_version_uses_the_v3_intake() {
    let counters = generate_counters();
    let (expected, rx) = start_test_with_series_version(counters, None).await;

    let output = rx.take(expected.len()).collect::<Vec<_>>().await;

    assert!(output.len() == 1, "Should have received a response");

    let request = output.first().unwrap();

    assert_eq!(
        request.0.uri.path(),
        SERIES_V3_PATH,
        "the default series version must submit to the v3 intake route"
    );

    validate_common(request);

    assert_eq!(
        request.0.headers.get("Content-Type").unwrap(),
        "application/x-protobuf"
    );
    assert_eq!(request.0.headers.get("Content-Encoding").unwrap(), "zstd");
    assert!(
        is_zstd(&request.1),
        "v3 only supports zstd, so the body must be a zstd stream"
    );

    let payload = decompress_payload(request.1.to_vec()).expect("Could not decompress v3 payload");
    assert!(!payload.is_empty(), "v3 payload should not be empty");
}

fn validate_common(request: &(Parts, Bytes)) {
    assert_eq!(request.0.headers.get("DD-API-KEY").unwrap(), "atoken");
    assert!(request.0.headers.contains_key("DD-Agent-Payload"));
}

// https://github.com/vectordotdev/vector/issues/23659
fn validate_protobuf_counters(request: &(Parts, Bytes)) {
    assert_eq!(
        request.0.headers.get("Content-Type").unwrap(),
        "application/x-protobuf"
    );

    validate_common(request);

    let compressed_payload = request.1.to_vec();
    let payload = decompress_payload(compressed_payload).expect("Could not decompress payload");
    let frame = Bytes::copy_from_slice(&payload);

    let payload =
        ddmetric_proto::MetricPayload::decode(frame).expect("Could not decode protobuf frame");

    let series = payload.series;

    assert_ne!(
        series,
        [] as [datadog_proto::agentpayload::metric_payload::MetricSeries; 0]
    );

    // check metrics are sorted by name, which helps HTTP compression
    let metric_names: Vec<String> = series.iter().map(|serie| serie.metric.clone()).collect();
    let mut sorted_names = metric_names.clone();
    sorted_names.sort();
    assert_eq!(metric_names, sorted_names);

    for serie in &series {
        // name
        assert!(serie.metric.starts_with("foo.counter_"));

        // type
        assert_eq!(
            serie.r#type(),
            ddmetric_proto::metric_payload::MetricType::Count
        );

        // resources
        for resource in &serie.resources {
            match resource.r#type.as_str() {
                "host" => assert_eq!(resource.name.as_str(), "a_host"),
                "device" => assert_eq!(resource.name.as_str(), "a_device"),
                _ => panic!("Unexpected resource found!"),
            }
        }

        // source_type_name
        assert_eq!(serie.source_type_name, "a_name");

        // tags
        assert_eq!(serie.tags.len(), 1);
        assert_eq!(serie.tags.first().unwrap(), "cool_tag_name:i_know_right");

        // unit
        assert_eq!(serie.unit, "");

        // interval
        assert_eq!(serie.interval, 0);

        // metadata
        let origin_metadata = serie.metadata.as_ref().unwrap().origin.as_ref().unwrap();
        assert_eq!(origin_metadata.origin_product, *ORIGIN_PRODUCT_VALUE);
        assert_eq!(origin_metadata.origin_category, ORIGIN_CATEGORY_VALUE);
        assert_eq!(origin_metadata.origin_service, 0);
    }

    // points
    // the input values are [0..10)
    assert_eq!(
        series
            .iter()
            .map(|serie| serie.points.iter().map(|point| point.value).sum::<f64>())
            .sum::<f64>(),
        45.0
    );
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the existing numeric conversion and precision until its bounds are audited."
)]
fn validate_protobuf_set_gauge_rate(request: &(Parts, Bytes)) {
    assert_eq!(
        request.0.headers.get("Content-Type").unwrap(),
        "application/x-protobuf"
    );

    validate_common(request);

    let compressed_payload = request.1.to_vec();
    let payload = decompress_payload(compressed_payload).expect("Could not decompress payload");
    let frame = Bytes::copy_from_slice(&payload);

    let payload =
        ddmetric_proto::MetricPayload::decode(frame).expect("Could not decode protobuf frame");

    let mut series = payload.series;

    assert_eq!(series.len(), 3);

    // The below evaluation of each metric type implies validation of sorting the metrics
    // by name to improve HTTP compression due to the order they are defined vs processed.
    // However just to be safe we will also validate explicitly.
    let metric_names: Vec<String> = series.iter().map(|serie| serie.metric.clone()).collect();
    let mut sorted_names = metric_names.clone();
    sorted_names.sort();
    assert_eq!(metric_names, sorted_names);

    // validate set (gauge)
    {
        let gauge = series.pop().unwrap();
        assert_eq!(
            gauge.r#type(),
            ddmetric_proto::metric_payload::MetricType::Gauge
        );
        assert_eq!(gauge.interval, 0);
        assert_eq!(gauge.points[0].value, 2_f64);
    }

    // validate gauge
    {
        let gauge = series.pop().unwrap();
        assert_eq!(
            gauge.r#type(),
            ddmetric_proto::metric_payload::MetricType::Gauge
        );
        assert_eq!(gauge.points[0].value, 5678.0);
        // interval_ms is dropped during normalization (incremental → absolute conversion
        // via into_absolute() sets interval_ms: None), so interval is always 0 for gauges.
        assert_eq!(gauge.interval, 0);
    }

    // validate counter w interval = rate
    {
        let count = series.pop().unwrap();
        assert_eq!(
            count.r#type(),
            ddmetric_proto::metric_payload::MetricType::Rate
        );
        assert_eq!(count.interval, 2);

        assert_eq!(count.points.len(), 1);
        assert_eq!(count.points[0].value, 1234.0 / count.interval as f64);
    }
}

async fn run_sink() {
    let config = indoc! {r#"
        default_api_key = "${TEST_DATADOG_API_KEY}"
        default_namespace = "fake.test.integration"
    "#};
    let api_key = std::env::var("TEST_DATADOG_API_KEY").unwrap();
    assert!(!api_key.is_empty(), "$TEST_DATADOG_API_KEY required");
    let config = config.replace("${TEST_DATADOG_API_KEY}", &api_key);
    let (config, cx) = load_sink::<DatadogMetricsConfig>(config.as_str()).unwrap();

    let (sink, _) = config.build(cx).await.unwrap();
    let (batch, receiver) = BatchNotifier::new_with_receiver();

    let events = generate_counters();

    let stream = map_event_batch_stream(stream::iter(events.clone()), Some(batch));

    sink.run(stream).await.unwrap();
    assert_eq!(receiver.await, BatchStatus::Delivered);
}

#[tokio::test]
async fn real_endpoint() {
    assert_sink_compliance(&SINK_TAGS, async { run_sink().await }).await;
}

const NATIVE_COUNT_CASES: [(&str, f64); 4] = [
    ("tagcase", 8.0),
    ("samepod", 8.0),
    ("bytepressure", 2_000.0),
    ("replicas", 8.0),
];

fn native_count_events(name: &str, case: &str, replica: &str) -> Vec<Event> {
    let values = match case {
        "bytepressure" => vec![1.0; 2_000],
        "replicas" => vec![if replica == "a" { 3.0 } else { 5.0 }],
        _ => vec![3.0, 5.0],
    };
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let mut metric = Metric::new(
                name.to_owned(),
                MetricKind::Incremental,
                MetricValue::Counter { value },
            )
            .with_tags(Some(metric_tags!(
                "host" => "vector-native-count-test",
                "service" => "vector-pr-validation",
                "pod_uid" => replica,
                "test_case" => case,
            )));
            if case == "tagcase" {
                metric.replace_tag(
                    "env".into(),
                    if index == 0 { "Prod" } else { "prod" }.into(),
                );
            }
            if case == "bytepressure" {
                for tag in 0..40 {
                    metric.replace_tag(format!("t{tag:02}"), "x".repeat(195));
                }
            }
            Event::Metric(metric)
        })
        .collect()
}

async fn run_native_count_case(
    endpoint: &str,
    name: &str,
    version: &str,
    aggregate_counts: bool,
    case: &str,
    replica: &str,
) -> (i64, i64, usize) {
    let mut config = format!(
        "default_api_key = \"native-count-test\"\nseries_api_version = \"{version}\"\n\
         aggregate_counts = {aggregate_counts}\n\
         [request]\nretry_attempts = 0\ntimeout_secs = 15\n"
    );
    if case == "samepod" {
        config.push_str("[batch]\ntimeout_secs = 0.03\n");
    }
    let (mut config, cx) = load_sink::<DatadogMetricsConfig>(&config).unwrap();
    config.local_dd_common.endpoint = Some(endpoint.to_owned());
    let (sink, _) = config.build(cx).await.unwrap();
    let events = native_count_events(name, case, replica);
    let records = events.len();
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    // Start near a second boundary so short-timeout inputs can share a timestamp.
    let nanos = Utc::now().timestamp_subsec_nanos();
    if nanos > 100_000_000 {
        tokio::time::sleep(Duration::from_nanos(1_010_000_000 - u64::from(nanos))).await;
    }
    let started = Utc::now().timestamp();
    let events =
        stream::iter(events.into_iter().enumerate()).then(move |(index, event)| async move {
            if case == "samepod" && index == 1 {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            event
        });
    let stream = map_event_batch_stream(events, Some(batch));
    tokio::time::timeout(Duration::from_secs(30), sink.run(stream))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receiver.await, BatchStatus::Delivered);
    (started, Utc::now().timestamp(), records)
}

#[tokio::test]
async fn native_count_cases_v2_wire_totals() {
    for aggregate_counts in [true, false] {
        for (case, expected) in NATIVE_COUNT_CASES {
            let (_guard, addr) = next_addr();
            let (rx, _trigger, server) = build_test_server_status(addr, StatusCode::OK);
            tokio::spawn(server);
            let endpoint = format!("http://{addr}");
            for replica in if case == "replicas" {
                &["a", "b"][..]
            } else {
                &["a"][..]
            } {
                run_native_count_case(&endpoint, case, "v2", aggregate_counts, case, replica).await;
            }
            let mut rx = rx;
            let mut total = 0.0;
            let mut identities = std::collections::HashSet::new();
            while let Ok(Some((parts, body))) =
                tokio::time::timeout(Duration::from_millis(100), rx.next()).await
            {
                assert_eq!(parts.uri.path(), SERIES_V2_PATH);
                let payload = decompress_payload(body.to_vec()).unwrap();
                let payload = ddmetric_proto::MetricPayload::decode(payload.as_slice()).unwrap();
                for series in payload.series {
                    assert_eq!(
                        series.r#type(),
                        ddmetric_proto::metric_payload::MetricType::Count
                    );
                    let tags = super::tag_normalization::normalize_tags(series.tags);
                    let mut resources = series
                        .resources
                        .into_iter()
                        .map(|resource| (resource.r#type, resource.name))
                        .collect::<Vec<_>>();
                    resources.sort_unstable();
                    for point in series.points {
                        if aggregate_counts {
                            assert!(
                                identities.insert((
                                    series.metric.clone(),
                                    tags.clone(),
                                    resources.clone(),
                                    point.timestamp,
                                )),
                                "duplicate {case} COUNT at {}",
                                point.timestamp
                            );
                        }
                        total += point.value;
                    }
                }
            }
            assert_eq!(
                total, expected,
                "{case}, aggregate_counts={aggregate_counts}"
            );
        }
    }
}

/// Native COUNTs bypass source parsing; replica sink instances run sequentially.
/// Byte-pressure input can span seconds; query the full printed processing window.
/// The loopback relay owns credentials; retained totals require a separate backend query.
#[tokio::test]
#[ignore = "requires an explicitly configured intake relay and fresh metric prefix"]
#[allow(
    clippy::print_stdout,
    reason = "Emit query metadata without credentials."
)]
async fn submit_native_count_cases() {
    let endpoint = std::env::var("TEST_DATADOG_COUNT_RELAY").unwrap();
    let uri = endpoint.parse::<http::Uri>().unwrap();
    assert_eq!(uri.scheme_str(), Some("http"));
    assert_eq!(uri.host(), Some("127.0.0.1"));
    assert_eq!(uri.path(), "/");
    let prefix = std::env::var("TEST_DATADOG_COUNT_PREFIX").unwrap();
    assert!(!prefix.is_empty() && prefix.len() <= 120);
    assert!(
        prefix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
    );
    for version in ["v2", "v3"] {
        for (variant, aggregate_counts) in [("candidate", true), ("control", false)] {
            for (case, expected) in NATIVE_COUNT_CASES {
                let name = format!("{prefix}.{version}.{case}.{variant}");
                let mut started = i64::MAX;
                let mut ended = 0;
                let mut input_records = 0;
                for replica in if case == "replicas" {
                    &["a", "b"][..]
                } else {
                    &["a"][..]
                } {
                    let (start, end, records) = run_native_count_case(
                        &endpoint,
                        &name,
                        version,
                        aggregate_counts,
                        case,
                        replica,
                    )
                    .await;
                    started = started.min(start);
                    ended = ended.max(end);
                    input_records += records;
                }
                println!(
                    "{}",
                    serde_json::json!({
                        "metric": name, "query": format!("sum:{name}{{*}}.as_count()"),
                        "series_api_version": version, "variant": variant, "case": case,
                        "expected_input_total": expected, "input_records": input_records,
                        "processing_start": started, "processing_end": ended,
                        "retained_validation": "pending",
                    })
                );
            }
        }
    }
}

#[tokio::test]
async fn data_volume_tags() {
    init_telemetry(
        Telemetry {
            tags: Tags {
                emit_service: true,
                emit_source: true,
            },
        },
        true,
    );

    assert_data_volume_sink_compliance(&DATA_VOLUME_SINK_TAGS, async { run_sink().await }).await;
}
