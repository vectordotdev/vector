use std::{cell::RefCell, collections::BTreeMap};

use similar_asserts::assert_eq;
use vector_core::event::{ObjectMap, Value};
use vrl::value;

use super::{decode_tracer_payload, encode_tracer_payload, native_to_legacy};
use crate::{
    idx::join_trace_id,
    trace::idx::{
        self, AnyValue, ArrayValue, KeyValue, KeyValueList, SpanKind, any_value::Value as IdxValue,
    },
};

struct Strings(RefCell<Vec<String>>);

impl Strings {
    fn new() -> Self {
        Self(RefCell::new(vec![String::new()]))
    }

    fn intern(&self, value: &str) -> u32 {
        let mut strings = self.0.borrow_mut();
        u32::try_from(
            strings
                .iter()
                .position(|existing| existing == value)
                .unwrap_or_else(|| {
                    strings.push(value.to_owned());
                    strings.len() - 1
                }),
        )
        .unwrap()
    }

    fn string(&self, value: &str) -> AnyValue {
        AnyValue {
            value: Some(IdxValue::StringValueRef(self.intern(value))),
        }
    }

    fn map(&self, entries: Vec<(&str, AnyValue)>) -> BTreeMap<u32, AnyValue> {
        entries
            .into_iter()
            .map(|(key, value)| (self.intern(key), value))
            .collect()
    }

    fn list(&self, entries: Vec<(&str, AnyValue)>) -> AnyValue {
        AnyValue {
            value: Some(IdxValue::KeyValueList(KeyValueList {
                key_values: entries
                    .into_iter()
                    .map(|(key, value)| KeyValue {
                        key: self.intern(key),
                        value: Some(value),
                    })
                    .collect(),
            })),
        }
    }
}

fn boolean(value: bool) -> AnyValue {
    AnyValue {
        value: Some(IdxValue::BoolValue(value)),
    }
}

fn int(value: i64) -> AnyValue {
    AnyValue {
        value: Some(IdxValue::IntValue(value)),
    }
}

fn double(value: f64) -> AnyValue {
    AnyValue {
        value: Some(IdxValue::DoubleValue(value)),
    }
}

fn bytes(value: &[u8]) -> AnyValue {
    AnyValue {
        value: Some(IdxValue::BytesValue(value.to_vec())),
    }
}

fn array(values: Vec<AnyValue>) -> AnyValue {
    AnyValue {
        value: Some(IdxValue::ArrayValue(ArrayValue { values })),
    }
}

fn sample_payload() -> idx::TracerPayload {
    let strings = Strings::new();
    let span_attributes = strings.map(vec![
        ("str-key", strings.string("hello")),
        ("bool-key", boolean(true)),
        ("int-key", int(2)),
        ("double-key", double(1.5)),
        ("nan-key", double(f64::NAN)),
        ("bytes-key", bytes(b"hi")),
        (
            "array-key",
            array(vec![strings.string("item"), boolean(true), int(1)]),
        ),
        (
            "map-key",
            strings.list(vec![("b", strings.string("z")), ("a", int(1))]),
        ),
    ]);
    let span = idx::Span {
        service_ref: strings.intern("svc"),
        name_ref: strings.intern("op"),
        resource_ref: strings.intern("res"),
        type_ref: strings.intern("web"),
        span_id: 7,
        parent_id: 0,
        start: 1_000,
        duration: 50,
        error: true,
        env_ref: strings.intern("prod"),
        version_ref: strings.intern("1"),
        component_ref: strings.intern("proxy"),
        kind: i32::from(SpanKind::Server),
        attributes: span_attributes,
        links: vec![idx::SpanLink {
            trace_id: vec![0x0a, 0x0b],
            span_id: 0xdead,
            attributes: strings.map(vec![
                ("link", strings.string("yes")),
                ("flag", boolean(false)),
            ]),
            tracestate_ref: strings.intern("vendor=1"),
            flags: 3,
        }],
        events: vec![idx::SpanEvent {
            time: 99,
            name_ref: strings.intern("exception"),
            attributes: strings.map(vec![
                ("flag", boolean(true)),
                ("blob", bytes(&[0xff, 0xfe])),
                ("nested", array(vec![array(vec![int(1)])])),
            ]),
        }],
    };
    let chunk = idx::TraceChunk {
        priority: -1,
        origin_ref: strings.intern("lambda"),
        trace_id: join_trace_id(0x1111, 0x2222).to_vec(),
        dropped_trace: true,
        sampling_mechanism: 4,
        attributes: strings.map(vec![
            ("kept", strings.string("yes")),
            ("tiny", double(1e-7)),
            ("nan", double(f64::NAN)),
        ]),
        spans: vec![span],
    };
    let container_id_ref = strings.intern("container");
    let language_name_ref = strings.intern("rust");
    let language_version_ref = strings.intern("1.80");
    let tracer_version_ref = strings.intern("1.2.3");
    let runtime_id_ref = strings.intern("runtime");
    let env_ref = strings.intern("payload-env");
    let hostname_ref = strings.intern("payload-host");
    let app_version_ref = strings.intern("app");
    let attributes = strings.map(vec![("_dd.p.dm", strings.string("from-payload"))]);
    idx::TracerPayload {
        strings: strings.0.into_inner(),
        container_id_ref,
        language_name_ref,
        language_version_ref,
        tracer_version_ref,
        runtime_id_ref,
        env_ref,
        hostname_ref,
        app_version_ref,
        attributes,
        chunks: vec![chunk],
        container_debug: Some(idx::ContainerDebug {
            latency_ms: 5,
            ..Default::default()
        }),
    }
}

