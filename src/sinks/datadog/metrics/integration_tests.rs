use std::num::NonZeroU32;

use bytes::Bytes;
use chrono::{DateTime, SubsecRound, Utc};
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

fn native_rate_cases(prefix: &str, version: &str, timestamp: DateTime<Utc>) -> Vec<Event> {
    let mut events = Vec::new();
    for (case, left, right) in [
        ("rate_rate", (10.0, 1_000), (24.0, 2_000)),
        ("count_rate", (5.0, 0), (24.0, 2_000)),
    ] {
        for (sample, inputs) in [
            ("left_control", vec![left]),
            ("right_control", vec![right]),
            ("forward", vec![left, right]),
            ("reverse", vec![right, left]),
        ] {
            let name = format!("{prefix}.{version}.{case}.{sample}");
            for (value, interval_ms) in inputs {
                events.push(Event::Metric(
                    Metric::new(
                        name.clone(),
                        MetricKind::Incremental,
                        MetricValue::Counter { value },
                    )
                    .with_timestamp(Some(timestamp))
                    .with_interval_ms(NonZeroU32::new(interval_ms))
                    .with_tags(Some(metric_tags!(
                        "host" => "vector-native-rate-test",
                        "test_case" => case,
                        "test_run" => prefix,
                    ))),
                ));
            }
        }
    }
    events
}

#[tokio::test]
async fn native_rate_cases_v2_wire_controls() {
    let timestamp = Utc::now().trunc_subsecs(0);
    let events = native_rate_cases("native_rate_cases", "v2", timestamp);
    let (_, rx) = start_test(events).await;
    let requests = rx.collect::<Vec<_>>().await;
    assert_eq!(requests.len(), 1);
    let payload = decompress_payload(requests[0].1.to_vec()).unwrap();
    let payload = ddmetric_proto::MetricPayload::decode(payload.as_slice()).unwrap();
    assert_eq!(payload.series.len(), 12);
    for series in payload.series {
        assert_eq!(series.points.len(), 1);
        assert_eq!(series.points[0].timestamp, timestamp.timestamp());
        let (metric_type, value) = match series.interval {
            0 => (ddmetric_proto::metric_payload::MetricType::Count, 5.0),
            1 => (ddmetric_proto::metric_payload::MetricType::Rate, 10.0),
            2 => (ddmetric_proto::metric_payload::MetricType::Rate, 12.0),
            interval => panic!("Unexpected interval {interval}"),
        };
        assert_eq!(series.r#type(), metric_type);
        assert_eq!(series.points[0].value, value);
    }
}

#[tokio::test]
async fn native_rate_cases_v3_wire_controls() {
    let timestamp = Utc::now().trunc_subsecs(0);
    let events = native_rate_cases("native_rate_cases", "v3", timestamp);
    let (_, rx) = start_test_with_series_version(events, Some("v3")).await;
    let requests = rx.collect::<Vec<_>>().await;
    assert_eq!(requests.len(), 1);
    let payload = decompress_payload(requests[0].1.to_vec()).unwrap();
    let payload = datadog_proto::metrics_v3::Payload::decode(payload.as_slice()).unwrap();
    let data = payload.metric_data.unwrap();
    assert_eq!(data.types.len(), 12);
    assert_eq!(data.intervals.len(), 12);
    assert_eq!(data.vals_sint64.len(), 12);
    assert_eq!(data.num_points, vec![1; 12]);
    assert_eq!(data.timestamps[0], timestamp.timestamp());
    assert!(data.timestamps[1..].iter().all(|delta| *delta == 0));
    assert_eq!(data.vals_float32, [] as [f32; 0]);
    assert_eq!(data.vals_float64, [] as [f64; 0]);
    for ((metric_type, interval), value) in
        data.types.iter().zip(data.intervals).zip(data.vals_sint64)
    {
        let (expected_type, expected_value) = match interval {
            0 => (0x11, 5),
            1 => (0x12, 10),
            2 => (0x12, 12),
            interval => panic!("Unexpected interval {interval}"),
        };
        assert_eq!(*metric_type, expected_type);
        assert_eq!(value, expected_value);
    }
}

/// Submits native interval-bearing counters; retained results must be queried separately.
/// The loopback relay supplies credentials and restricts the real intake destination.
#[tokio::test]
#[ignore = "requires an explicitly configured intake relay and fresh metric prefix"]
#[allow(
    clippy::print_stdout,
    reason = "Emit the test manifest for retained-value queries."
)]
async fn submit_native_rate_cases() {
    let endpoint = std::env::var("TEST_DATADOG_RATE_RELAY").unwrap();
    let uri = endpoint.parse::<http::Uri>().unwrap();
    assert_eq!(uri.scheme_str(), Some("http"));
    assert_eq!(uri.host(), Some("127.0.0.1"));
    assert_eq!(uri.path(), "/");
    let prefix = std::env::var("TEST_DATADOG_RATE_PREFIX").unwrap();
    assert_ne!(prefix, "");
    assert!(
        prefix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
    );
    let timestamp = std::env::var("TEST_DATADOG_RATE_TIMESTAMP")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let age = Utc::now().timestamp() - timestamp;
    assert!((30..=3_600).contains(&age));
    let timestamp = DateTime::from_timestamp(timestamp, 0).unwrap();

    let mut all_delivered = true;
    for version in ["v2", "v3"] {
        let events = native_rate_cases(&prefix, version, timestamp);
        for event in &events {
            let metric = event.as_metric();
            let MetricValue::Counter { value } = metric.value() else {
                unreachable!()
            };
            println!(
                "{}",
                serde_json::json!({
                    "metric": metric.name(), "timestamp": timestamp.timestamp(),
                    "raw_delta": value,
                    "interval_ms": metric.interval_ms().map(NonZeroU32::get),
                    "series_api_version": version,
                })
            );
        }
        for events in
            events.chunk_by(|left, right| left.as_metric().name() == right.as_metric().name())
        {
            let config = format!(
                "default_api_key = \"native-rate-test\"\nseries_api_version = \"{version}\"\n\
             [request]\nretry_attempts = 0\ntimeout_secs = 15\n"
            );
            let (mut config, cx) = load_sink::<DatadogMetricsConfig>(&config).unwrap();
            config.local_dd_common.endpoint = Some(endpoint.clone());
            let (sink, _) = config.build(cx).await.unwrap();
            let (batch, receiver) = BatchNotifier::new_with_receiver();
            let stream = map_event_batch_stream(stream::iter(events.to_vec()), Some(batch));
            tokio::time::timeout(std::time::Duration::from_secs(30), sink.run(stream))
                .await
                .unwrap()
                .unwrap();
            let status = receiver.await;
            all_delivered &= status == BatchStatus::Delivered;
            println!(
                "{}",
                serde_json::json!({
                    "metric": events[0].as_metric().name(),
                    "series_api_version": version,
                    "delivery": format!("{status:?}"),
                    "retained_validation": "pending",
                })
            );
        }
    }
    println!("Intake submission complete; retained-value validation is pending.");
    assert!(
        all_delivered,
        "Some submissions were not delivered; inspect the per-case outcomes."
    );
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
