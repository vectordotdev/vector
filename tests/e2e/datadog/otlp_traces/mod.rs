//! Cross-format E2E validation: `OTel` Demo -> `opentelemetry` source (`use_otlp_decoding: true`)
//! -> `datadog_traces` sink -> `fakeintake-vector`, with a live Datadog Agent OTLP ingest
//! side-by-side (`fakeintake-agent`).
//!
//! Uses a hybrid oracle aligned with RFC 25329 (`datadog-mapping.md`):
//! 1. RFC-specified fields are checked strictly against an RFC model computed from `input.jsonl`.
//! 2. The three derivations `datadog-mapping.md` defers to upstream Datadog Agent `main`
//!    (`Span.type`, `Span.resource`, and `TracerPayload` semconv scalars) are checked against the
//!    live Datadog Agent's `fakeintake-agent` output, matched by 128-bit `(trace_id, span_id)`.
//! 3. Any *other* differences between `fakeintake-agent` and `fakeintake-vector` are summarized
//!    in `summary.md` and `agent_vs_vector_diff.txt` as non-blocking evidence so RFC gaps stay
//!    visible without making CI brittle to Agent-only wire quirks.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::Path,
};

use datadog_proto::trace::{
    AgentPayload, AttributeAnyValue, AttributeArray, AttributeArrayValue, Span as DdSpan,
    SpanEvent as DdSpanEvent, SpanLink as DdSpanLink, TracerPayload,
    attribute_any_value::AttributeAnyValueType, attribute_array_value::AttributeArrayValueType,
};
use serde::Serialize;
use vector_lib::opentelemetry::proto::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{AnyValue, KeyValue, any_value::Value as OtlpValue},
    trace::v1::{
        ResourceSpans, Span as OtlpSpan, span::SpanKind as OtlpSpanKind,
        status::StatusCode as OtlpStatusCode,
    },
};

use super::*;
use crate::opentelemetry::parse_export_traces_request;

const OUTPUT: &str = "/output/opentelemetry-datadog-traces";
const TRACES_ENDPOINT: &str = "/api/v0.2/traces";
const TRACE_ID_HIGH_TAG: &str = "_dd.p.tid";
const LOGGED_DIFFERENCES: usize = 5;

const REQUIRED_SERVICES: &[&str] = &[
    "ad",
    "cart",
    "checkout",
    "currency",
    "email",
    "frontend",
    "payment",
    "product-catalog",
    "quote",
    "recommendation",
    "shipping",
    "load-generator",
    "accounting",
    "fraud-detection",
];

/// Resource keys that map to typed slots or `TracerPayload` scalars and are not flattened
/// into per-span `meta` per `datadog-mapping.md`.
const UNFLATTENED_RESOURCE_KEYS: &[&str] = &[
    "service.name",
    "deployment.environment.name",
    "deployment.environment",
    "host.name",
    "container.id",
    "telemetry.sdk.language",
    "process.runtime.version",
    "telemetry.sdk.version",
    "runtime-id",
    "service.version",
];

/// Full 128-bit trace ID and 64-bit span ID.
type SpanKey = (u128, u64);

#[derive(Clone, Debug)]
struct CapturedDdRecord {
    agent_host: String,
    agent_env: String,
    agent_version: String,
    agent_target_tps: f64,
    agent_error_tps: f64,
    agent_rare_sampler_enabled: bool,
    agent_tags: BTreeMap<String, String>,
    tracer: TracerPayload,
    chunk_priority: i32,
    chunk_origin: String,
    chunk_dropped: bool,
    chunk_tags: BTreeMap<String, String>,
    span: DdSpan,
}

#[derive(Clone, Debug, PartialEq)]
struct RfcExpectedSpan {
    service: String,
    name: String,
    trace_id_low: u64,
    span_id: u64,
    parent_id: u64,
    start: i64,
    duration: i64,
    error: i32,
    hostname: String,
    env: String,
    meta: BTreeMap<String, String>,
    metrics: BTreeMap<String, f64>,
    span_events: Vec<DdSpanEvent>,
    span_links: Vec<DdSpanLink>,
}

#[derive(Serialize)]
struct Coverage<'a> {
    services: BTreeMap<&'a str, usize>,
    otlp_spans: usize,
    vector_spans: usize,
    agent_spans: usize,
    traces: usize,
    multi_span_traces: usize,
    root_spans: usize,
    children_with_captured_parent: usize,
    cross_service_parent_links: usize,
    error_spans: usize,
    spans_with_events: usize,
    spans_with_links: usize,
}

fn read_input_jsonl(path: &Path) -> ExportTraceServiceRequest {
    let content = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("reading {} failed: {error}", path.display()));
    let mut resource_spans = Vec::new();
    for (line_number, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut request = parse_export_traces_request(line).unwrap_or_else(|error| {
            panic!(
                "parsing {} line {} failed: {error}",
                path.display(),
                line_number + 1
            )
        });
        resource_spans.append(&mut request.resource_spans);
    }
    ExportTraceServiceRequest { resource_spans }
}

fn decode_trace_id_bytes(bytes: &[u8]) -> Option<u128> {
    let array: [u8; 16] = bytes.try_into().ok()?;
    let id = u128::from_be_bytes(array);
    (id != 0).then_some(id)
}

