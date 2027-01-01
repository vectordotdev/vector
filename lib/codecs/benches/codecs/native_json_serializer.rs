use bytes::BytesMut;
use codecs::NativeJsonSerializer;
use criterion::{BatchSize, Criterion, Throughput, criterion_group};
use tokio_util::codec::Encoder as _;
use vector_core::event::{Event, LogEvent};

const LOG: &str = r#"{"timestamp":"2026-12-07T10:15:42.123Z","level":"info","service":"checkout","host":"web-12","method":"GET","path":"/api/v1/orders","status":200,"latency_ms":123,"user_id":834512,"message":"request completed in time","http":{"request":{"headers":{"user-agent":"curl/8.4.0","accept":"*/*"}},"response":{"bytes":512}},"tags":["a","b","c"]}"#;

fn native_json_serializer(c: &mut Criterion) {
    let mut group = c.benchmark_group("vector::codecs::encoding::NativeJsonSerializer");
    let value: serde_json::Value = serde_json::from_str(LOG).unwrap();
    let event = Event::Log(LogEvent::from(vrl::value::Value::from(value)));
    group.throughput(Throughput::Elements(1));
    group.bench_function("log", |b| {
        b.iter_batched(
            || (event.clone(), BytesMut::new()),
            |(event, mut buffer)| NativeJsonSerializer.encode(event, &mut buffer).unwrap(),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

criterion_group!(
    name = benches;
    config = Criterion::default();
    targets = native_json_serializer
);
