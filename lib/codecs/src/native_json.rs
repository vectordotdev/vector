use std::{collections::HashSet, sync::LazyLock};

use chrono::{TimeZone, Utc};
use http::HeaderValue;
use prost_reflect::{
    DescriptorPool, DynamicMessage, FieldDescriptor, Kind, MessageDescriptor, ReflectMessage, Value,
};
use vector_core::event::{Event, proto};

const SOURCE_EVENT_ID_BYTES: usize = 16;
// Reserve one container below serde_json's default limit for an outer batch array.
const MAX_JSON_EVENT_DEPTH: usize = 126;

static DESCRIPTOR_POOL: LazyLock<DescriptorPool> =
    LazyLock::new(
        || match DescriptorPool::decode(proto::FILE_DESCRIPTOR_SET) {
            Ok(pool) => pool,
            Err(error) => panic!("native event descriptors must be valid: {error}"),
        },
    );

static EVENT_WRAPPER_DESCRIPTOR: LazyLock<MessageDescriptor> =
    LazyLock::new(
        || match DESCRIPTOR_POOL.get_message_by_name("event.EventWrapper") {
            Some(descriptor) => descriptor,
            None => panic!("native event descriptors must contain event.EventWrapper"),
        },
    );

static NATIVE_JSON_DESCRIPTOR: LazyLock<MessageDescriptor> = LazyLock::new(
    || match DESCRIPTOR_POOL.get_message_by_name("event.NativeJsonEnvelope") {
        Some(descriptor) => descriptor,
        None => panic!("native event descriptors must contain event.NativeJsonEnvelope"),
    },
);

pub(crate) fn to_json_value(event: Event) -> vector_common::Result<serde_json::Value> {
    let event = proto::EventWrapper::from_event_for_native_json(event);
    let encoded = prost::Message::encode_to_vec(&event);

    // The generated decoder counts map entries toward its recursion limit,
    // unlike prost-reflect. Reject events that cannot pass the decoding bridge.
    <proto::EventWrapper as prost::Message>::decode(encoded.as_slice())
        .map_err(|error| format!("Error encoding native JSON event: {error}"))?;

    // Bridge the generated event types to prost-reflect through their shared wire representation.
    let mut dynamic = DynamicMessage::decode(EVENT_WRAPPER_DESCRIPTOR.clone(), encoded.as_slice())
        .map_err(|error| format!("Error encoding native JSON event: {error}"))?;
    omit_deprecated_fields(&mut dynamic);

    let event_field = NATIVE_JSON_DESCRIPTOR
        .get_field_by_name("event")
        .unwrap_or_else(|| panic!("event.NativeJsonEnvelope must contain an event field"));
    let mut envelope = DynamicMessage::new(NATIVE_JSON_DESCRIPTOR.clone());
    envelope.set_field(&event_field, Value::Message(dynamic));

    // Intentionally allow the timestamp formatter to normalize Chrono leap seconds.
    // These events remain encodable, but their leap-second representation is lost.
    let mut json = serde_json::to_value(envelope)?;
    if !fits_json_depth(&json, MAX_JSON_EVENT_DEPTH) {
        return Err("Error encoding native JSON event: JSON nesting limit exceeded".into());
    }
    json.sort_all_objects();
    Ok(json)
}

fn fits_json_depth(value: &serde_json::Value, remaining_depth: usize) -> bool {
    if remaining_depth == 0 {
        return !value.is_array() && !value.is_object();
    }

    match value {
        serde_json::Value::Array(values) => values
            .iter()
            .all(|value| fits_json_depth(value, remaining_depth - 1)),
        serde_json::Value::Object(values) => values
            .values()
            .all(|value| fits_json_depth(value, remaining_depth - 1)),
        _ => true,
    }
}

