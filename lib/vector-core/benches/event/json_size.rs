use std::time::Duration;

use criterion::{BatchSize, Criterion, criterion_group};
use serde_json::json;
use vector_core::{
    EstimatedJsonEncodedSizeOf,
    event::{EventMetadata, LogEvent, Metric, MetricKind, MetricTags, MetricValue},
};
use vrl::{path, value::Value};

fn flat() -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for i in 0..10 {
        map.insert(
            format!("string_field_{i}"),
            json!(format!("some value number {i}")),
        );
        map.insert(format!("int_field_{i}"), json!(i * 1_234_567));
        map.insert(format!("float_field_{i}"), json!(f64::from(i) * 1.5));
    }
    map.insert("host".into(), json!("ip-10-0-0-1.ec2.internal"));
    map.insert("message".into(), json!("GET /api/v1/users 200 13ms"));
    serde_json::Value::Object(map)
}

fn nested() -> serde_json::Value {
    json!({
        "message": "GET /api/v1/users?page=2 HTTP/1.1 200 1534 13ms",
        "host": "ip-10-0-0-1.ec2.internal",
        "status": "info",
        "service": "users-api",
        "kubernetes": {
            "pod_name": "users-api-7d9f8b6c5-x2k4p",
            "pod_namespace": "production",
            "pod_uid": "0f6c1a8e-2b1d-4c3e-9f7a-1234567890ab",
            "pod_ip": "10.0.12.34",
            "pod_labels": {
                "app": "users-api", "version": "1.42.0", "tier": "backend",
                "team": "identity", "env": "prod", "pod-template-hash": "7d9f8b6c5"
            },
            "pod_annotations": {
                "ad.datadoghq.com/users-api.logs": "[{\"source\":\"go\"}]",
                "kubernetes.io/psp": "eks.privileged",
                "prometheus.io/scrape": "true", "prometheus.io/port": "9090"
            },
            "container_name": "users-api",
            "container_image": "registry.example.com/users-api:1.42.0",
            "node_labels": {
                "kubernetes.io/arch": "amd64", "kubernetes.io/os": "linux",
                "node.kubernetes.io/instance-type": "m5.2xlarge",
                "topology.kubernetes.io/zone": "us-east-1a"
            }
        },
        "http": {
            "method": "GET", "url": "/api/v1/users?page=2", "status_code": 200,
            "duration_ms": 13.37, "bytes": 1534,
            "request_headers": {
                "accept": "application/json", "user-agent": "curl/8.4.0",
                "x-request-id": "5b8f7a2e-1c3d-4e5f-8a9b-0c1d2e3f4a5b",
                "x-forwarded-for": "203.0.113.7", "host": "users.example.com"
            },
            "response_headers": {
                "content-type": "application/json", "content-length": "1534",
                "cache-control": "no-cache"
            }
        },
        "usr": {"id": 123_456, "email": "someone@example.com", "roles": ["admin", "dev"]},
        "dd": {"trace_id": "1234567890123456789", "span_id": "987654321987654321"}
    })
}

/// 20 copies of `nested` under distinct keys, ~25KB of JSON.
fn large() -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for i in 0..20 {
        map.insert(format!("service_{i}"), nested());
    }
    map.insert("host".into(), json!("ip-10-0-0-1.ec2.internal"));
    serde_json::Value::Object(map)
}

/// A value whose size was already estimated once, as after the source emitted it.
fn measured(json: &serde_json::Value) -> Value {
    let value = Value::from(json.clone());
    let _ = value.estimated_json_encoded_size_of();
    value
}

/// Wraps the value as a remap output does, then estimates its size. The event is
/// returned so that criterion drops it outside of the timed section.
fn measure(value: Value) -> (usize, LogEvent) {
    let event = LogEvent::from_parts(value, EventMetadata::default());
    (event.estimated_json_encoded_size_of().get(), event)
}

