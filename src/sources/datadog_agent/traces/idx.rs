use std::{cell::Cell, collections::HashMap, fmt};

use bytes::Bytes;

use vector_lib::event::TraceLayout;

use super::{super::TracesLayout, super::ddtrace_proto, handler::event_from_map};
use crate::event::{ObjectMap, TraceEvent, Value};
use ddtrace_proto::{
    events::{
        decode_tracer_payload, double_text_len, event_attribute_becomes_json, native_to_legacy,
    },
    idx::{self, InvalidStringRef, StringTable},
};

#[cfg(test)]
mod tests;

// Approximates the container (`Value` or map entry) that holds each copied string, so refs to
// empty strings still count.
const STRING_COPY_OVERHEAD_BYTES: usize = std::mem::size_of::<Value>();

/// Bounds the bytes copied out of idx string tables, the payload-level values copied into every
/// chunk, and the values built from non-string scalars, across all idx tracer payloads in one
/// request.
///
/// A single string table entry can be referenced any number of times, and a scalar that takes a few
/// bytes on the wire can become a much longer string or a whole `Value` slot, so the decoded events
/// can be far larger than the request body that the decompression limit already bounds.
pub(super) struct ExpansionBudget {
    limit: usize,
    used: Cell<usize>,
}

impl ExpansionBudget {
    pub(super) const fn new(limit: usize) -> Self {
        Self {
            limit,
            used: Cell::new(0),
        }
    }

    fn charge(&self, bytes: usize) -> Result<(), IdxConversionError> {
        self.check_room(bytes).map(|()| {
            self.used.set(self.used.get().saturating_add(bytes));
        })
    }

    /// Fails if `bytes` more would exceed the limit, without charging them.
    fn check_room(&self, bytes: usize) -> Result<(), IdxConversionError> {
        self.used
            .get()
            .checked_add(bytes)
            .filter(|&used| used <= self.limit)
            .map(drop)
            .ok_or(IdxConversionError::ExpansionLimitExceeded { limit: self.limit })
    }

    /// Charges one copy of the Agent fields written onto every trace event.
    ///
    /// `copies` is the number of events converted from indexed payloads. Events from legacy payloads
    /// are not charged, because their count is already bounded by the encoded body size.
    pub(super) fn charge_agent_metadata(
        &self,
        copies: usize,
        hostname: &str,
        env: &str,
        agent_version: &str,
        tags: &ObjectMap,
    ) -> Result<(), IdxConversionError> {
        let per_copy = [hostname, env, agent_version]
            .into_iter()
            .map(|value| value.len().saturating_add(STRING_COPY_OVERHEAD_BYTES))
            .chain(tags.iter().map(|(key, value)| {
                key.len()
                    .saturating_add(value.as_bytes().map_or(0, Bytes::len))
                    .saturating_add(STRING_COPY_OVERHEAD_BYTES)
            }))
            .fold(0, usize::saturating_add);
        self.charge(
            per_copy
                .checked_mul(copies)
                .ok_or(IdxConversionError::ExpansionLimitExceeded { limit: self.limit })?,
        )
    }
}

#[derive(Debug)]
pub(super) enum IdxConversionError {
    InvalidStringRef(InvalidStringRef),
    ExpansionLimitExceeded { limit: usize },
}

impl From<InvalidStringRef> for IdxConversionError {
    fn from(error: InvalidStringRef) -> Self {
        Self::InvalidStringRef(error)
    }
}

impl fmt::Display for IdxConversionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStringRef(error) => error.fmt(formatter),
            Self::ExpansionLimitExceeded { limit } => write!(
                formatter,
                "idx trace payload expands beyond the limit of {limit} bytes"
            ),
        }
    }
}

impl std::error::Error for IdxConversionError {}