pub(crate) fn from_dynamic_message(message: &DynamicMessage) -> vector_common::Result<Event> {
    let event_field = NATIVE_JSON_DESCRIPTOR
        .get_field_by_name("event")
        .unwrap_or_else(|| panic!("event.NativeJsonEnvelope must contain an event field"));
    let event_value = message.get_field(&event_field);
    let event = match event_value.as_ref() {
        Value::Message(event) if message.has_field(&event_field) => event,
        _ => return Err("Error decoding native JSON event: envelope is missing event".into()),
    };

    // See the corresponding wire bridge in `to_json_value`.
    let bytes = prost_reflect::prost::Message::encode_to_vec(event);
    let event = <proto::EventWrapper as prost::Message>::decode(bytes.as_slice())
        .map_err(|error| format!("Error decoding native JSON event: {error}"))?;
    validate_json_constraints(&event)
        .map_err(|error| format!("Error decoding native JSON event: {error}"))?;
    event
        .try_into()
        .map_err(|error| format!("Error decoding native JSON event: {error}").into())
}

pub(crate) fn descriptor() -> MessageDescriptor {
    NATIVE_JSON_DESCRIPTOR.clone()
}

#[allow(deprecated)]
fn validate_json_constraints(wrapper: &proto::EventWrapper) -> Result<(), &'static str> {
    // Core conversion rejects missing event/metric/sketch variants, invalid metric timestamps,
    // and mismatched sketch bins. Check only the additional native JSON constraints here.
    let Some(event) = wrapper.event.as_ref() else {
        return Ok(());
    };

    match event {
        proto::event_wrapper::Event::Log(log) => {
            validate_value(log.value.as_ref().ok_or("log is missing value")?)?;
            validate_optional_value(log.metadata.as_ref())?;
            validate_metadata(log.metadata_full.as_ref())
        }
        proto::event_wrapper::Event::Trace(trace) => {
            validate_values(trace.fields.values())?;
            validate_optional_value(trace.metadata.as_ref())?;
            validate_metadata(trace.metadata_full.as_ref())
        }
        proto::event_wrapper::Event::Metric(metric) => {
            proto::metric::Kind::try_from(metric.kind).map_err(|_| "metric has invalid kind")?;
            match metric.value.as_ref() {
                Some(proto::metric::Value::Distribution1(distribution)) => {
                    validate_statistic_kind(distribution.statistic)?;
                    if distribution.values.len() != distribution.sample_rates.len() {
                        return Err("distribution values and sample rates have different lengths");
                    }
                }
                Some(proto::metric::Value::Distribution2(distribution)) => {
                    validate_statistic_kind(distribution.statistic)?;
                }
                Some(proto::metric::Value::AggregatedHistogram1(histogram))
                    if histogram.buckets.len() != histogram.counts.len() =>
                {
                    return Err("histogram buckets and counts have different lengths");
                }
                Some(proto::metric::Value::AggregatedSummary1(summary))
                    if summary.quantiles.len() != summary.values.len() =>
                {
                    return Err("summary quantiles and values have different lengths");
                }
                Some(proto::metric::Value::Sketch(proto::Sketch {
                    sketch: Some(proto::sketch::Sketch::AgentDdSketch(sketch)),
                    ..
                })) => {
                    if sketch.k.iter().any(|key| i16::try_from(*key).is_err()) {
                        return Err("sketch contains an out-of-range bin key");
                    }
                    if sketch.n.iter().any(|count| u16::try_from(*count).is_err()) {
                        return Err("sketch contains an out-of-range bin count");
                    }
                }
                _ => {}
            }
            validate_optional_value(metric.metadata.as_ref())?;
            validate_metadata(metric.metadata_full.as_ref())
        }
    }
}

fn validate_metadata(metadata: Option<&proto::Metadata>) -> Result<(), &'static str> {
    if let Some(metadata) = metadata {
        validate_optional_value(metadata.value.as_ref())?;
        if let Some(api_key) = metadata
            .secrets
            .as_ref()
            .and_then(|secrets| secrets.entries.get("datadog_api_key"))
        {
            // Datadog sinks use forwarded API keys as HTTP header values.
            HeaderValue::from_str(api_key).map_err(|_| "metadata has invalid Datadog API key")?;
        }
        if !metadata.source_event_id.is_empty()
            && metadata.source_event_id.len() != SOURCE_EVENT_ID_BYTES
        {
            return Err("metadata has invalid source event ID");
        }
    }
    Ok(())
}

