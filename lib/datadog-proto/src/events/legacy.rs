use base64::prelude::{BASE64_STANDARD, Engine as _};
use fixed_decimal::{Decimal, FloatPrecision};
use serde_json::{Map as JsonMap, Value as JsonValue};
use vector_core::event::{ObjectMap, Value};

use super::{
    any_value::{as_escaped_object, as_tagged_bytes, float_value},
    native::{
        SAMPLING_MECHANISM_TAG, TRACE_ID_HIGH_TAG, field_array, field_bool, field_i64,
        field_object, field_text, field_timestamp, parse_u64_hex, trace_halves, u64_as_i64,
    },
};
use crate::idx::{encode_u64_id_hex, format_sampling_mechanism};

/// Projects one native idx trace event into the legacy Datadog trace shape.
///
/// Bools, arrays, and key-value lists become strings. Integers and doubles become
/// span metrics. Byte values become `meta_struct` on spans and lossy UTF-8 strings
/// on chunk tags. A null left by a NaN double becomes the string `NaN` in a tag and
/// a null metric on a span.
#[must_use]
pub fn native_to_legacy(event: &ObjectMap) -> ObjectMap {
    let mut tags = stringify_attributes(field_object(event, "attributes"));
    let mechanism = field_i64(event, "sampling_mechanism");
    if mechanism != 0 && !tags.contains_key(SAMPLING_MECHANISM_TAG) {
        tags.insert(
            SAMPLING_MECHANISM_TAG.into(),
            Value::from(format_sampling_mechanism(u32_from_i64(mechanism))),
        );
    }
    if let Some(payload_tags) = field_object(event, "payload_attributes") {
        for (key, value) in payload_tags {
            tags.insert(key.clone(), Value::from(value_as_legacy_string(value)));
        }
    }

    let (trace_high, trace_low) = trace_halves(&field_text(event, "trace_id"));
    let trace_id_high_tag = (trace_high != 0).then(|| encode_u64_id_hex(trace_high));
    let spans = field_array(event, "spans");
    let root_id = root_span_id(spans);
    let span_values = spans
        .iter()
        .filter_map(Value::as_object)
        .map(|span| {
            let high = trace_id_high_tag
                .as_deref()
                .filter(|_| Some(span_id(span)) == root_id);
            Value::Object(legacy_span(span, trace_low, high))
        })
        .collect();

    ObjectMap::from([
        ("priority".into(), Value::from(field_i64(event, "priority"))),
        ("origin".into(), owned_text(event, "origin")),
        ("dropped".into(), Value::from(field_bool(event, "dropped"))),
        ("tags".into(), Value::Object(tags)),
        ("spans".into(), Value::Array(span_values)),
        ("container_id".into(), owned_text(event, "container_id")),
        ("language_name".into(), owned_text(event, "language_name")),
        (
            "language_version".into(),
            owned_text(event, "language_version"),
        ),
        ("tracer_version".into(), owned_text(event, "tracer_version")),
        ("runtime_id".into(), owned_text(event, "runtime_id")),
        ("app_version".into(), owned_text(event, "app_version")),
    ])
}

fn legacy_span(span: &ObjectMap, trace_id_low: u64, trace_id_high_tag: Option<&str>) -> ObjectMap {
    let mut attributes = split_span_attributes(field_object(span, "attributes"));
    if let Some(trace_id_high_tag) = trace_id_high_tag
        && !attributes.meta.contains_key(TRACE_ID_HIGH_TAG)
    {
        attributes.meta.insert(
            TRACE_ID_HIGH_TAG.into(),
            Value::from(trace_id_high_tag.to_owned()),
        );
    }
    for (key, field) in [
        ("env", "env"),
        ("version", "version"),
        ("component", "component"),
    ] {
        insert_promoted(&mut attributes, key, &field_text(span, field));
    }
    let kind = field_text(span, "kind");
    if kind != "unknown" && !kind.is_empty() {
        insert_promoted(&mut attributes, "span.kind", &kind);
    }

    let links = field_array(span, "links")
        .iter()
        .filter_map(Value::as_object)
        .map(|link| Value::Object(legacy_link(link)))
        .collect();
    let events = field_array(span, "events")
        .iter()
        .filter_map(Value::as_object)
        .map(|event| Value::Object(legacy_event(event)))
        .collect();

    ObjectMap::from([
        ("service".into(), owned_text(span, "service")),
        ("name".into(), owned_text(span, "name")),
        ("resource".into(), owned_text(span, "resource")),
        ("trace_id".into(), Value::from(u64_as_i64(trace_id_low))),
        ("span_id".into(), Value::from(u64_as_i64(span_id(span)))),
        ("parent_id".into(), Value::from(u64_as_i64(parent_id(span)))),
        ("start".into(), field_timestamp(span, "start")),
        ("duration".into(), Value::from(field_i64(span, "duration"))),
        (
            "error".into(),
            Value::from(i64::from(field_bool(span, "error"))),
        ),
        ("meta".into(), Value::Object(attributes.meta)),
        ("metrics".into(), Value::Object(attributes.metrics)),
        ("type".into(), owned_text(span, "type")),
        ("meta_struct".into(), Value::Object(attributes.meta_struct)),
        ("span_links".into(), Value::Array(links)),
        ("span_events".into(), Value::Array(events)),
    ])
}

