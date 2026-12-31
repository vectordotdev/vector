use bytes::Bytes;
use futures::StreamExt;
use http::HeaderMap;
use indoc::indoc;
use prost::Message;
use vector_lib::{metric_tags, prometheus::parser::proto};

use super::*;
use crate::{
    config::SinkContext,
    event::{MetricKind, MetricValue},
    sinks::{prometheus::remote_write::config::RemoteWriteConfig, util::test::build_test_server},
    test_util::{
        self,
        components::{HTTP_SINK_TAGS, assert_sink_compliance},
    },
};

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<RemoteWriteConfig>();
}

macro_rules! labels {
        ( $( $name:expr_2021 => $value:expr_2021 ),* ) => {
            vec![ $( proto::Label {
                name: $name.to_string(),
                value: $value.to_string()
            }, )* ]
        }
    }

#[tokio::test]
async fn sends_request() {
    let outputs = send_request("", vec![create_event("gauge-2".into(), 32.0)]).await;
    assert_eq!(outputs.len(), 1);
    let (headers, req) = &outputs[0];

    assert!(!headers.contains_key("x-scope-orgid"));

    assert_eq!(req.timeseries.len(), 1);
    assert_eq!(
        req.timeseries[0].labels,
        labels!("__name__" => "gauge-2", "production" => "true", "region" => "us-west-1")
    );
    assert_eq!(req.timeseries[0].samples.len(), 1);
    assert_eq!(req.timeseries[0].samples[0].value, 32.0);
    assert_eq!(req.metadata.len(), 1);
    assert_eq!(req.metadata[0].r#type, proto::MetricType::Gauge as i32);
    assert_eq!(req.metadata[0].metric_family_name, "gauge-2");
}

#[tokio::test]
async fn sends_authenticated_request() {
    let outputs = send_request(
        indoc! {r#"
                tenant_id: "tenant-%Y"
                auth:
                  strategy: "basic"
                  user: "user"
                  password: "password"
            "#},
        vec![create_event("gauge-2".into(), 32.0)],
    )
    .await;

    assert_eq!(outputs.len(), 1);
    let (_headers, req) = &outputs[0];

    assert_eq!(req.timeseries.len(), 1);
    assert_eq!(
        req.timeseries[0].labels,
        labels!("__name__" => "gauge-2", "production" => "true", "region" => "us-west-1")
    );
    assert_eq!(req.timeseries[0].samples.len(), 1);
    assert_eq!(req.timeseries[0].samples[0].value, 32.0);
    assert_eq!(req.metadata.len(), 1);
    assert_eq!(req.metadata[0].r#type, proto::MetricType::Gauge as i32);
    assert_eq!(req.metadata[0].metric_family_name, "gauge-2");
}

#[cfg(feature = "aws-core")]
#[tokio::test]
async fn sends_authenticated_aws_request() {
    let outputs = send_request(
        indoc! {r#"
                tenant_id: "tenant-%Y"
                aws:
                  region: "foo"
                auth:
                  strategy: "aws"
                  access_key_id: "foo"
                  secret_access_key: "bar"
            "#},
        vec![create_event("gauge-2".into(), 32.0)],
    )
    .await;

    assert_eq!(outputs.len(), 1);
    let (headers, _req) = &outputs[0];

    let auth = headers["authorization"]
        .to_str()
        .expect("Missing AWS authorization header");
    assert!(auth.starts_with("AWS4-HMAC-SHA256"));
}

#[tokio::test]
async fn sends_x_scope_orgid_header() {
    let outputs = send_request(
        r#"tenant_id: "tenant""#,
        vec![create_event("gauge-3".into(), 12.0)],
    )
    .await;

    assert_eq!(outputs.len(), 1);
    let (headers, _) = &outputs[0];
    assert_eq!(headers["x-scope-orgid"], "tenant");
}

#[tokio::test]
async fn sends_templated_x_scope_orgid_header() {
    let outputs = send_request(
        r#"tenant_id: "tenant-%Y""#,
        vec![create_event("gauge-3".into(), 12.0)],
    )
    .await;

    assert_eq!(outputs.len(), 1);
    let (headers, _) = &outputs[0];
    let orgid = headers["x-scope-orgid"]
        .to_str()
        .expect("Missing x-scope-orgid header");
    assert!(orgid.starts_with("tenant-20"));
    assert_eq!(orgid.len(), 11);
}

#[tokio::test]
async fn sends_custom_headers() {
    let outputs = send_request(
        indoc! {r#"
                request:
                  headers:
                    X-Custom-Header: "custom-value"
                    X-Another-Header: "another-value"
            "#},
        vec![create_event("gauge-4".into(), 42.0)],
    )
    .await;

    assert_eq!(outputs.len(), 1);
    let (headers, req) = &outputs[0];

    // Verify custom headers are present
    assert_eq!(headers["x-custom-header"], "custom-value");
    assert_eq!(headers["x-another-header"], "another-value");

    // Verify standard headers are still present
    assert_eq!(headers["x-prometheus-remote-write-version"], "0.1.0");
    assert_eq!(headers["content-type"], "application/x-protobuf");

    // Verify the metric data is correct
    assert_eq!(req.timeseries.len(), 1);
    assert_eq!(
        req.timeseries[0].labels,
        labels!("__name__" => "gauge-4", "production" => "true", "region" => "us-west-1")
    );
    assert_eq!(req.timeseries[0].samples[0].value, 42.0);
}

#[tokio::test]
async fn retains_state_between_requests() {
    // This sink converts all incremental events to absolute, and
    // should accumulate their totals between batches.
    let outputs = send_request(
        "batch:\n  max_events: 1",
        vec![
            create_inc_event("counter-1".into(), 12.0),
            create_inc_event("counter-2".into(), 13.0),
            create_inc_event("counter-1".into(), 14.0),
        ],
    )
    .await;

    assert_eq!(outputs.len(), 3);

    let check_output = |index: usize, name: &str, value: f64| {
        let (_, req) = &outputs[index];
        assert_eq!(req.timeseries.len(), 1);
        assert_eq!(req.timeseries[0].labels, labels!("__name__" => name));
        assert_eq!(req.timeseries[0].samples.len(), 1);
        assert_eq!(req.timeseries[0].samples[0].value, value);
    };
    check_output(0, "counter-1", 12.0);
    check_output(1, "counter-2", 13.0);
    check_output(2, "counter-1", 26.0);
}

#[tokio::test]
async fn aggregates_batches() {
    let outputs = send_request(
        "batch:\n  max_events: 3",
        vec![
            create_inc_event("counter-1".into(), 12.0),
            create_inc_event("counter-1".into(), 14.0),
            create_inc_event("counter-2".into(), 13.0),
            create_inc_event("counter-2".into(), 14.0),
        ],
    )
    .await;

    assert_eq!(outputs.len(), 1);

    let (_, req) = &outputs[0];
    assert_eq!(req.timeseries.len(), 2);
    assert_eq!(req.timeseries[0].labels, labels!("__name__" => "counter-1"));
    assert_eq!(req.timeseries[0].samples.len(), 1);
    assert_eq!(req.timeseries[0].samples[0].value, 26.0);

    assert_eq!(req.timeseries[1].labels, labels!("__name__" => "counter-2"));
    assert_eq!(req.timeseries[1].samples.len(), 1);
    assert_eq!(req.timeseries[1].samples[0].value, 27.0);
}

#[tokio::test]
async fn doesnt_aggregate_batches() {
    let outputs = send_request(
        indoc! {"
            batch:
              max_events: 3
              aggregate: false
        "},
        vec![
            create_inc_event("counter-1".into(), 12.0),
            create_inc_event("counter-1".into(), 14.0),
            create_inc_event("counter-2".into(), 13.0),
            create_inc_event("counter-2".into(), 14.0),
        ],
    )
    .await;

    assert_eq!(outputs.len(), 2);

    // The first three metrics are in the first batch.
    let (_, req) = &outputs[0];
    assert_eq!(req.timeseries.len(), 2);
    assert_eq!(req.timeseries[0].labels, labels!("__name__" => "counter-1"));
    assert_eq!(req.timeseries[0].samples.len(), 2);
    assert_eq!(req.timeseries[0].samples[0].value, 12.0);
    assert_eq!(req.timeseries[0].samples[1].value, 26.0);

    assert_eq!(req.timeseries[1].labels, labels!("__name__" => "counter-2"));
    assert_eq!(req.timeseries[1].samples.len(), 1);
    assert_eq!(req.timeseries[1].samples[0].value, 13.0);

    // The last metric is in the last batch.
    let (_, req) = &outputs[1];
    assert_eq!(req.timeseries[0].labels, labels!("__name__" => "counter-2"));
    assert_eq!(req.timeseries[0].samples.len(), 1);
    assert_eq!(req.timeseries[0].samples[0].value, 27.0);
}

async fn send_request(config: &str, events: Vec<Event>) -> Vec<(HeaderMap, proto::WriteRequest)> {
    assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let (_guard, addr) = test_util::addr::next_addr();
        let (rx, trigger, server) = build_test_server(addr);
        tokio::spawn(server);

        let config = indoc::formatdoc! {r#"
            endpoint: "http://{addr}/write"
            {config}"#};
        let config: RemoteWriteConfig = serde_yaml::from_str(&config).unwrap();
        let cx = SinkContext::default();

        let (sink, _) = config.build(cx).await.unwrap();
        sink.run_events(events).await.unwrap();

        drop(trigger);

        rx.map(|(parts, body)| {
            assert_eq!(parts.method, "POST");
            assert_eq!(parts.uri.path(), "/write");
            let headers = parts.headers;
            assert_eq!(headers["x-prometheus-remote-write-version"], "0.1.0");
            assert_eq!(headers["content-encoding"], "snappy");
            assert_eq!(headers["content-type"], "application/x-protobuf");

            if config.auth.is_some() {
                assert!(headers.contains_key("authorization"));
            }

            let decoded = snap::raw::Decoder::new()
                .decompress_vec(&body)
                .expect("Invalid snappy compressed data");
            let request =
                proto::WriteRequest::decode(Bytes::from(decoded)).expect("Invalid protobuf");
            (headers, request)
        })
        .collect::<Vec<_>>()
        .await
    })
    .await
}

pub(super) fn create_event(name: String, value: f64) -> Event {
    Metric::new(name, MetricKind::Absolute, MetricValue::Gauge { value })
        .with_tags(Some(metric_tags!(
            "region" => "us-west-1",
            "production" => "true",
        )))
        .with_timestamp(Some(chrono::Utc::now()))
        .into()
}

fn create_inc_event(name: String, value: f64) -> Event {
    Metric::new(
        name,
        MetricKind::Incremental,
        MetricValue::Counter { value },
    )
    .with_timestamp(Some(chrono::Utc::now()))
    .into()
}

#[tokio::test]
async fn conflicting_auth_headers_rejected() {
    let config = indoc! {r#"
        endpoint: "http://localhost:9090/api/v1/write"
        request:
          headers:
            Authorization: "Bearer my-token"
        auth:
          strategy: "bearer"
          token: "another-token"
    "#};

    let config: RemoteWriteConfig = serde_yaml::from_str(config).unwrap();
    let cx = SinkContext::default();

    let result = config.build(cx).await;
    match result {
        Err(error) => {
            let error_msg = error.to_string();
            assert!(
                error_msg
                    .contains("Authorization header can not be used with defined auth options"),
                "Expected auth conflict error, got: {error_msg}"
            );
        }
        Ok(_) => panic!("Expected an error for conflicting auth settings, but build succeeded"),
    }
}

/// A single Remote Write v1 request with classic and native histograms in the same family,
/// with two native histogram timestamps. Shared with the real Prometheus integration test.
#[cfg(any(
    feature = "sources-prometheus_remote_write",
    feature = "prometheus-integration-tests"
))]
pub(super) fn mixed_histogram_request(timestamp: i64) -> proto::WriteRequest {
    let mut request = proto::WriteRequest::default();
    request.metadata.push(proto::MetricMetadata {
        r#type: proto::MetricType::Histogram as i32,
        metric_family_name: "pass_through_latency".into(),
        ..Default::default()
    });
    for (suffix, le, value) in [
        ("_bucket", Some("+Inf"), 3.0),
        ("_sum", None, 8.0),
        ("_count", None, 3.0),
    ] {
        let mut labels = labels!("__name__" => format!("pass_through_latency{suffix}"));
        if let Some(le) = le {
            labels.push(proto::Label {
                name: "le".into(),
                value: le.into(),
            });
        }
        request.timeseries.push(proto::TimeSeries {
            labels,
            samples: vec![proto::Sample { value, timestamp }],
            ..Default::default()
        });
    }
    request.timeseries.push(proto::TimeSeries {
        labels: labels!("__name__" => "pass_through_latency"),
        histograms: (0..2)
            .map(|i| proto::Histogram {
                count: Some(proto::histogram::Count::CountInt(
                    6 + u64::try_from(i).unwrap(),
                )),
                sum: 9.0 + f64::from(i),
                schema: 0,
                zero_threshold: 0.001,
                zero_count: Some(proto::histogram::ZeroCount::ZeroCountInt(1)),
                positive_spans: vec![proto::BucketSpan {
                    offset: 1,
                    length: 2,
                }],
                positive_deltas: vec![2 + i64::from(i), -1 - i64::from(i)],
                positive_counts: vec![],
                negative_spans: vec![proto::BucketSpan {
                    offset: 0,
                    length: 1,
                }],
                negative_deltas: vec![2],
                negative_counts: vec![],
                reset_hint: proto::histogram::ResetHint::No as i32,
                timestamp: timestamp + i64::from(i) * 1000,
            })
            .collect(),
        ..Default::default()
    });
    request
}

#[cfg(feature = "sources-prometheus_remote_write")]
#[tokio::test]
async fn aggregates_classic_and_native_histograms_separately() {
    let input = mixed_histogram_request(1_700_000_000_000);
    let events = crate::sources::prometheus::parser::parse_request(
        input.clone(),
        crate::sources::prometheus::parser::MetadataConflictStrategy::Reject,
        false,
    )
    .unwrap();

    let output = send_request("", events).await;
    assert_eq!(output.len(), 1);
    let output = &output[0].1;
    assert_eq!(output.timeseries.len(), input.timeseries.len());
    for expected in &input.timeseries {
        let mut expected = expected.clone();
        if let Some(latest) = expected.histograms.last().cloned() {
            expected.histograms = vec![latest];
        }
        let actual = output
            .timeseries
            .iter()
            .find(|ts| ts.labels == expected.labels)
            .unwrap();
        assert_eq!(actual, &expected);
    }
}

#[cfg(feature = "sources-prometheus_remote_write")]
#[tokio::test]
async fn native_histogram_pass_through() {
    let mut input = mixed_histogram_request(1_700_000_000_000);
    input.timeseries.push(proto::TimeSeries {
        labels: labels!("__name__" => "pass_through_latency", "encoding" => "float"),
        histograms: vec![proto::Histogram {
            count: Some(proto::histogram::Count::CountFloat(4.5)),
            sum: 3.0,
            zero_threshold: 0.001,
            zero_count: Some(proto::histogram::ZeroCount::ZeroCountFloat(0.5)),
            positive_spans: vec![proto::BucketSpan {
                offset: 1,
                length: 1,
            }],
            positive_counts: vec![2.5],
            negative_spans: vec![proto::BucketSpan {
                offset: 0,
                length: 1,
            }],
            negative_counts: vec![1.5],
            timestamp: 1_700_000_000_000,
            ..Default::default()
        }],
        ..Default::default()
    });
    let events = crate::sources::prometheus::parser::parse_request(
        input.clone(),
        crate::sources::prometheus::parser::MetadataConflictStrategy::Reject,
        false,
    )
    .unwrap();
    let output = send_request("batch:\n  aggregate: false", events).await;
    assert_eq!(output.len(), 1);
    let output = &output[0].1;
    assert_eq!(output.timeseries.len(), input.timeseries.len());
    for expected in &input.timeseries {
        let actual = output
            .timeseries
            .iter()
            .find(|ts| ts.labels == expected.labels)
            .unwrap();
        assert_eq!(actual, expected);
    }
}