fn decode_span_id_bytes(bytes: &[u8]) -> Option<u64> {
    let array: [u8; 8] = bytes.try_into().ok()?;
    let id = u64::from_be_bytes(array);
    (id != 0).then_some(id)
}

fn decode_parent_span_id_bytes(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    bytes.try_into().map_or(0, u64::from_be_bytes)
}

fn parse_dd_trace_id(span: &DdSpan) -> u128 {
    let high = span
        .meta
        .get(TRACE_ID_HIGH_TAG)
        .and_then(|value| u64::from_str_radix(value, 16).ok())
        .unwrap_or(0);
    (u128::from(high) << 64) | u128::from(span.trace_id)
}

fn parse_agent_trace_id(chunk_tags: &BTreeMap<String, String>, span: &DdSpan) -> u128 {
    if let Some(full) = span
        .meta
        .get("otel.trace_id")
        .and_then(|value| u128::from_str_radix(value, 16).ok())
    {
        return full;
    }
    let high = span
        .meta
        .get(TRACE_ID_HIGH_TAG)
        .or_else(|| chunk_tags.get(TRACE_ID_HIGH_TAG))
        .and_then(|value| u64::from_str_radix(value, 16).ok())
        .unwrap_or(0);
    (u128::from(high) << 64) | u128::from(span.trace_id)
}

fn flatten_dd_payloads(
    payloads: &[AgentPayload],
    is_agent_reference: bool,
) -> BTreeMap<SpanKey, Vec<CapturedDdRecord>> {
    let mut records: BTreeMap<SpanKey, Vec<CapturedDdRecord>> = BTreeMap::new();
    for agent in payloads {
        for tracer in &agent.tracer_payloads {
            let mut stripped_tracer = tracer.clone();
            stripped_tracer.chunks.clear();
            for chunk in &tracer.chunks {
                for span in &chunk.spans {
                    let trace_id = if is_agent_reference {
                        parse_agent_trace_id(&chunk.tags, span)
                    } else {
                        parse_dd_trace_id(span)
                    };
                    let key = (trace_id, span.span_id);
                    records.entry(key).or_default().push(CapturedDdRecord {
                        agent_host: agent.host_name.clone(),
                        agent_env: agent.env.clone(),
                        agent_version: agent.agent_version.clone(),
                        agent_target_tps: agent.target_tps,
                        agent_error_tps: agent.error_tps,
                        agent_rare_sampler_enabled: agent.rare_sampler_enabled,
                        agent_tags: agent.tags.clone(),
                        tracer: stripped_tracer.clone(),
                        chunk_priority: chunk.priority,
                        chunk_origin: chunk.origin.clone(),
                        chunk_dropped: chunk.dropped_trace,
                        chunk_tags: chunk.tags.clone(),
                        span: span.clone(),
                    });
                }
            }
        }
    }
    records
}