fn legacy_link(link: &ObjectMap) -> ObjectMap {
    let (trace_high, trace_low) = trace_halves(&field_text(link, "trace_id"));
    ObjectMap::from([
        ("trace_id".into(), Value::from(encode_u64_id_hex(trace_low))),
        (
            "trace_id_high".into(),
            Value::from(encode_u64_id_hex(trace_high)),
        ),
        (
            "span_id".into(),
            Value::from(encode_u64_id_hex(parse_u64_hex(&field_text(
                link, "span_id",
            )))),
        ),
        (
            "attributes".into(),
            Value::Object(stringify_attributes(field_object(link, "attributes"))),
        ),
        ("tracestate".into(), owned_text(link, "tracestate")),
        ("flags".into(), Value::from(field_i64(link, "flags"))),
    ])
}

fn legacy_event(event: &ObjectMap) -> ObjectMap {
    let attributes = field_object(event, "attributes").map_or_else(ObjectMap::new, |attributes| {
        attributes
            .iter()
            .map(|(key, value)| (key.clone(), event_attribute_value(value)))
            .collect()
    });
    ObjectMap::from([
        ("time_unix_nano".into(), field_timestamp(event, "time")),
        ("name".into(), owned_text(event, "name")),
        ("attributes".into(), Value::Object(attributes)),
    ])
}

struct SpanAttributes {
    meta: ObjectMap,
    metrics: ObjectMap,
    meta_struct: ObjectMap,
}

fn split_span_attributes(attributes: Option<&ObjectMap>) -> SpanAttributes {
    let mut split = SpanAttributes {
        meta: ObjectMap::new(),
        metrics: ObjectMap::new(),
        meta_struct: ObjectMap::new(),
    };
    let Some(attributes) = attributes else {
        return split;
    };
    for (key, value) in attributes {
        match value {
            Value::String(text) => {
                split.meta.insert(key.clone(), Value::String(text.clone()));
            }
            Value::Bytes(bytes) => {
                split.meta.insert(
                    key.clone(),
                    Value::from(String::from_utf8_lossy(bytes).into_owned()),
                );
            }
            Value::Boolean(bool_value) => {
                split.meta.insert(
                    key.clone(),
                    Value::from(if *bool_value { "true" } else { "false" }),
                );
            }
            Value::Integer(int_value) => {
                split
                    .metrics
                    .insert(key.clone(), metric_from_int(*int_value));
            }
            Value::Float(float_value) => {
                split
                    .metrics
                    .insert(key.clone(), Value::Float(*float_value));
            }
            Value::Null => {
                split.metrics.insert(key.clone(), Value::Null);
            }
            Value::Object(entries) => {
                if let Some(bytes) = as_tagged_bytes(entries) {
                    split.meta_struct.insert(key.clone(), Value::Bytes(bytes));
                } else {
                    split
                        .meta
                        .insert(key.clone(), Value::from(json_text(&value_to_json(value))));
                }
            }
            Value::Array(_) => {
                split
                    .meta
                    .insert(key.clone(), Value::from(json_text(&value_to_json(value))));
            }
            Value::Timestamp(_) | Value::Regex(_) => {
                split.meta.insert(
                    key.clone(),
                    Value::from(value.to_string_lossy().into_owned()),
                );
            }
        }
    }
    split
}

fn insert_promoted(attributes: &mut SpanAttributes, key: &str, value: &str) {
    if !value.is_empty()
        && !attributes.meta.contains_key(key)
        && !attributes.metrics.contains_key(key)
        && !attributes.meta_struct.contains_key(key)
    {
        attributes.meta.insert(key.into(), Value::from(value));
    }
}

fn stringify_attributes(attributes: Option<&ObjectMap>) -> ObjectMap {
    attributes.map_or_else(ObjectMap::new, |attributes| {
        attributes
            .iter()
            .map(|(key, value)| (key.clone(), Value::from(value_as_legacy_string(value))))
            .collect()
    })
}