pub(super) fn convert_idx_tracer_payload_with_layout(
    payload: ddtrace_proto::idx::TracerPayload,
    budget: &ExpansionBudget,
    layout: TracesLayout,
) -> Result<Vec<TraceEvent>, IdxConversionError> {
    // Reject before decoding. `referenced_bytes` bounds the copies decoding builds, including
    // native fields the legacy projection later drops. It can reject a payload whose final
    // events alone would fit.
    //
    // Decoding builds every native chunk before any is converted, and the native chunks are not
    // charged, so on the legacy layout the native chunks that have not yet been converted and the
    // charged legacy events can coexist. The pre-decode check keeps the former near the limit and
    // `charge_map` bounds the latter, so the transient peak is about twice the limit.
    if payload.chunks.is_empty() {
        budget.charge(referenced_bytes(&payload, TracesLayout::Native)?)?;
    } else {
        let estimated_bytes = referenced_bytes(&payload, layout)?;
        budget.check_room(estimated_bytes)?;
        if layout == TracesLayout::Legacy {
            // A key-value list keeps the last entry for each key, so `charge_map` sees only the
            // surviving entries. Charge the entries it overwrites too, so the legacy layout counts
            // every entry in the payload.
            charge_overwritten_json_entries(budget, &payload)?;
            budget.check_room(estimated_bytes)?;
        }
    }
    decode_tracer_payload(payload)?
        .into_iter()
        .map(|chunk| {
            let (map, trace_layout) = match layout {
                TracesLayout::Legacy => {
                    // Rendering a compound value as JSON keeps each string beside its escaped
                    // text. `charge_map` sees only the finished JSON.
                    charge_json_string_copies(budget, &chunk)?;
                    (native_to_legacy(&chunk), TraceLayout::Datadog)
                }
                TracesLayout::Native => (chunk, TraceLayout::DatadogIdx),
            };
            charge_map(budget, &map)?;
            Ok(event_from_map(map, trace_layout))
        })
        .collect()
}

fn charge_overwritten_json_entries(
    budget: &ExpansionBudget,
    payload: &idx::TracerPayload,
) -> Result<(), IdxConversionError> {
    let table = StringTable::new(&payload.strings);
    for value in payload.attributes.values() {
        charge_overwritten_value(budget, &table, value)?;
    }
    for chunk in &payload.chunks {
        for value in chunk.attributes.values() {
            charge_overwritten_value(budget, &table, value)?;
        }
        for span in &chunk.spans {
            for value in span.attributes.values() {
                charge_overwritten_value(budget, &table, value)?;
            }
            for link in &span.links {
                for value in link.attributes.values() {
                    charge_overwritten_value(budget, &table, value)?;
                }
            }
            for event in &span.events {
                for value in event.attributes.values() {
                    charge_overwritten_value(budget, &table, value)?;
                }
            }
        }
    }
    Ok(())
}

