use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use vector::{
    event::LogEvent,
    sinks::{
        splunk_hec::{
            common::EndpointTarget,
            logs::{HecLogsProcessedEventMetadata, encoder::HecLogsEncoder},
        },
        util::{encoding::Encoder as _, processed_event::ProcessedEvent},
    },
};
use vector_lib::codecs::{Encoder, JsonSerializerConfig, Transformer};
use vrl::{event_path, value::Value};

const BATCH_SIZE: usize = 100;

fn processed_event(i: usize) -> ProcessedEvent<LogEvent, HecLogsProcessedEventMetadata> {
    let mut log = LogEvent::from(format!("GET /api/v1/items/{i} HTTP/1.1 200 1234"));
    log.insert(event_path!("service"), "checkout");
    log.insert(event_path!("status"), 200);
    log.insert(event_path!("duration_ms"), 12.5);
    log.insert(event_path!("http", "method"), "GET");
    log.insert(event_path!("http", "path"), format!("/api/v1/items/{i}"));
    log.insert(
        event_path!("http", "user_agent"),
        "Mozilla/5.0 (X11; Linux x86_64)",
    );
    log.insert(
        event_path!("tags"),
        vec![Value::from("env:prod"), Value::from("team:core")],
    );

    let mut fields = LogEvent::default();
    fields.insert(event_path!("env"), "prod");

    ProcessedEvent {
        event: log,
        metadata: HecLogsProcessedEventMetadata {
            sourcetype: Some("access_combined".to_owned()),
            source: Some("/var/log/nginx/access.log".to_owned()),
            index: Some("main".to_owned()),
            host: Some(Value::from("web-01")),
            timestamp: Some(1_638_366_107.111),
            fields,
            endpoint_target: EndpointTarget::Event,
        },
    }
}

fn bench_encode_event_json(c: &mut Criterion) {
    let encoder = HecLogsEncoder {
        transformer: Transformer::default(),
        encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
        auto_extract_timestamp: false,
    };
    let mut group = c.benchmark_group("splunk_hec_logs");
    group.throughput(Throughput::Elements(BATCH_SIZE as u64));
    group.bench_function("encode_event_json", |b| {
        b.iter_batched(
            || (0..BATCH_SIZE).map(processed_event).collect(),
            |input| {
                let mut buffer = Vec::new();
                encoder.encode_input(input, &mut buffer).unwrap();
                buffer
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

criterion_group!(benches, bench_encode_event_json);
criterion_main!(benches);
