use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use bytes::Bytes;
use chrono::{TimeZone, Utc};
use vector_core::event::{ObjectMap, Value};

use super::any_value::{
    UnsetAttribute, attributes_to_object, bytes_value, float_value, from_value,
    object_to_attributes,
};
use crate::{
    idx::{
        encode_u64_id_hex, join_trace_id, parse_sampling_mechanism, span_kind_from_name,
        span_kind_name, split_trace_id,
    },
    trace::{
        self,
        idx::{self, InvalidStringRef, SpanKind, StringTable},
    },
};

pub(super) const SAMPLING_MECHANISM_TAG: &str = "_dd.p.dm";
pub(super) const TRACE_ID_HIGH_TAG: &str = "_dd.p.tid";

/// One native trace event per chunk in `payload`.
///
/// `containerDebug` is dropped. String refs that miss the table return
/// [`InvalidStringRef`].
///
/// # Errors
///
/// Returns [`InvalidStringRef`] when a string ref is past the end of the table.
pub fn decode_tracer_payload(
    payload: idx::TracerPayload,
) -> Result<Vec<ObjectMap>, InvalidStringRef> {
    let table = StringTable::new(&payload.strings);
    let fields = TracerFields {
        container_id: table.get(payload.container_id_ref)?,
        language_name: table.get(payload.language_name_ref)?,
        language_version: table.get(payload.language_version_ref)?,
        tracer_version: table.get(payload.tracer_version_ref)?,
        runtime_id: table.get(payload.runtime_id_ref)?,
        app_version: table.get(payload.app_version_ref)?,
        payload_env: table.get(payload.env_ref)?,
        payload_hostname: table.get(payload.hostname_ref)?,
        payload_attributes: attributes_to_object(
            &table,
            &payload.attributes,
            UnsetAttribute::EmptyString,
        )?,
    };
    payload
        .chunks
        .into_iter()
        .map(|chunk| decode_chunk(&table, &fields, chunk))
        .collect()
}

/// One native trace event per chunk in legacy `payload`.
///
/// Preserves the separate payload-level and chunk-level metadata while they are still intact:
/// `chunk.tags` becomes `attributes`, `payload.tags` becomes `payload_attributes`, and
/// `payload.env` / `payload.hostname` become `payload_env` / `payload_hostname`.
/// `containerDebug` is dropped.
#[must_use]
pub fn decode_legacy_tracer_payload(payload: trace::TracerPayload) -> Vec<ObjectMap> {
    let payload_attributes = string_map_to_object(payload.tags);
    let fields = TracerFields {
        container_id: &payload.container_id,
        language_name: &payload.language_name,
        language_version: &payload.language_version,
        tracer_version: &payload.tracer_version,
        runtime_id: &payload.runtime_id,
        app_version: &payload.app_version,
        payload_env: &payload.env,
        payload_hostname: &payload.hostname,
        payload_attributes,
    };
    payload
        .chunks
        .into_iter()
        .map(|chunk| decode_legacy_chunk(&fields, chunk))
        .collect()
}

/// Encodes one native trace event as an idx `TracerPayload` with a single chunk.
///
/// The string table starts with `""` and has no duplicate entries. Missing fields
/// use the protobuf defaults.
#[must_use]
pub fn encode_tracer_payload(event: &ObjectMap) -> idx::TracerPayload {
    let mut interner = Interner::new();
    let chunk = encode_chunk(&mut interner, event);
    let container_id_ref = interner.intern(&field_text(event, "container_id"));
    let language_name_ref = interner.intern(&field_text(event, "language_name"));
    let language_version_ref = interner.intern(&field_text(event, "language_version"));
    let tracer_version_ref = interner.intern(&field_text(event, "tracer_version"));
    let runtime_id_ref = interner.intern(&field_text(event, "runtime_id"));
    let env_ref = interner.intern(&field_text(event, "payload_env"));
    let hostname_ref = interner.intern(&field_text(event, "payload_hostname"));
    let app_version_ref = interner.intern(&field_text(event, "app_version"));
    let mut attributes = field_object(event, "payload_attributes")
        .map_or_else(BTreeMap::new, |attributes| {
            object_to_attributes(&mut interner, attributes)
        });
    // Agent payload tags are not an idx field. They fill payload attribute keys that are
    // not already set, so a native event does not drop them on the way back out. A key
    // that is already in `payload_attributes` keeps that value.
    if let Some(tags) = field_object(event, "tags") {
        for (key, value) in tags {
            let key_ref = interner.intern(key);
            attributes
                .entry(key_ref)
                .or_insert_with(|| from_value(&mut interner, value));
        }
    }
    idx::TracerPayload {
        strings: interner.strings,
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
        container_debug: None,
    }
}