fn charge_overwritten_value(
    budget: &ExpansionBudget,
    table: &StringTable<'_>,
    value: &idx::AnyValue,
) -> Result<(), IdxConversionError> {
    match &value.value {
        Some(idx::any_value::Value::ArrayValue(array)) => {
            for item in &array.values {
                charge_overwritten_value(budget, table, item)?;
            }
            Ok(())
        }
        Some(idx::any_value::Value::KeyValueList(list)) => {
            let mut last_for_key = HashMap::new();
            for (index, entry) in list.key_values.iter().enumerate() {
                last_for_key.insert(table.get(entry.key)?, index);
            }
            for (index, entry) in list.key_values.iter().enumerate() {
                if last_for_key.get(table.get(entry.key)?) == Some(&index) {
                    if let Some(item) = &entry.value {
                        charge_overwritten_value(budget, table, item)?;
                    }
                } else {
                    charge_dropped_json_entry(budget, table, entry)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn charge_dropped_json_entry(
    budget: &ExpansionBudget,
    table: &StringTable<'_>,
    entry: &idx::KeyValue,
) -> Result<(), IdxConversionError> {
    let key = table.get(entry.key)?;
    budget.charge(key.len().saturating_add(json_string_len(key)))?;
    charge_dropped_json_value(budget, table, entry.value.as_ref())
}

fn charge_dropped_json_value(
    budget: &ExpansionBudget,
    table: &StringTable<'_>,
    value: Option<&idx::AnyValue>,
) -> Result<(), IdxConversionError> {
    let Some(value) = value else {
        return budget.charge("null".len());
    };
    match &value.value {
        None => budget.charge("null".len()),
        Some(idx::any_value::Value::BoolValue(bool_value)) => budget.charge(if *bool_value {
            "true".len()
        } else {
            "false".len()
        }),
        Some(idx::any_value::Value::IntValue(int_value)) => budget.charge(i64_json_len(*int_value)),
        Some(idx::any_value::Value::DoubleValue(double_value)) => {
            budget.charge(json_f64_len(*double_value))
        }
        Some(idx::any_value::Value::StringValueRef(index)) => {
            let text = table.get(*index)?;
            budget.charge(text.len().saturating_add(json_string_len(text)))
        }
        Some(idx::any_value::Value::BytesValue(bytes)) => {
            budget.charge(bytes.len().div_ceil(3).saturating_mul(8))
        }
        Some(idx::any_value::Value::ArrayValue(array)) => {
            budget.charge(array.values.len().saturating_add(1))?;
            for item in &array.values {
                charge_dropped_json_value(budget, table, Some(item))?;
            }
            Ok(())
        }
        Some(idx::any_value::Value::KeyValueList(list)) => {
            budget.charge(list.key_values.len().saturating_add(1))?;
            for entry in &list.key_values {
                charge_dropped_json_entry(budget, table, entry)?;
            }
            Ok(())
        }
    }
}

fn json_string_len(value: &str) -> usize {
    value
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .fold(2, usize::saturating_add)
}

const fn i64_json_len(value: i64) -> usize {
    let mut magnitude = value.unsigned_abs();
    let mut digits = 1usize;
    while magnitude >= 10 {
        magnitude /= 10;
        digits = digits.saturating_add(1);
    }
    if value < 0 {
        digits.saturating_add(1)
    } else {
        digits
    }
}

fn json_f64_len(value: f64) -> usize {
    serde_json::Number::from_f64(value).map_or("null".len(), |number| number.to_string().len())
}

/// Charges the raw string copies that exist while a legacy compound value is rendered as JSON.
fn charge_json_string_copies(
    budget: &ExpansionBudget,
    chunk: &ObjectMap,
) -> Result<(), IdxConversionError> {
    let mut escaped_bytes = 0_usize;
    charge_compound_attributes(budget, chunk.get("attributes"), &mut escaped_bytes)?;
    charge_compound_attributes(budget, chunk.get("payload_attributes"), &mut escaped_bytes)?;
    for span in array_items(chunk.get("spans")) {
        let Some(span) = span.as_object() else {
            continue;
        };
        charge_compound_attributes(budget, span.get("attributes"), &mut escaped_bytes)?;
        for link in array_items(span.get("links")) {
            charge_compound_attributes(
                budget,
                link.as_object().and_then(|link| link.get("attributes")),
                &mut escaped_bytes,
            )?;
        }
        for event in array_items(span.get("events")) {
            let Some(attributes) = event
                .as_object()
                .and_then(|event| event.get("attributes"))
                .and_then(Value::as_object)
            else {
                continue;
            };
            for value in attributes.values() {
                if event_attribute_becomes_json(value) {
                    charge_json_strings(budget, value, &mut escaped_bytes)?;
                }
            }
        }
    }
    budget.check_room(escaped_bytes)
}

fn charge_compound_attributes(
    budget: &ExpansionBudget,
    attributes: Option<&Value>,
    escaped_bytes: &mut usize,
) -> Result<(), IdxConversionError> {
    let Some(attributes) = attributes.and_then(Value::as_object) else {
        return Ok(());
    };
    for value in attributes.values() {
        if matches!(value, Value::Array(_) | Value::Object(_)) {
            charge_json_strings(budget, value, escaped_bytes)?;
        }
    }
    Ok(())
}

fn charge_json_strings(
    budget: &ExpansionBudget,
    value: &Value,
    escaped_bytes: &mut usize,
) -> Result<(), IdxConversionError> {
    match value {
        Value::String(text) => {
            *escaped_bytes = escaped_bytes.saturating_add(json_string_len(text));
            budget.charge(text.len())
        }
        Value::Array(items) => {
            for item in items {
                charge_json_strings(budget, item, escaped_bytes)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (key, item) in map {
                *escaped_bytes = escaped_bytes.saturating_add(json_string_len(key));
                budget.charge(key.len())?;
                charge_json_strings(budget, item, escaped_bytes)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn array_items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).unwrap_or(&[])
}

fn charge_map(budget: &ExpansionBudget, map: &ObjectMap) -> Result<(), IdxConversionError> {
    for (key, value) in map {
        budget.charge(key.len().saturating_add(STRING_COPY_OVERHEAD_BYTES))?;
        charge_value(budget, value)?;
    }
    Ok(())
}

/// Fixed object-key cost of one legacy chunk, span, link, or span event.
const LEGACY_CHUNK_KEY_BYTES: usize = 106 + 11 * STRING_COPY_OVERHEAD_BYTES;
const LEGACY_SPAN_KEY_BYTES: usize = 108 + 15 * STRING_COPY_OVERHEAD_BYTES;
const LEGACY_LINK_KEY_BYTES: usize = 53 + 6 * STRING_COPY_OVERHEAD_BYTES;
const LEGACY_SPAN_EVENT_KEY_BYTES: usize = 28 + 3 * STRING_COPY_OVERHEAD_BYTES;

/// Fixed object-key cost of one native chunk, span, link, or span event.
const NATIVE_CHUNK_KEY_BYTES: usize = 183 + 16 * STRING_COPY_OVERHEAD_BYTES;
const NATIVE_SPAN_KEY_BYTES: usize = 101 + 16 * STRING_COPY_OVERHEAD_BYTES;
const NATIVE_LINK_KEY_BYTES: usize = 40 + 5 * STRING_COPY_OVERHEAD_BYTES;
const NATIVE_SPAN_EVENT_KEY_BYTES: usize = 18 + 3 * STRING_COPY_OVERHEAD_BYTES;

struct ByteCounter<'a> {
    table: StringTable<'a>,
    total: usize,
}

impl ByteCounter<'_> {
    const fn add(&mut self, len: usize) {
        self.total = self
            .total
            .saturating_add(len.saturating_add(STRING_COPY_OVERHEAD_BYTES));
    }

    fn add_ref(&mut self, index: u32) -> Result<(), IdxConversionError> {
        let len = self.table.get(index)?.len();
        self.add(len);
        Ok(())
    }

    fn add_ref_unless_empty(&mut self, index: u32) -> Result<(), IdxConversionError> {
        let text = self.table.get(index)?;
        if !text.is_empty() {
            self.add(text.len());
        }
        Ok(())
    }

    fn add_attributes(
        &mut self,
        attributes: &std::collections::BTreeMap<u32, idx::AnyValue>,
        doubles_become_text: bool,
    ) -> Result<(), IdxConversionError> {
        for (key_ref, value) in attributes {
            self.add_ref(*key_ref)?;
            self.add_value(value, doubles_become_text)?;
        }
        Ok(())
    }

    /// Counts copied strings and byte values. Doubles count only where the legacy layout stores
    /// them as text. Nested elements count as the native values decoding builds.
    fn add_value(
        &mut self,
        value: &idx::AnyValue,
        doubles_become_text: bool,
    ) -> Result<(), IdxConversionError> {
        use idx::any_value::Value as IdxValue;
        match &value.value {
            Some(IdxValue::StringValueRef(index)) => self.add_ref(*index)?,
            Some(IdxValue::BytesValue(bytes)) => {
                self.add("$bytes".len());
                self.add(bytes.len());
            }
            Some(IdxValue::DoubleValue(double)) if doubles_become_text => {
                self.add(double_text_len(*double));
            }
            Some(IdxValue::ArrayValue(array)) => {
                for item in &array.values {
                    self.add_array_item(item)?;
                }
            }
            Some(IdxValue::KeyValueList(list)) => {
                for entry in &list.key_values {
                    self.add_ref(entry.key)?;
                    if let Some(item) = &entry.value {
                        self.add_value(item, false)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// An array element has no object key of its own, so each slot counts even when it is a
    /// scalar or an empty container.
    fn add_array_item(&mut self, value: &idx::AnyValue) -> Result<(), IdxConversionError> {
        use idx::any_value::Value as IdxValue;
        match &value.value {
            Some(IdxValue::StringValueRef(_)) => self.add_value(value, false),
            Some(IdxValue::ArrayValue(_) | IdxValue::KeyValueList(_) | IdxValue::BytesValue(_)) => {
                self.add(0);
                self.add_value(value, false)
            }
            _ => {
                self.add(0);
                Ok(())
            }
        }
    }
}

fn referenced_bytes(
    payload: &idx::TracerPayload,
    layout: TracesLayout,
) -> Result<usize, IdxConversionError> {
    let mut counter = ByteCounter {
        table: StringTable::new(&payload.strings),
        total: 0,
    };
    let tracer = [
        payload.container_id_ref,
        payload.language_name_ref,
        payload.language_version_ref,
        payload.tracer_version_ref,
        payload.runtime_id_ref,
        payload.app_version_ref,
    ];
    let legacy = layout == TracesLayout::Legacy;
    // Payload attributes are stored once and copied onto every chunk.
    counter.add_attributes(&payload.attributes, legacy)?;
    let payload_attributes = std::mem::take(&mut counter.total);
    // Decoding still builds the attribute map when there is no chunk to copy it onto.
    if payload.chunks.is_empty() {
        return Ok(payload_attributes);
    }
    for chunk in &payload.chunks {
        counter.total = counter.total.saturating_add(if legacy {
            LEGACY_CHUNK_KEY_BYTES
        } else {
            NATIVE_CHUNK_KEY_BYTES
        });
        counter.total = counter.total.saturating_add(payload_attributes);
        // Decoding copies these into every chunk before the legacy projection drops them.
        counter.add_ref(payload.env_ref)?;
        counter.add_ref(payload.hostname_ref)?;
        if !legacy {
            counter.add(32);
        }
        for index in tracer {
            counter.add_ref(index)?;
        }
        counter.add_ref(chunk.origin_ref)?;
        counter.add_attributes(&chunk.attributes, legacy)?;
        for span in &chunk.spans {
            if legacy {
                counter.total = counter.total.saturating_add(LEGACY_SPAN_KEY_BYTES);
            } else {
                counter.total = counter.total.saturating_add(NATIVE_SPAN_KEY_BYTES);
                counter.add(16);
                counter.add(16);
                counter.add(
                    idx::SpanKind::try_from(span.kind)
                        .map_or("unknown", idx::span_kind_name)
                        .len(),
                );
            }
            for index in [
                span.service_ref,
                span.name_ref,
                span.resource_ref,
                span.type_ref,
            ] {
                counter.add_ref(index)?;
            }
            for index in [span.env_ref, span.version_ref, span.component_ref] {
                if legacy {
                    counter.add_ref_unless_empty(index)?;
                } else {
                    counter.add_ref(index)?;
                }
            }
            counter.add_attributes(&span.attributes, false)?;
            for link in &span.links {
                if legacy {
                    counter.total = counter.total.saturating_add(LEGACY_LINK_KEY_BYTES);
                    counter.add(16);
                    counter.add(16);
                    counter.add(16);
                } else {
                    counter.total = counter.total.saturating_add(NATIVE_LINK_KEY_BYTES);
                    counter.add(32);
                    counter.add(16);
                }
                counter.add_ref(link.tracestate_ref)?;
                counter.add_attributes(&link.attributes, legacy)?;
            }
            for event in &span.events {
                counter.total = counter.total.saturating_add(if legacy {
                    LEGACY_SPAN_EVENT_KEY_BYTES
                } else {
                    NATIVE_SPAN_EVENT_KEY_BYTES
                });
                counter.add_ref(event.name_ref)?;
                counter.add_attributes(&event.attributes, false)?;
            }
        }
    }
    Ok(counter.total)
}

fn charge_value(budget: &ExpansionBudget, value: &Value) -> Result<(), IdxConversionError> {
    match value {
        Value::Object(map) => charge_map(budget, map),
        Value::Array(items) => {
            for item in items {
                if !matches!(item, Value::String(_) | Value::Bytes(_) | Value::Null) {
                    budget.charge(STRING_COPY_OVERHEAD_BYTES)?;
                }
                charge_value(budget, item)?;
            }
            Ok(())
        }
        Value::String(text) => budget.charge(text.len().saturating_add(STRING_COPY_OVERHEAD_BYTES)),
        Value::Bytes(bytes) => {
            budget.charge(bytes.len().saturating_add(STRING_COPY_OVERHEAD_BYTES))
        }
        Value::Null => budget.charge(STRING_COPY_OVERHEAD_BYTES),
        Value::Boolean(_)
        | Value::Integer(_)
        | Value::Float(_)
        | Value::Timestamp(_)
        | Value::Regex(_) => Ok(()),
    }
}