fn validate_statistic_kind(statistic: i32) -> Result<(), &'static str> {
    proto::StatisticKind::try_from(statistic)
        .map(|_| ())
        .map_err(|_| "distribution has invalid statistic kind")
}

fn validate_optional_value(value: Option<&proto::Value>) -> Result<(), &'static str> {
    if let Some(value) = value {
        validate_value(value)?;
    }
    Ok(())
}

fn validate_values<'a>(
    values: impl IntoIterator<Item = &'a proto::Value>,
) -> Result<(), &'static str> {
    for value in values {
        validate_value(value)?;
    }
    Ok(())
}

fn validate_value(value: &proto::Value) -> Result<(), &'static str> {
    // Core conversion tolerates missing kinds and unknown null enums, and can ignore legacy
    // metadata when metadata_full is present. Validate the complete tree to retain JSON's
    // stricter rejection of malformed values, including NaN and timestamps in ignored metadata.
    match value.kind.as_ref().ok_or("value is missing kind")? {
        proto::value::Kind::Timestamp(timestamp) => {
            validate_timestamp(timestamp.seconds, timestamp.nanos)
        }
        proto::value::Kind::Float(value) if value.is_nan() => Err("value contains NaN"),
        proto::value::Kind::Map(map) => validate_values(map.fields.values()),
        proto::value::Kind::Array(array) => validate_values(&array.items),
        proto::value::Kind::Null(value) => proto::ValueNull::try_from(*value)
            .map(|_| ())
            .map_err(|_| "value has invalid null kind"),
        _ => Ok(()),
    }
}

fn validate_timestamp(seconds: i64, nanos: i32) -> Result<(), &'static str> {
    #[allow(clippy::cast_sign_loss)]
    match Utc.timestamp_opt(seconds, nanos as u32).single() {
        Some(_) => Ok(()),
        None => Err("value contains an invalid timestamp"),
    }
}

/// Full names of the messages that declare a deprecated field or can contain, at any depth, a
/// message that does. Every other message is left untouched by [`omit_deprecated_fields`].
///
/// Without this, every event value (each one a nested `Value` message) would be walked field by
/// field, which made the walk one of the most expensive steps of native JSON encoding.
static MESSAGES_WITH_DEPRECATED_FIELDS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let messages: Vec<MessageDescriptor> = DESCRIPTOR_POOL.all_messages().collect();
    let mut found: HashSet<String> = messages
        .iter()
        .filter(|message| message.fields().any(|field| is_deprecated(&field)))
        .map(|message| message.full_name().to_owned())
        .collect();
    // Propagate to the messages that can contain one of them until nothing changes.
    loop {
        let before = found.len();
        for message in &messages {
            if !found.contains(message.full_name())
                && message.fields().any(|field| {
                    nested_message(&field).is_some_and(|nested| found.contains(nested.full_name()))
                })
            {
                found.insert(message.full_name().to_owned());
            }
        }
        if found.len() == before {
            return found;
        }
    }
});

fn is_deprecated(field: &FieldDescriptor) -> bool {
    field
        .field_descriptor_proto()
        .options
        .as_ref()
        .and_then(|options| options.deprecated)
        .unwrap_or(false)
}

/// The message type held by a field, including the value type of a map field.
fn nested_message(field: &FieldDescriptor) -> Option<MessageDescriptor> {
    match field.kind() {
        Kind::Message(message) if field.is_map() => match message.map_entry_value_field().kind() {
            Kind::Message(value) => Some(value),
            _ => None,
        },
        Kind::Message(message) => Some(message),
        _ => None,
    }
}

