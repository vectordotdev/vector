use std::{collections::HashMap, net::ToSocketAddrs, ops::Range, time::Duration};

use futures::StreamExt as _;
use prost::Message as _;
use serde_json::Value;
use vector_lib::prometheus::parser::proto;

use super::tests::*;
use crate::{
    SourceSender,
    config::{SinkConfig as _, SinkContext, SourceConfig as _, SourceContext},
    event::{Event, metric::MetricValue},
    sinks::{
        influxdb::test_util::{cleanup_v1, format_timestamp, onboarding_v1, query_v1},
        prometheus::remote_write::config::RemoteWriteConfig,
        util::HttpEndpoint,
    },
    sources::prometheus::PrometheusRemoteWriteConfig,
    test_util::{
        components::{HTTP_SINK_TAGS, assert_sink_compliance},
        retry_until, wait_for_tcp,
    },
    tls::{self, TlsConfig},
};

const HTTP_URL: &str = "http://influxdb-v1:8086";
const HTTPS_URL: &str = "https://influxdb-v1-tls:8087";

#[tokio::test]
async fn insert_metrics_over_http() {
    insert_metrics(HTTP_URL).await;
}

#[tokio::test]
async fn insert_metrics_over_https() {
    insert_metrics(HTTPS_URL).await;
}