fn attr_string(attrs: &[KeyValue], key: &str) -> Option<String> {
    attrs.iter().rev().find(|kv| kv.key == key).and_then(|kv| {
        match kv.value.as_ref()?.value.as_ref()? {
            OtlpValue::StringValue(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        }
    })
}

fn service_name(rs: &ResourceSpans) -> &str {
    rs.resource
        .as_ref()
        .and_then(|resource| {
            resource
                .attributes
                .iter()
                .rev()
                .find(|attribute| attribute.key == "service.name")
        })
        .and_then(|attribute| attribute.value.as_ref())
        .and_then(|value| value.value.as_ref())
        .and_then(|value| match value {
            OtlpValue::StringValue(value) if !value.is_empty() => Some(value.as_str()),
            _ => None,
        })
        .unwrap_or("<missing>")
}

fn otlp_value_to_json(value: &OtlpValue) -> serde_json::Value {
    match value {
        OtlpValue::StringValue(s) => serde_json::Value::String(s.clone()),
        OtlpValue::BoolValue(b) => serde_json::Value::Bool(*b),
        OtlpValue::IntValue(i) => serde_json::Value::from(*i),
        OtlpValue::DoubleValue(d) => serde_json::Number::from_f64(*d)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        OtlpValue::BytesValue(b) => {
            serde_json::Value::String(String::from_utf8_lossy(b).into_owned())
        }
        OtlpValue::ArrayValue(arr) => serde_json::Value::Array(
            arr.values
                .iter()
                .map(|v| {
                    v.value
                        .as_ref()
                        .map_or(serde_json::Value::Null, otlp_value_to_json)
                })
                .collect(),
        ),
        OtlpValue::KvlistValue(kv) => {
            let mut map = serde_json::Map::new();
            for entry in &kv.values {
                let val = entry
                    .value
                    .as_ref()
                    .and_then(|v| v.value.as_ref())
                    .map_or(serde_json::Value::Null, otlp_value_to_json);
                map.insert(entry.key.clone(), val);
            }
            serde_json::Value::Object(map)
        }
    }
}

fn dd_value_to_string(value: &OtlpValue) -> String {
    match value {
        OtlpValue::StringValue(s) => s.clone(),
        OtlpValue::BoolValue(b) => b.to_string(),
        OtlpValue::IntValue(i) => i.to_string(),
        OtlpValue::DoubleValue(d) => d.to_string(),
        OtlpValue::BytesValue(b) => String::from_utf8_lossy(b).into_owned(),
        OtlpValue::ArrayValue(_) | OtlpValue::KvlistValue(_) => {
            serde_json::to_string(&otlp_value_to_json(value)).unwrap_or_default()
        }
    }
}

fn insert_partitioned_attr(
    meta: &mut BTreeMap<String, String>,
    metrics: &mut BTreeMap<String, f64>,
    key: &str,
    value: Option<&OtlpValue>,
) {
    let Some(value) = value else {
        return;
    };
    meta.remove(key);
    metrics.remove(key);
    match value {
        OtlpValue::IntValue(i) => {
            #[allow(clippy::cast_precision_loss)]
            metrics.insert(key.to_owned(), *i as f64);
        }
        OtlpValue::DoubleValue(d) => {
            metrics.insert(key.to_owned(), *d);
        }
        other => {
            meta.insert(key.to_owned(), dd_value_to_string(other));
        }
    }
}

fn encode_event_any_value(value: &OtlpValue) -> AttributeAnyValue {
    match value {
        OtlpValue::StringValue(s) => AttributeAnyValue {
            r#type: AttributeAnyValueType::StringValue as i32,
            string_value: s.clone(),
            ..Default::default()
        },
        OtlpValue::BoolValue(b) => AttributeAnyValue {
            r#type: AttributeAnyValueType::BoolValue as i32,
            bool_value: *b,
            ..Default::default()
        },
        OtlpValue::IntValue(i) => AttributeAnyValue {
            r#type: AttributeAnyValueType::IntValue as i32,
            int_value: *i,
            ..Default::default()
        },
        OtlpValue::DoubleValue(d) => AttributeAnyValue {
            r#type: AttributeAnyValueType::DoubleValue as i32,
            double_value: *d,
            ..Default::default()
        },
        OtlpValue::ArrayValue(arr) => AttributeAnyValue {
            r#type: AttributeAnyValueType::ArrayValue as i32,
            array_value: Some(AttributeArray {
                values: arr
                    .values
                    .iter()
                    .map(|elem| match elem.value.as_ref() {
                        Some(OtlpValue::StringValue(s)) => AttributeArrayValue {
                            r#type: AttributeArrayValueType::StringValue as i32,
                            string_value: s.clone(),
                            ..Default::default()
                        },
                        Some(OtlpValue::BoolValue(b)) => AttributeArrayValue {
                            r#type: AttributeArrayValueType::BoolValue as i32,
                            bool_value: *b,
                            ..Default::default()
                        },
                        Some(OtlpValue::IntValue(i)) => AttributeArrayValue {
                            r#type: AttributeArrayValueType::IntValue as i32,
                            int_value: *i,
                            ..Default::default()
                        },
                        Some(OtlpValue::DoubleValue(d)) => AttributeArrayValue {
                            r#type: AttributeArrayValueType::DoubleValue as i32,
                            double_value: *d,
                            ..Default::default()
                        },
                        Some(other) => AttributeArrayValue {
                            r#type: AttributeArrayValueType::StringValue as i32,
                            string_value: dd_value_to_string(other),
                            ..Default::default()
                        },
                        None => AttributeArrayValue {
                            r#type: AttributeArrayValueType::StringValue as i32,
                            string_value: "null".to_owned(),
                            ..Default::default()
                        },
                    })
                    .collect(),
            }),
            ..Default::default()
        },
        other => AttributeAnyValue {
            r#type: AttributeAnyValueType::StringValue as i32,
            string_value: dd_value_to_string(other),
            ..Default::default()
        },
    }
}

#[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
fn rfc_expected_span(rs: &ResourceSpans, span: &OtlpSpan) -> Option<(SpanKey, RfcExpectedSpan)> {
    let trace_id = decode_trace_id_bytes(&span.trace_id)?;
    let span_id = decode_span_id_bytes(&span.span_id)?;
    let parent_id = decode_parent_span_id_bytes(&span.parent_span_id);
    let trace_id_high = (trace_id >> 64) as u64;
    let trace_id_low = trace_id as u64;

    let res_attrs = rs
        .resource
        .as_ref()
        .map_or(&[][..], |r| r.attributes.as_slice());

    let service = attr_string(res_attrs, "service.name").unwrap_or_default();
    let hostname = attr_string(res_attrs, "host.name").unwrap_or_default();
    let env = attr_string(res_attrs, "deployment.environment.name")
        .or_else(|| attr_string(res_attrs, "deployment.environment"))
        .unwrap_or_default();

    let mut meta = BTreeMap::new();
    let mut metrics = BTreeMap::new();

    // 1. Unmapped Resource.attributes flattened into each span's wire `meta`
    //    (stringified via `dd_value_to_string`; Span.attributes wins on collision).
    for kv in res_attrs {
        if UNFLATTENED_RESOURCE_KEYS.contains(&kv.key.as_str()) {
            continue;
        }
        if let Some(value) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            meta.insert(kv.key.clone(), dd_value_to_string(value));
        }
    }

    // 2. Span.attributes partitioned into meta / metrics.
    for kv in &span.attributes {
        insert_partitioned_attr(
            &mut meta,
            &mut metrics,
            &kv.key,
            kv.value.as_ref().and_then(|v| v.value.as_ref()),
        );
    }

    // 3. Sink-owned & typed-slot writes (evict from both partitions first).
    meta.remove(TRACE_ID_HIGH_TAG);
    metrics.remove(TRACE_ID_HIGH_TAG);
    if trace_id_high != 0 {
        meta.insert(
            TRACE_ID_HIGH_TAG.to_owned(),
            format!("{trace_id_high:016x}"),
        );
    }

    meta.remove("_dd.p.dm");
    metrics.remove("_dd.p.dm");

    let kind_name = match OtlpSpanKind::try_from(span.kind).ok() {
        Some(OtlpSpanKind::Internal) => Some("internal"),
        Some(OtlpSpanKind::Server) => Some("server"),
        Some(OtlpSpanKind::Client) => Some("client"),
        Some(OtlpSpanKind::Producer) => Some("producer"),
        Some(OtlpSpanKind::Consumer) => Some("consumer"),
        _ => None,
    };
    if let Some(kind_name) = kind_name {
        meta.remove("span.kind");
        metrics.remove("span.kind");
        meta.insert("span.kind".to_owned(), kind_name.to_owned());
    }

    let (error, error_message) = match span.status.as_ref() {
        Some(status) if status.code == OtlpStatusCode::Error as i32 => (
            1,
            (!status.message.is_empty()).then(|| status.message.clone()),
        ),
        Some(status)
            if status.code != OtlpStatusCode::Unset as i32
                && status.code != OtlpStatusCode::Ok as i32 =>
        {
            (
                1,
                (!status.message.is_empty()).then(|| status.message.clone()),
            )
        }
        _ => (0, None),
    };
    if let Some(message) = error_message {
        meta.remove("error.message");
        metrics.remove("error.message");
        meta.insert("error.message".to_owned(), message);
    }

    #[allow(clippy::cast_possible_wrap)]
    let start = span.start_time_unix_nano as i64;
    let duration = span
        .end_time_unix_nano
        .saturating_sub(span.start_time_unix_nano);
    #[allow(clippy::cast_possible_wrap)]
    let duration = i64::try_from(duration).unwrap_or(i64::MAX);

    let span_events = span
        .events
        .iter()
        .map(|ev| {
            let mut attributes = BTreeMap::new();
            for kv in &ev.attributes {
                if let Some(val) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                    attributes.insert(kv.key.clone(), encode_event_any_value(val));
                }
            }
            DdSpanEvent {
                time_unix_nano: ev.time_unix_nano,
                name: ev.name.clone(),
                attributes,
            }
        })
        .collect();

    let span_links = span
        .links
        .iter()
        .filter_map(|link| {
            let link_trace_id = decode_trace_id_bytes(&link.trace_id)?;
            let link_span_id = decode_span_id_bytes(&link.span_id)?;
            let mut attributes = BTreeMap::new();
            for kv in &link.attributes {
                if let Some(val) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                    attributes.insert(kv.key.clone(), dd_value_to_string(val));
                }
            }
            Some(DdSpanLink {
                trace_id: link_trace_id as u64,
                trace_id_high: (link_trace_id >> 64) as u64,
                span_id: link_span_id,
                attributes,
                tracestate: link.trace_state.clone(),
                flags: link.flags,
            })
        })
        .collect();

    Some((
        (trace_id, span_id),
        RfcExpectedSpan {
            service,
            name: span.name.clone(),
            trace_id_low,
            span_id,
            parent_id,
            start,
            duration,
            error,
            hostname,
            env,
            meta,
            metrics,
            span_events,
            span_links,
        },
    ))
}

