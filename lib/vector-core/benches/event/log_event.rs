use std::time::Duration;

use chrono::Utc;
use criterion::{
    BatchSize, BenchmarkGroup, Criterion, SamplingMode, criterion_group, measurement::WallTime,
};
use lookup::event_path;
use vector_core::{
    EstimatedJsonEncodedSizeOf,
    event::{LogEvent, Value},
};

fn default_log_event() -> LogEvent {
    let mut log_event = LogEvent::default();
    log_event.insert(event_path!("one"), 1);
    log_event.insert(event_path!("two"), 2);
    log_event.insert(event_path!("three"), 3);
    log_event
}

fn rename_key_flat(c: &mut Criterion) {
    let mut group: BenchmarkGroup<WallTime> =
        c.benchmark_group("vector_core::event::log_event::LogEvent::rename_key_flat");
    group.sampling_mode(SamplingMode::Auto);

    group.bench_function("rename_flat_key (key is present)", move |b| {
        b.iter_batched(
            default_log_event,
            |mut log_event| {
                log_event.rename_key(event_path!("one"), event_path!("1"));
            },
            BatchSize::SmallInput,
        );
    });

    group.bench_function("rename_flat_key (key is NOT present)", move |b| {
        b.iter_batched(
            default_log_event,
            |mut log_event| {
                log_event.rename_key(event_path!("four"), event_path!("4"));
            },
            BatchSize::SmallInput,
        );
    });
}

/// A source's pattern: size the decoded event, add a few top-level fields, size it again.
fn size_after_enrich(c: &mut Criterion) {
    let decoded: Value = serde_json::from_str(
        r#"{"message":"GET /api/v2/series 202 1532 0.003","status":"info","service":"api",
            "host":"i-0abc123","ddsource":"nginx","ddtags":"env:prod,team:core,version:1.2.3",
            "http":{"method":"GET","url":"/api/v2/series","status_code":202,"bytes":1532,
            "useragent":"datadog-agent/7.50.0","referer":"-"},
            "network":{"client":{"ip":"10.0.0.12","port":51234}},
            "duration":3021000,"trace_id":"5523342378923834","span_id":"883423984",
            "user":{"id":"u-123","org":"o-42"},"tags":["a","b","c","d"]}"#,
    )
    .unwrap();

    c.bench_function(
        "vector_core::event::log_event::LogEvent::size_after_enrich",
        move |b| {
            b.iter_batched(
                || {
                    // A freshly decoded event: owned by one `LogEvent`, size computed on receive.
                    let log = LogEvent::from(decoded.clone());
                    log.estimated_json_encoded_size_of();
                    log
                },
                |mut log| {
                    log.try_insert(event_path!("source_type"), "http_server");
                    log.insert(event_path!("timestamp"), Utc::now());
                    log.insert(event_path!("path"), "/v1/input");
                    let size = log.estimated_json_encoded_size_of();
                    (log, size) // dropped outside the measurement
                },
                BatchSize::SmallInput,
            );
        },
    );
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(5))
        .measurement_time(Duration::from_mins(2))
        // degree of noise to ignore in measurements, here 1%
        .noise_threshold(0.01)
        // likelihood of noise registering as difference, here 5%
        .significance_level(0.05)
        // likelihood of capturing the true runtime, here 95%
        .confidence_level(0.95)
        // total number of bootstrap resamples, higher is less noisy but slower
        .nresamples(100_000)
        // total samples to collect within the set measurement time
        .sample_size(150);
    targets = rename_key_flat, size_after_enrich
);