fn json_size(c: &mut Criterion) {
    for (name, json) in [("flat", flat()), ("nested", nested()), ("large", large())] {
        let mut group = c.benchmark_group(format!("vector_core::event::json_size/{name}"));
        let text = serde_json::to_string(&json).unwrap();
        let fresh = Value::from(json.clone());
        let measured = measured(&json);

        group.bench_function("decode", |b| {
            b.iter_with_large_drop(|| serde_json::from_str::<Value>(&text).unwrap());
        });

        group.bench_function("cold_measure", |b| {
            b.iter_batched(|| fresh.clone(), measure, BatchSize::SmallInput);
        });

        // A remap that only reads or routes: the event goes through
        // `into_parts`/`from_parts` unchanged.
        group.bench_function("roundtrip_unchanged", |b| {
            b.iter_batched(|| measured.clone(), measure, BatchSize::SmallInput);
        });

        group.bench_function("remap_top_level", |b| {
            b.iter_batched(
                || measured.clone(),
                |mut value| {
                    value.insert(path!("env"), "prod");
                    value.remove(path!("host"), false);
                    measure(value)
                },
                BatchSize::SmallInput,
            );
        });

        if name != "flat" {
            group.bench_function("remap_nested", |b| {
                b.iter_batched(
                    || measured.clone(),
                    |mut value| {
                        value.insert(path!("env"), "prod");
                        value.remove(path!("host"), false);
                        if name == "large" {
                            value.insert(
                                path!("service_3", "kubernetes", "pod_labels", "owner"),
                                "infra",
                            );
                            value.insert(path!("service_3", "http", "status_code"), 500);
                        } else {
                            value.insert(path!("kubernetes", "pod_labels", "owner"), "infra");
                            value.insert(path!("http", "status_code"), 500);
                        }
                        measure(value)
                    },
                    BatchSize::SmallInput,
                );
            });
        }

        group.finish();
    }
}

/// A counter with 30 tags, as received from an OpenTelemetry source, whose size was already
/// estimated once.
fn measured_metric() -> Metric {
    let metric = new_metric();
    let _ = metric.estimated_json_encoded_size_of();
    metric
}

/// A counter with 30 tags, as built by a source, whose size was never estimated.
fn new_metric() -> Metric {
    let tags = (0..30)
        .map(|i| {
            (
                format!("attribute_{i}"),
                format!("some attribute value {i}"),
            )
        })
        .collect::<MetricTags>();
    Metric::new(
        "http.server.request.duration",
        MetricKind::Incremental,
        MetricValue::Counter { value: 1.0 },
    )
    .with_namespace(Some("otel"))
    .with_tags(Some(tags))
}

fn metric_json_size(c: &mut Criterion) {
    let mut group = c.benchmark_group("vector_core::event::json_size/metric");
    let metric = measured_metric();

    // A processor that does not change the metric: measured on input and on output.
    group.bench_function("boundary_unchanged", |b| {
        b.iter(|| {
            metric.estimated_json_encoded_size_of().get()
                + metric.estimated_json_encoded_size_of().get()
        });
    });

    // A processor that changes one tag: measured on input, then on output.
    group.bench_function("boundary_replace_tag", |b| {
        b.iter_batched(
            || metric.clone(),
            |mut metric| {
                let received = metric.estimated_json_encoded_size_of().get();
                metric.replace_tag("pipeline_stage".into(), "aggregated".into());
                (
                    received + metric.estimated_json_encoded_size_of().get(),
                    metric,
                )
            },
            BatchSize::SmallInput,
        );
    });

    // A processor that keeps only some tags: measured on input, then on output.
    group.bench_function("boundary_retain_tags", |b| {
        b.iter_batched(
            || metric.clone(),
            |mut metric| {
                let received = metric.estimated_json_encoded_size_of().get();
                if let Some(tags) = metric.tags_mut() {
                    tags.retain(|key, _| key.ends_with('0'));
                }
                (
                    received + metric.estimated_json_encoded_size_of().get(),
                    metric,
                )
            },
            BatchSize::SmallInput,
        );
    });

    // A source measuring a metric it just built.
    group.bench_function("new_metric", |b| {
        b.iter_batched(
            new_metric,
            |metric| (metric.estimated_json_encoded_size_of().get(), metric),
            BatchSize::SmallInput,
        );
    });

    // A source building a metric, then measuring it. Tags may track their size while they are
    // built, so this includes the cost of building them.
    group.bench_function("build_and_measure", |b| {
        b.iter_with_large_drop(|| {
            let metric = new_metric();
            (metric.estimated_json_encoded_size_of().get(), metric)
        });
    });

    // A metric rebuilt from the parts of a measured one, as aggregations do.
    group.bench_function("from_parts", |b| {
        b.iter_batched(
            || metric.clone().into_parts(),
            |(series, data, metadata)| {
                let metric = Metric::from_parts(series, data, metadata);
                (metric.estimated_json_encoded_size_of().get(), metric)
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(2))
        .measurement_time(Duration::from_secs(5))
        .noise_threshold(0.02)
        .sample_size(100);
    targets = json_size, metric_json_size
);