struct TracerFields<'a> {
    container_id: &'a str,
    language_name: &'a str,
    language_version: &'a str,
    tracer_version: &'a str,
    runtime_id: &'a str,
    app_version: &'a str,
    payload_env: &'a str,
    payload_hostname: &'a str,
    payload_attributes: ObjectMap,
}

fn decode_chunk(
    table: &StringTable<'_>,
    fields: &TracerFields<'_>,
    chunk: idx::TraceChunk,
) -> Result<ObjectMap, InvalidStringRef> {
    let spans = chunk
        .spans
        .into_iter()
        .map(|span| decode_span(table, &span).map(Value::Object))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ObjectMap::from([
        ("container_id".into(), Value::from(fields.container_id)),
        ("language_name".into(), Value::from(fields.language_name)),
        (
            "language_version".into(),
            Value::from(fields.language_version),
        ),
        ("tracer_version".into(), Value::from(fields.tracer_version)),
        ("runtime_id".into(), Value::from(fields.runtime_id)),
        ("app_version".into(), Value::from(fields.app_version)),
        ("payload_env".into(), Value::from(fields.payload_env)),
        (
            "payload_hostname".into(),
            Value::from(fields.payload_hostname),
        ),
        (
            "payload_attributes".into(),
            Value::Object(fields.payload_attributes.clone()),
        ),
        ("priority".into(), Value::from(i64::from(chunk.priority))),
        ("origin".into(), Value::from(table.get(chunk.origin_ref)?)),
        ("dropped".into(), Value::from(chunk.dropped_trace)),
        (
            "sampling_mechanism".into(),
            Value::from(i64::from(chunk.sampling_mechanism)),
        ),
        (
            "trace_id".into(),
            Value::from(trace_id_hex(&chunk.trace_id)),
        ),
        (
            "attributes".into(),
            Value::Object(attributes_to_object(
                table,
                &chunk.attributes,
                UnsetAttribute::EmptyString,
            )?),
        ),
        ("spans".into(), Value::Array(spans)),
    ]))
}

fn decode_span(table: &StringTable<'_>, span: &idx::Span) -> Result<ObjectMap, InvalidStringRef> {
    let links = span
        .links
        .iter()
        .map(|link| decode_link(table, link).map(Value::Object))
        .collect::<Result<Vec<_>, _>>()?;
    let events = span
        .events
        .iter()
        .map(|event| decode_event(table, event).map(Value::Object))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ObjectMap::from([
        ("service".into(), Value::from(table.get(span.service_ref)?)),
        ("name".into(), Value::from(table.get(span.name_ref)?)),
        (
            "resource".into(),
            Value::from(table.get(span.resource_ref)?),
        ),
        ("type".into(), Value::from(table.get(span.type_ref)?)),
        (
            "span_id".into(),
            Value::from(encode_u64_id_hex(span.span_id)),
        ),
        (
            "parent_id".into(),
            Value::from(encode_u64_id_hex(span.parent_id)),
        ),
        ("start".into(), timestamp_from_nanos(span.start)),
        ("duration".into(), Value::from(u64_as_i64(span.duration))),
        ("error".into(), Value::from(span.error)),
        ("env".into(), Value::from(table.get(span.env_ref)?)),
        ("version".into(), Value::from(table.get(span.version_ref)?)),
        (
            "component".into(),
            Value::from(table.get(span.component_ref)?),
        ),
        ("kind".into(), Value::from(kind_name(span.kind))),
        (
            "attributes".into(),
            Value::Object(attributes_to_object(
                table,
                &span.attributes,
                UnsetAttribute::Skip,
            )?),
        ),
        ("links".into(), Value::Array(links)),
        ("events".into(), Value::Array(events)),
    ]))
}

