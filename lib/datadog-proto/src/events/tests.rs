use std::{cell::RefCell, collections::BTreeMap};

use similar_asserts::assert_eq;
use vector_core::event::{ObjectMap, Value};
use vrl::value;

use super::{
    decode_legacy_tracer_payload, decode_tracer_payload, encode_tracer_payload, native_to_legacy,
};
use crate::{
    idx::join_trace_id,
    trace::{
        self,
        idx::{
            self, AnyValue, ArrayValue, KeyValue, KeyValueList, SpanKind,
            any_value::Value as IdxValue,
        },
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

fn sample_legacy_span_event() -> trace::SpanEvent {
    use trace::{
        attribute_any_value::AttributeAnyValueType, attribute_array_value::AttributeArrayValueType,
    };

    trace::SpanEvent {
        time_unix_nano: 1_050,
        name: "exception".into(),
        attributes: BTreeMap::from([
            (
                "str".into(),
                trace::AttributeAnyValue {
                    r#type: AttributeAnyValueType::StringValue.into(),
                    string_value: "boom".into(),
                    ..Default::default()
                },
            ),
            (
                "flag".into(),
                trace::AttributeAnyValue {
                    r#type: AttributeAnyValueType::BoolValue.into(),
                    bool_value: true,
                    ..Default::default()
                },
            ),
            (
                "count".into(),
                trace::AttributeAnyValue {
                    r#type: AttributeAnyValueType::IntValue.into(),
                    int_value: 7,
                    ..Default::default()
                },
            ),
            (
                "ratio".into(),
                trace::AttributeAnyValue {
                    r#type: AttributeAnyValueType::DoubleValue.into(),
                    double_value: 0.5,
                    ..Default::default()
                },
            ),
            (
                "arr".into(),
                trace::AttributeAnyValue {
                    r#type: AttributeAnyValueType::ArrayValue.into(),
                    array_value: Some(trace::AttributeArray {
                        values: vec![
                            trace::AttributeArrayValue {
                                r#type: AttributeArrayValueType::StringValue.into(),
                                string_value: "a".into(),
                                ..Default::default()
                            },
                            trace::AttributeArrayValue {
                                r#type: AttributeArrayValueType::IntValue.into(),
                                int_value: 42,
                                ..Default::default()
                            },
                        ],
                    }),
                    ..Default::default()
                },
            ),
        ]),
    }
}

fn sample_legacy_payload(high_id: u64) -> trace::TracerPayload {
    trace::TracerPayload {
        container_id: "cid".into(),
        language_name: "rust".into(),
        language_version: "1.80".into(),
        tracer_version: "2.0".into(),
        runtime_id: "rt-1".into(),
        env: "tracer-env".into(),
        hostname: "tracer-host".into(),
        app_version: "3.1".into(),
        tags: BTreeMap::from([
            ("payload-only".into(), "from-payload".into()),
            ("shared".into(), "payload-val".into()),
        ]),
        container_debug: Some(trace::ContainerDebug {
            error: "ignored".into(),
            ..Default::default()
        }),
        chunks: vec![trace::TraceChunk {
            priority: 2,
            origin: "rum".into(),
            dropped_trace: false,
            tags: BTreeMap::from([
                ("chunk-only".into(), "from-chunk".into()),
                ("shared".into(), "chunk-val".into()),
                ("_dd.p.dm".into(), "-4".into()),
            ]),
            spans: vec![
                trace::Span {
                    service: "svc".into(),
                    name: "root".into(),
                    resource: "/items".into(),
                    r#type: "web".into(),
                    trace_id: 0x2222,
                    span_id: high_id,
                    parent_id: 0,
                    start: 1_000,
                    duration: 250,
                    error: 1,
                    meta: BTreeMap::from([
                        ("env".into(), "prod".into()),
                        ("version".into(), "1.2.3".into()),
                        ("component".into(), "http".into()),
                        ("span.kind".into(), "server".into()),
                        ("_dd.p.tid".into(), "0000000000001111".into()),
                        ("http.method".into(), "GET".into()),
                    ]),
                    metrics: BTreeMap::from([
                        ("http.status_code".into(), 200.0),
                        ("nan_metric".into(), f64::NAN),
                    ]),
                    meta_struct: BTreeMap::from([("appsec".into(), b"blob".to_vec())]),
                    span_links: vec![trace::SpanLink {
                        trace_id: 0x0a0b,
                        trace_id_high: 0x0c0d,
                        span_id: 0xdead,
                        attributes: BTreeMap::from([("link-k".into(), "link-v".into())]),
                        tracestate: "vendor=1".into(),
                        flags: 3,
                    }],
                    span_events: vec![sample_legacy_span_event()],
                },
                trace::Span {
                    service: "svc".into(),
                    name: "child".into(),
                    resource: "db".into(),
                    r#type: "sql".into(),
                    trace_id: 0x2222,
                    span_id: 99,
                    parent_id: high_id,
                    start: 1_010,
                    duration: 40,
                    error: 0,
                    ..Default::default()
                },
            ],
        }],
    }
}

#[test]
fn legacy_tracer_payload_decodes_to_native() {
    let high_id = u64::MAX - 5;
    let decoded = decode_legacy_tracer_payload(sample_legacy_payload(high_id));
    assert_eq!(decoded.len(), 1);
    let event = &decoded[0];

    assert_eq!(event.get("container_id").unwrap(), &Value::from("cid"));
    assert_eq!(event.get("language_name").unwrap(), &Value::from("rust"));
    assert_eq!(event.get("language_version").unwrap(), &Value::from("1.80"));
    assert_eq!(event.get("tracer_version").unwrap(), &Value::from("2.0"));
    assert_eq!(event.get("runtime_id").unwrap(), &Value::from("rt-1"));
    assert_eq!(event.get("app_version").unwrap(), &Value::from("3.1"));
    assert_eq!(
        event.get("payload_env").unwrap(),
        &Value::from("tracer-env")
    );
    assert_eq!(
        event.get("payload_hostname").unwrap(),
        &Value::from("tracer-host")
    );
    assert_eq!(
        event.get("payload_attributes").unwrap(),
        &value!({ "payload-only": "from-payload", shared: "payload-val" })
    );
    assert_eq!(
        event.get("attributes").unwrap(),
        &value!({ "chunk-only": "from-chunk", shared: "chunk-val" })
    );
    assert_eq!(event.get("priority").unwrap(), &Value::from(2));
    assert_eq!(event.get("origin").unwrap(), &Value::from("rum"));
    assert_eq!(event.get("dropped").unwrap(), &Value::from(false));
    assert_eq!(event.get("sampling_mechanism").unwrap(), &Value::from(4));
    assert_eq!(
        event.get("trace_id").unwrap(),
        &Value::from("00000000000011110000000000002222")
    );

    let spans = event.get("spans").unwrap().as_array().unwrap();
    assert_eq!(spans.len(), 2);
    let root = spans[0].as_object().unwrap();
    assert_eq!(
        root.get("span_id").unwrap(),
        &Value::from(format!("{high_id:016x}"))
    );
    assert_eq!(
        root.get("parent_id").unwrap(),
        &Value::from("0000000000000000")
    );
    assert_eq!(root.get("error").unwrap(), &Value::from(true));
    assert_eq!(root.get("env").unwrap(), &Value::from("prod"));
    assert_eq!(root.get("version").unwrap(), &Value::from("1.2.3"));
    assert_eq!(root.get("component").unwrap(), &Value::from("http"));
    assert_eq!(root.get("kind").unwrap(), &Value::from("server"));
    assert_eq!(
        root.get("attributes").unwrap(),
        &Value::Object(ObjectMap::from([
            ("http.method".into(), Value::from("GET")),
            ("http.status_code".into(), Value::from(200.0)),
            ("nan_metric".into(), Value::Null),
            ("appsec".into(), bytes_value(b"blob")),
        ]))
    );
    assert_eq!(
        &root.get("links").unwrap().as_array().unwrap()[0],
        &value!({
            trace_id: "0000000000000c0d0000000000000a0b",
            span_id: "000000000000dead",
            attributes: { "link-k": "link-v" },
            tracestate: "vendor=1",
            flags: 3,
        })
    );
    let span_event = root.get("events").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(span_event.get("name").unwrap(), &Value::from("exception"));
    assert_eq!(
        span_event.get("attributes").unwrap(),
        &value!({
            str: "boom",
            flag: true,
            count: 7,
            ratio: 0.5,
            arr: ["a", 42],
        })
    );

    let child = spans[1].as_object().unwrap();
    assert_eq!(child.get("error").unwrap(), &Value::from(false));
    assert_eq!(child.get("kind").unwrap(), &Value::from("unknown"));
    assert_eq!(
        child.get("parent_id").unwrap(),
        &Value::from(format!("{high_id:016x}"))
    );
}

#[test]
fn legacy_tracer_payload_native_round_trips_and_projects_back() {
    let decoded = decode_legacy_tracer_payload(sample_legacy_payload(u64::MAX - 5));
    let event = &decoded[0];

    // Round-trip through idx protobuf preserves the native event verbatim.
    let encoded = encode_tracer_payload(event);
    let round_tripped = decode_tracer_payload(encoded).unwrap();
    assert_eq!(round_tripped, decoded);

    // Projecting back to legacy restores promoted tags, _dd.p.dm, and _dd.p.tid.
    let legacy = native_to_legacy(event);
    assert_eq!(
        legacy.get("tags").unwrap(),
        &value!({
            "chunk-only": "from-chunk",
            "payload-only": "from-payload",
            shared: "payload-val",
            "_dd.p.dm": "-4",
        })
    );
    let legacy_root = legacy.get("spans").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(
        legacy_root.get("meta").unwrap(),
        &value!({
            "http.method": "GET",
            env: "prod",
            version: "1.2.3",
            component: "http",
            "span.kind": "server",
            "_dd.p.tid": "0000000000001111",
        })
    );
}

#[test]
fn legacy_tracer_payload_edge_cases() {
    let payload = trace::TracerPayload {
        chunks: vec![trace::TraceChunk {
            tags: BTreeMap::from([("_dd.p.dm".into(), "not-a-number".into())]),
            spans: vec![
                trace::Span {
                    trace_id: 0x42,
                    span_id: 1,
                    parent_id: 0,
                    meta: BTreeMap::from([
                        ("span.kind".into(), "custom".into()),
                        ("env".into(), "from-meta".into()),
                        ("_dd.p.tid".into(), "+1".into()),
                        ("_dd.p.dm".into(), "-4".into()),
                    ]),
                    metrics: BTreeMap::from([("env".into(), 1.0)]),
                    ..Default::default()
                },
                trace::Span {
                    trace_id: 0x42,
                    span_id: 2,
                    parent_id: 1,
                    meta: BTreeMap::from([("_dd.p.tid".into(), "000000000000abcd".into())]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };

    let decoded = decode_legacy_tracer_payload(payload);
    let event = &decoded[0];
    // Invalid chunk _dd.p.dm is preserved in attributes and sampling_mechanism stays 0.
    assert_eq!(event.get("sampling_mechanism").unwrap(), &Value::from(0));
    assert_eq!(
        event.get("attributes").unwrap(),
        &value!({ "_dd.p.dm": "not-a-number" })
    );
    // Valid _dd.p.tid on child span is promoted to chunk trace_id.
    assert_eq!(
        event.get("trace_id").unwrap(),
        &Value::from("000000000000abcd0000000000000042")
    );

    let spans = event.get("spans").unwrap().as_array().unwrap();
    let root = spans[0].as_object().unwrap();
    // Unrecognized span.kind stays in attributes with kind="unknown".
    assert_eq!(root.get("kind").unwrap(), &Value::from("unknown"));
    // env shadowed by metrics is not promoted.
    assert_eq!(root.get("env").unwrap(), &Value::from(""));
    assert_eq!(
        root.get("attributes").unwrap(),
        &value!({
            "span.kind": "custom",
            env: 1.0,
            "_dd.p.tid": "+1",
            "_dd.p.dm": "-4",
        })
    );
    let child = spans[1].as_object().unwrap();
    assert_eq!(child.get("attributes").unwrap(), &value!({}));

    // Root span _dd.p.dm fallback when chunk.tags does not set _dd.p.dm.
    let fallback_payload = trace::TracerPayload {
        chunks: vec![trace::TraceChunk {
            spans: vec![trace::Span {
                trace_id: 1,
                span_id: 1,
                parent_id: 0,
                meta: BTreeMap::from([("_dd.p.dm".into(), "-9".into())]),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let decoded = decode_legacy_tracer_payload(fallback_payload);
    assert_eq!(
        decoded[0].get("sampling_mechanism").unwrap(),
        &Value::from(9)
    );
    let root = decoded[0].get("spans").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(root.get("attributes").unwrap(), &value!({}));
}
