#![allow(clippy::unwrap_used)]

use bytes::BytesMut;
use codecs::{
    NativeJsonDeserializerConfig, NativeJsonSerializerConfig, decoding::format::Deserializer as _,
};
use rstest::rstest;
use serde_json::json;
use similar_asserts::assert_eq;
use tokio_util::codec::Encoder as _;
use vector_core::{
    buckets,
    config::LogNamespace,
    event::{DatadogMetricOriginMetadata, Event, EventMetadata, Metric, MetricKind, MetricValue},
};

fn assert_roundtrip(input_event: &Event, expected_json_value: &serde_json::Value) {
    let mut bytes = BytesMut::new();
    NativeJsonSerializerConfig
        .build()
        .encode(input_event.clone(), &mut bytes)
        .unwrap();
    let json_value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(&json_value, expected_json_value);

    let events = NativeJsonDeserializerConfig::default()
        .build()
        .parse(bytes.freeze(), LogNamespace::Vector)
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(&events[0], input_event);
}

#[test]
fn histogram_metric_roundtrip() {
    let histogram_event = Event::from(Metric::new_with_metadata(
        "histogram",
        MetricKind::Absolute,
        MetricValue::AggregatedHistogram {
            count: u64::MAX,
            sum: Some(1.0),
            buckets: buckets!(
                f64::NEG_INFINITY => 10, f64::MIN => 10, 1.5 => 10,
                f64::MAX => 10, f64::INFINITY => 10
            ),
        },
        EventMetadata::default().with_source_event_id(None),
    ));

    assert_roundtrip(
        &histogram_event,
        &json!({
            "event": {
                "metric": {
                    "aggregatedHistogram3": {
                        "buckets": [
                            {"count": "10", "upperLimit": "-Infinity"},
                            {"count": "10", "upperLimit": f64::MIN},
                            {"count": "10", "upperLimit": 1.5},
                            {"count": "10", "upperLimit": f64::MAX},
                            {"count": "10", "upperLimit": "Infinity"}
                        ],
                        "count": "18446744073709551615",
                        "sum": 1.0
                    },
                    "kind": "Absolute",
                    "metadataFull": {"value": {"map": {}}},
                    "name": "histogram"
                }
            }
        }),
    );
}

// ProtoJSON omits a zero-valued sum. Only sumMissing distinguishes an absent sum from zero.
#[rstest]
#[case::missing(None, &json!({"sumMissing": true}))]
#[case::zero(Some(0.0), &json!({}))]
fn histogram_optional_sum_metric_roundtrip(
    #[case] sum: Option<f64>,
    #[case] expected_sum_fields: &serde_json::Value,
) {
    let histogram_event = Event::from(Metric::new_with_metadata(
        "histogram",
        MetricKind::Absolute,
        MetricValue::AggregatedHistogram {
            count: 3,
            sum,
            buckets: buckets!(1.0 => 1, 2.0 => 2),
        },
        EventMetadata::default().with_source_event_id(None),
    ));
    let mut histogram = json!({
        "buckets": [
            {"count": "1", "upperLimit": 1.0},
            {"count": "2", "upperLimit": 2.0}
        ],
        "count": "3"
    });
    histogram
        .as_object_mut()
        .unwrap()
        .extend(expected_sum_fields.as_object().unwrap().clone());

    assert_roundtrip(
        &histogram_event,
        &json!({
            "event": {
                "metric": {
                    "aggregatedHistogram3": histogram,
                    "kind": "Absolute",
                    "metadataFull": {"value": {"map": {}}},
                    "name": "histogram"
                }
            }
        }),
    );
}

#[rstest]
#[case::absent(None, None, &json!({"value": {"map": {}}}))]
#[case::present(Some(7), Some("byte"), &json!({
    "value": {"map": {}},
    "datadogOriginMetadata": {"metricType": 7},
    "datadogMetricUnit": "byte"
}))]
#[case::zero_and_empty(Some(0), Some(""), &json!({
    "value": {"map": {}},
    "datadogOriginMetadata": {"metricType": 0},
    "datadogMetricUnit": ""
}))]
fn metric_metadata_roundtrip(
    #[case] metric_type: Option<i32>,
    #[case] metric_unit: Option<&str>,
    #[case] expected_metadata: &serde_json::Value,
) {
    let mut metadata = EventMetadata::default().with_source_event_id(None);
    if let Some(metric_type) = metric_type {
        metadata = metadata.with_origin_metadata(
            DatadogMetricOriginMetadata::new(None, None, None).with_metric_type(Some(metric_type)),
        );
    }
    if let Some(unit) = metric_unit {
        metadata.set_datadog_metric_unit(unit);
    }
    let event = Event::from(Metric::new_with_metadata(
        "requests",
        MetricKind::Absolute,
        MetricValue::Counter { value: 1.0 },
        metadata,
    ));

    assert_roundtrip(
        &event,
        &json!({
            "event": {
                "metric": {
                    "name": "requests",
                    "kind": "Absolute",
                    "counter": {"value": 1.0},
                    "metadataFull": expected_metadata
                }
            }
        }),
    );
}