fn decode_link(
    table: &StringTable<'_>,
    link: &idx::SpanLink,
) -> Result<ObjectMap, InvalidStringRef> {
    Ok(ObjectMap::from([
        ("trace_id".into(), Value::from(trace_id_hex(&link.trace_id))),
        (
            "span_id".into(),
            Value::from(encode_u64_id_hex(link.span_id)),
        ),
        (
            "attributes".into(),
            Value::Object(attributes_to_object(
                table,
                &link.attributes,
                UnsetAttribute::EmptyString,
            )?),
        ),
        (
            "tracestate".into(),
            Value::from(table.get(link.tracestate_ref)?),
        ),
        ("flags".into(), Value::from(i64::from(link.flags))),
    ]))
}

fn decode_event(
    table: &StringTable<'_>,
    event: &idx::SpanEvent,
) -> Result<ObjectMap, InvalidStringRef> {
    Ok(ObjectMap::from([
        ("time".into(), timestamp_from_nanos(event.time)),
        ("name".into(), Value::from(table.get(event.name_ref)?)),
        (
            "attributes".into(),
            Value::Object(attributes_to_object(
                table,
                &event.attributes,
                UnsetAttribute::Null,
            )?),
        ),
    ]))
}

fn decode_legacy_chunk(fields: &TracerFields<'_>, mut chunk: trace::TraceChunk) -> ObjectMap {
    let root_index = chunk
        .spans
        .iter()
        .position(|span| span.parent_id == 0)
        .or_else(|| (!chunk.spans.is_empty()).then_some(0));

    let mut sampling_mechanism = 0_u32;
    if let Some(value) = chunk.tags.get(SAMPLING_MECHANISM_TAG) {
        if let Some(mechanism) = parse_sampling_mechanism(value)
            && mechanism != 0
        {
            sampling_mechanism = mechanism;
            chunk.tags.remove(SAMPLING_MECHANISM_TAG);
        }
    } else {
        sampling_mechanism = extract_sampling_mechanism(&mut chunk.spans, root_index);
    }

    let trace_low = root_index.map_or(0, |index| chunk.spans[index].trace_id);
    let trace_high = extract_trace_id_high(&mut chunk.spans, root_index);
    let trace_id = format_trace_id_hex(trace_high, trace_low);

    let spans = chunk
        .spans
        .into_iter()
        .map(|span| Value::Object(decode_legacy_span(span)))
        .collect();

    ObjectMap::from([
        ("container_id".into(), Value::from(fields.container_id)),
        ("language_name".into(), Value::from(fields.language_name)),
        (
            "language_version".into(),
            Value::from(fields.language_version),
        ),
        ("tracer_version".into(), Value::from(fields.tracer_version)),
        ("runtime_id".into(), Value::from(fields.runtime_id)),
        ("app_version".into(), Value::from(fields.app_version)),
        ("payload_env".into(), Value::from(fields.payload_env)),
        (
            "payload_hostname".into(),
            Value::from(fields.payload_hostname),
        ),
        (
            "payload_attributes".into(),
            Value::Object(fields.payload_attributes.clone()),
        ),
        ("priority".into(), Value::from(i64::from(chunk.priority))),
        ("origin".into(), Value::from(chunk.origin)),
        ("dropped".into(), Value::from(chunk.dropped_trace)),
        (
            "sampling_mechanism".into(),
            Value::from(i64::from(sampling_mechanism)),
        ),
        ("trace_id".into(), Value::from(trace_id)),
        (
            "attributes".into(),
            Value::Object(string_map_to_object(chunk.tags)),
        ),
        ("spans".into(), Value::Array(spans)),
    ])
}

