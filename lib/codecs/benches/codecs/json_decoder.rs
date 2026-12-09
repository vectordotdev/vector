use std::fmt::Write;

use bytes::Bytes;
use codecs::{JsonDeserializer, decoding::format::Deserializer};
use criterion::{BenchmarkGroup, Criterion, Throughput, criterion_group, measurement::WallTime};
use vector_core::config::LogNamespace;

fn flat_log(i: usize) -> String {
    format!(
        r#"{{"timestamp":"2026-12-09T10:00:{:02}.123Z","host":"web-{i}.prod.example.com","service":"checkout","level":"info","status":200,"duration_ms":{}.{},"message":"GET /api/v1/cart/{i} HTTP/1.1 \"Mozilla/5.0\""}}"#,
        i % 60,
        i * 7,
        i % 1000
    )
}

fn nested_log() -> String {
    let mut tags = String::new();
    for i in 0..20 {
        write!(
            tags,
            r#"{}"tag_{i}:value_{i}""#,
            if i > 0 { "," } else { "" }
        )
        .unwrap();
    }
    let mut spans = String::new();
    for i in 0..10_usize {
        write!(
            spans,
            r#"{}{{"id":{},"parent":{},"name":"span_{i}","start":1765274400.{i},"meta":{{"k8s.pod":"pod-{i}","retry":false,"attempts":[1,2,3]}}}}"#,
            if i > 0 { "," } else { "" },
            1_000_000 + i,
            1_000_000 + i.saturating_sub(1),
        )
        .unwrap();
    }
    format!(
        r#"{{"message":"request completed with nested context and some escaped chars: \t é \"quoted\"","tags":[{tags}],"http":{{"method":"POST","url":"https://example.com/a/b/c?x=1&y=2","status_code":503,"headers":{{"content-type":"application/json","x-request-id":"8f14e45f-ceea-467a-9b3f-1a2b3c4d5e6f"}}}},"spans":[{spans}]}}"#
    )
}

fn batch(n: usize) -> String {
    let items: Vec<String> = (0..n).map(flat_log).collect();
    format!("[{}]", items.join(","))
}

fn json_decoder(c: &mut Criterion) {
    let mut group: BenchmarkGroup<WallTime> = c.benchmark_group("json_decoder");

    let inputs = [
        ("flat", Bytes::from(flat_log(42))),
        ("nested", Bytes::from(nested_log())),
        ("batch_200", Bytes::from(batch(200))),
    ];

    for (name, input) in &inputs {
        group.throughput(Throughput::Bytes(input.len() as u64));
        for lossy in [true, false] {
            let deserializer = JsonDeserializer::new(lossy);
            group.bench_function(format!("{name}/lossy_{lossy}"), |b| {
                b.iter(|| {
                    deserializer
                        .parse(input.clone(), LogNamespace::Legacy)
                        .unwrap()
                });
            });
        }
    }

    group.finish();
}

criterion_group!(
    name = benches;
    config = Criterion::default().noise_threshold(0.02);
    targets = json_decoder
);
