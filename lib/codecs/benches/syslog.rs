//! Run with cargo bench -p codecs --features syslog --bench syslog.

use std::fmt::Write as _;

use bytes::BytesMut;
use chrono::{DateTime, Utc};
use codecs::{SyslogSerializer, SyslogSerializerConfig};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use tokio_util::codec::Encoder as _;
use vector_core::event::{Event, LogEvent, ObjectMap, Value};
use vrl::{event_path, value};

fn base_log() -> LogEvent {
    let mut log = LogEvent::from_str_legacy("request completed");
    log.insert(event_path!("timestamp"), DateTime::<Utc>::UNIX_EPOCH);
    log.insert(event_path!("host"), "host.example");
    log
}

fn fixture(parameters: usize) -> (Event, String) {
    let mut log = base_log();
    let mut expected = String::new();
    if parameters == 0 {
        expected.push('-');
    } else {
        let mut fields = ObjectMap::new();
        expected.push_str("[request@32473");
        for i in 0..parameters {
            let name = format!("field{i:03}");
            write!(expected, " {name}=\"value\"").expect("write into String");
            fields.insert(name.into(), Value::from("value"));
        }
        expected.push(']');
        let mut data = ObjectMap::new();
        data.insert("request@32473".into(), Value::Object(fields));
        log.insert(event_path!("structured_data"), Value::Object(data));
    }

    (Event::Log(log), expected)
}

fn mixed_fixture() -> (Event, String) {
    let mut log = base_log();
    log.insert(
        event_path!("structured_data"),
        value!({
            "request@32473": {
                "session": {"id": "A"},
                "label": "a]b",
                "two words": "x"
            }
        }),
    );
    let expected = r#"[request@32473 label="a\]b" session.id="A" two_words="x"]"#;
    (Event::Log(log), expected.to_owned())
}

fn encode(serializer: &mut SyslogSerializer, event: Event) -> BytesMut {
    let mut bytes = BytesMut::new();
    serializer.encode(event, &mut bytes).expect("encode syslog");
    bytes
}

fn syslog(c: &mut Criterion) {
    let mut group = c.benchmark_group("syslog_encode");
    group.throughput(Throughput::Elements(1));
    for (case, (input, sd)) in [
        ("0", fixture(0)),
        ("8", fixture(8)),
        ("128", fixture(128)),
        ("mixed", mixed_fixture()),
    ] {
        for rfc in ["rfc3164", "rfc5424"] {
            let config = format!("syslog.rfc = \"{rfc}\"");
            let mut serializer = toml::from_str::<SyslogSerializerConfig>(&config)
                .expect("valid syslog configuration")
                .build();
            let expected = if rfc == "rfc3164" {
                "<14>Jan  1 00:00:00 host.example vector: request completed".to_owned()
            } else {
                let header = "<14>1 1970-01-01T00:00:00.000000Z host.example vector - -";
                format!("{header} {sd} request completed")
            };
            let actual = encode(&mut serializer, input.clone());
            assert_eq!(&actual[..], expected.as_bytes());

            // Build and clone the fixture outside the timer. Each timed call
            // receives an event and a fresh output buffer as in the TCP sink.
            let id = BenchmarkId::new(rfc, case);
            group.bench_with_input(id, &input, |b, event| {
                b.iter_batched(
                    || event.clone(),
                    |event| encode(&mut serializer, event),
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

criterion_group!(benches, syslog);
criterion_main!(benches);