fn extract_sampling_mechanism(spans: &mut [trace::Span], root_index: Option<usize>) -> u32 {
    if let Some(index) = root_index
        && let Some(mechanism) = take_sampling_mechanism(&mut spans[index])
    {
        return mechanism;
    }
    for (index, span) in spans.iter_mut().enumerate() {
        if Some(index) == root_index {
            continue;
        }
        if let Some(mechanism) = take_sampling_mechanism(span) {
            return mechanism;
        }
    }
    0
}

fn take_sampling_mechanism(span: &mut trace::Span) -> Option<u32> {
    if span.metrics.contains_key(SAMPLING_MECHANISM_TAG)
        || span.meta_struct.contains_key(SAMPLING_MECHANISM_TAG)
    {
        return None;
    }
    let mechanism = span
        .meta
        .get(SAMPLING_MECHANISM_TAG)
        .and_then(|value| parse_sampling_mechanism(value))
        .filter(|&mechanism| mechanism != 0)?;
    span.meta.remove(SAMPLING_MECHANISM_TAG);
    Some(mechanism)
}

fn extract_trace_id_high(spans: &mut [trace::Span], root_index: Option<usize>) -> u64 {
    if let Some(index) = root_index
        && let Some(high) = take_trace_id_high(&mut spans[index])
    {
        return high;
    }
    for (index, span) in spans.iter_mut().enumerate() {
        if Some(index) == root_index {
            continue;
        }
        if let Some(high) = take_trace_id_high(span) {
            return high;
        }
    }
    0
}

fn take_trace_id_high(span: &mut trace::Span) -> Option<u64> {
    if span.metrics.contains_key(TRACE_ID_HIGH_TAG)
        || span.meta_struct.contains_key(TRACE_ID_HIGH_TAG)
    {
        return None;
    }
    let high = span
        .meta
        .get(TRACE_ID_HIGH_TAG)
        .filter(|value| !value.starts_with('+'))
        .and_then(|value| u64::from_str_radix(value, 16).ok())?;
    span.meta.remove(TRACE_ID_HIGH_TAG);
    Some(high)
}

fn take_promoted_meta(
    meta: &mut BTreeMap<String, String>,
    metrics: &BTreeMap<String, f64>,
    meta_struct: &BTreeMap<String, Vec<u8>>,
    key: &str,
) -> String {
    if metrics.contains_key(key) || meta_struct.contains_key(key) {
        return String::new();
    }
    meta.remove(key).unwrap_or_default()
}

fn take_promoted_span_kind(
    meta: &mut BTreeMap<String, String>,
    metrics: &BTreeMap<String, f64>,
    meta_struct: &BTreeMap<String, Vec<u8>>,
) -> &'static str {
    if metrics.contains_key("span.kind") || meta_struct.contains_key("span.kind") {
        return "unknown";
    }
    let kind = match meta.get("span.kind").map(String::as_str) {
        Some("internal") => "internal",
        Some("server") => "server",
        Some("client") => "client",
        Some("producer") => "producer",
        Some("consumer") => "consumer",
        _ => return "unknown",
    };
    meta.remove("span.kind");
    kind
}