fn check_field<T: PartialEq + std::fmt::Debug>(
    diffs: &mut Vec<String>,
    field: &str,
    exp: &T,
    act: &T,
) {
    if exp != act {
        diffs.push(format!("  {field}: expected {exp:?}, got {act:?}"));
    }
}

#[allow(clippy::too_many_lines)]
fn check_rfc_record(
    key: SpanKey,
    expected: &RfcExpectedSpan,
    actual: &CapturedDdRecord,
) -> Vec<String> {
    let mut diffs = Vec::new();

    // AgentPayload defaults (datadog.agent = None).
    check_field(
        &mut diffs,
        "agent.host_name",
        &"",
        &actual.agent_host.as_str(),
    );
    check_field(&mut diffs, "agent.env", &"", &actual.agent_env.as_str());
    check_field(
        &mut diffs,
        "agent.agent_version",
        &"",
        &actual.agent_version.as_str(),
    );
    check_field(
        &mut diffs,
        "agent.target_tps",
        &0.0_f64,
        &actual.agent_target_tps,
    );
    check_field(
        &mut diffs,
        "agent.error_tps",
        &0.0_f64,
        &actual.agent_error_tps,
    );
    check_field(
        &mut diffs,
        "agent.rare_sampler_enabled",
        &false,
        &actual.agent_rare_sampler_enabled,
    );
    if !actual.agent_tags.is_empty() {
        diffs.push(format!(
            "  agent.tags: expected empty, got {:?}",
            actual.agent_tags
        ));
    }

    // TraceChunk defaults (datadog.chunk = None -> AutoKeep).
    check_field(&mut diffs, "chunk.priority", &1_i32, &actual.chunk_priority);
    check_field(
        &mut diffs,
        "chunk.origin",
        &"",
        &actual.chunk_origin.as_str(),
    );
    check_field(
        &mut diffs,
        "chunk.dropped_trace",
        &false,
        &actual.chunk_dropped,
    );
    if !actual.chunk_tags.is_empty() {
        diffs.push(format!(
            "  chunk.tags: expected empty, got {:?}",
            actual.chunk_tags
        ));
    }

    // TracerPayload typed-slot scalars.
    check_field(
        &mut diffs,
        "tracer.hostname",
        &expected.hostname,
        &actual.tracer.hostname,
    );
    check_field(&mut diffs, "tracer.env", &expected.env, &actual.tracer.env);
    if !actual.tracer.tags.is_empty() {
        diffs.push(format!(
            "  tracer.tags: expected empty, got {:?}",
            actual.tracer.tags
        ));
    }
    if actual.tracer.container_debug.is_some() {
        diffs.push("  tracer.container_debug: expected None, got Some(...)".to_owned());
    }

    // Core span fields.
    let s = &actual.span;
    check_field(&mut diffs, "span.service", &expected.service, &s.service);
    check_field(&mut diffs, "span.name", &expected.name, &s.name);
    check_field(
        &mut diffs,
        "span.trace_id",
        &expected.trace_id_low,
        &s.trace_id,
    );
    check_field(&mut diffs, "span.span_id", &expected.span_id, &s.span_id);
    check_field(
        &mut diffs,
        "span.parent_id",
        &expected.parent_id,
        &s.parent_id,
    );
    check_field(&mut diffs, "span.start", &expected.start, &s.start);
    check_field(&mut diffs, "span.duration", &expected.duration, &s.duration);
    check_field(&mut diffs, "span.error", &expected.error, &s.error);
    if !s.meta_struct.is_empty() {
        diffs.push(format!(
            "  span.meta_struct: expected empty, got {:?}",
            s.meta_struct.keys().collect::<Vec<_>>()
        ));
    }

    // Meta diff.
    let meta_keys: BTreeSet<&String> = expected.meta.keys().chain(s.meta.keys()).collect();
    for k in meta_keys {
        if expected.meta.get(k) != s.meta.get(k) {
            diffs.push(format!(
                "  span.meta[{k:?}]: expected {:?}, got {:?}",
                expected.meta.get(k),
                s.meta.get(k)
            ));
        }
    }

    // Metrics diff (bitwise f64 comparison).
    let metric_keys: BTreeSet<&String> = expected.metrics.keys().chain(s.metrics.keys()).collect();
    for k in metric_keys {
        let exp = expected.metrics.get(k).map(|v| v.to_bits());
        let act = s.metrics.get(k).map(|v| v.to_bits());
        if exp != act {
            diffs.push(format!(
                "  span.metrics[{k:?}]: expected {:?}, got {:?}",
                expected.metrics.get(k),
                s.metrics.get(k)
            ));
        }
    }

    // Native events & links.
    if expected.span_events != s.span_events {
        diffs.push(format!(
            "  span.span_events: expected {:?}, got {:?}",
            expected.span_events, s.span_events
        ));
    }
    if expected.span_links != s.span_links {
        diffs.push(format!(
            "  span.span_links: expected {:?}, got {:?}",
            expected.span_links, s.span_links
        ));
    }

    if diffs.is_empty() {
        Vec::new()
    } else {
        let mut header = vec![format!(
            "trace={:032x} span={:016x} service={} name={:?}",
            key.0, key.1, expected.service, expected.name
        )];
        header.extend(diffs);
        header
    }
}

