use std::time::Duration;

use criterion::{BatchSize, Criterion, Throughput, criterion_group};
use vector_buffers::{Bufferable, encoding::Encodable};
use vector_core::event::{EventArray, EventMetadata, LogEvent};
use vrl::value::Value;

use super::json_size::{flat, large, nested};

const EVENTS: usize = 100;

fn disk_buffer(c: &mut Criterion) {
    for (name, json) in [("flat", flat()), ("nested", nested()), ("large", large())] {
        let log = LogEvent::from_parts(Value::from(json), EventMetadata::default());
        let events = EventArray::Logs(vec![log; EVENTS]);
        let encode = |events: EventArray| {
            let mut buffer = Vec::new();
            assert!(events.encode_recoverable(&mut buffer).is_ok());
            buffer
        };
        let encoded = encode(events.clone());

        let mut group = c.benchmark_group(format!("vector_core::event::disk_buffer/{name}"));
        group.throughput(Throughput::Elements(EVENTS as u64));
        group.bench_function("encode", |b| {
            b.iter_batched(|| events.clone(), encode, BatchSize::LargeInput);
        });
        group.bench_function("decode", |b| {
            b.iter_with_large_drop(|| {
                EventArray::decode(EventArray::get_metadata(), &*encoded).unwrap()
            });
        });
        group.finish();
    }
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(5))
        .sample_size(50);
    targets = disk_buffer
);