fn decode_legacy_span(mut span: trace::Span) -> ObjectMap {
    let env = take_promoted_meta(&mut span.meta, &span.metrics, &span.meta_struct, "env");
    let version = take_promoted_meta(&mut span.meta, &span.metrics, &span.meta_struct, "version");
    let component = take_promoted_meta(
        &mut span.meta,
        &span.metrics,
        &span.meta_struct,
        "component",
    );
    let kind = take_promoted_span_kind(&mut span.meta, &span.metrics, &span.meta_struct);

    let mut attributes = string_map_to_object(span.meta);
    for (key, value) in span.metrics {
        attributes.insert(key.into(), float_value(value));
    }
    for (key, value) in span.meta_struct {
        attributes.insert(key.into(), bytes_value(Bytes::from(value)));
    }

    let links = span
        .span_links
        .into_iter()
        .map(|link| Value::Object(decode_legacy_link(link)))
        .collect();
    let events = span
        .span_events
        .into_iter()
        .map(|event| Value::Object(decode_legacy_event(event)))
        .collect();

    ObjectMap::from([
        ("service".into(), Value::from(span.service)),
        ("name".into(), Value::from(span.name)),
        ("resource".into(), Value::from(span.resource)),
        ("type".into(), Value::from(span.r#type)),
        (
            "span_id".into(),
            Value::from(encode_u64_id_hex(span.span_id)),
        ),
        (
            "parent_id".into(),
            Value::from(encode_u64_id_hex(span.parent_id)),
        ),
        ("start".into(), Value::from(Utc.timestamp_nanos(span.start))),
        ("duration".into(), Value::from(span.duration)),
        ("error".into(), Value::from(span.error != 0)),
        ("env".into(), Value::from(env)),
        ("version".into(), Value::from(version)),
        ("component".into(), Value::from(component)),
        ("kind".into(), Value::from(kind)),
        ("attributes".into(), Value::Object(attributes)),
        ("links".into(), Value::Array(links)),
        ("events".into(), Value::Array(events)),
    ])
}

fn decode_legacy_link(link: trace::SpanLink) -> ObjectMap {
    let trace_id = format_trace_id_hex(link.trace_id_high, link.trace_id);
    ObjectMap::from([
        ("trace_id".into(), Value::from(trace_id)),
        (
            "span_id".into(),
            Value::from(encode_u64_id_hex(link.span_id)),
        ),
        (
            "attributes".into(),
            Value::Object(string_map_to_object(link.attributes)),
        ),
        ("tracestate".into(), Value::from(link.tracestate)),
        ("flags".into(), Value::from(i64::from(link.flags))),
    ])
}

fn decode_legacy_event(event: trace::SpanEvent) -> ObjectMap {
    let attributes = event
        .attributes
        .into_iter()
        .map(|(key, value)| (key.into(), decode_legacy_event_attribute(value)))
        .collect();
    ObjectMap::from([
        ("time".into(), timestamp_from_nanos(event.time_unix_nano)),
        ("name".into(), Value::from(event.name)),
        ("attributes".into(), Value::Object(attributes)),
    ])
}

fn decode_legacy_event_attribute(value: trace::AttributeAnyValue) -> Value {
    use trace::attribute_any_value::AttributeAnyValueType;

    match AttributeAnyValueType::try_from(value.r#type)
        .unwrap_or(AttributeAnyValueType::StringValue)
    {
        AttributeAnyValueType::StringValue => Value::from(value.string_value),
        AttributeAnyValueType::BoolValue => Value::from(value.bool_value),
        AttributeAnyValueType::IntValue => Value::from(value.int_value),
        AttributeAnyValueType::DoubleValue => float_value(value.double_value),
        AttributeAnyValueType::ArrayValue => {
            Value::Array(value.array_value.map_or_else(Vec::new, |array| {
                array
                    .values
                    .into_iter()
                    .map(decode_legacy_event_array_value)
                    .collect()
            }))
        }
    }
}

fn decode_legacy_event_array_value(value: trace::AttributeArrayValue) -> Value {
    use trace::attribute_array_value::AttributeArrayValueType;

    match AttributeArrayValueType::try_from(value.r#type)
        .unwrap_or(AttributeArrayValueType::StringValue)
    {
        AttributeArrayValueType::StringValue => Value::from(value.string_value),
        AttributeArrayValueType::BoolValue => Value::from(value.bool_value),
        AttributeArrayValueType::IntValue => Value::from(value.int_value),
        AttributeArrayValueType::DoubleValue => float_value(value.double_value),
    }
}

fn string_map_to_object(map: BTreeMap<String, String>) -> ObjectMap {
    map.into_iter()
        .map(|(key, value)| (key.into(), Value::from(value)))
        .collect()
}

fn encode_chunk(interner: &mut Interner, event: &ObjectMap) -> idx::TraceChunk {
    let spans = field_array(event, "spans")
        .iter()
        .filter_map(Value::as_object)
        .map(|span| encode_span(interner, span))
        .collect();
    idx::TraceChunk {
        priority: i32_field(event, "priority"),
        origin_ref: interner.intern(&field_text(event, "origin")),
        attributes: field_object(event, "attributes").map_or_else(BTreeMap::new, |attributes| {
            object_to_attributes(interner, attributes)
        }),
        spans,
        dropped_trace: field_bool(event, "dropped"),
        trace_id: trace_id_bytes(&field_text(event, "trace_id")),
        sampling_mechanism: u32_field(event, "sampling_mechanism"),
    }
}

fn encode_span(interner: &mut Interner, span: &ObjectMap) -> idx::Span {
    idx::Span {
        service_ref: interner.intern(&field_text(span, "service")),
        name_ref: interner.intern(&field_text(span, "name")),
        resource_ref: interner.intern(&field_text(span, "resource")),
        span_id: parse_u64_hex(&field_text(span, "span_id")),
        parent_id: parse_u64_hex(&field_text(span, "parent_id")),
        start: timestamp_nanos(span, "start"),
        duration: u64_field(span, "duration"),
        error: field_bool(span, "error"),
        attributes: field_object(span, "attributes").map_or_else(BTreeMap::new, |attributes| {
            object_to_attributes(interner, attributes)
        }),
        type_ref: interner.intern(&field_text(span, "type")),
        links: field_array(span, "links")
            .iter()
            .filter_map(Value::as_object)
            .map(|link| encode_link(interner, link))
            .collect(),
        events: field_array(span, "events")
            .iter()
            .filter_map(Value::as_object)
            .map(|event| encode_event(interner, event))
            .collect(),
        env_ref: interner.intern(&field_text(span, "env")),
        version_ref: interner.intern(&field_text(span, "version")),
        component_ref: interner.intern(&field_text(span, "component")),
        kind: kind_from_name(&field_text(span, "kind")),
    }
}

fn encode_link(interner: &mut Interner, link: &ObjectMap) -> idx::SpanLink {
    idx::SpanLink {
        trace_id: trace_id_bytes(&field_text(link, "trace_id")),
        span_id: parse_u64_hex(&field_text(link, "span_id")),
        attributes: field_object(link, "attributes").map_or_else(BTreeMap::new, |attributes| {
            object_to_attributes(interner, attributes)
        }),
        tracestate_ref: interner.intern(&field_text(link, "tracestate")),
        flags: u32_field(link, "flags"),
    }
}

fn encode_event(interner: &mut Interner, event: &ObjectMap) -> idx::SpanEvent {
    idx::SpanEvent {
        time: timestamp_nanos(event, "time"),
        name_ref: interner.intern(&field_text(event, "name")),
        attributes: field_object(event, "attributes").map_or_else(BTreeMap::new, |attributes| {
            object_to_attributes(interner, attributes)
        }),
    }
}

pub(super) struct Interner {
    strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl Interner {
    pub(super) fn new() -> Self {
        Self {
            strings: vec![String::new()],
            index: HashMap::from([(String::new(), 0)]),
        }
    }

    pub(super) fn intern(&mut self, value: &str) -> u32 {
        if let Some(index) = self.index.get(value) {
            return *index;
        }
        let index = u32::try_from(self.strings.len()).expect("idx string table fits in u32");
        self.strings.push(value.to_owned());
        self.index.insert(value.to_owned(), index);
        index
    }
}

pub(super) fn trace_halves(text: &str) -> (u64, u64) {
    split_trace_id(&trace_id_bytes(text))
}

fn format_trace_id_hex(high: u64, low: u64) -> String {
    format!("{high:016x}{low:016x}")
}

fn trace_id_hex(bytes: &[u8]) -> String {
    let (high, low) = split_trace_id(bytes);
    format_trace_id_hex(high, low)
}

fn trace_id_bytes(text: &str) -> Vec<u8> {
    let (high_hex, low_hex) = if text.len() == 32 && text.is_ascii() {
        text.split_at(16)
    } else {
        let padded = format!("{text:0>32}");
        let hex = padded.get(padded.len().saturating_sub(32)..).unwrap_or("");
        let (high_hex, low_hex) = hex.split_at_checked(16).unwrap_or(("", ""));
        let high = u64::from_str_radix(high_hex, 16).unwrap_or(0);
        let low = u64::from_str_radix(low_hex, 16).unwrap_or(0);
        return join_trace_id(high, low).to_vec();
    };
    let high = u64::from_str_radix(high_hex, 16).unwrap_or(0);
    let low = u64::from_str_radix(low_hex, 16).unwrap_or(0);
    join_trace_id(high, low).to_vec()
}

pub(super) fn parse_u64_hex(text: &str) -> u64 {
    u64::from_str_radix(text, 16).unwrap_or(0)
}

fn kind_name(kind: i32) -> &'static str {
    SpanKind::try_from(kind).map_or("unknown", span_kind_name)
}

fn kind_from_name(name: &str) -> i32 {
    match name {
        "unknown" | "" => SpanKind::Unspecified,
        other => span_kind_from_name(other),
    }
    .into()
}

pub(super) fn field_text<'a>(map: &'a ObjectMap, key: &str) -> Cow<'a, str> {
    map.get(key)
        .map_or(Cow::Borrowed(""), Value::to_string_lossy)
}

pub(super) fn field_i64(map: &ObjectMap, key: &str) -> i64 {
    map.get(key).and_then(Value::as_integer).unwrap_or(0)
}

pub(super) fn field_bool(map: &ObjectMap, key: &str) -> bool {
    map.get(key).and_then(Value::as_boolean).unwrap_or(false)
}

pub(super) fn field_object<'a>(map: &'a ObjectMap, key: &str) -> Option<&'a ObjectMap> {
    map.get(key).and_then(Value::as_object)
}