/// Checks the three derivations `datadog-mapping.md` explicitly defers to upstream Datadog Agent
/// against the live Agent's `fakeintake-agent` output for the same `(trace_id, span_id)`.
fn check_agent_deferred_fields(
    key: SpanKey,
    agent: &CapturedDdRecord,
    vector: &CapturedDdRecord,
) -> Vec<String> {
    let mut diffs = Vec::new();
    let mut cmp = |field: &str, a: &str, v: &str| {
        if a != v {
            diffs.push(format!("  {field}: agent={a:?}, vector={v:?}"));
        }
    };

    cmp("span.type", &agent.span.r#type, &vector.span.r#type);
    cmp("span.resource", &agent.span.resource, &vector.span.resource);
    cmp(
        "tracer.container_id",
        &agent.tracer.container_id,
        &vector.tracer.container_id,
    );
    cmp(
        "tracer.language_name",
        &agent.tracer.language_name,
        &vector.tracer.language_name,
    );
    cmp(
        "tracer.language_version",
        &agent.tracer.language_version,
        &vector.tracer.language_version,
    );
    cmp(
        "tracer.tracer_version",
        &agent.tracer.tracer_version,
        &vector.tracer.tracer_version,
    );
    cmp(
        "tracer.runtime_id",
        &agent.tracer.runtime_id,
        &vector.tracer.runtime_id,
    );
    cmp(
        "tracer.app_version",
        &agent.tracer.app_version,
        &vector.tracer.app_version,
    );

    if diffs.is_empty() {
        Vec::new()
    } else {
        let mut header = vec![format!(
            "trace={:032x} span={:016x} service={} name={:?}",
            key.0, key.1, vector.span.service, vector.span.name
        )];
        header.extend(diffs);
        header
    }
}

/// Non-blocking summary of *other* differences between `fakeintake-agent` and `fakeintake-vector`,
/// grouped by field/key so RFC blind spots are easy to inspect without breaking CI on Agent quirks.
fn summarize_other_agent_diffs(
    agent_records: &BTreeMap<SpanKey, Vec<CapturedDdRecord>>,
    vector_records: &BTreeMap<SpanKey, Vec<CapturedDdRecord>>,
) -> BTreeMap<String, (usize, String)> {
    let mut grouped: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut record = |bucket: String, example: String| {
        grouped
            .entry(bucket)
            .and_modify(|(count, _)| *count += 1)
            .or_insert((1, example));
    };

    for (key, vec_list) in vector_records {
        let Some(agent_list) = agent_records.get(key) else {
            continue;
        };
        let (Some(a), Some(v)) = (agent_list.first(), vec_list.first()) else {
            continue;
        };

        if a.span.service != v.span.service {
            record(
                "span.service".to_owned(),
                format!("agent={:?} vector={:?}", a.span.service, v.span.service),
            );
        }
        if a.span.name != v.span.name {
            record(
                "span.name".to_owned(),
                format!("agent={:?} vector={:?}", a.span.name, v.span.name),
            );
        }
        if a.span.error != v.span.error {
            record(
                "span.error".to_owned(),
                format!("agent={} vector={}", a.span.error, v.span.error),
            );
        }
        if a.tracer.env != v.tracer.env {
            record(
                "tracer.env".to_owned(),
                format!("agent={:?} vector={:?}", a.tracer.env, v.tracer.env),
            );
        }
        if a.tracer.hostname != v.tracer.hostname {
            record(
                "tracer.hostname".to_owned(),
                format!(
                    "agent={:?} vector={:?}",
                    a.tracer.hostname, v.tracer.hostname
                ),
            );
        }

        let meta_keys: BTreeSet<&String> = a.span.meta.keys().chain(v.span.meta.keys()).collect();
        for k in meta_keys {
            if a.span.meta.get(k) != v.span.meta.get(k) {
                record(
                    format!("meta.{k}"),
                    format!(
                        "agent={:?} vector={:?}",
                        a.span.meta.get(k),
                        v.span.meta.get(k)
                    ),
                );
            }
        }

        let metric_keys: BTreeSet<&String> =
            a.span.metrics.keys().chain(v.span.metrics.keys()).collect();
        for k in metric_keys {
            if a.span.metrics.get(k).map(|x| x.to_bits())
                != v.span.metrics.get(k).map(|x| x.to_bits())
            {
                record(
                    format!("metrics.{k}"),
                    format!(
                        "agent={:?} vector={:?}",
                        a.span.metrics.get(k),
                        v.span.metrics.get(k)
                    ),
                );
            }
        }
    }

    grouped
}

fn compute_coverage<'a>(
    input: &'a ExportTraceServiceRequest,
    vector_spans: usize,
    agent_spans: usize,
) -> Coverage<'a> {
    let mut services: BTreeMap<&'a str, usize> = BTreeMap::new();
    let mut traces: BTreeMap<&'a [u8], usize> = BTreeMap::new();
    let mut span_services: BTreeMap<(&'a [u8], &'a [u8]), &'a str> = BTreeMap::new();
    let mut otlp_spans = 0;
    let mut root_spans = 0;
    let mut error_spans = 0;
    let mut spans_with_events = 0;
    let mut spans_with_links = 0;

    for rs in &input.resource_spans {
        let svc = service_name(rs);
        for ss in &rs.scope_spans {
            for span in &ss.spans {
                otlp_spans += 1;
                *services.entry(svc).or_default() += 1;
                *traces.entry(span.trace_id.as_slice()).or_default() += 1;
                span_services.insert((span.trace_id.as_slice(), span.span_id.as_slice()), svc);
                if span.parent_span_id.is_empty() {
                    root_spans += 1;
                }
                if span
                    .status
                    .as_ref()
                    .is_some_and(|s| s.code == OtlpStatusCode::Error as i32)
                {
                    error_spans += 1;
                }
                if !span.events.is_empty() {
                    spans_with_events += 1;
                }
                if !span.links.is_empty() {
                    spans_with_links += 1;
                }
            }
        }
    }

    let mut children_with_captured_parent = 0;
    let mut cross_service_parent_links = 0;
    for rs in &input.resource_spans {
        let svc = service_name(rs);
        for ss in &rs.scope_spans {
            for span in &ss.spans {
                if !span.parent_span_id.is_empty()
                    && let Some(&parent_svc) = span_services
                        .get(&(span.trace_id.as_slice(), span.parent_span_id.as_slice()))
                {
                    children_with_captured_parent += 1;
                    if parent_svc != svc {
                        cross_service_parent_links += 1;
                    }
                }
            }
        }
    }

    Coverage {
        services,
        otlp_spans,
        vector_spans,
        agent_spans,
        multi_span_traces: traces.values().filter(|&&count| count > 1).count(),
        traces: traces.len(),
        root_spans,
        children_with_captured_parent,
        cross_service_parent_links,
        error_spans,
        spans_with_events,
        spans_with_links,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn otlp_to_datadog_traces_conformance() {
    let output_dir = Path::new(OUTPUT);
    let input = read_input_jsonl(&output_dir.join("input.jsonl"));

    let vector_raw: FakeIntakeResponseRaw =
        get_fakeintake_payloads(&fake_intake_vector_address(), TRACES_ENDPOINT).await;
    let agent_raw: FakeIntakeResponseRaw =
        get_fakeintake_payloads(&fake_intake_agent_address(), TRACES_ENDPOINT).await;

    let vector_payloads =
        decode_agent_payloads(&vector_raw).expect("decoding fakeintake-vector payloads failed");
    let agent_payloads =
        decode_agent_payloads(&agent_raw).expect("decoding fakeintake-agent payloads failed");

    assert!(
        !vector_payloads.is_empty(),
        "fakeintake-vector received no AgentPayloads"
    );
    assert!(
        !agent_payloads.is_empty(),
        "fakeintake-agent received no AgentPayloads"
    );
    assert!(
        agent_payloads
            .iter()
            .all(|p| p.idx_tracer_payloads.is_empty()),
        "fakeintake-agent received indexed payloads; expected disable-convert-traces"
    );

    let vector_records = flatten_dd_payloads(&vector_payloads, false);
    let agent_records = flatten_dd_payloads(&agent_payloads, true);

    let vector_span_count: usize = vector_records.values().map(Vec::len).sum();
    let agent_span_count: usize = agent_records.values().map(Vec::len).sum();

    let coverage = compute_coverage(&input, vector_span_count, agent_span_count);
    fs::write(
        output_dir.join("coverage.json"),
        serde_json::to_string_pretty(&coverage).unwrap(),
    )
    .expect("writing coverage.json failed");

    // 1. Input coverage checks.
    for required in REQUIRED_SERVICES {
        assert!(
            coverage.services.get(required).copied().unwrap_or(0) > 0,
            "input capture missing required service {required}; saw {:?}",
            coverage.services
        );
    }
    assert!(coverage.root_spans > 0, "input capture has no root spans");
    assert!(
        coverage.multi_span_traces > 0,
        "input capture has no multi-span traces"
    );
    assert!(
        coverage.cross_service_parent_links > 0,
        "input capture has no cross-service parent links"
    );
    assert!(coverage.error_spans > 0, "input capture has no error spans");

    // 2. Build RFC-expected spans from input.jsonl.
    let mut expected_records: BTreeMap<SpanKey, Vec<RfcExpectedSpan>> = BTreeMap::new();
    for rs in &input.resource_spans {
        for ss in &rs.scope_spans {
            for span in &ss.spans {
                if let Some((key, expected)) = rfc_expected_span(rs, span) {
                    expected_records.entry(key).or_default().push(expected);
                }
            }
        }
    }

    // 3. Hard check A: completeness + RFC-specified fields against input.jsonl.
    let mut rfc_diffs: Vec<String> = Vec::new();
    let all_keys: BTreeSet<SpanKey> = expected_records
        .keys()
        .chain(vector_records.keys())
        .copied()
        .collect();
    for key in all_keys {
        let exp_list = expected_records.get(&key);
        let act_list = vector_records.get(&key);
        match (exp_list, act_list) {
            (Some(exp), None) => {
                rfc_diffs.push(format!(
                    "MISSING trace={:032x} span={:016x} ({} expected, 0 actual) service={} name={:?}",
                    key.0, key.1, exp.len(), exp[0].service, exp[0].name
                ));
            }
            (None, Some(act)) => {
                rfc_diffs.push(format!(
                    "EXTRA trace={:032x} span={:016x} (0 expected, {} actual) service={} name={:?}",
                    key.0,
                    key.1,
                    act.len(),
                    act[0].span.service,
                    act[0].span.name
                ));
            }
            (Some(exp), Some(act)) => {
                if exp.len() != act.len() {
                    rfc_diffs.push(format!(
                        "COUNT MISMATCH trace={:032x} span={:016x}: expected {}, got {}",
                        key.0,
                        key.1,
                        exp.len(),
                        act.len()
                    ));
                    continue;
                }
                for (e, a) in exp.iter().zip(act.iter()) {
                    let lines = check_rfc_record(key, e, a);
                    if !lines.is_empty() {
                        rfc_diffs.push(lines.join("\n"));
                    }
                }
            }
            (None, None) => unreachable!(),
        }
    }

    // 4. Hard check B: Agent-deferred derivations (Span.type, Span.resource, TracerPayload semconv).
    let mut agent_deferred_diffs: Vec<String> = Vec::new();
    let mut agent_matched_spans = 0usize;
    for (key, vec_list) in &vector_records {
        let Some(agent_list) = agent_records.get(key) else {
            continue;
        };
        if let (Some(a), Some(v)) = (agent_list.first(), vec_list.first()) {
            agent_matched_spans += 1;
            let lines = check_agent_deferred_fields(*key, a, v);
            if !lines.is_empty() {
                agent_deferred_diffs.push(lines.join("\n"));
            }
        }
    }

    // 5. Non-blocking informational diff summary (everything else Agent vs Vector).
    let other_diffs = summarize_other_agent_diffs(&agent_records, &vector_records);

    // Write evidence files.
    fs::write(
        output_dir.join("rfc_differences.txt"),
        rfc_diffs.join("\n\n"),
    )
    .expect("writing rfc_differences.txt failed");
    fs::write(
        output_dir.join("agent_deferred_differences.txt"),
        agent_deferred_diffs.join("\n\n"),
    )
    .expect("writing agent_deferred_differences.txt failed");

    let mut other_diff_text = String::new();
    for (bucket, (count, example)) in &other_diffs {
        writeln!(other_diff_text, "{bucket}: {count} spans (e.g. {example})").unwrap();
    }
    fs::write(
        output_dir.join("agent_vs_vector_diff.txt"),
        &other_diff_text,
    )
    .expect("writing agent_vs_vector_diff.txt failed");

    let mut summary = String::new();
    writeln!(summary, "# OTLP -> datadog_traces E2E summary\n").unwrap();
    writeln!(summary, "- OTLP input spans: {}", coverage.otlp_spans).unwrap();
    writeln!(summary, "- Vector output spans: {}", coverage.vector_spans).unwrap();
    writeln!(summary, "- Agent reference spans: {}", coverage.agent_spans).unwrap();
    writeln!(
        summary,
        "- Spans matched between Agent and Vector: {agent_matched_spans}"
    )
    .unwrap();
    writeln!(
        summary,
        "- RFC-specified check failures: {}",
        rfc_diffs.len()
    )
    .unwrap();
    writeln!(
        summary,
        "- Agent-deferred check failures: {}",
        agent_deferred_diffs.len()
    )
    .unwrap();
    writeln!(
        summary,
        "\n## Informational: other Agent vs Vector differences ({} keys)\n",
        other_diffs.len()
    )
    .unwrap();
    for (bucket, (count, example)) in other_diffs.iter().take(40) {
        writeln!(summary, "- `{bucket}`: {count} spans ({example})").unwrap();
    }
    fs::write(output_dir.join("summary.md"), &summary).expect("writing summary.md failed");
    eprintln!("{summary}");

    assert!(
        agent_matched_spans > 0,
        "no spans matched between fakeintake-agent and fakeintake-vector"
    );

    if !rfc_diffs.is_empty() || !agent_deferred_diffs.is_empty() {
        let mut msg = String::new();
        if !rfc_diffs.is_empty() {
            writeln!(
                msg,
                "{} RFC-specified span differences (showing first {}):",
                rfc_diffs.len(),
                rfc_diffs.len().min(LOGGED_DIFFERENCES)
            )
            .unwrap();
            for diff in rfc_diffs.iter().take(LOGGED_DIFFERENCES) {
                writeln!(msg, "{diff}\n").unwrap();
            }
        }
        if !agent_deferred_diffs.is_empty() {
            writeln!(
                msg,
                "{} Agent-deferred derivation differences (showing first {}):",
                agent_deferred_diffs.len(),
                agent_deferred_diffs.len().min(LOGGED_DIFFERENCES)
            )
            .unwrap();
            for diff in agent_deferred_diffs.iter().take(LOGGED_DIFFERENCES) {
                writeln!(msg, "{diff}\n").unwrap();
            }
        }
        panic!("{msg}");
    }
}

#[cfg(test)]
mod unit_tests {
    use vector_lib::opentelemetry::proto::{
        resource::v1::Resource,
        trace::v1::{ScopeSpans, Status},
    };

    use super::*;

    fn kv_str(k: &str, v: &str) -> KeyValue {
        KeyValue {
            key: k.to_owned(),
            value: Some(AnyValue {
                value: Some(OtlpValue::StringValue(v.to_owned())),
            }),
        }
    }

    fn kv_int(k: &str, v: i64) -> KeyValue {
        KeyValue {
            key: k.to_owned(),
            value: Some(AnyValue {
                value: Some(OtlpValue::IntValue(v)),
            }),
        }
    }

    #[test]
    fn rfc_model_flattens_resource_attrs_with_span_tie_breaker_and_sink_tags() {
        let trace_id = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10_u128;
        let span_id = 0x1112_1314_1516_1718_u64;
        let rs = ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    kv_str("service.name", "checkout"),
                    kv_str("deployment.environment", "staging"),
                    kv_str("host.name", "node-1"),
                    kv_str("service.version", "3.1.0"),
                    kv_str("custom.resource", "from-resource"),
                    kv_str("shared.key", "resource-loses"),
                ],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans::default()],
            ..Default::default()
        };
        let span = OtlpSpan {
            trace_id: trace_id.to_be_bytes().to_vec(),
            span_id: span_id.to_be_bytes().to_vec(),
            name: "POST /checkout".to_owned(),
            kind: OtlpSpanKind::Server as i32,
            start_time_unix_nano: 1_000,
            end_time_unix_nano: 2_500,
            attributes: vec![
                kv_str("shared.key", "span-wins"),
                kv_int("http.status_code", 500),
            ],
            status: Some(Status {
                code: OtlpStatusCode::Error as i32,
                message: "boom".to_owned(),
            }),
            ..Default::default()
        };

        let ((got_trace_id, got_span_id), expected) = rfc_expected_span(&rs, &span).unwrap();
        assert_eq!(got_trace_id, trace_id);
        assert_eq!(got_span_id, span_id);
        assert_eq!(expected.service, "checkout");
        assert_eq!(expected.env, "staging");
        assert_eq!(expected.hostname, "node-1");
        assert_eq!(expected.duration, 1_500);
        assert_eq!(expected.error, 1);
        assert_eq!(
            expected.meta.get("_dd.p.tid").map(String::as_str),
            Some("0102030405060708")
        );
        assert_eq!(
            expected.meta.get("span.kind").map(String::as_str),
            Some("server")
        );
        assert_eq!(
            expected.meta.get("error.message").map(String::as_str),
            Some("boom")
        );
        assert_eq!(
            expected.meta.get("custom.resource").map(String::as_str),
            Some("from-resource")
        );
        assert_eq!(
            expected.meta.get("shared.key").map(String::as_str),
            Some("span-wins")
        );
        assert!(!expected.meta.contains_key("service.version"));
        assert_eq!(expected.metrics.get("http.status_code"), Some(&500.0));
    }
}
