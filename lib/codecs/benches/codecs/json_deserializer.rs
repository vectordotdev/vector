use bytes::Bytes;
use codecs::{JsonDeserializer, decoding::format::Deserializer as _};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group};
use vector_core::config::LogNamespace;

const FLAT: &str = r#"{"timestamp":"2026-12-07T10:15:42.123Z","level":"info","service":"checkout","host":"web-12","method":"GET","path":"/api/v1/orders","status":200,"latency_ms":123,"user_id":834512,"message":"request completed in time"}"#;
const NESTED: &str = r#"{"kubernetes":{"pod_name":"checkout-7d9f8b6c4d-x2x9z","namespace_name":"prod","labels":{"app":"checkout","tier":"backend","version":"v1.2.3"},"container_name":"app"},"http":{"request":{"method":"POST","path":"/api/v1/orders","headers":{"user-agent":"curl/8.4.0","accept":"*/*"}},"response":{"status":201,"bytes":512}},"tags":["a","b","c"],"duration":0.0123}"#;

fn json_deserializer(c: &mut Criterion) {
    let mut group = c.benchmark_group("vector::codecs::decoding::JsonDeserializer");
    let deserializer = JsonDeserializer::default();
    for (name, input) in [("flat", FLAT), ("nested", NESTED)] {
        let input = Bytes::from_static(input.as_bytes());
        group.throughput(Throughput::Bytes(input.len() as u64));
        for namespace in [LogNamespace::Legacy, LogNamespace::Vector] {
            group.bench_with_input(
                BenchmarkId::new(name, format!("{namespace:?}")),
                &input,
                |b, input| b.iter(|| deserializer.parse(input.clone(), namespace).unwrap()),
            );
        }
    }
    group.finish();
}

criterion_group!(
    name = benches;
    config = Criterion::default();
    targets = json_deserializer
);