pub(super) fn field_array<'a>(map: &'a ObjectMap, key: &str) -> &'a [Value] {
    map.get(key).and_then(Value::as_array).unwrap_or(&[])
}

pub(super) fn field_timestamp(map: &ObjectMap, key: &str) -> Value {
    map.get(key)
        .filter(|value| matches!(value, Value::Timestamp(_)))
        .cloned()
        .unwrap_or_else(|| timestamp_from_nanos(0))
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "Idx priority is a protobuf int32 stored in an i64."
)]
fn i32_field(map: &ObjectMap, key: &str) -> i32 {
    field_i64(map, key) as i32
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Idx flags and sampling mechanism are protobuf uint32 values."
)]
fn u32_field(map: &ObjectMap, key: &str) -> u32 {
    field_i64(map, key) as u32
}

#[allow(
    clippy::cast_sign_loss,
    reason = "Native duration keeps the protobuf uint64 bit pattern in an i64."
)]
fn u64_field(map: &ObjectMap, key: &str) -> u64 {
    field_i64(map, key) as u64
}

#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "Match the existing idx timestamp conversion."
)]
fn timestamp_nanos(map: &ObjectMap, key: &str) -> u64 {
    match map.get(key) {
        Some(Value::Timestamp(timestamp)) => timestamp.timestamp_nanos_opt().unwrap_or(0) as u64,
        Some(Value::Integer(value)) => *value as u64,
        _ => 0,
    }
}

#[allow(
    clippy::cast_possible_wrap,
    reason = "Match the existing idx timestamp conversion."
)]
fn timestamp_from_nanos(nanos: u64) -> Value {
    Value::from(Utc.timestamp_nanos(nanos as i64))
}

#[allow(
    clippy::cast_possible_wrap,
    reason = "Native duration keeps the protobuf uint64 bit pattern in an i64."
)]
pub(super) const fn u64_as_i64(value: u64) -> i64 {
    value as i64
}