fn assert_fields(map: &ObjectMap, expected: &Value) {
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(map.get(key.as_ref()), Some(value));
    }
}

fn bytes_value(bytes: &'static [u8]) -> Value {
    Value::Bytes(bytes::Bytes::from_static(bytes))
}

#[test]
fn protobuf_round_trip_keeps_native_values_and_drops_container_debug() {
    let payload = sample_payload();
    let native = decode_tracer_payload(payload).unwrap();
    assert_eq!(native.len(), 1);
    let event = &native[0];
    assert_fields(
        event,
        &value!({
            payload_env: "payload-env",
            payload_hostname: "payload-host",
            priority: (-1),
            dropped: true,
            trace_id: "00000000000011110000000000002222",
        }),
    );
    assert!(event.get("container_debug").is_none());

    let span = event.get("spans").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_fields(
        span,
        &value!({
            error: true,
            kind: "server",
            span_id: "0000000000000007",
        }),
    );
    let mut attributes = value!({
        "str-key": "hello",
        "bool-key": true,
        "int-key": 2,
        "double-key": 1.5,
        "nan-key": null,
        "array-key": ["item", true, 1],
        "map-key": { "a": 1, "b": "z" },
    });
    attributes
        .as_object_mut()
        .unwrap()
        .insert("bytes-key".into(), bytes_value(b"hi"));
    assert_eq!(span.get("attributes").unwrap(), &attributes);

    let encoded = encode_tracer_payload(event);
    assert!(encoded.container_debug.is_none());
    let encoded_chunk = &encoded.chunks[0];
    let encoded_span = &encoded_chunk.spans[0];
    assert_eq!(
        (
            encoded_chunk.priority,
            encoded_chunk.dropped_trace,
            encoded_chunk.sampling_mechanism,
            encoded_span.start,
            encoded_span.duration,
            encoded_span.kind,
            encoded_span.links[0].flags,
        ),
        (-1, true, 4, 1_000, 50, i32::from(SpanKind::Server), 3)
    );
    assert_eq!(encoded.strings.first().map(String::as_str), Some(""));
    assert_eq!(
        encoded.strings.len(),
        encoded
            .strings
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    );
    let again = decode_tracer_payload(encoded).unwrap();
    assert_eq!(again, native);
}

#[test]
fn native_to_legacy_matches_the_idx_mapping_cases() {
    let native = decode_tracer_payload(sample_payload()).unwrap();
    let legacy = native_to_legacy(&native[0]);
    assert_eq!(
        legacy.get("tags").unwrap(),
        &value!({
            kept: "yes",
            tiny: "0.0000001",
            nan: "NaN",
            "_dd.p.dm": "from-payload",
        })
    );

    let span = legacy.get("spans").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_fields(
        span,
        &value!({
            error: 1,
            trace_id: 0x2222,
        }),
    );
    assert_eq!(
        span.get("meta").unwrap(),
        &value!({
            "str-key": "hello",
            "bool-key": "true",
            "array-key": "[\"item\",true,1]",
            "map-key": "{\"a\":1,\"b\":\"z\"}",
            "span.kind": "server",
            env: "prod",
            version: "1",
            component: "proxy",
            "_dd.p.tid": "0000000000001111",
        })
    );
    assert_eq!(
        span.get("metrics").unwrap(),
        &value!({
            "int-key": 2.0,
            "double-key": 1.5,
            "nan-key": null,
        })
    );
    assert_eq!(
        span.get("meta_struct").unwrap(),
        &Value::Object(ObjectMap::from([("bytes-key".into(), bytes_value(b"hi"))]))
    );
    assert_eq!(
        &span.get("span_links").unwrap().as_array().unwrap()[0],
        &value!({
            trace_id: "0000000000000a0b",
            trace_id_high: "0000000000000000",
            span_id: "000000000000dead",
            attributes: { flag: "false", link: "yes" },
            tracestate: "vendor=1",
            flags: 3,
        })
    );
    let event = span.get("span_events").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(event.get("name").unwrap(), &Value::from("exception"));
    assert_eq!(
        event.get("attributes").unwrap(),
        &value!({
            flag: true,
            nested: "[[1]]",
            blob: "\"//4=\"",
        })
    );
}

#[test]
fn payload_attributes_win_over_agent_tags() {
    let event = value!({
        payload_attributes: { agent: "payload" },
        tags: { agent: "tag", extra: "yes" },
    });
    let decoded = decode_tracer_payload(encode_tracer_payload(event.as_object().unwrap())).unwrap();
    assert_eq!(
        decoded[0].get("payload_attributes").unwrap(),
        &value!({ agent: "payload", extra: "yes" })
    );
}