fn omit_deprecated_fields(message: &mut DynamicMessage) {
    let descriptor = message.descriptor();
    if !MESSAGES_WITH_DEPRECATED_FIELDS.contains(descriptor.full_name()) {
        return;
    }
    for field in descriptor.fields() {
        if !message.has_field(&field) {
            continue;
        }
        if is_deprecated(&field) {
            message.clear_field(&field);
        } else if nested_message(&field)
            .is_some_and(|nested| MESSAGES_WITH_DEPRECATED_FIELDS.contains(nested.full_name()))
        {
            omit_deprecated_nested_fields(message.get_field_mut(&field));
        }
    }
}

fn omit_deprecated_nested_fields(value: &mut Value) {
    match value {
        Value::Message(message) => omit_deprecated_fields(message),
        Value::List(values) => values.iter_mut().for_each(omit_deprecated_nested_fields),
        Value::Map(values) => values.values_mut().for_each(omit_deprecated_nested_fields),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The previous implementation, which visits every set field of every message.
    fn omit_deprecated_fields_everywhere(message: &mut DynamicMessage) {
        let fields = message.descriptor().fields().collect::<Vec<_>>();
        for field in fields {
            if is_deprecated(&field) {
                message.clear_field(&field);
            } else if message.has_field(&field) {
                match message.get_field_mut(&field) {
                    Value::Message(message) => omit_deprecated_fields_everywhere(message),
                    Value::List(values) => values.iter_mut().for_each(|value| {
                        if let Value::Message(message) = value {
                            omit_deprecated_fields_everywhere(message);
                        }
                    }),
                    Value::Map(values) => values.values_mut().for_each(|value| {
                        if let Value::Message(message) = value {
                            omit_deprecated_fields_everywhere(message);
                        }
                    }),
                    _ => {}
                }
            }
        }
    }

    fn wrapper(json: serde_json::Value) -> DynamicMessage {
        DynamicMessage::deserialize(EVENT_WRAPPER_DESCRIPTOR.clone(), json).unwrap()
    }

    #[test]
    fn deprecated_fields_are_only_searched_where_they_can_occur() {
        for name in [
            "event.EventWrapper",
            "event.Log",
            "event.Metric",
            "event.Trace",
        ] {
            assert!(MESSAGES_WITH_DEPRECATED_FIELDS.contains(name), "{name}");
        }
        for name in [
            "event.Value",
            "event.ValueMap",
            "event.ValueArray",
            "event.Metadata",
        ] {
            assert!(!MESSAGES_WITH_DEPRECATED_FIELDS.contains(name), "{name}");
        }
    }

    #[test]
    fn omits_the_same_fields_as_a_full_walk() {
        let value = serde_json::json!({
            "map": {"fields": {
                "nested": {"array": {"items": [{"rawBytes": "aGk="}, {"integer": "1"}]}},
                "flag": {"boolean": true}
            }}
        });
        let inputs = [
            serde_json::json!({"log": {
                "fields": {"deprecated": {"rawBytes": "aGk="}},
                "value": value,
                "metadata": {"integer": "7"},
                "metadataFull": {"value": value}
            }}),
            serde_json::json!({"trace": {
                "fields": {"kept": value},
                "metadata": {"integer": "7"}
            }}),
            serde_json::json!({"metric": {
                "name": "requests",
                "tagsV1": {"host": "a"},
                "tagsV2": {"host": {"values": [{"value": "a"}]}},
                "counter": {"value": 1.0},
                "metadata": {"integer": "7"},
                "metadataFull": {"value": value}
            }}),
            serde_json::json!({"metric": {
                "name": "latency",
                "distribution1": {"values": [1.0], "sampleRates": [1]}
            }}),
        ];
        for input in inputs {
            let mut expected = wrapper(input.clone());
            omit_deprecated_fields_everywhere(&mut expected);
            let mut actual = wrapper(input.clone());
            omit_deprecated_fields(&mut actual);
            assert_eq!(expected, actual, "{input}");
            assert_ne!(
                wrapper(input.clone()),
                actual,
                "nothing was omitted from {input}"
            );
        }
    }
}
