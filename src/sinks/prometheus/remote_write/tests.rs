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
async fn preserves_absolute_stale_markers_on_the_wire() {
    let stale = f64::from_bits(0x7ff0_0000_0000_0002);
    let mut events = Vec::new();
    for (timestamp, value) in [(1000, 10.0), (1001, stale), (1002, 1.0)] {
        for (name, sample) in [
            ("load", MetricValue::Gauge { value }),
            ("hits", MetricValue::Counter { value }),
        ] {
            events.push(
                Metric::new(name, MetricKind::Absolute, sample)
                    .with_tags(Some(metric_tags!("instance" => "app")))
                    .with_timestamp(chrono::DateTime::from_timestamp_millis(timestamp))
                    .into(),
            );
        }
    }

    let outputs = send_request("batch: { aggregate: false }", events).await;
    assert_eq!(outputs.len(), 1);
    let series = &outputs[0].1.timeseries;
    assert_eq!(series.len(), 2);
    for (series, name) in series.iter().zip(["load", "hits"]) {
        assert_eq!(
            series.labels,
            labels!("__name__" => name, "instance" => "app")
        );
        let samples = &series.samples;
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].value, 10.0);
        assert_eq!(samples[1].value.to_bits(), 0x7ff0_0000_0000_0002);
        assert_eq!(samples[2].value, 1.0);
        assert_eq!(samples[0].timestamp, 1000);
        assert_eq!(samples[1].timestamp, 1001);
        assert_eq!(samples[2].timestamp, 1002);
    }
}

#[tokio::test]
async fn omits_empty_labels_after_tenant_routing() {
    let stale = f64::from_bits(0x7ff0_0000_0000_0002);
    let live = metric_tags!("instance" => "app", "route" => "", "zone" => "");
    let recovered = metric_tags!("instance" => "app", "route" => "");
    let events = [
        (1000, 10.0, live.clone()),
        (1001, stale, live),
        (1002, 1.0, recovered),
    ]
    .into_iter()
    .map(|(timestamp, value, tags)| {
        Metric::new("load", MetricKind::Absolute, MetricValue::Gauge { value })
            .with_tags(Some(tags))
            .with_timestamp(chrono::DateTime::from_timestamp_millis(timestamp))
            .into()
    })
    .collect();

    let outputs = send_request(
        indoc! {r#"
            tenant_id: "tenant-{{tags.route}}-app"
            batch: { aggregate: false }
        "#},
        events,
    )
    .await;
    assert_eq!(outputs.len(), 1);
    let (headers, request) = &outputs[0];
    assert_eq!(headers["x-scope-orgid"], "tenant--app");
    assert_eq!(request.timeseries.len(), 1);
    let series = &request.timeseries[0];
    assert_eq!(
        series.labels,
        labels!("__name__" => "load", "instance" => "app")
    );
    assert_eq!(
        series
            .samples
            .iter()
            .map(|sample| (sample.timestamp, sample.value.to_bits()))
            .collect::<Vec<_>>(),
        [
            (1000, 10.0_f64.to_bits()),
            (1001, stale.to_bits()),
            (1002, 1.0_f64.to_bits()),
        ]
    );
}

#[tokio::test]
async fn aggregates_empty_and_absent_labels_as_one_series() {
    let events = [1000, 1001, 1002]
        .into_iter()
        .map(|timestamp| {
            Metric::new(
                "load",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            )
            .with_tags((timestamp != 1001).then(|| metric_tags!("zone" => "")))
            .with_timestamp(chrono::DateTime::from_timestamp_millis(timestamp))
            .into()
        })
        .collect();

    let outputs = send_request("", events).await;
    assert_eq!(outputs.len(), 1);
    let series = &outputs[0].1.timeseries;
    assert_eq!(series.len(), 1);
    assert_eq!(series[0].labels, labels!("__name__" => "load"));
    assert_eq!(series[0].samples.len(), 1);
    assert_eq!(series[0].samples[0].timestamp, 1002);
}

#[tokio::test]
async fn accumulates_empty_and_absent_labels_per_tenant() {
    let events = [(1000, 10.0), (2000, 7.0), (1001, 1.0)]
        .into_iter()
        .map(|(timestamp, value)| {
            Metric::new(
                "hits",
                MetricKind::Incremental,
                MetricValue::Counter { value },
            )
            .with_tags((timestamp != 1001).then(|| metric_tags!("zone" => "")))
            .with_timestamp(chrono::DateTime::from_timestamp_millis(timestamp))
            .into()
        })
        .collect();

    let outputs = send_request(
        indoc! {r#"
            tenant_id: "tenant-%S"
            batch: { aggregate: false }
        "#},
        events,
    )
    .await;
    assert_eq!(outputs.len(), 2);
    for (tenant, expected) in [("tenant-01", vec![10.0, 11.0]), ("tenant-02", vec![7.0])] {
        let (_, request) = outputs
            .iter()
            .find(|(headers, _)| headers["x-scope-orgid"] == tenant)
            .unwrap();
        assert_eq!(request.timeseries.len(), 1);
        let series = &request.timeseries[0];
        assert_eq!(series.labels, labels!("__name__" => "hits"));
        let values: Vec<_> = series.samples.iter().map(|sample| sample.value).collect();
        assert_eq!(values, expected);
    }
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