async fn insert_metrics(url: &str) {
    assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let database = onboarding_v1(url).await;

        let cx = SinkContext::default();

        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse(&format!("{url}/api/v1/prom/write?db={database}"))
                .unwrap(),
            tls: Some(TlsConfig {
                ca_file: Some(tls::TEST_PEM_CA_PATH.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let events = create_events(0..5, |n| n * 11.0);

        let (sink, _) = config.build(cx).await.expect("error building config");
        sink.run_events(events.clone()).await.unwrap();

        let result = query(url, &format!("show series on {database}")).await;

        let values = &result["results"][0]["series"][0]["values"];
        assert_eq!(values.as_array().unwrap().len(), 5);

        for event in events {
            let metric = event.into_metric();
            let result = query(
                url,
                &format!(r#"SELECT * FROM "{database}".."{}""#, metric.name()),
            )
            .await;

            let metrics = decode_metrics(&result["results"][0]["series"][0]);
            assert_eq!(metrics.len(), 1);
            let output = &metrics[0];

            match metric.value() {
                MetricValue::Gauge { value } => {
                    assert_eq!(output["value"].as_f64().unwrap(), *value);
                }
                _ => panic!("Unhandled metric value, fix the test"),
            }
            for (tag, value) in metric.tags().unwrap().iter_single() {
                assert_eq!(output[tag], Value::String(value.to_string()));
            }
            let timestamp =
                format_timestamp(metric.timestamp().unwrap(), chrono::SecondsFormat::Millis);
            assert_eq!(output["time"], Value::String(timestamp));
        }

        cleanup_v1(url, &database).await;
    })
    .await;
}

async fn query(url: &str, query: &str) -> Value {
    let result = query_v1(url, query).await;
    let text = result.text().await.unwrap();
    serde_json::from_str(&text).expect("error when parsing InfluxDB response JSON")
}

fn decode_metrics(data: &Value) -> Vec<HashMap<String, Value>> {
    let data = data.as_object().expect("Data is not an object");
    let columns = data["columns"].as_array().expect("Columns is not an array");
    data["values"]
        .as_array()
        .expect("Values is not an array")
        .iter()
        .map(|values| {
            columns
                .iter()
                .zip(values.as_array().unwrap().iter())
                .map(|(column, value)| (column.as_str().unwrap().to_owned(), value.clone()))
                .collect()
        })
        .collect()
}

fn create_events(name_range: Range<i32>, value: impl Fn(f64) -> f64) -> Vec<Event> {
    name_range
        .map(move |num| create_event(format!("metric_{num}"), value(f64::from(num))))
        .collect()
}

/// Verify Prometheus → Vector → Prometheus preserves two native histogram timestamps alongside classic samples.
#[tokio::test]
async fn native_histogram_prometheus_pass_through() {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let timestamp = (chrono::Utc::now().timestamp() - 10) * 1000;
    let mut input = mixed_histogram_request(timestamp);
    for series in &mut input.timeseries {
        series.labels.push(proto::Label {
            name: "test_run".into(),
            value: timestamp.to_string(),
        });
    }
    let address = std::env::var("NATIVE_HISTOGRAM_RECEIVE_ADDRESS")
        .unwrap_or_else(|_| "127.0.0.1:9103".into())
        .to_socket_addrs()
        .unwrap()
        .next()
        .unwrap();
    let (tx, events) = SourceSender::new_test();
    let source: PrometheusRemoteWriteConfig =
        serde_yaml::from_str(&format!("address: {address}\npath: /api/v1/write")).unwrap();
    let source = tokio::spawn(
        source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap(),
    );
    wait_for_tcp(address).await;

    let sink: RemoteWriteConfig = serde_yaml::from_str(&format!(
        "endpoint: {}/api/v1/write\nbatch:\n  aggregate: false",
        native_prometheus_url("receiver"),
    ))
    .unwrap();
    let (sink, _) = sink.build(SinkContext::default()).await.unwrap();
    let sink = tokio::spawn(sink.run(events.map(Into::into)));

    let body = snap::raw::Encoder::new()
        .compress_vec(&input.encode_to_vec())
        .unwrap();
    client
        .post(format!("{}/api/v1/write", native_prometheus_url("sender")))
        .header("Content-Type", "application/x-protobuf")
        .header("Content-Encoding", "snappy")
        .header("X-Prometheus-Remote-Write-Version", "0.1.0")
        .body(body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_prometheus_histogram_samples(&client, &input).await;
    source.abort();
    sink.abort();
}

async fn assert_prometheus_histogram_samples(
    client: &reqwest::Client,
    input: &proto::WriteRequest,
) {
    for expected in &input.timeseries {
        let selector = expected
            .labels
            .iter()
            .map(|label| format!(r#"{}="{}""#, label.name, label.value))
            .collect::<Vec<_>>()
            .join(",");
        let field = if expected.samples.is_empty() {
            "histograms"
        } else {
            "values"
        };
        let expected_points = expected.samples.len() + expected.histograms.len();
        let response = retry_until(
            || async {
                let response: Value = client
                    .get(format!(
                        "{}/api/v1/query",
                        native_prometheus_url("receiver")
                    ))
                    .query(&[("query", format!("{{{selector}}}[5m]"))])
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                match response["data"]["result"][0][field].as_array() {
                    Some(points) if points.len() >= expected_points => Ok(response),
                    _ => Err(()),
                }
            },
            Duration::from_millis(100),
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(response["status"], "success");
        let series = response["data"]["result"].as_array().unwrap();
        assert_eq!(series.len(), 1, "{selector}: {response}");
        let points = series[0][field].as_array().unwrap();
        assert_eq!(points.len(), expected_points, "{selector}: {response}");
        for (point, sample) in points.iter().zip(&expected.samples) {
            assert_eq!(
                point[0].as_f64().unwrap(),
                f64::from(u32::try_from(sample.timestamp / 1000).unwrap())
            );
            assert_eq!(
                point[1].as_str().unwrap().parse::<f64>().unwrap(),
                sample.value
            );
        }
        for (point, histogram) in points.iter().zip(&expected.histograms) {
            assert_eq!(
                point[0].as_f64().unwrap(),
                f64::from(u32::try_from(histogram.timestamp / 1000).unwrap())
            );
            let proto::histogram::Count::CountInt(count) = histogram.count.unwrap() else {
                panic!("fixture must use integer histograms");
            };
            assert_eq!(point[1]["count"], count.to_string());
            assert_eq!(point[1]["sum"], histogram.sum.to_string());
        }
    }
}

fn native_prometheus_url(role: &str) -> String {
    std::env::var(format!("NATIVE_HISTOGRAM_{}_URL", role.to_uppercase()))
        .unwrap_or_else(|_| format!("http://prometheus-native-{role}:9090"))
}