fn value_as_legacy_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.to_string(),
        Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Boolean(bool_value) => if *bool_value { "true" } else { "false" }.to_owned(),
        Value::Integer(int_value) => int_value.to_string(),
        Value::Float(float_value) => format_f64(float_value.into_inner()),
        Value::Null => "NaN".to_owned(),
        Value::Object(entries) => {
            if let Some(bytes) = as_tagged_bytes(entries) {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                json_text(&value_to_json(value))
            }
        }
        Value::Array(_) => json_text(&value_to_json(value)),
        Value::Timestamp(_) | Value::Regex(_) => value.to_string_lossy().into_owned(),
    }
}

fn event_attribute_value(value: &Value) -> Value {
    if event_attribute_becomes_json(value) {
        Value::from(json_text(&value_to_json(value)))
    } else {
        value.clone()
    }
}

/// Whether [`native_to_legacy`] stores an event attribute as JSON text rather than as is.
#[must_use]
pub fn event_attribute_becomes_json(value: &Value) -> bool {
    match value {
        Value::Object(_) => true,
        Value::Array(items) => !items.iter().all(is_scalar),
        _ => false,
    }
}

const fn is_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Null
            | Value::String(_)
            | Value::Bytes(_)
            | Value::Boolean(_)
            | Value::Integer(_)
            | Value::Float(_)
    )
}

fn value_to_json(value: &Value) -> JsonValue {
    match value {
        Value::String(text) => JsonValue::String(text.to_string()),
        Value::Bytes(bytes) => JsonValue::String(String::from_utf8_lossy(bytes).into_owned()),
        Value::Boolean(bool_value) => JsonValue::Bool(*bool_value),
        Value::Integer(int_value) => JsonValue::Number((*int_value).into()),
        Value::Float(float_value) => json_f64(float_value.into_inner()),
        Value::Array(items) => JsonValue::Array(items.iter().map(value_to_json).collect()),
        Value::Object(entries) => {
            if let Some(bytes) = as_tagged_bytes(entries) {
                return JsonValue::String(BASE64_STANDARD.encode(&bytes));
            }
            let entries = as_escaped_object(entries).unwrap_or(entries);
            let mut object = JsonMap::new();
            for (key, item) in entries {
                object.insert(key.to_string(), value_to_json(item));
            }
            JsonValue::Object(object)
        }
        Value::Null => JsonValue::Null,
        Value::Timestamp(_) | Value::Regex(_) => {
            JsonValue::String(value.to_string_lossy().into_owned())
        }
    }
}

fn json_f64(value: f64) -> JsonValue {
    serde_json::Number::from_f64(value).map_or(JsonValue::Null, JsonValue::Number)
}

fn json_text(value: &JsonValue) -> String {
    serde_json::to_string(value).expect("serializing a serde_json::Value cannot fail")
}

/// Byte length of a double rendered the way the Agent's `AnyValue.AsString` does.
#[must_use]
pub fn double_text_len(value: f64) -> usize {
    format_f64(value).len()
}

/// Renders `value` the way the Agent's `AnyValue.AsString` does.
fn format_f64(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            "+Inf"
        } else {
            "-Inf"
        }
        .to_owned()
    } else {
        Decimal::try_from_f64(value, FloatPrecision::RoundTrip)
            .expect("a finite f64 is within Decimal's magnitude limits")
            .to_string()
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Legacy span metrics are f64, and the Datadog traces sink drops other metric types."
)]
fn metric_from_int(value: i64) -> Value {
    float_value(value as f64)
}

fn owned_text(map: &ObjectMap, key: &str) -> Value {
    Value::from(field_text(map, key).into_owned())
}

fn root_span_id(spans: &[Value]) -> Option<u64> {
    spans
        .iter()
        .filter_map(Value::as_object)
        .find(|span| parent_id(span) == 0)
        .or_else(|| spans.iter().find_map(Value::as_object))
        .map(span_id)
}

fn span_id(span: &ObjectMap) -> u64 {
    parse_u64_hex(&field_text(span, "span_id"))
}

fn parent_id(span: &ObjectMap) -> u64 {
    parse_u64_hex(&field_text(span, "parent_id"))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Sampling mechanisms are protobuf uint32 values stored in an i64."
)]
const fn u32_from_i64(value: i64) -> u32 {
    value as u32
}

#[cfg(test)]
mod tests {
    use proptest::{
        num::f64::{NEGATIVE, NORMAL, POSITIVE, SUBNORMAL, ZERO},
        prelude::*,
    };

    use super::format_f64;

    proptest! {
        /// Parsing the output must recover the input bits, so digit placement cannot
        /// drift. The literal cases in the mapping tests pin Go's tie-breaking, which
        /// `f64::parse` cannot observe on its own.
        #[test]
        fn format_f64_round_trips(value in POSITIVE | NEGATIVE | NORMAL | SUBNORMAL | ZERO) {
            let formatted = format_f64(value);
            prop_assert!(!formatted.contains('e'));
            prop_assert_eq!(formatted.parse::<f64>().unwrap().to_bits(), value.to_bits());
        }
    }
}
